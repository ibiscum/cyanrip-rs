use async_trait::async_trait;
use musicbrainz_rs::entity::artist_credit::ArtistCredit;
use musicbrainz_rs::entity::release::{Media, Release, ReleasePackaging, ReleaseStatus, Track};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
#[cfg(not(test))]
use std::time::Instant;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ReleaseSelection;

const MB_INC: &str = "recordings artist-credits labels";
const MB_HTTP_RETRY_MAX_RETRIES: u32 = 4;
const MB_HTTP_RETRY_INITIAL_DELAY_SECS: u64 = 10;
const MB_HTTP_RETRY_JITTER_MAX_MILLIS: u64 = 1_000;
#[cfg(not(test))]
const MB_MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(1_100);
const MB_HTTP_REDIRECT_MAX_HOPS: u8 = 5;
const MB_CACHE_SCHEMA_VERSION: u32 = 1;
const MB_CACHE_FILE_NAME: &str = "musicbrainz-discid-cache-v1.json";
const MB_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const MB_CACHE_MAX_ENTRIES: usize = 1024;
const MB_CACHE_LOCK_SPINS: usize = 80;
const MB_CACHE_LOCK_SPIN_DELAY_MILLIS: u64 = 25;
const MB_CACHE_LOCK_STALE_SECS: u64 = 30;
const DEFAULT_HTTP_USER_AGENTS: &[&str] = &[
    "python-requests",
    "axios",
    "fetch",
    "urllib",
    "Go-http-client",
    "reqwest",
    "curl",
    "Wget",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedDiscidEntry {
    body: String,
    fetched_at_secs: u64,
    expires_at_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MusicBrainzCacheFile {
    schema_version: u32,
    entries: HashMap<String, CachedDiscidEntry>,
}

impl Default for MusicBrainzCacheFile {
    fn default() -> Self {
        Self {
            schema_version: MB_CACHE_SCHEMA_VERSION,
            entries: HashMap::new(),
        }
    }
}

#[derive(Debug)]
struct CacheFileLock {
    path: PathBuf,
}

impl Drop for CacheFileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn cache_file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn cache_lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

fn lockfile_is_stale(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(age) = SystemTime::now().duration_since(modified) else {
        return false;
    };
    age.as_secs() >= MB_CACHE_LOCK_STALE_SECS
}

fn acquire_cache_file_lock(path: &Path) -> Option<CacheFileLock> {
    use std::io::ErrorKind;
    if let Some(parent) = path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        log::warn!(
            "Failed to create MusicBrainz cache directory {} for lock file: {}",
            parent.display(),
            e
        );
        return None;
    }
    let lock_path = cache_lock_path(path);
    for _ in 0..MB_CACHE_LOCK_SPINS {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => return Some(CacheFileLock { path: lock_path }),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if lockfile_is_stale(&lock_path) {
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
                std::thread::sleep(Duration::from_millis(MB_CACHE_LOCK_SPIN_DELAY_MILLIS));
            }
            Err(e) => {
                log::warn!(
                    "Failed to create MusicBrainz cache lock file {}: {}",
                    lock_path.display(),
                    e
                );
                return None;
            }
        }
    }
    log::warn!(
        "Timeout acquiring MusicBrainz cache lock file {}; proceeding without cache lock",
        lock_path.display()
    );
    None
}

#[cfg(not(test))]
fn mb_rate_limit_state() -> &'static tokio::sync::Mutex<Option<Instant>> {
    static STATE: OnceLock<tokio::sync::Mutex<Option<Instant>>> = OnceLock::new();
    STATE.get_or_init(|| tokio::sync::Mutex::new(None))
}

fn mb_retry_delay_secs(retry_index: u32) -> u64 {
    MB_HTTP_RETRY_INITIAL_DELAY_SECS.saturating_mul(1u64 << retry_index)
}

fn mb_retry_jitter(retry_index: u32) -> Duration {
    let jitter_cap = MB_HTTP_RETRY_JITTER_MAX_MILLIS.saturating_mul(1u64 << retry_index.min(6)) / 2;
    if jitter_cap == 0 {
        return Duration::from_millis(0);
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    Duration::from_millis(nanos % (jitter_cap + 1))
}

fn retry_after_delay_secs(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    let date = chrono::DateTime::parse_from_rfc2822(trimmed).ok()?;
    let now = chrono::Utc::now();
    let delta = date.with_timezone(&chrono::Utc) - now;
    if delta.num_seconds() <= 0 {
        return Some(0);
    }
    Some(delta.num_seconds() as u64)
}

fn effective_retry_delay(retry_index: u32, retry_after: Option<u64>, status_code: u16) -> Duration {
    let base = Duration::from_secs(mb_retry_delay_secs(retry_index));
    let jitter = mb_retry_jitter(retry_index);
    let mut delay = base.saturating_add(jitter);
    if let Some(retry_after_secs) = retry_after {
        let retry_after_delay = Duration::from_secs(retry_after_secs);
        if retry_after_delay > delay {
            delay = retry_after_delay;
        }
    }
    log::warn!(
        "MusicBrainz HTTP {} received, retrying in {}s (attempt {} of {})",
        status_code,
        delay.as_secs(),
        retry_index + 1,
        MB_HTTP_RETRY_MAX_RETRIES
    );
    delay
}

fn is_valid_musicbrainz_user_agent(user_agent: &str) -> bool {
    let trimmed = user_agent.trim();
    if trimmed.is_empty() {
        return false;
    }
    if DEFAULT_HTTP_USER_AGENTS
        .iter()
        .any(|default_ua| trimmed.starts_with(default_ua))
    {
        return false;
    }
    if !trimmed.contains('/') {
        return false;
    }
    let Some(open) = trimmed.find('(') else {
        return false;
    };
    let Some(close) = trimmed.rfind(')') else {
        return false;
    };
    if close <= open + 1 {
        return false;
    }
    let contact = trimmed[open + 1..close].trim();
    contact.contains('@') || contact.starts_with("http://") || contact.starts_with("https://")
}

#[cfg(not(test))]
fn default_cache_path() -> Option<PathBuf> {
    let root = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(root.join("cyanrip-rs").join(MB_CACHE_FILE_NAME))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn cache_key(base_url: &str, discid: &str) -> String {
    format!(
        "{}|/ws/2/discid/{}|inc={}|fmt=json",
        base_url.trim_end_matches('/'),
        discid.trim(),
        MB_INC
    )
}

fn load_cache_file(path: &Path) -> MusicBrainzCacheFile {
    let text = match fs::read_to_string(path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return MusicBrainzCacheFile::default();
        }
        Err(e) => {
            log::warn!(
                "Failed to read MusicBrainz cache file {}: {}",
                path.display(),
                e
            );
            return MusicBrainzCacheFile::default();
        }
    };

    match serde_json::from_str::<MusicBrainzCacheFile>(&text) {
        Ok(parsed) if parsed.schema_version == MB_CACHE_SCHEMA_VERSION => parsed,
        Ok(_) => MusicBrainzCacheFile::default(),
        Err(e) => {
            log::warn!(
                "Failed to parse MusicBrainz cache file {}: {}",
                path.display(),
                e
            );
            MusicBrainzCacheFile::default()
        }
    }
}

fn prune_cache_entries(cache: &mut MusicBrainzCacheFile, now: u64) {
    cache.entries.retain(|_, entry| entry.expires_at_secs > now);
    if cache.entries.len() <= MB_CACHE_MAX_ENTRIES {
        return;
    }
    let mut keys_by_age: Vec<(String, u64)> = cache
        .entries
        .iter()
        .map(|(k, v)| (k.clone(), v.fetched_at_secs))
        .collect();
    keys_by_age.sort_by_key(|(_, fetched_at)| *fetched_at);
    let remove_count = cache.entries.len().saturating_sub(MB_CACHE_MAX_ENTRIES);
    for (key, _) in keys_by_age.into_iter().take(remove_count) {
        cache.entries.remove(&key);
    }
}

fn save_cache_file(path: &Path, cache: &MusicBrainzCacheFile) {
    let Some(parent) = path.parent() else {
        return;
    };

    if let Err(e) = fs::create_dir_all(parent) {
        log::warn!(
            "Failed to create MusicBrainz cache directory {}: {}",
            parent.display(),
            e
        );
        return;
    }

    let serialized = match serde_json::to_string(cache) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("Failed to serialize MusicBrainz cache: {}", e);
            return;
        }
    };

    let tmp_path = path.with_extension(format!("tmp-{}-{}", std::process::id(), now_unix_secs()));

    let mut file = match fs::File::create(&tmp_path) {
        Ok(v) => v,
        Err(e) => {
            log::warn!(
                "Failed to open temporary MusicBrainz cache file {}: {}",
                tmp_path.display(),
                e
            );
            return;
        }
    };

    if let Err(e) = file.write_all(serialized.as_bytes()) {
        log::warn!(
            "Failed to write temporary MusicBrainz cache file {}: {}",
            tmp_path.display(),
            e
        );
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    if let Err(e) = file.sync_all() {
        log::warn!(
            "Failed to fsync temporary MusicBrainz cache file {}: {}",
            tmp_path.display(),
            e
        );
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        log::warn!(
            "Failed to atomically replace MusicBrainz cache file {}: {}",
            path.display(),
            e
        );
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
}

#[cfg(not(test))]
pub(crate) async fn throttle_musicbrainz_request(url: &str) {
    if !is_musicbrainz_url(url) {
        return;
    }
    loop {
        let mut guard = mb_rate_limit_state().lock().await;
        let now = Instant::now();
        if let Some(last) = *guard {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < MB_MIN_REQUEST_INTERVAL {
                let wait = MB_MIN_REQUEST_INTERVAL - elapsed;
                drop(guard);
                tokio::time::sleep(wait).await;
                continue;
            }
        }
        *guard = Some(now);
        return;
    }
}

#[cfg(test)]
pub(crate) async fn throttle_musicbrainz_request(_url: &str) {}

pub(crate) fn is_musicbrainz_url(url: &str) -> bool {
    match reqwest::Url::parse(url) {
        Ok(parsed) => parsed
            .host_str()
            .map(|host| host.eq_ignore_ascii_case("musicbrainz.org"))
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(not(test))]
async fn sleep_before_mb_retry(delay: Duration) {
    tokio::time::sleep(delay).await;
}

#[cfg(test)]
async fn sleep_before_mb_retry(_delay: Duration) {
    // Keep retry tests deterministic and fast while preserving production backoff behavior.
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicBrainzTrackMeta {
    pub mbid: Option<String>,
    pub title: String,
    pub artist: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicBrainzReleaseMeta {
    pub musicbrainz_albumid: String,
    pub releasecomment: Option<String>,
    pub date: Option<String>,
    pub album: String,
    pub barcode: Option<String>,
    pub packaging: Option<String>,
    pub country: Option<String>,
    pub releasestatus: Option<String>,
    pub catalognumber: Option<String>,
    pub label: Option<String>,
    pub album_artist: Option<String>,
    pub discname: Option<String>,
    pub format: Option<String>,
    pub discnumber: Option<i32>,
    pub totaldiscs: i32,
    pub tracks: Vec<MusicBrainzTrackMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseSummary {
    pub id: String,
    pub album: String,
    pub disambiguation: Option<String>,
    pub country: Option<String>,
    pub date: Option<String>,
    pub num_cds: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MusicBrainzError {
    MissingDiscid,
    Http(String),
    Parse(String),
    NotFound,
    MultipleReleases(Vec<ReleaseSummary>),
    InvalidReleaseIndex { requested: i32, available: i32 },
    ReleaseIdNotFound(String),
    InvalidDiscNumber { requested: i32, available: i32 },
}

#[async_trait]
pub trait MusicBrainzHttpClient: Send + Sync {
    async fn get(&self, url: &str, user_agent: &str) -> Result<String, MusicBrainzError>;
}

#[derive(Debug, Clone)]
pub struct ReqwestMusicBrainzHttpClient {
    client: reqwest::Client,
}

impl Default for ReqwestMusicBrainzHttpClient {
    fn default() -> Self {
        Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()
                .unwrap_or_else(|e| panic!("failed to construct reqwest client: {e}")),
        }
    }
}

#[async_trait]
impl MusicBrainzHttpClient for ReqwestMusicBrainzHttpClient {
    async fn get(&self, url: &str, user_agent: &str) -> Result<String, MusicBrainzError> {
        if !is_valid_musicbrainz_user_agent(user_agent) {
            return Err(MusicBrainzError::Http(
                "invalid MusicBrainz User-Agent; expected AppName/Version (contact URL or email)"
                    .to_string(),
            ));
        }

        let mut retry_count = 0u32;
        let mut redirect_count = 0u8;
        let mut current_url = url.to_string();
        loop {
            throttle_musicbrainz_request(&current_url).await;
            let resp = self
                .client
                .get(&current_url)
                .header(reqwest::header::USER_AGENT, user_agent)
                .send()
                .await
                .map_err(|e| MusicBrainzError::Http(e.to_string()))?;

            if resp.status().is_redirection() {
                if redirect_count >= MB_HTTP_REDIRECT_MAX_HOPS {
                    return Err(MusicBrainzError::Http(
                        "too many redirects while querying MusicBrainz".to_string(),
                    ));
                }
                let location = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        MusicBrainzError::Http("redirect without Location header".to_string())
                    })?;
                let next_url = reqwest::Url::parse(&current_url)
                    .and_then(|base| base.join(location))
                    .map_err(|e| MusicBrainzError::Http(e.to_string()))?;
                current_url = next_url.to_string();
                redirect_count = redirect_count.saturating_add(1);
                continue;
            }

            if resp.status().is_success() {
                return resp
                    .text()
                    .await
                    .map_err(|e| MusicBrainzError::Http(e.to_string()));
            }

            if resp.status().as_u16() == 404 {
                return Err(MusicBrainzError::NotFound);
            }

            let status_code = resp.status().as_u16();
            if (status_code == 429 || status_code == 502 || status_code == 503)
                && retry_count < MB_HTTP_RETRY_MAX_RETRIES
            {
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(retry_after_delay_secs);
                let delay = effective_retry_delay(retry_count, retry_after, status_code);
                retry_count = retry_count.saturating_add(1);
                sleep_before_mb_retry(delay).await;
                continue;
            }

            return Err(MusicBrainzError::Http(format!(
                "unexpected status {}",
                resp.status()
            )));
        }
    }
}

#[derive(Debug, Clone)]
pub struct MusicBrainzService<H: MusicBrainzHttpClient> {
    http: H,
    base_url: String,
    user_agent: String,
    cache_path: Option<PathBuf>,
    cache_ttl: Duration,
}

impl<H: MusicBrainzHttpClient> MusicBrainzService<H> {
    pub fn new(http: H, base_url: impl Into<String>, user_agent: impl Into<String>) -> Self {
        let user_agent: String = user_agent.into();
        assert!(
            is_valid_musicbrainz_user_agent(&user_agent),
            "MusicBrainz user agent must be AppName/Version (contact URL or email)"
        );
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            user_agent,
            cache_path: {
                #[cfg(test)]
                {
                    None
                }
                #[cfg(not(test))]
                {
                    default_cache_path()
                }
            },
            cache_ttl: Duration::from_secs(MB_CACHE_TTL_SECS),
        }
    }

    #[cfg(test)]
    fn with_cache_path_for_tests(mut self, cache_path: Option<PathBuf>) -> Self {
        self.cache_path = cache_path;
        self
    }

    fn read_cache_entry(&self, key: &str) -> Option<String> {
        let path = self.cache_path.as_ref()?;
        let now = now_unix_secs();
        let _guard = cache_file_lock().lock().ok()?;
        let _file_lock = acquire_cache_file_lock(path)?;
        let mut cache = load_cache_file(path);
        prune_cache_entries(&mut cache, now);

        match cache.entries.get(key) {
            Some(entry) if entry.expires_at_secs > now => return Some(entry.body.clone()),
            Some(_) => {
                cache.entries.remove(key);
                save_cache_file(path, &cache);
            }
            None => {}
        }
        None
    }

    fn write_cache_entry(&self, key: &str, body: &str) {
        let Some(path) = self.cache_path.as_ref() else {
            return;
        };
        let now = now_unix_secs();
        let _guard = match cache_file_lock().lock() {
            Ok(v) => v,
            Err(_) => return,
        };
        let Some(_file_lock) = acquire_cache_file_lock(path) else {
            return;
        };
        let mut cache = load_cache_file(path);
        prune_cache_entries(&mut cache, now);
        cache.entries.insert(
            key.to_string(),
            CachedDiscidEntry {
                body: body.to_string(),
                fetched_at_secs: now,
                expires_at_secs: now.saturating_add(self.cache_ttl.as_secs()),
            },
        );
        prune_cache_entries(&mut cache, now);
        save_cache_file(path, &cache);
    }

    async fn get_discid_body_from_cache_or_network(
        &self,
        discid: &str,
        url: &str,
    ) -> Result<String, MusicBrainzError> {
        let key = cache_key(&self.base_url, discid);
        if let Some(cached) = self.read_cache_entry(&key) {
            return Ok(cached);
        }
        let body = self.http.get(url, &self.user_agent).await?;
        self.write_cache_entry(&key, &body);
        Ok(body)
    }

    pub async fn lookup_release(
        &self,
        discid: &str,
        release_selection: Option<&ReleaseSelection>,
        discnumber: i32,
        nb_cd_tracks: usize,
    ) -> Result<MusicBrainzReleaseMeta, MusicBrainzError> {
        if discid.trim().is_empty() {
            return Err(MusicBrainzError::MissingDiscid);
        }

        let url = format!(
            "{}/ws/2/discid/{}?inc={}&fmt=json",
            self.base_url,
            discid,
            MB_INC.replace(' ', "%20")
        );

        let body = self
            .get_discid_body_from_cache_or_network(discid, &url)
            .await?;
        // Use a minimal, MusicBrainz-response-tolerant wrapper instead of the
        // musicbrainz_rs Discid struct, which can fail on field-name mismatches
        // such as `offset-count` in some API responses.
        #[derive(Debug, Deserialize)]
        struct DiscidResponse {
            releases: Option<Vec<Release>>,
        }
        let disc: DiscidResponse =
            serde_json::from_str(&body).map_err(|e| MusicBrainzError::Parse(e.to_string()))?;

        let releases = disc.releases.unwrap_or_default();
        if releases.is_empty() {
            return Err(MusicBrainzError::NotFound);
        }

        if releases.len() > 1 && release_selection.is_none() {
            let summaries = releases.iter().map(release_summary).collect();
            return Err(MusicBrainzError::MultipleReleases(summaries));
        }

        let release = pick_release(&releases, release_selection)?;
        map_release(release, discid, discnumber, nb_cd_tracks)
    }
}

fn pick_release<'a>(
    releases: &'a [Release],
    release_selection: Option<&ReleaseSelection>,
) -> Result<&'a Release, MusicBrainzError> {
    match release_selection {
        None => Ok(&releases[0]),
        Some(ReleaseSelection::Index(i)) => {
            if *i < 1 || *i > releases.len() as i32 {
                return Err(MusicBrainzError::InvalidReleaseIndex {
                    requested: *i,
                    available: releases.len() as i32,
                });
            }
            Ok(&releases[*i as usize - 1])
        }
        Some(ReleaseSelection::Id(id)) => releases
            .iter()
            .find(|r| r.id == *id)
            .ok_or_else(|| MusicBrainzError::ReleaseIdNotFound(id.clone())),
    }
}

fn map_release(
    release: &Release,
    discid: &str,
    discnumber: i32,
    nb_cd_tracks: usize,
) -> Result<MusicBrainzReleaseMeta, MusicBrainzError> {
    let media = release.media.clone().unwrap_or_default();
    let totaldiscs = media.len() as i32;

    let (selected_medium, selected_disc_number) = pick_medium(&media, discid, discnumber)?;

    let (discname, format, tracks, inferred_discnumber) = if let Some(medium) = selected_medium {
        (
            medium.title.clone(),
            medium.format.clone(),
            map_tracks(medium, nb_cd_tracks),
            medium.position.map(|p| p as i32),
        )
    } else {
        (None, None, Vec::new(), None)
    };

    let (label, catalognumber) = first_label_info(release);

    Ok(MusicBrainzReleaseMeta {
        musicbrainz_albumid: release.id.clone(),
        releasecomment: release.disambiguation.clone(),
        date: release.date.clone().map(|d| d.0),
        album: release.title.clone(),
        barcode: release.barcode.clone(),
        packaging: release.packaging.as_ref().map(release_packaging_name),
        country: release.country.clone(),
        releasestatus: release.status.as_ref().map(release_status_name),
        catalognumber,
        label,
        album_artist: release
            .artist_credit
            .as_ref()
            .map(|ac| join_artist_credit(ac))
            .filter(|s| !s.is_empty()),
        discname,
        format,
        discnumber: selected_disc_number.or(inferred_discnumber),
        totaldiscs,
        tracks,
    })
}

fn pick_medium<'a>(
    media: &'a [Media],
    discid: &str,
    discnumber: i32,
) -> Result<(Option<&'a Media>, Option<i32>), MusicBrainzError> {
    if media.is_empty() {
        return Ok((None, None));
    }

    if discnumber != 0 {
        if discnumber < 1 || discnumber > media.len() as i32 {
            return Err(MusicBrainzError::InvalidDiscNumber {
                requested: discnumber,
                available: media.len() as i32,
            });
        }
        return Ok((Some(&media[discnumber as usize - 1]), Some(discnumber)));
    }

    if let Some((idx, m)) = media
        .iter()
        .enumerate()
        .find(|(_, m)| medium_has_discid(m, discid))
    {
        return Ok((Some(m), Some(idx as i32 + 1)));
    }

    if media.len() == 1 {
        return Ok((Some(&media[0]), Some(1)));
    }

    Ok((Some(&media[0]), None))
}

fn medium_has_discid(medium: &Media, discid: &str) -> bool {
    medium
        .discs
        .as_ref()
        .map(|discs| discs.iter().any(|d| d.id == discid))
        .unwrap_or(false)
}

fn map_tracks(medium: &Media, nb_cd_tracks: usize) -> Vec<MusicBrainzTrackMeta> {
    let tracks = medium.tracks.as_deref().unwrap_or(&[]);
    tracks.iter().take(nb_cd_tracks).map(map_track).collect()
}

fn map_track(track: &Track) -> MusicBrainzTrackMeta {
    let rec = track.recording.as_ref();

    let mbid = rec.map(|r| r.id.clone());
    let title = if !track.title.trim().is_empty() {
        track.title.clone()
    } else {
        rec.map(|r| r.title.clone()).unwrap_or_default()
    };

    let artist = track
        .artist_credit
        .as_ref()
        .or_else(|| rec.and_then(|r| r.artist_credit.as_ref()))
        .map(|ac| join_artist_credit(ac))
        .filter(|s| !s.is_empty());

    MusicBrainzTrackMeta {
        mbid,
        title,
        artist,
    }
}

fn join_artist_credit(credits: &[ArtistCredit]) -> String {
    let mut out = String::new();
    for credit in credits {
        if !credit.name.is_empty() {
            out.push_str(&credit.name);
        } else {
            out.push_str(&credit.artist.name);
        }
        if let Some(join) = &credit.joinphrase {
            out.push_str(join);
        }
    }
    out
}

fn first_label_info(release: &Release) -> (Option<String>, Option<String>) {
    let Some(info) = release.label_info.as_ref().and_then(|li| li.first()) else {
        return (None, None);
    };

    let label = info.label.as_ref().map(|l| l.name.clone());
    let catalog = info.catalog_number.clone();
    (label, catalog)
}

fn release_summary(release: &Release) -> ReleaseSummary {
    ReleaseSummary {
        id: release.id.clone(),
        album: release.title.clone(),
        disambiguation: release.disambiguation.clone(),
        country: release.country.clone(),
        date: release.date.clone().map(|d| d.0),
        num_cds: release
            .media
            .as_ref()
            .map(|m| m.len() as i32)
            .unwrap_or_default(),
    }
}

fn release_status_name(status: &ReleaseStatus) -> String {
    match status {
        ReleaseStatus::Official => "Official",
        ReleaseStatus::Promotion => "Promotion",
        ReleaseStatus::Bootleg => "Bootleg",
        ReleaseStatus::PseudoRelease => "Pseudo-Release",
        ReleaseStatus::UnrecognizedReleaseStatus => "Unrecognized",
        _ => "Unknown",
    }
    .to_string()
}

fn release_packaging_name(packaging: &ReleasePackaging) -> String {
    match packaging {
        ReleasePackaging::Book => "Book",
        ReleasePackaging::Box => "Box",
        ReleasePackaging::CardboardPaperSleeve => "Cardboard/Paper Sleeve",
        ReleasePackaging::CassetteCase => "Cassette Case",
        ReleasePackaging::Digibook => "Digibook",
        ReleasePackaging::Digipak => "Digipak",
        ReleasePackaging::DiscboxSlider => "Discbox Slider",
        ReleasePackaging::Fatbox => "Fatbox",
        ReleasePackaging::GatefoldCover => "Gatefold Cover",
        ReleasePackaging::JewelCase => "Jewel Case",
        ReleasePackaging::KeepCase => "Keep Case",
        ReleasePackaging::PlasticSleeve => "Plastic Sleeve",
        ReleasePackaging::Slidepack => "Slidepack",
        ReleasePackaging::SlimJewelCase => "Slim Jewel Case",
        ReleasePackaging::SnapCase => "Snap Case",
        ReleasePackaging::Snappack => "SnapPack",
        ReleasePackaging::SuperJewelBox => "Super Jewel Box",
        ReleasePackaging::Other => "Other",
        ReleasePackaging::None => "None",
        ReleasePackaging::UnrecognizedReleasePackaging => "Unrecognized",
        _ => "Unknown",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn fixture(name: &str) -> String {
        fs::read_to_string(format!("tests/fixtures/musicbrainz/{name}"))
            .expect("fixture should exist")
    }

    #[tokio::test]
    async fn lookup_maps_release_and_tracks_from_wiremock_fixture() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/TESTDISC"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .and(header(
                "user-agent",
                "cyanrip-rs-test/0.1 (https://example.test/contact)",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("discid_multi_release.json")),
            )
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let out = svc
            .lookup_release(
                "TESTDISC",
                Some(&ReleaseSelection::Id("rel-2".to_string())),
                0,
                99,
            )
            .await
            .expect("lookup should succeed");

        assert_eq!(out.musicbrainz_albumid, "rel-2");
        assert_eq!(out.album, "Album Two");
        assert_eq!(out.album_artist.as_deref(), Some("The Artist feat. Guest"));
        assert_eq!(out.discnumber, Some(2));
        assert_eq!(out.totaldiscs, 2);
        assert_eq!(out.discname.as_deref(), Some("Bonus Disc"));
        assert_eq!(out.format.as_deref(), Some("CD"));
        assert_eq!(out.tracks.len(), 2);
        assert_eq!(out.tracks[0].mbid.as_deref(), Some("rec-21"));
        assert_eq!(out.tracks[0].title, "Track Title Should Be Overridden");
        assert_eq!(out.tracks[0].artist.as_deref(), Some("Track Artist"));
        assert_eq!(out.tracks[1].title, "Fallback Title");
        assert_eq!(
            out.tracks[1].artist.as_deref(),
            Some("Track Fallback Artist")
        );
    }

    #[tokio::test]
    async fn lookup_requires_selection_for_multiple_releases() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/TESTDISC"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("discid_multi_release.json")),
            )
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let err = svc
            .lookup_release("TESTDISC", None, 0, 99)
            .await
            .expect_err("should require release selection");

        match err {
            MusicBrainzError::MultipleReleases(list) => {
                assert_eq!(list.len(), 2);
                assert_eq!(list[0].id, "rel-1");
                assert_eq!(list[1].id, "rel-2");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn lookup_live_multi_release_fixture_requires_selection() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/BKkzOxbdODYWFIOEEZ3b.b_nm64-"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("discid_bkkz_multi_release_live.json")),
            )
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let err = svc
            .lookup_release("BKkzOxbdODYWFIOEEZ3b.b_nm64-", None, 0, 99)
            .await
            .expect_err("should require release selection for captured live fixture");

        match err {
            MusicBrainzError::MultipleReleases(list) => {
                assert!(
                    list.len() >= 2,
                    "expected at least two releases in live fixture"
                );
                assert_eq!(list[0].id, "4c63d77d-6348-4ae1-9616-f25e625fa0d7");
                assert_eq!(list[1].id, "1f504c20-5423-47fb-8d25-243ce749b92c");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn lookup_live_multi_release_fixture_release_index_1_maps_expected_release() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/BKkzOxbdODYWFIOEEZ3b.b_nm64-"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("discid_bkkz_multi_release_live.json")),
            )
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let out = svc
            .lookup_release(
                "BKkzOxbdODYWFIOEEZ3b.b_nm64-",
                Some(&ReleaseSelection::Index(1)),
                0,
                10,
            )
            .await
            .expect("lookup should succeed");

        assert_eq!(
            out.musicbrainz_albumid,
            "4c63d77d-6348-4ae1-9616-f25e625fa0d7"
        );
        assert_eq!(
            out.album,
            "Power Classics! Classical Music for Your Active Lifestyle, Volume 3"
        );
        assert_eq!(out.totaldiscs, 1);
        assert_eq!(out.discnumber, Some(1));
        assert_eq!(out.barcode.as_deref(), Some("018111414920"));
    }

    #[tokio::test]
    async fn lookup_live_multi_release_fixture_release_index_2_maps_expected_release() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/BKkzOxbdODYWFIOEEZ3b.b_nm64-"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(fixture("discid_bkkz_multi_release_live.json")),
            )
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let out = svc
            .lookup_release(
                "BKkzOxbdODYWFIOEEZ3b.b_nm64-",
                Some(&ReleaseSelection::Index(2)),
                0,
                10,
            )
            .await
            .expect("lookup should succeed");

        assert_eq!(
            out.musicbrainz_albumid,
            "1f504c20-5423-47fb-8d25-243ce749b92c"
        );
        assert_eq!(
            out.album,
            "Power Classics! Classical Music for your Active Lifestyle"
        );
        assert_eq!(out.totaldiscs, 10);
        assert_eq!(out.discnumber, Some(3));
        assert_eq!(out.barcode.as_deref(), Some("018111584821"));
    }

    #[tokio::test]
    async fn lookup_handles_invalid_discnumber() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/TESTDISC"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("discid_single_release.json")),
            )
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let err = svc
            .lookup_release("TESTDISC", Some(&ReleaseSelection::Index(1)), 3, 99)
            .await
            .expect_err("discnumber should be invalid");

        assert_eq!(
            err,
            MusicBrainzError::InvalidDiscNumber {
                requested: 3,
                available: 1
            }
        );
    }

    #[tokio::test]
    async fn lookup_maps_not_found_from_http_404() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/MISSING"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let err = svc
            .lookup_release("MISSING", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect_err("missing discid should map to not found");
        assert_eq!(err, MusicBrainzError::NotFound);
    }

    #[tokio::test]
    async fn lookup_maps_not_found_from_empty_releases_fixture() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/EMPTY"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("discid_no_releases.json")),
            )
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let err = svc
            .lookup_release("EMPTY", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect_err("empty releases should map to not found");
        assert_eq!(err, MusicBrainzError::NotFound);
    }

    #[test]
    fn retry_delay_sequence_doubles_from_ten_seconds() {
        assert_eq!(mb_retry_delay_secs(0), 10);
        assert_eq!(mb_retry_delay_secs(1), 20);
        assert_eq!(mb_retry_delay_secs(2), 40);
        assert_eq!(mb_retry_delay_secs(3), 80);
    }

    #[test]
    fn validates_required_user_agent_shape() {
        assert!(!is_valid_musicbrainz_user_agent("reqwest/0.12.28"));
        assert!(!is_valid_musicbrainz_user_agent("cyanrip-rs/0.5.0"));
        assert!(is_valid_musicbrainz_user_agent(
            "cyanrip-rs/0.5.0 (https://github.com/ibiscum/cyanrip-rs)"
        ));
    }

    #[test]
    fn parses_retry_after_seconds_header() {
        assert_eq!(retry_after_delay_secs("120"), Some(120));
    }

    #[tokio::test]
    async fn lookup_retries_http_503_up_to_four_times_then_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/RETRY503"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(ResponseTemplate::new(503))
            .expect(5)
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let err = svc
            .lookup_release("RETRY503", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect_err("503 should fail after retries are exhausted");

        match err {
            MusicBrainzError::Http(msg) => {
                assert!(
                    msg.contains("503 Service Unavailable"),
                    "unexpected http message: {msg}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn lookup_retries_http_429_up_to_four_times_then_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/RETRY429"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(ResponseTemplate::new(429))
            .expect(5)
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let err = svc
            .lookup_release("RETRY429", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect_err("429 should fail after retries are exhausted");

        match err {
            MusicBrainzError::Http(msg) => {
                assert!(msg.contains("429 Too Many Requests"), "unexpected: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn lookup_retries_http_502_up_to_four_times_then_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/RETRY502"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(ResponseTemplate::new(502))
            .expect(5)
            .mount(&server)
            .await;

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        );

        let err = svc
            .lookup_release("RETRY502", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect_err("502 should fail after retries are exhausted");

        match err {
            MusicBrainzError::Http(msg) => {
                assert!(msg.contains("502 Bad Gateway"), "unexpected: {msg}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn lookup_reuses_disk_cache_for_same_discid() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/CACHEDDISC"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("discid_single_release.json")),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cache_dir = std::env::temp_dir().join(format!(
            "cyanrip-rs-mb-cache-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let cache_path = cache_dir.join(MB_CACHE_FILE_NAME);

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        )
        .with_cache_path_for_tests(Some(cache_path.clone()));

        let first = svc
            .lookup_release("CACHEDDISC", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect("first call should succeed");
        let second = svc
            .lookup_release("CACHEDDISC", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect("second call should use cache");

        assert_eq!(first.musicbrainz_albumid, second.musicbrainz_albumid);
        assert!(cache_path.exists());
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[tokio::test]
    async fn lookup_ignores_expired_cache_entries_and_refreshes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/EXPIREDDISC"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("discid_single_release.json")),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cache_dir = std::env::temp_dir().join(format!(
            "cyanrip-rs-mb-cache-expired-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let cache_path = cache_dir.join(MB_CACHE_FILE_NAME);

        let now = now_unix_secs();
        let mut entries = HashMap::new();
        entries.insert(
            cache_key(&server.uri(), "EXPIREDDISC"),
            CachedDiscidEntry {
                body: fixture("discid_multi_release.json"),
                fetched_at_secs: now.saturating_sub(100),
                expires_at_secs: now.saturating_sub(1),
            },
        );
        save_cache_file(
            &cache_path,
            &MusicBrainzCacheFile {
                schema_version: MB_CACHE_SCHEMA_VERSION,
                entries,
            },
        );

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        )
        .with_cache_path_for_tests(Some(cache_path.clone()));

        let out = svc
            .lookup_release("EXPIREDDISC", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect("lookup should succeed with refreshed network response");

        assert_eq!(out.musicbrainz_albumid, "rel-single");
        let refreshed = load_cache_file(&cache_path);
        assert!(
            refreshed
                .entries
                .contains_key(&cache_key(&server.uri(), "EXPIREDDISC"))
        );
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[tokio::test]
    async fn lookup_prunes_cache_when_entry_count_exceeds_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ws/2/discid/PRUNEDDISC"))
            .and(query_param("inc", MB_INC))
            .and(query_param("fmt", "json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(fixture("discid_single_release.json")),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cache_dir = std::env::temp_dir().join(format!(
            "cyanrip-rs-mb-cache-prune-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let cache_path = cache_dir.join(MB_CACHE_FILE_NAME);
        let now = now_unix_secs();

        let mut entries = HashMap::new();
        for i in 0..(MB_CACHE_MAX_ENTRIES + 10) {
            entries.insert(
                format!("dummy-key-{i}"),
                CachedDiscidEntry {
                    body: fixture("discid_single_release.json"),
                    fetched_at_secs: now.saturating_sub((MB_CACHE_MAX_ENTRIES + 10 - i) as u64),
                    expires_at_secs: now.saturating_add(MB_CACHE_TTL_SECS),
                },
            );
        }
        save_cache_file(
            &cache_path,
            &MusicBrainzCacheFile {
                schema_version: MB_CACHE_SCHEMA_VERSION,
                entries,
            },
        );

        let http = ReqwestMusicBrainzHttpClient::default();
        let svc = MusicBrainzService::new(
            http,
            server.uri(),
            "cyanrip-rs-test/0.1 (https://example.test/contact)",
        )
        .with_cache_path_for_tests(Some(cache_path.clone()));

        let out = svc
            .lookup_release("PRUNEDDISC", Some(&ReleaseSelection::Index(1)), 0, 99)
            .await
            .expect("lookup should succeed and prune oversized cache");
        assert_eq!(out.musicbrainz_albumid, "rel-single");

        let pruned = load_cache_file(&cache_path);
        assert!(pruned.entries.len() <= MB_CACHE_MAX_ENTRIES);
        assert!(
            pruned
                .entries
                .contains_key(&cache_key(&server.uri(), "PRUNEDDISC"))
        );
        let _ = fs::remove_dir_all(&cache_dir);
    }
}
