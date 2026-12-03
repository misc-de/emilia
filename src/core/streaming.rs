//! Streaming / internet radio: searching stations worldwide via the
//! **Radio-Browser API** (no API key needed). Playback itself runs – as with
//! podcasts – directly through `playbin3`; nothing is downloaded.

use std::io::Read;
use std::time::Duration;

use anyhow::{Result, anyhow};

/// A station search result (Radio-Browser): enough to display it and –
/// when selected – save it as a station.
#[derive(Debug, Clone)]
pub struct StationResult {
    pub name: String,
    /// Playable stream URL. Prefers `url_resolved` (already resolves
    /// `.pls`/`.m3u`), otherwise the raw URL.
    pub url: String,
    pub favicon: Option<String>,
    /// Genre/tags (comma-separated).
    pub tags: Option<String>,
    pub country: Option<String>,
    pub codec: Option<String>,
    pub bitrate: Option<i64>,
}

/// Radio-Browser mirrors, tried in order. `all.` is the official DNS round-robin
/// entry (resolves to a different server each time); the country mirrors are
/// stable fallbacks. A mirror that still fails after its own retry budget moves
/// on to the next, so a single dead server no longer blanks the search.
const API_MIRRORS: [&str; 3] = [
    "https://de1.api.radio-browser.info",
    "https://all.api.radio-browser.info",
    "https://nl1.api.radio-browser.info",
];

/// Searches stations via the Radio-Browser API. **Blocking** – only call
/// from worker threads. An empty search term yields an empty list.
pub fn search_stations(term: &str) -> Result<Vec<StationResult>> {
    let term = term.trim();
    if term.is_empty() {
        return Ok(Vec::new());
    }
    // Sorted by popularity (votes); hide broken stations.
    let query = format!(
        "/json/stations/search?limit=60&hidebroken=true&order=votes&reverse=true&name={}",
        crate::core::online::percent_encode(term),
    );
    match rb_get(&query)? {
        Some(body) => parse_stations(&body),
        None => Ok(Vec::new()),
    }
}

/// Runs one Radio-Browser API request (path + query) across the mirrors and
/// returns the raw body. `Ok(None)` = 404. **Blocking.**
fn rb_get(query: &str) -> Result<Option<Vec<u8>>> {
    let agent = crate::core::tls::http_agent()
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(20))
        .build();
    // The API asks for a meaningful User-Agent.
    let ua = format!("Emilia/{}", env!("CARGO_PKG_VERSION"));
    let mut last_err = None;
    for base in API_MIRRORS {
        let url = format!("{base}{query}");
        // Defensive retry/backoff so a transient hiccup doesn't blank the search.
        match crate::core::net::get_with_retry(&agent, &url, Some(&ua), base) {
            Ok(Some(resp)) => {
                let mut bytes = Vec::new();
                resp.into_reader()
                    .take(8 * 1024 * 1024) // Cap against unexpectedly large responses.
                    .read_to_end(&mut bytes)?;
                return Ok(Some(bytes));
            }
            Ok(None) => return Ok(None),  // 404 (unlikely) — no results
            Err(e) => last_err = Some(e), // mirror unreachable — try the next
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("no Radio-Browser mirror reachable")))
}

/// What Radio-Browser knows about a stream URL that helps finding its logo:
/// the listed favicons and homepages of all entries with that URL. Empty if the
/// stream isn't listed. **Blocking.**
pub fn logo_hints_by_url(stream_url: &str) -> Result<(Vec<String>, Vec<String>)> {
    let query = format!(
        "/json/stations/byurl?url={}",
        crate::core::online::percent_encode(stream_url.trim()),
    );
    let Some(body) = rb_get(&query)? else {
        return Ok((Vec::new(), Vec::new()));
    };
    let raw: Vec<RbStation> = serde_json::from_slice(&body)?;
    let mut favicons = Vec::new();
    let mut homepages = Vec::new();
    for s in raw {
        let clean = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        if let Some(f) = clean(s.favicon).filter(|f| !favicons.contains(f)) {
            favicons.push(f);
        }
        if let Some(h) = clean(s.homepage).filter(|h| !homepages.contains(h)) {
            homepages.push(h);
        }
    }
    Ok((favicons, homepages))
}

/// The Radio-Browser entry for a stream URL (genre, country, codec, bitrate),
/// used to refresh a saved station's details. `None` if the stream isn't
/// listed. **Blocking.**
pub fn station_by_url(stream_url: &str) -> Result<Option<StationResult>> {
    let query = format!(
        "/json/stations/byurl?url={}",
        crate::core::online::percent_encode(stream_url.trim()),
    );
    let Some(body) = rb_get(&query)? else {
        return Ok(None);
    };
    // The same stream is often listed more than once, and not every entry
    // fills every field — take the most complete one (the first on a tie).
    let completeness = |s: &StationResult| {
        [
            s.tags.is_some(),
            s.country.is_some(),
            s.codec.is_some(),
            s.bitrate.is_some(),
        ]
        .into_iter()
        .filter(|b| *b)
        .count()
    };
    let mut best: Option<StationResult> = None;
    for s in parse_stations(&body)? {
        if best
            .as_ref()
            .is_none_or(|b| completeness(&s) > completeness(b))
        {
            best = Some(s);
        }
    }
    Ok(best)
}

/// Parses the Radio-Browser response. Results without a playable URL are
/// discarded.
fn parse_stations(body: &[u8]) -> Result<Vec<StationResult>> {
    let raw: Vec<RbStation> = serde_json::from_slice(body)?;
    let results = raw
        .into_iter()
        .filter_map(|s| {
            let url = s
                .url_resolved
                .filter(|u| !u.trim().is_empty())
                .or(s.url)?
                .trim()
                .to_string();
            if url.is_empty() {
                return None;
            }
            let name = s.name.unwrap_or_default().trim().to_string();
            let name = if name.is_empty() {
                "Station".to_string()
            } else {
                name
            };
            Some(StationResult {
                name,
                url,
                favicon: s.favicon.filter(|s| !s.trim().is_empty()),
                tags: s.tags.filter(|s| !s.trim().is_empty()),
                country: s.country.filter(|s| !s.trim().is_empty()),
                codec: s.codec.filter(|s| !s.trim().is_empty()),
                bitrate: s.bitrate.filter(|&b| b > 0),
            })
        })
        .collect();
    Ok(results)
}

/// Derives a usable display name from a stream URL (host without
/// "www."). For manually added stations that bring no metadata.
pub fn name_from_url(url: &str) -> String {
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or(url)
        .trim_start_matches("www.")
        .trim();
    if host.is_empty() {
        url.trim().to_string()
    } else {
        host.to_string()
    }
}

#[derive(serde::Deserialize)]
struct RbStation {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    url_resolved: Option<String>,
    #[serde(default)]
    favicon: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    tags: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    codec: Option<String>,
    #[serde(default)]
    bitrate: Option<i64>,
}
