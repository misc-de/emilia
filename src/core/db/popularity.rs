//! Cache of online popularity data (see `core::online::popularity`) for
//! [`Library`].
//!
//! Found data (an artist's hits and best-known songs, a song's rank) is kept
//! for good and served at any age; after a month it is only *due* for a
//! refresh, which runs in the background while the stored data is shown. A
//! failed or empty refresh never discards it.

use rusqlite::OptionalExtension;

use super::Library;

/// Found data counts as current for 30 days (popularity moves slowly) and is
/// refreshed after that …
const FRESH_SECS: i64 = 30 * 86_400;
/// … a lookup without a match is retried after a week.
const MISS_SECS: i64 = 7 * 86_400;

/// A cached popularity entry.
#[derive(Debug, Clone, PartialEq)]
pub struct CachedPopularity {
    /// The JSON, `None` for a recent lookup without a match.
    pub data: Option<String>,
    /// Older than [`FRESH_SECS`]: still shown, but due for a refresh.
    pub stale: bool,
}

impl Library {
    /// Cached popularity of `(kind, key)`: `None` when nothing usable is
    /// cached (→ fetch). Found data is returned at any age (`stale` once due
    /// for a refresh); a lookup without a match only while recent.
    pub fn cached_popularity(&self, kind: &str, key: &str) -> Option<CachedPopularity> {
        self.conn
            .query_row(
                "SELECT data, fetched_at <= strftime('%s','now') - ?4 FROM popularity \
                 WHERE kind = ?1 AND key = ?2 \
                   AND (data IS NOT NULL OR fetched_at > strftime('%s','now') - ?3)",
                rusqlite::params![kind, key, MISS_SECS, FRESH_SECS],
                |r| {
                    Ok(CachedPopularity {
                        data: r.get(0)?,
                        stale: r.get(1)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Stores the popularity entry of `(kind, key)`; `None` records a lookup
    /// without a match. Data found earlier is kept then (only its refresh
    /// time moves on), so a hiccup of the service can't wipe an artist's
    /// hits.
    pub fn store_popularity(&self, kind: &str, key: &str, data: Option<&str>) {
        let _ = self.conn.execute(
            "INSERT INTO popularity(kind, key, data, fetched_at) \
             VALUES(?1, ?2, ?3, strftime('%s','now')) \
             ON CONFLICT(kind, key) DO UPDATE SET \
               data = COALESCE(excluded.data, popularity.data), \
               fetched_at = excluded.fetched_at",
            rusqlite::params![kind, key, data],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn age(lib: &Library, kind: &str, key: &str, days: i64) {
        lib.conn
            .execute(
                "UPDATE popularity SET fetched_at = strftime('%s','now') - ?3 \
                 WHERE kind = ?1 AND key = ?2",
                rusqlite::params![kind, key, days * 86_400],
            )
            .unwrap();
    }

    #[test]
    fn found_data_is_kept_and_only_marked_stale_after_a_month() {
        let lib = Library::open_in_memory().unwrap();
        lib.store_popularity("artist", "queen", Some("{}"));
        let fresh = lib.cached_popularity("artist", "queen").unwrap();
        assert_eq!(fresh.data.as_deref(), Some("{}"));
        assert!(!fresh.stale);

        age(&lib, "artist", "queen", 29);
        assert!(!lib.cached_popularity("artist", "queen").unwrap().stale);

        age(&lib, "artist", "queen", 31);
        let old = lib.cached_popularity("artist", "queen").unwrap();
        assert_eq!(old.data.as_deref(), Some("{}"));
        assert!(old.stale);

        age(&lib, "artist", "queen", 400);
        assert!(lib.cached_popularity("artist", "queen").is_some());
    }

    #[test]
    fn a_miss_is_retried_after_a_week() {
        let lib = Library::open_in_memory().unwrap();
        lib.store_popularity("artist", "nobody", None);
        assert_eq!(
            lib.cached_popularity("artist", "nobody"),
            Some(CachedPopularity {
                data: None,
                stale: false
            })
        );
        age(&lib, "artist", "nobody", 8);
        assert_eq!(lib.cached_popularity("artist", "nobody"), None);
    }

    #[test]
    fn a_miss_does_not_wipe_found_data_but_restarts_the_month() {
        let lib = Library::open_in_memory().unwrap();
        lib.store_popularity("artist", "queen", Some("{\"fans\":1}"));
        age(&lib, "artist", "queen", 40);
        lib.store_popularity("artist", "queen", None);
        let e = lib.cached_popularity("artist", "queen").unwrap();
        assert_eq!(e.data.as_deref(), Some("{\"fans\":1}"));
        assert!(!e.stale);

        lib.store_popularity("artist", "queen", Some("{\"fans\":2}"));
        let e = lib.cached_popularity("artist", "queen").unwrap();
        assert_eq!(e.data.as_deref(), Some("{\"fans\":2}"));
    }
}
