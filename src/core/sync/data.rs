//! Bridge between the SQLite `Library` and the transferable [`LibraryExport`].
//!
//! Deliberately without network/server so that export↔import is testable standalone.
//! File paths are stored relative to the music folder so they can be
//! resolved against the target device's music folder.

use std::collections::BTreeSet;

use anyhow::Result;
use base64::Engine;

use crate::core::db::Library;
use crate::core::sync::protocol::*;

/// Base64 engine for inline image bytes in the manifest.
fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

/// Reads the configured music folder (empty if not set).
pub(crate) fn music_dir(lib: &Library) -> String {
    lib.get_setting("music_dir")
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// For which scopes is the `key` a file path (instead of an artist/album name)?
pub(crate) fn key_is_path(scope: &str) -> bool {
    matches!(scope, "track" | "folder")
}

/// Make an absolute path relative to the music folder (otherwise leave unchanged).
pub(crate) fn relativize(path: &str, base: &str) -> String {
    if base.is_empty() {
        return path.to_string();
    }
    let base = base.trim_end_matches('/');
    match path.strip_prefix(base) {
        Some(rest) => rest.trim_start_matches('/').to_string(),
        None => path.to_string(),
    }
}

/// Resolve a relative path against the local music folder.
pub(crate) fn resolve(rel: &str, base: &str) -> String {
    if rel.starts_with('/') || base.is_empty() {
        return rel.to_string();
    }
    format!("{}/{}", base.trim_end_matches('/'), rel)
}

// --- Per-facet export helpers (reused by `export_library` and `share`) -------

pub(crate) fn export_favorites(lib: &Library, base: &str) -> Result<Vec<FavoriteRec>> {
    Ok(lib
        .favorites()?
        .into_iter()
        .map(|(scope, key, title, is_dir)| {
            let key = if key_is_path(&scope) {
                relativize(&key, base)
            } else {
                key
            };
            FavoriteRec {
                scope,
                key,
                title,
                is_dir,
            }
        })
        .collect())
}

/// User playlists only (origin IS NULL) — YT-mirror playlists are conveyed as YT
/// items, never as plain path playlists.
pub(crate) fn export_playlists_user(lib: &Library, base: &str) -> Result<Vec<PlaylistRec>> {
    let mut playlists = Vec::new();
    for (id, name, _count, origin) in lib.playlists_with_origin()? {
        if origin.is_some() {
            continue;
        }
        let paths = lib
            .playlist_paths(id)?
            .into_iter()
            .map(|p| relativize(&p, base))
            .collect();
        playlists.push(PlaylistRec { name, paths });
    }
    Ok(playlists)
}

pub(crate) fn export_podcasts(lib: &Library) -> Result<Vec<PodcastRec>> {
    let progress: std::collections::HashMap<String, (i64, bool)> = lib
        .all_episode_progress()
        .unwrap_or_default()
        .into_iter()
        .map(|(url, pos, fin)| (url, (pos, fin)))
        .collect();
    let mut podcasts = Vec::new();
    for (id, title, image_url, _count) in lib.podcasts()? {
        if let Some(feed_url) = lib.podcast_feed_url(id)? {
            let episodes = lib
                .episodes(id)
                .unwrap_or_default()
                .into_iter()
                .map(|e| {
                    let (position_ms, finished) =
                        progress.get(&e.audio_url).copied().unwrap_or((0, false));
                    EpisodeRec {
                        position_ms,
                        finished,
                        guid: e.guid,
                        title: e.title,
                        audio_url: e.audio_url,
                        published: e.published,
                        duration: e.duration,
                        description: e.description,
                    }
                })
                .collect();
            podcasts.push(PodcastRec {
                title,
                feed_url,
                image_url,
                episodes,
            });
        }
    }
    Ok(podcasts)
}

/// Like [`export_podcasts`] but only the podcasts whose feed URL is listed
/// (for sharing a single podcast from its detail view).
pub(crate) fn export_podcasts_for(lib: &Library, feeds: &[String]) -> Vec<PodcastRec> {
    let want: std::collections::HashSet<&str> = feeds.iter().map(String::as_str).collect();
    export_podcasts(lib)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| want.contains(p.feed_url.as_str()))
        .collect()
}

/// The podcasts of single shared episodes (audio URLs), with their full
/// episode list so the episode shows up on the receiver — but the listening
/// progress only of the shared episodes, so sharing one episode never marks
/// the receiver's other episodes as heard.
pub(crate) fn export_podcast_episodes(lib: &Library, urls: &[String]) -> Vec<PodcastRec> {
    if urls.is_empty() {
        return Vec::new();
    }
    let want: std::collections::HashSet<&str> = urls.iter().map(String::as_str).collect();
    let mut feeds: Vec<String> = Vec::new();
    for url in urls {
        let feed = lib
            .podcast_id_for_episode_url(url)
            .ok()
            .flatten()
            .and_then(|id| lib.podcast_feed_url(id).ok().flatten());
        if let Some(f) = feed.filter(|f| !feeds.contains(f)) {
            feeds.push(f);
        }
    }
    let mut pcs = export_podcasts_for(lib, &feeds);
    for pc in &mut pcs {
        for ep in &mut pc.episodes {
            if !want.contains(ep.audio_url.as_str()) {
                ep.position_ms = 0;
                ep.finished = false;
            }
        }
    }
    pcs
}

/// Like [`export_playlists_user`] but only the user playlists with the given ids
/// (for sharing a single playlist from its detail view).
pub(crate) fn export_playlists_for(lib: &Library, base: &str, ids: &[i64]) -> Vec<PlaylistRec> {
    let want: std::collections::HashSet<i64> = ids.iter().copied().collect();
    let mut out = Vec::new();
    for (id, name, _count, origin) in lib.playlists_with_origin().unwrap_or_default() {
        if origin.is_some() || !want.contains(&id) {
            continue;
        }
        let paths = lib
            .playlist_paths(id)
            .unwrap_or_default()
            .into_iter()
            .map(|p| relativize(&p, base))
            .collect();
        out.push(PlaylistRec { name, paths });
    }
    out
}

pub(crate) fn export_categories(lib: &Library, base: &str) -> Result<Vec<CategoryRec>> {
    Ok(lib
        .all_categories()?
        .into_iter()
        .map(|(scope, key, value)| {
            let key = if key_is_path(&scope) {
                relativize(&key, base)
            } else {
                key
            };
            CategoryRec { scope, key, value }
        })
        .collect())
}

pub(crate) fn export_eq(lib: &Library, base: &str) -> Result<Vec<EqRec>> {
    Ok(lib
        .all_eq_settings()?
        .into_iter()
        .map(|(output, scope, key, bands)| {
            let key = if scope == "track" {
                relativize(&key, base)
            } else {
                key
            };
            EqRec {
                output,
                scope,
                key,
                bands,
            }
        })
        .collect())
}

// --- Per-facet import helpers (reused by `import_library` and `share::apply`) -

pub(crate) fn import_favorites(lib: &Library, base: &str, favs: &[FavoriteRec]) -> usize {
    let mut n = 0;
    for f in favs {
        let key = if key_is_path(&f.scope) {
            resolve(&f.key, base)
        } else {
            f.key.clone()
        };
        if lib
            .set_favorite(&f.scope, &key, &f.title, f.is_dir, true)
            .is_ok()
        {
            n += 1;
        }
    }
    n
}

pub(crate) fn import_playlists(lib: &Library, base: &str, pls: &[PlaylistRec]) -> usize {
    let existing: Vec<String> = lib
        .playlists()
        .unwrap_or_default()
        .into_iter()
        .map(|(_, name, _)| name)
        .collect();
    let mut n = 0;
    for pl in pls {
        if existing.contains(&pl.name) {
            continue; // don't duplicate a playlist with the same name
        }
        if let Ok(id) = lib.create_playlist(&pl.name) {
            let paths: Vec<String> = pl.paths.iter().map(|p| resolve(p, base)).collect();
            if lib.add_to_playlist(id, &paths).is_ok() {
                n += 1;
            }
        }
    }
    n
}

pub(crate) fn import_podcasts(lib: &Library, pcs: &[PodcastRec]) -> usize {
    let mut n = 0;
    for pc in pcs {
        if let Ok(id) = lib.subscribe_podcast(&pc.title, &pc.feed_url, pc.image_url.as_deref()) {
            n += 1;
            // Take over episodes incl. show notes – only if none exist locally yet,
            // so existing/more recent episodes (own feed fetch) aren't overwritten.
            if !pc.episodes.is_empty() && lib.episodes(id).map(|e| e.is_empty()).unwrap_or(false) {
                let eps: Vec<crate::model::Episode> = pc
                    .episodes
                    .iter()
                    .map(|e| crate::model::Episode {
                        guid: e.guid.clone(),
                        title: e.title.clone(),
                        audio_url: e.audio_url.clone(),
                        published: e.published.clone(),
                        duration: e.duration.clone(),
                        description: e.description.clone(),
                    })
                    .collect();
                let _ = lib.set_episodes(id, &eps);
            }
            // Merge episode progress: a finished mark wins outright; otherwise
            // the furthest position wins.
            for ep in &pc.episodes {
                if ep.finished {
                    let _ = lib.mark_episode_finished(&ep.audio_url);
                } else if ep.position_ms > 0
                    && ep.position_ms > lib.episode_progress(&ep.audio_url).unwrap_or(0)
                {
                    let _ = lib.set_episode_progress(&ep.audio_url, ep.position_ms);
                }
            }
        }
    }
    n
}

pub(crate) fn import_categories(lib: &Library, base: &str, cats: &[CategoryRec]) -> usize {
    let mut n = 0;
    for c in cats {
        let key = if key_is_path(&c.scope) {
            resolve(&c.key, base)
        } else {
            c.key.clone()
        };
        if lib.set_category(&c.scope, &key, Some(&c.value)).is_ok() {
            n += 1;
        }
    }
    n
}

pub(crate) fn import_eq(lib: &Library, base: &str, eqs: &[EqRec]) -> usize {
    let mut n = 0;
    for e in eqs {
        let key = if e.scope == "track" {
            resolve(&e.key, base)
        } else {
            e.key.clone()
        };
        if lib.set_eq(&e.output, &e.scope, &key, &e.bands).is_ok() {
            n += 1;
        }
    }
    n
}

// --- Metadata (artist photos, album covers + year) ---------------------------

/// Collects the (online-enriched) photo of each named artist, inlining the image
/// bytes as base64 so the receiver does not re-fetch them.
pub(crate) fn export_meta_artists(lib: &Library, names: &BTreeSet<String>) -> Vec<MetaArtistRec> {
    names
        .iter()
        .map(|name| {
            let image = lib
                .get_artist_meta(name)
                .ok()
                .flatten()
                .and_then(|m| m.image_path)
                .and_then(|p| std::fs::read(&p).ok())
                .map(|bytes| b64().encode(bytes));
            MetaArtistRec {
                name: name.clone(),
                image,
            }
        })
        .collect()
}

/// Collects cover (base64) + release year of each shared album.
pub(crate) fn export_meta_albums(
    lib: &Library,
    albums: &BTreeSet<(String, String)>,
) -> Vec<MetaAlbumRec> {
    albums
        .iter()
        .filter_map(|(artist, album)| {
            let meta = lib.get_album_meta(artist, album).ok().flatten()?;
            let cover = meta
                .cover_path
                .as_deref()
                .and_then(|p| std::fs::read(p).ok())
                .map(|bytes| b64().encode(bytes));
            if cover.is_none() && meta.year.is_none() {
                return None;
            }
            Some(MetaAlbumRec {
                artist: artist.clone(),
                album: album.clone(),
                year: meta.year,
                cover,
            })
        })
        .collect()
}

pub(crate) fn import_meta_artists(lib: &Library, recs: &[MetaArtistRec]) -> usize {
    let mut n = 0;
    for r in recs {
        let Some(bytes) = r.image.as_ref().and_then(|b| b64().decode(b).ok()) else {
            continue;
        };
        let meta = crate::core::online::store_artist_image(&r.name, Some(bytes), false);
        // Only persist when the photo was actually saved: a failed save leaves
        // `image_path = None`, which would otherwise null out a good local photo
        // (`upsert_artist_meta` overwrites `image_path` unconditionally).
        if meta.image_path.is_some() && lib.upsert_artist_meta(&meta).is_ok() {
            n += 1;
        }
    }
    n
}

pub(crate) fn import_meta_albums(lib: &Library, recs: &[MetaAlbumRec]) -> usize {
    let mut n = 0;
    for r in recs {
        let cover_path = r
            .cover
            .as_ref()
            .and_then(|b| b64().decode(b).ok())
            .and_then(|bytes| {
                crate::core::online::store_album_cover_bytes(&r.artist, &r.album, &bytes)
            });
        if cover_path.is_none() && r.year.is_none() {
            continue;
        }
        let existing = lib.get_album_meta(&r.artist, &r.album).ok().flatten();
        let meta = crate::model::AlbumMeta {
            artist: r.artist.clone(),
            album: r.album.clone(),
            mbid: existing.as_ref().and_then(|m| m.mbid.clone()),
            cover_path: cover_path.or_else(|| existing.as_ref().and_then(|m| m.cover_path.clone())),
            year: r.year.or_else(|| existing.and_then(|m| m.year)),
            status: "matched".to_string(),
            track_count: 0,
            total_duration_ms: None,
        };
        if lib.upsert_album_meta(&meta).is_ok() {
            n += 1;
        }
    }
    n
}

// --- Radio stations ----------------------------------------------------------

/// Exports the stations with the given ids. An empty `ids` list exports
/// nothing (not "all"), so a "no stations selected" case can never accidentally
/// dump the whole station list.
pub(crate) fn export_stations(lib: &Library, ids: &[i64]) -> Vec<StationRec> {
    if ids.is_empty() {
        return Vec::new();
    }
    let want: std::collections::HashSet<i64> = ids.iter().copied().collect();
    lib.streams()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| want.contains(&s.id))
        .map(|s| StationRec {
            name: s.name,
            url: s.url,
            // A hand-picked local logo only exists on this device.
            favicon: s
                .favicon
                .filter(|f| !crate::core::online::is_local_station_logo(f)),
            homepage: None,
            genre: s.tags,
        })
        .collect()
}

/// Registers received timeshift recordings (their audio already arrived as
/// files under `<Music>/Streaming`). Only rows whose file actually landed are
/// added, so a partial transfer leaves no dangling recording.
///
/// `rel_path` comes from the peer, and deleting a recording later removes its
/// file — so it must be a plain relative path that resolves (canonicalized) to
/// an existing file inside the music folder. Absolute paths, traversal and the
/// memo prefix are rejected; otherwise a peer could register e.g. an SSH key as
/// a "recording" and have the user delete it.
pub(crate) fn import_recordings(lib: &Library, base: &str, recs: &[RecordingRec]) -> usize {
    let mut n = 0;
    for r in recs {
        if r.rel_path.starts_with(crate::core::sync::MEMO_PREFIX)
            || crate::core::sync::resolve_existing(base, &r.rel_path).is_none()
        {
            continue;
        }
        let path = resolve(&r.rel_path, base);
        if lib
            .add_recording(
                &path,
                r.artist.as_deref(),
                &r.title,
                r.station.as_deref(),
                r.incomplete,
            )
            .is_ok()
        {
            n += 1;
        }
    }
    n
}

/// Registers received voice memos (their audio already arrived in the memo
/// store via the `MEMO_PREFIX` transfer). Only memos whose file actually landed
/// are added; the category is created on demand and matched by name.
pub(crate) fn import_memos(lib: &Library, recs: &[crate::core::sync::protocol::MemoRec]) -> usize {
    import_memos_into(lib, &crate::core::mic::memos_dir(), recs)
}

/// [`import_memos`] against an explicit memo store (testable). A memo name from
/// the peer must be a single plain file name that resolves to an existing file
/// strictly inside the store — never a path elsewhere (see [`import_recordings`]).
fn import_memos_into(
    lib: &Library,
    memos_dir: &std::path::Path,
    recs: &[crate::core::sync::protocol::MemoRec],
) -> usize {
    let store = memos_dir.to_string_lossy();
    // Existing categories by name (lower-cased), so a shared category merges
    // into an equally-named local one instead of duplicating.
    let mut by_name: std::collections::HashMap<String, i64> = lib
        .memo_categories()
        .unwrap_or_default()
        .into_iter()
        .map(|c| (c.name.to_lowercase(), c.id))
        .collect();
    let mut n = 0;
    for r in recs {
        if !crate::core::sync::is_plain_file_name(&r.name)
            || crate::core::sync::resolve_existing(&store, &r.name).is_none()
        {
            continue;
        }
        let path = memos_dir.join(&r.name);
        let category_id = r.category.as_deref().map(|name| {
            *by_name
                .entry(name.to_lowercase())
                .or_insert_with(|| lib.add_memo_category(name).unwrap_or(0))
        });
        let category_id = category_id.filter(|id| *id > 0);
        if lib
            .add_memo(&path.to_string_lossy(), &r.title, category_id, 0)
            .is_ok()
        {
            n += 1;
        }
    }
    n
}

pub(crate) fn import_stations(lib: &Library, recs: &[StationRec]) -> usize {
    let mut n = 0;
    for s in recs {
        if lib
            .add_stream(
                &s.name,
                &s.url,
                s.favicon.as_deref(),
                s.genre.as_deref(),
                None,
                None,
                None,
            )
            .is_ok()
        {
            n += 1;
        }
    }
    n
}

/// Assembles the full library export. Test-only since the whole-library
/// `/sync/export` endpoint was removed (it bypassed the share review); it still
/// exercises the per-facet helpers above as one roundtrip.
#[cfg(test)]
pub fn export_library(lib: &Library) -> Result<LibraryExport> {
    let base = music_dir(lib);
    let device_name = lib
        .get_setting("sync_device_name")
        .ok()
        .flatten()
        .unwrap_or_else(super::default_device_name);

    let files = lib
        .all_tracks()?
        .into_iter()
        .map(|t| {
            let size = std::fs::metadata(&t.path).map(|m| m.len()).unwrap_or(0);
            FileRec {
                path: relativize(&t.path, &base),
                title: t.title,
                artist: t.artist,
                album: t.album,
                duration_ms: t.duration_ms,
                size,
            }
        })
        .collect();

    Ok(LibraryExport {
        schema: SCHEMA_VERSION,
        device_name,
        favorites: export_favorites(lib, &base)?,
        playlists: export_playlists_user(lib, &base)?,
        podcasts: export_podcasts(lib)?,
        categories: export_categories(lib, &base)?,
        eq: export_eq(lib, &base)?,
        files,
    })
}

/// Applies a received export into the local library (additive/merging).
/// File paths are resolved against the local music folder. The audio files
/// themselves are transferred separately – only the metadata import counts here.
/// Test-only counterpart of [`export_library`] (`/sync/import` was removed).
#[cfg(test)]
pub fn import_library(lib: &Library, exp: &LibraryExport) -> Result<super::ImportStats> {
    let base = music_dir(lib);
    Ok(super::ImportStats {
        favorites: import_favorites(lib, &base, &exp.favorites),
        playlists: import_playlists(lib, &base, &exp.playlists),
        podcasts: import_podcasts(lib, &exp.podcasts),
        categories: import_categories(lib, &base, &exp.categories),
        eq: import_eq(lib, &base, &exp.eq),
        files: 0,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fresh scratch dir for one test (unique per process + tag).
    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("emilia-data-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A peer's manifest must not be able to register files outside the music
    /// folder as recordings (deleting the row later removes the file).
    #[test]
    fn import_recordings_rejects_absolute_and_traversal() {
        let music = scratch("rec-music");
        let outside = scratch("rec-outside");
        std::fs::create_dir_all(music.join("Streaming")).unwrap();
        std::fs::write(music.join("Streaming/ok.opus"), b"x").unwrap();
        std::fs::write(outside.join("id_ed25519"), b"key").unwrap();
        let base = music.to_string_lossy().into_owned();
        let rec = |rel: String| RecordingRec {
            rel_path: rel,
            artist: None,
            title: "T".into(),
            station: None,
            incomplete: false,
        };
        let outside_name = outside.file_name().unwrap().to_string_lossy().into_owned();
        let recs = [
            rec(outside.join("id_ed25519").to_string_lossy().into_owned()),
            rec(format!("../{outside_name}/id_ed25519")),
            rec(format!("{}x.opus", crate::core::sync::MEMO_PREFIX)),
            rec("Streaming/ok.opus".into()),
        ];
        let lib = Library::open_in_memory().unwrap();
        assert_eq!(import_recordings(&lib, &base, &recs), 1);
        let rows = lib.recordings().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].path.ends_with("Streaming/ok.opus"));
        let _ = std::fs::remove_dir_all(music);
        let _ = std::fs::remove_dir_all(outside);
    }

    /// Memo names must be plain file names inside the memo store.
    #[test]
    fn import_memos_rejects_paths_outside_the_store() {
        let store = scratch("memo-store");
        let outside = scratch("memo-outside");
        std::fs::write(store.join("note.opus"), b"x").unwrap();
        std::fs::write(outside.join("id_ed25519"), b"key").unwrap();
        let memo = |name: String| crate::core::sync::protocol::MemoRec {
            name,
            title: "M".into(),
            category: None,
        };
        let outside_name = outside.file_name().unwrap().to_string_lossy().into_owned();
        let recs = [
            memo(outside.join("id_ed25519").to_string_lossy().into_owned()),
            memo(format!("../{outside_name}/id_ed25519")),
            memo("note.opus".into()),
        ];
        let lib = Library::open_in_memory().unwrap();
        assert_eq!(import_memos_into(&lib, &store, &recs), 1);
        let rows = lib.memos().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].path.ends_with("note.opus"));
        let _ = std::fs::remove_dir_all(store);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn meta_album_year_and_station_roundtrip() {
        let src = Library::open_in_memory().unwrap();
        // Album meta with a year (cover_path None → no cache write needed).
        src.upsert_album_meta(&crate::model::AlbumMeta {
            artist: "A".into(),
            album: "B".into(),
            mbid: None,
            cover_path: None,
            year: Some(1999),
            status: "matched".into(),
            track_count: 0,
            total_duration_ms: None,
        })
        .unwrap();
        let albums: BTreeSet<(String, String)> =
            [("A".to_string(), "B".to_string())].into_iter().collect();
        let recs = export_meta_albums(&src, &albums);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].year, Some(1999));

        let dst = Library::open_in_memory().unwrap();
        assert_eq!(import_meta_albums(&dst, &recs), 1);
        assert_eq!(
            dst.get_album_meta("A", "B").unwrap().unwrap().year,
            Some(1999)
        );

        // Saved radio stations roundtrip (by id).
        src.add_stream(
            "Radio",
            "http://x/stream",
            None,
            Some("pop"),
            None,
            None,
            None,
        )
        .unwrap();
        let sid = src.streams().unwrap()[0].id;
        let st = export_stations(&src, &[sid]);
        assert_eq!(st.len(), 1);
        // An empty id list exports nothing (never "all").
        assert!(export_stations(&src, &[]).is_empty());
        let dst2 = Library::open_in_memory().unwrap();
        assert_eq!(import_stations(&dst2, &st), 1);
        assert_eq!(dst2.streams().unwrap()[0].url, "http://x/stream");
    }

    #[test]
    fn metadata_roundtrip() {
        let src = Library::open_in_memory().unwrap();
        src.set_setting("music_dir", "/home/a/Musik").unwrap();
        src.set_favorite("album", "Künstler\u{1}Album", "Album", true, true)
            .unwrap();
        src.set_favorite("track", "/home/a/Musik/song.mp3", "Song", false, true)
            .unwrap();
        let pid = src.create_playlist("Lieblinge").unwrap();
        src.add_to_playlist(pid, &["/home/a/Musik/song.mp3".to_string()])
            .unwrap();
        src.set_category("track", "/home/a/Musik/song.mp3", Some("podcast"))
            .unwrap();
        src.set_eq("", "track", "/home/a/Musik/song.mp3", &[1.0; 10])
            .unwrap();

        let exp = export_library(&src).unwrap();
        // Paths are exported relative.
        assert!(exp.files.iter().all(|f| !f.path.starts_with('/')));
        assert_eq!(exp.playlists[0].paths[0], "song.mp3");

        // Import into a target device with a different music folder.
        let dst = Library::open_in_memory().unwrap();
        dst.set_setting("music_dir", "/data/Audio").unwrap();
        let stats = import_library(&dst, &exp).unwrap();
        assert_eq!(stats.favorites, 2);
        assert_eq!(stats.playlists, 1);
        assert_eq!(stats.eq, 1);

        // Track favorite resolved against the local music folder.
        assert!(dst.is_favorite("track", "/data/Audio/song.mp3"));
        assert!(dst.is_favorite("album", "Künstler\u{1}Album"));
        assert_eq!(
            dst.get_eq("", "track", "/data/Audio/song.mp3").unwrap(),
            Some([1.0; 10])
        );
    }

    #[test]
    fn single_episode_share_keeps_only_its_progress() {
        let lib = Library::open_in_memory().unwrap();
        let pid = lib
            .subscribe_podcast("Mein Podcast", "https://example.com/feed.xml", None)
            .unwrap();
        let ep = |n: u32| crate::model::Episode {
            guid: Some(format!("ep-{n}")),
            title: format!("Folge {n}"),
            audio_url: format!("https://example.com/{n}.mp3"),
            published: None,
            duration: None,
            description: None,
        };
        lib.set_episodes(pid, &[ep(1), ep(2)]).unwrap();
        lib.set_episode_progress("https://example.com/1.mp3", 60_000)
            .unwrap();
        lib.mark_episode_finished("https://example.com/2.mp3")
            .unwrap();

        let pcs = export_podcast_episodes(&lib, &["https://example.com/1.mp3".to_string()]);
        // The podcast comes along with its whole episode list …
        assert_eq!(pcs.len(), 1);
        assert_eq!(pcs[0].episodes.len(), 2);
        // … but only the shared episode carries its progress.
        let by_url = |u: &str| pcs[0].episodes.iter().find(|e| e.audio_url == u).unwrap();
        assert_eq!(by_url("https://example.com/1.mp3").position_ms, 60_000);
        let other = by_url("https://example.com/2.mp3");
        assert!(!other.finished);
        assert_eq!(other.position_ms, 0);
    }

    #[test]
    fn podcast_episodes_and_shownotes_roundtrip() {
        let src = Library::open_in_memory().unwrap();
        let pid = src
            .subscribe_podcast(
                "Mein Podcast",
                "https://example.com/feed.xml",
                Some("https://example.com/cover.jpg"),
            )
            .unwrap();
        src.set_episodes(
            pid,
            &[crate::model::Episode {
                guid: Some("ep-1".into()),
                title: "Folge 1".into(),
                audio_url: "https://example.com/1.mp3".into(),
                published: Some("Mon, 01 Jan 2024".into()),
                duration: Some("00:30:00".into()),
                description: Some("Die Shownotes der Folge.".into()),
            }],
        )
        .unwrap();
        // Saved playback position of the episode.
        src.set_episode_progress("https://example.com/1.mp3", 90_000)
            .unwrap();

        // Export contains the episode incl. show notes and position.
        let exp = export_library(&src).unwrap();
        assert_eq!(exp.podcasts.len(), 1);
        assert_eq!(exp.podcasts[0].episodes.len(), 1);
        assert_eq!(
            exp.podcasts[0].episodes[0].description.as_deref(),
            Some("Die Shownotes der Folge.")
        );
        assert_eq!(exp.podcasts[0].episodes[0].position_ms, 90_000);

        // Import into an empty target device: episodes incl. show notes + position.
        let dst = Library::open_in_memory().unwrap();
        let stats = import_library(&dst, &exp).unwrap();
        assert_eq!(stats.podcasts, 1);
        let did = dst.podcasts().unwrap()[0].0;
        let eps = dst.episodes(did).unwrap();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].title, "Folge 1");
        assert_eq!(
            eps[0].description.as_deref(),
            Some("Die Shownotes der Folge.")
        );
        assert_eq!(
            dst.episode_progress("https://example.com/1.mp3").unwrap(),
            90_000
        );
    }
}
