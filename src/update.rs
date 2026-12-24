//! Downloading, extracting and installing a GTFS feed.
//!
//! The feed is fetched from BART's permalink, which always serves the
//! current release, and installed into the user cache directory. The
//! installation is atomic: a partially extracted feed is never visible to
//! readers.
//!
//! See `docs/03-data-sources.md` for the on-disk layout and the update
//! lifecycle.

use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::attributes::calendar::Calendar;
use crate::attributes::calendar_dates::CalendarDate;
use crate::attributes::feed_info::FeedInfo;
use crate::error::{Error, Result};
use crate::helper;
use crate::paths;

/// The permalink to BART's current GTFS schedule feed.
///
/// The response is a `301` to a versioned file whose name encodes the
/// coverage window; the redirect is followed automatically.
///
/// BART sometimes points this permalink at a *future* release before the
/// current one has expired. Do not trust the redirect on its own: see
/// [`probe_release`] and [`FEED_PAGE_URL`].
pub const FEED_URL: &str = "https://www.bart.gov/dev/schedules/google_transit.zip";

/// BART's GTFS developer page, which links to the dated archive that is
/// actually current.
///
/// When the permalink points at a future or expired release, the active
/// archive URL is taken from this page instead. Only the linked archive
/// URLs are trusted — the page's link text has been wrong before.
pub const FEED_PAGE_URL: &str = "https://www.bart.gov/schedules/developers/gtfs";

const BART_ORIGIN: &str = "https://www.bart.gov";

/// The tables a BART feed is expected to contain.
pub const EXPECTED_TABLES: [&str; 18] = crate::attributes::TABLE_NAMES;

/// A downloaded feed, before it is installed.
pub struct DownloadedFeed {
    /// The raw archive bytes.
    pub bytes: Vec<u8>,
    /// The URL the download was ultimately served from.
    pub source_url: String,
    /// The feed's version, read out of the archive.
    pub version: Option<String>,
    /// The feed's metadata, read out of the archive.
    pub feed_info: Option<FeedInfo>,
    /// The window during which the feed's service actually runs.
    pub coverage: Option<(NaiveDate, NaiveDate)>,
    /// The `Last-Modified` header of the response, if the server sent one.
    pub last_modified: Option<String>,
}

/// A pointer to the release the server is currently offering.
///
/// BART's permalink redirects to a file whose name encodes the coverage
/// window and a release counter — `google_transit_20260810-20270108_v02.zip`
/// — and that name changes with every release.
///
/// It is the only reliable release identifier: `feed_info.txt`'s
/// `feed_version` is the same in every release BART has published, so
/// comparing it can never detect a new feed.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Release {
    /// The URL the release is served from, after redirects.
    pub url: String,
    /// The file name, e.g. `google_transit_20260810-20270108_v02.zip`.
    pub name: Option<String>,
    /// The `Last-Modified` header of the release, if the server sent one.
    pub last_modified: Option<String>,
}

impl Release {
    /// Whether this release is the same as `other`.
    ///
    /// The name is the primary signal. The modification time only breaks
    /// ties, and only when both sides have one.
    pub fn is_same(&self, other: &Release) -> bool {
        if self.name != other.name {
            return false;
        }
        match (&self.last_modified, &other.last_modified) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    /// A short name for the release, for printing.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.url)
    }

    /// The coverage window encoded in the release's filename, if it has one.
    pub fn coverage(&self) -> Option<(NaiveDate, NaiveDate)> {
        self.name
            .as_deref()
            .and_then(release_coverage)
            .or_else(|| release_coverage(&self.url))
    }

    /// Whether the release's filename says it covers `date`.
    pub fn is_active_on(&self, date: NaiveDate) -> bool {
        self.coverage()
            .is_some_and(|(start, end)| start <= date && date <= end)
    }
}

/// The name of the release a URL points at.
pub fn release_name(url: &str) -> Option<String> {
    url.rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// The coverage window encoded in a versioned release filename.
///
/// BART names releases `google_transit_YYYYMMDD-YYYYMMDD_vNN.zip`, where the
/// two dates are the service window. Returns `None` for anything that does
/// not have that shape, including the unfinished `google_transit.zip`
/// permalink.
pub fn release_coverage(name: &str) -> Option<(NaiveDate, NaiveDate)> {
    let file = name
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .split(['?', '#'])
        .next()
        .unwrap_or(name);
    let rest = file.strip_prefix("google_transit_")?;
    let (start, rest) = rest.split_once('-')?;
    let (end, suffix) = rest.split_once('_')?;

    if start.len() != 8 || end.len() != 8 {
        return None;
    }

    let revision = suffix.strip_suffix(".zip")?.strip_prefix('v')?;
    if revision.is_empty() || !revision.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let start = helper::parse_gtfs_date(start)?;
    let end = helper::parse_gtfs_date(end)?;
    Some((start, end))
}

/// The bookkeeping the tool keeps about the installed feed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateState {
    /// The version of the installed feed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_version: Option<String>,
    /// When the feed was downloaded, in RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloaded_at: Option<String>,
    /// When the feed was last checked for updates, in RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    /// The URL the feed was downloaded from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// The `Last-Modified` header of the downloaded release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
}

impl UpdateState {
    /// The release the installed feed came from, as far as the state records.
    pub fn release(&self) -> Option<Release> {
        let url = self.source_url.clone()?;
        Some(Release {
            name: release_name(&url),
            url,
            last_modified: self.last_modified.clone(),
        })
    }
}

/// Something worth telling the user about the installed feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Staleness {
    /// The feed's coverage window has ended.
    Expired {
        /// How many days ago it ended.
        days: i64,
    },
    /// The feed's coverage window ends soon.
    ExpiringSoon {
        /// How many days are left.
        days: i64,
    },
    /// The feed's coverage window has not started yet.
    NotYetValid,
    /// The feed has not been checked for updates in a while.
    CheckStale {
        /// How many days since the last check.
        days: i64,
    },
    /// There is no feed installed.
    Missing,
    /// The feed is installed but its coverage window could not be worked out.
    UnknownCoverage,
}

impl Staleness {
    /// A human-readable description of the condition.
    pub fn message(&self) -> String {
        match self {
            Staleness::Expired { days } => format!(
                "the feed expired {days} day{} ago; run `bart-rs update`",
                if *days == 1 { "" } else { "s" }
            ),
            Staleness::ExpiringSoon { days } => {
                format!(
                    "the feed expires in {days} day{}",
                    if *days == 1 { "" } else { "s" }
                )
            }
            Staleness::NotYetValid => "the feed's coverage window has not started yet".to_string(),
            Staleness::CheckStale { days } => format!(
                "the feed has not been checked for {days} day{}; run `bart-rs update --check`",
                if *days == 1 { "" } else { "s" }
            ),
            Staleness::Missing => "no feed is installed; run `bart-rs update`".to_string(),
            Staleness::UnknownCoverage => {
                "the feed's coverage window could not be determined".to_string()
            }
        }
    }
}

/// Build an HTTP client with a sensible user agent and timeouts.
pub fn client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("bart-rs/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| Error::Http {
            url: FEED_URL.to_owned(),
            source: e,
        })
}

/// The current service date in Pacific time.
///
/// Coverage windows are service-day dates, so this uses the same 04:00
/// rollover as the schedule queries. Between midnight and 04:00 the active
/// feed is still the one covering yesterday's service day.
fn today_service_date() -> NaiveDate {
    crate::schedule::current_service_date(crate::schedule::now_pacific())
}

/// Ask the permalink where it redirects, without downloading the feed.
fn probe_permalink(client: &reqwest::blocking::Client) -> Result<Release> {
    let response = client.head(FEED_URL).send().map_err(|e| Error::Http {
        url: FEED_URL.to_owned(),
        source: e,
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(Error::HttpStatus {
            url: FEED_URL.to_owned(),
            status: status.as_u16(),
        });
    }

    let url = response.url().to_string();
    let last_modified = response
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);

    Ok(Release {
        name: release_name(&url),
        url,
        last_modified,
    })
}

/// Fetch BART's GTFS developer page, which links to the dated archives.
fn fetch_feed_page(client: &reqwest::blocking::Client) -> Result<String> {
    let response = client.get(FEED_PAGE_URL).send().map_err(|e| Error::Http {
        url: FEED_PAGE_URL.to_owned(),
        source: e,
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(Error::HttpStatus {
            url: FEED_PAGE_URL.to_owned(),
            status: status.as_u16(),
        });
    }

    let bytes = response.bytes().map_err(|e| Error::Http {
        url: FEED_PAGE_URL.to_owned(),
        source: e,
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The dated archive URLs linked from the GTFS developer page.
///
/// Only `href` values whose filename has BART's versioned release shape are
/// considered. Link text is deliberately ignored: BART has left stale
/// "Starting …" labels pointing at the active archive.
fn archive_links(html: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut search_from = 0;

    while let Some(relative) = html[search_from..].find("href=") {
        let attr_start = search_from + relative;
        let mut value_start = attr_start + "href=".len();
        let bytes = html.as_bytes();
        while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace() {
            value_start += 1;
        }
        let Some(&quote) = bytes.get(value_start) else {
            break;
        };
        if quote != b'"' && quote != b'\'' {
            search_from = value_start;
            continue;
        }
        let content_start = value_start + 1;
        let Some(end_relative) = html[content_start..].find(quote as char) else {
            break;
        };
        let content_end = content_start + end_relative;
        let raw = html[content_start..content_end].trim();

        if raw.contains("google_transit_")
            && release_coverage(raw).is_some()
            && let Some(url) = resolve_archive_url(raw)
            && !urls.contains(&url)
        {
            urls.push(url);
        }

        search_from = content_end + 1;
    }

    urls
}

/// Turn an archive link from the GTFS page into an absolute BART URL.
fn resolve_archive_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.starts_with('/') && !raw.starts_with("//") {
        Some(format!("{BART_ORIGIN}{raw}"))
    } else if let Some(rest) = raw.strip_prefix("http://www.bart.gov/") {
        Some(format!("https://www.bart.gov/{rest}"))
    } else if let Some(rest) = raw.strip_prefix("//www.bart.gov/") {
        Some(format!("https://www.bart.gov/{rest}"))
    } else if raw.starts_with("https://") {
        Some(raw.to_string())
    } else {
        None
    }
}

/// Pick the release that should be installed on `today`.
///
/// A release whose filename window covers today wins. If none does (BART's
/// filename end date can be a couple of days before the calendar's last
/// service day), the most recently ended release that has already started
/// is used; that is the one that may still be covering the weekend.
///
/// Releases that have not started yet are never selected here. That is what
/// stops a prematurely switched permalink from replacing an active feed
/// with a future one.
fn choose_active_release(candidates: &[Release], today: NaiveDate) -> Option<Release> {
    let parsed: Vec<(&Release, NaiveDate, NaiveDate)> = candidates
        .iter()
        .filter_map(|release| release.coverage().map(|(start, end)| (release, start, end)))
        .collect();

    let covering = parsed
        .iter()
        .filter(|(_, start, end)| *start <= today && today <= *end)
        .max_by(|a, b| a.1.cmp(&b.1).then(a.2.cmp(&b.2)))
        .map(|(release, _, _)| (*release).clone());
    if covering.is_some() {
        return covering;
    }

    parsed
        .iter()
        .filter(|(_, start, _)| *start <= today)
        .max_by(|a, b| a.2.cmp(&b.2).then(a.1.cmp(&b.1)))
        .map(|(release, _, _)| (*release).clone())
}

/// Ask for the `Last-Modified` header on a dated archive.
fn head_last_modified(client: &reqwest::blocking::Client, url: &str) -> Result<Option<String>> {
    let response = client.head(url).send().map_err(|e| Error::Http {
        url: url.to_owned(),
        source: e,
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(Error::HttpStatus {
            url: url.to_owned(),
            status: status.as_u16(),
        });
    }

    Ok(response
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string))
}

/// Resolve the release that covers `today`.
///
/// The permalink is asked first with a `HEAD`. If its redirect points at a
/// release that covers `today`, that is the answer. If it points at a
/// future or expired release, the GTFS developer page is read for its dated
/// archive links and the active one is chosen. A `HEAD` on the chosen
/// archive gets its modification time for tie-breaking.
fn resolve_release_at(client: &reqwest::blocking::Client, today: NaiveDate) -> Result<Release> {
    let permalink = probe_permalink(client).ok();
    if let Some(release) = &permalink
        && release.is_active_on(today)
    {
        return Ok(release.clone());
    }

    let html = fetch_feed_page(client)?;
    let mut candidates: Vec<Release> = archive_links(&html)
        .into_iter()
        .map(|url| Release {
            name: release_name(&url),
            url,
            last_modified: None,
        })
        .collect();
    if let Some(release) = permalink {
        candidates.push(release);
    }

    let mut selected = choose_active_release(&candidates, today).ok_or_else(|| {
        Error::msg(format!(
            "no active BART GTFS release covers {today}; refusing to use a future or expired feed"
        ))
    })?;

    if selected.last_modified.is_none() {
        selected.last_modified = head_last_modified(client, &selected.url).ok().flatten();
    }

    Ok(selected)
}

/// Refuse to install a feed whose calendar does not cover `today`.
fn ensure_active_coverage(
    coverage: Option<(NaiveDate, NaiveDate)>,
    today: NaiveDate,
) -> Result<()> {
    match coverage {
        Some((start, end)) if start <= today && today <= end => Ok(()),
        Some((start, end)) => Err(Error::msg(format!(
            "the downloaded feed covers {start} to {end}, not {today}; \
             refusing to install an inactive feed"
        ))),
        None => Err(Error::msg(
            "the downloaded feed has no calendar coverage; refusing to install it",
        )),
    }
}

/// Fetch one resolved release and check that its calendar covers `today`.
fn download_release(
    client: &reqwest::blocking::Client,
    release: &Release,
    today: NaiveDate,
) -> Result<DownloadedFeed> {
    let response = client.get(&release.url).send().map_err(|e| Error::Http {
        url: release.url.clone(),
        source: e,
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(Error::HttpStatus {
            url: release.url.clone(),
            status: status.as_u16(),
        });
    }

    let source_url = response.url().to_string();
    let last_modified = response
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .or_else(|| release.last_modified.clone());
    let bytes = response
        .bytes()
        .map_err(|e| Error::Http {
            url: release.url.clone(),
            source: e,
        })?
        .to_vec();

    let (version, feed_info) = read_feed_info(&bytes)?;
    let coverage = coverage_from_archive(&bytes);
    ensure_active_coverage(coverage, today)?;

    Ok(DownloadedFeed {
        bytes,
        source_url,
        version,
        feed_info,
        coverage,
        last_modified,
    })
}

/// Download the feed that covers today, without installing it.
///
/// The permalink is resolved first, with a fallback to the dated archive
/// linked from BART's GTFS page when the permalink points at a future or
/// expired release. The archive's actual calendar coverage is checked
/// before the feed is returned, so an inactive release is rejected rather
/// than handed to the installer.
pub fn download_latest(client: &reqwest::blocking::Client) -> Result<DownloadedFeed> {
    let today = today_service_date();
    let release = resolve_release_at(client, today)?;
    download_release(client, &release, today)
}

/// Ask BART which release is currently active, without downloading the feed.
///
/// A `HEAD` request follows the permalink redirect and reports the release
/// it points at. If that release's filename does not cover today — BART
/// switches the permalink to the next release early — the dated archive
/// linked from the GTFS developer page is inspected and the active one is
/// returned instead.
///
/// A future or expired release is never returned as the offered release.
pub fn probe_release(client: &reqwest::blocking::Client) -> Result<Release> {
    resolve_release_at(client, today_service_date())
}

/// Read one of the GTFS tables out of a zipped feed.
fn read_archive_table<T: serde::de::DeserializeOwned>(bytes: &[u8], name: &str) -> Result<Vec<T>> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| Error::BadArchive(e.to_string()))?;

    let mut file = archive
        .by_name(name)
        .map_err(|_| Error::BadArchive(format!("the archive has no {name}")))?;

    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| Error::BadArchive(format!("could not read {name}: {e}")))?;

    helper::parse_table(&text, name)
}

/// The window during which a downloaded feed's service actually runs.
fn coverage_from_archive(bytes: &[u8]) -> Option<(NaiveDate, NaiveDate)> {
    let calendar = read_archive_table::<Calendar>(bytes, "calendar.txt").ok()?;
    let calendar_dates = read_archive_table::<CalendarDate>(bytes, "calendar_dates.txt").ok()?;
    crate::attributes::calendar::coverage(&calendar, &calendar_dates)
}

/// Read `feed_info.txt` out of a zipped feed.
fn read_feed_info(bytes: &[u8]) -> Result<(Option<String>, Option<FeedInfo>)> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| Error::BadArchive(e.to_string()))?;

    let mut file = archive
        .by_name("feed_info.txt")
        .map_err(|_| Error::BadArchive("the archive has no feed_info.txt".to_string()))?;

    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| Error::BadArchive(format!("could not read feed_info.txt: {e}")))?;

    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());

    let mut records = reader.records();
    let record = records
        .next()
        .transpose()
        .map_err(|e| Error::BadArchive(format!("could not parse feed_info.txt: {e}")))?
        .ok_or_else(|| Error::BadArchive("feed_info.txt is empty".to_string()))?;

    let mut info = FeedInfo {
        publisher_name: record.get(0).unwrap_or_default().to_string(),
        publisher_url: record.get(1).filter(|s| !s.is_empty()).map(str::to_string),
        lang: record.get(2).filter(|s| !s.is_empty()).map(str::to_string),
        start_date: record
            .get(3)
            .filter(|s| !s.is_empty())
            .and_then(crate::helper::parse_gtfs_date),
        end_date: record
            .get(4)
            .filter(|s| !s.is_empty())
            .and_then(crate::helper::parse_gtfs_date),
        version: record.get(5).filter(|s| !s.is_empty()).map(str::to_string),
    };
    if info.publisher_name.is_empty() {
        info.publisher_name = "Unknown".to_string();
    }

    let version = info.version.clone();
    Ok((version, Some(info)))
}

/// Extract a zipped feed into `dest`.
///
/// The archive must contain all 18 tables; anything else is rejected rather
/// than installed.
pub fn extract(bytes: &[u8], dest: &Path) -> Result<()> {
    fs::create_dir_all(dest).map_err(|e| Error::io(dest, e))?;

    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| Error::BadArchive(e.to_string()))?;

    let mut written: Vec<String> = Vec::new();

    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| Error::BadArchive(e.to_string()))?;

        if entry.is_dir() {
            continue;
        }

        // `zip` 9 validates the entry name and returns an error rather than
        // handing back a lossy string, so a name that is not valid UTF-8 is
        // rejected here rather than being mangled.
        let name = entry
            .name()
            .map_err(|e| Error::BadArchive(e.to_string()))?
            .into_owned();
        // Refuse anything that could escape the destination directory.
        if name.contains("..") || name.starts_with('/') || name.contains('\\') {
            return Err(Error::BadArchive(format!(
                "the archive contains an unsafe path: {name}"
            )));
        }

        // Only the top-level .txt tables are wanted; anything else (README,
        // licence files, nested directories) is ignored.
        if !name.ends_with(".txt") || name.contains('/') {
            continue;
        }

        let target = dest.join(&name);
        let mut buffer = Vec::with_capacity(entry.size() as usize);
        entry
            .read_to_end(&mut buffer)
            .map_err(|e| Error::io(&target, e))?;

        let mut file = fs::File::create(&target).map_err(|e| Error::io(&target, e))?;
        file.write_all(&buffer).map_err(|e| Error::io(&target, e))?;

        written.push(name);
    }

    let missing: Vec<String> = EXPECTED_TABLES
        .iter()
        .map(|t| format!("{t}.txt"))
        .filter(|f| !written.iter().any(|w| w == f))
        .collect();

    if !missing.is_empty() {
        return Err(Error::BadArchive(format!(
            "the archive is missing {} of the expected tables: {}",
            missing.len(),
            missing.join(", ")
        )));
    }

    Ok(())
}

/// Install a staged feed as the current one.
///
/// The swap is atomic from a reader's point of view: the staging directory is
/// renamed into place, and the previous feed is removed afterwards. If the
/// rename fails, the previous feed is put back.
pub fn install(staging: &Path, feed_dir: &Path) -> Result<()> {
    fs::create_dir_all(feed_dir).map_err(|e| Error::io(feed_dir, e))?;

    let current = feed_dir.join("current");
    let previous = feed_dir.join(".previous");

    if previous.exists() {
        let _ = fs::remove_dir_all(&previous);
    }

    let had_current = current.exists();
    if had_current {
        fs::rename(&current, &previous).map_err(|e| Error::io(&current, e))?;
    }

    if let Err(e) = fs::rename(staging, &current) {
        // Put the old feed back before giving up.
        if had_current {
            let _ = fs::rename(&previous, &current);
        }
        return Err(Error::io(&current, e));
    }

    if had_current {
        let _ = fs::remove_dir_all(&previous);
    }

    Ok(())
}

/// Store the downloaded archive.
pub fn store_archive(bytes: &[u8], version: Option<&str>) -> Result<PathBuf> {
    let dir = paths::archives_dir()?;
    fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;

    let name = match version {
        Some(v) => format!("{v}.zip"),
        None => "unknown.zip".to_string(),
    };
    let path = dir.join(name);
    fs::write(&path, bytes).map_err(|e| Error::io(&path, e))?;
    Ok(path)
}

/// Read the bookkeeping file, returning the default if it does not exist.
pub fn read_state() -> Result<UpdateState> {
    let path = paths::state_path()?;
    if !path.exists() {
        return Ok(UpdateState::default());
    }

    let text = fs::read_to_string(&path).map_err(|e| Error::State {
        path: path.clone(),
        source: e,
    })?;

    serde_json::from_str(&text).map_err(|e| Error::State {
        path: path.clone(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()),
    })
}

/// Write the bookkeeping file.
pub fn write_state(state: &UpdateState) -> Result<()> {
    let path = paths::state_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }

    let text = serde_json::to_string_pretty(state)
        .map_err(|e| Error::msg(format!("could not serialise the feed state: {e}")))?;
    fs::write(&path, text).map_err(|e| Error::State {
        path: path.clone(),
        source: e,
    })
}

/// Check the release the server is offering, without downloading the feed.
///
/// The whole feed is not fetched: a `HEAD` request is enough to learn which
/// release is current.
pub fn check_latest(client: &reqwest::blocking::Client) -> Result<Release> {
    probe_release(client)
}

/// Work out what is worth telling the user about the installed feed.
///
/// `coverage` is the window during which the feed's service actually runs.
/// It is taken from the calendar rather than from `feed_info.txt`, because
/// BART leaves `feed_info.txt` describing the previous release.
pub fn staleness(
    coverage: Option<(NaiveDate, NaiveDate)>,
    state: &UpdateState,
    now: DateTime<Utc>,
) -> Vec<Staleness> {
    let mut warnings = Vec::new();

    let Some((start, end)) = coverage else {
        warnings.push(if state.feed_version.is_some() {
            Staleness::UnknownCoverage
        } else {
            Staleness::Missing
        });
        return warnings;
    };

    let today = now.date_naive();

    if end < today {
        warnings.push(Staleness::Expired {
            days: (today - end).num_days(),
        });
    } else if (end - today).num_days() <= 7 {
        warnings.push(Staleness::ExpiringSoon {
            days: (end - today).num_days(),
        });
    }

    if start > today {
        warnings.push(Staleness::NotYetValid);
    }

    if let Some(checked) = state
        .last_checked_at
        .as_deref()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
    {
        let days = (now - checked.with_timezone(&Utc)).num_days();
        if days >= 7 {
            warnings.push(Staleness::CheckStale { days });
        }
    }

    warnings
}

/// Whether a date falls inside a feed's coverage window.
pub fn is_covered(info: &FeedInfo, date: NaiveDate) -> bool {
    info.start_date.is_none_or(|start| date >= start) && info.end_date.is_none_or(|end| date <= end)
}

/// The age of a timestamp, in days.
pub fn age_in_days(now: DateTime<Utc>, then: DateTime<Utc>) -> i64 {
    Duration::num_days(&(now - then))
}

/// What [`ensure_current`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The installed feed was already the release the server is offering.
    UpToDate {
        /// The release that is installed.
        release: Option<Release>,
    },
    /// A new release was downloaded and installed.
    Updated {
        /// The release that was installed, if it could be identified.
        release: Option<Release>,
        /// How many bytes were downloaded.
        bytes: usize,
    },
    /// The server could not be reached, so the installed feed was left alone.
    ///
    /// This is not an error: an application that is merely showing a
    /// schedule should keep working offline with whatever it already has.
    /// The installed feed may still be perfectly good.
    Unreachable {
        /// Why the check failed.
        reason: String,
    },
}

/// Make sure the installed feed is the current release, downloading it if not.
///
/// This is the whole update lifecycle in one call, and it is what an
/// application should do on startup: ask the server which release it is
/// offering (a `HEAD` request, so it costs nothing), compare that with the
/// installed feed, and download only if they differ.
///
/// A failure to reach the server is reported as
/// [`UpdateOutcome::Unreachable`] rather than as an error, because an
/// application that is showing a schedule should keep working offline with
/// whatever feed it already has. Everything else — a corrupt archive, a
/// missing table, a failure to write the feed directory — is an error.
///
/// The feed is installed atomically, so a reader never sees a half-written
/// feed, even if this is called while another process is reading.
///
/// # Example
///
/// ```no_run
/// use bart_rs::update::{self, UpdateOutcome};
///
/// let client = update::client()?;
/// match update::ensure_current(&client)? {
///     UpdateOutcome::UpToDate { .. } => println!("already current"),
///     UpdateOutcome::Updated { bytes, .. } => println!("downloaded {bytes} bytes"),
///     UpdateOutcome::Unreachable { reason } => println!("offline: {reason}"),
/// }
/// # Ok::<(), bart_rs::Error>(())
/// ```
pub fn ensure_current(client: &reqwest::blocking::Client) -> Result<UpdateOutcome> {
    ensure_current_with(client, false)
}

/// Make sure the installed feed is current, optionally forcing a download.
///
/// With `force`, the feed is downloaded and installed even if it is already
/// the current release. That is worth doing occasionally, because BART
/// occasionally re-publishes a release with corrections under the same
/// versioned name.
pub fn ensure_current_with(
    client: &reqwest::blocking::Client,
    force: bool,
) -> Result<UpdateOutcome> {
    let mut state = read_state()?;
    let local = state.release();

    let today = today_service_date();

    // A HEAD request tells us which release is currently active without
    // paying for the feed. If the permalink points at a future or expired
    // release, probing falls back to the dated archive on BART's GTFS page.
    // If that fails, the safest thing is to leave the installed feed alone.
    let remote = match resolve_release_at(client, today) {
        Ok(release) => release,
        Err(e) => {
            return Ok(UpdateOutcome::Unreachable {
                reason: e.to_string(),
            });
        }
    };

    if !force
        && let Some(local) = &local
        && local.is_same(&remote)
    {
        state.last_checked_at = Some(Utc::now().to_rfc3339());
        write_state(&state)?;
        return Ok(UpdateOutcome::UpToDate {
            release: Some(remote),
        });
    }

    // The download itself is also checked against the archive's calendar
    // before anything on disk is touched, so an inactive release cannot
    // replace a working installed feed.
    let download = download_release(client, &remote, today)?;

    let archive = store_archive(&download.bytes, download.version.as_deref())?;

    let feed_dir = paths::feed_dir()?;
    let staging = feed_dir.join(format!(".staging-{}", std::process::id()));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }

    extract(&download.bytes, &staging)?;
    install(&staging, &feed_dir)?;

    write_state(&UpdateState {
        feed_version: download.version.clone(),
        downloaded_at: Some(Utc::now().to_rfc3339()),
        last_checked_at: Some(Utc::now().to_rfc3339()),
        source_url: Some(download.source_url.clone()),
        last_modified: download.last_modified.clone(),
    })?;

    let installed_release = Release {
        url: download.source_url.clone(),
        name: release_name(&download.source_url),
        last_modified: download.last_modified.clone(),
    };

    Ok(UpdateOutcome::Updated {
        release: Some(installed_release),
        bytes: archive
            .metadata()
            .map(|m| m.len() as usize)
            .unwrap_or(download.bytes.len()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
    }

    fn release(url: &str) -> Release {
        Release {
            url: url.to_string(),
            name: release_name(url),
            last_modified: None,
        }
    }

    #[test]
    fn release_coverage_parses_the_versioned_filename() {
        assert_eq!(
            release_coverage("google_transit_20260810-20270108_v06.zip"),
            Some((date(2026, 8, 10), date(2027, 1, 8)))
        );
        assert_eq!(
            release_coverage(
                "https://www.bart.gov/sites/default/files/2026-12/\
                 google_transit_20270111-20270806_v01.zip"
            ),
            Some((date(2027, 1, 11), date(2027, 8, 6)))
        );
        assert_eq!(release_coverage("google_transit.zip"), None);
        assert_eq!(
            release_coverage("google_transit_20260230-20270108_v01.zip"),
            None
        );
        assert_eq!(
            release_coverage("google_transit_20260810-20270108.zip"),
            None
        );
    }

    #[test]
    fn archive_links_reads_href_values_not_link_text() {
        let html = r#"
            <p>Current archive until Jan 10th, 2027</p>
            <a href="/sites/default/files/2026-12/google_transit_20260810-20270108_v06.zip"
               title="google_transit_20270111-20270806_v01.zip">Starting Jan 11th, 2027</a>
            <a href='http://www.bart.gov/sites/default/files/2026-12/google_transit_20260810-20270108_v06.zip'>dupe</a>
            <a href="/dev/schedules/google_transit.zip">permalink</a>
        "#;
        assert_eq!(
            archive_links(html),
            vec![
                "https://www.bart.gov/sites/default/files/2026-12/\
                 google_transit_20260810-20270108_v06.zip"
                    .to_string()
            ]
        );
    }

    #[test]
    fn a_future_permalink_does_not_beat_an_active_archive() {
        let active = release(
            "https://www.bart.gov/sites/default/files/2026-12/\
             google_transit_20260810-20270108_v06.zip",
        );
        let future = release(
            "https://www.bart.gov/sites/default/files/2026-12/\
             google_transit_20270111-20270806_v01.zip",
        );
        let today = date(2026, 12, 24);

        assert_eq!(
            choose_active_release(&[future, active.clone()], today),
            Some(active)
        );
    }

    #[test]
    fn a_release_that_has_not_started_is_never_selected() {
        let future = release(
            "https://www.bart.gov/sites/default/files/2026-12/\
             google_transit_20270111-20270806_v01.zip",
        );
        let today = date(2026, 12, 24);
        assert_eq!(choose_active_release(&[future], today), None);
    }

    #[test]
    fn an_already_started_release_is_used_past_the_filename_end_date() {
        let active = release(
            "https://www.bart.gov/sites/default/files/2026-12/\
             google_transit_20260810-20270108_v06.zip",
        );
        let future = release(
            "https://www.bart.gov/sites/default/files/2026-12/\
             google_transit_20270111-20270806_v01.zip",
        );
        // Jan 9 is after the active filename's Jan 8 end date, but the
        // archive's calendar still covers the weekend and the future feed
        // has not started.
        assert_eq!(
            choose_active_release(&[future, active.clone()], date(2027, 1, 9)),
            Some(active)
        );
    }

    #[test]
    fn inactive_downloaded_coverage_is_rejected() {
        let today = date(2026, 12, 24);
        assert!(
            ensure_active_coverage(Some((date(2026, 8, 10), date(2027, 1, 10))), today).is_ok()
        );
        assert!(
            ensure_active_coverage(Some((date(2027, 1, 11), date(2027, 8, 6))), today).is_err()
        );
        assert!(
            ensure_active_coverage(Some((date(2026, 1, 1), date(2026, 8, 30))), today).is_err()
        );
        assert!(ensure_active_coverage(None, today).is_err());
    }
}
