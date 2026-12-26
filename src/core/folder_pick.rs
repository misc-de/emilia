//! Which folders of a server the folder chooser lets the user pick. Each picked
//! folder becomes a source of its own, so no folder may be covered twice: one a
//! source already uses, one inside a used or picked folder, or one holding a
//! used folder would have tracks indexed twice. Picking a folder therefore
//! drops the picks inside it (those are only choices of this round).
//!
//! Paths are music paths from the user's root (leading slash, no trailing one;
//! `""` = the whole cloud), as [`crate::core::webdav::DavFolder`] gives them.

use std::collections::{BTreeSet, HashSet};

/// How the chooser shows a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderState {
    /// Can be picked.
    Free,
    /// Picked in this round.
    Picked,
    /// A source of this connection already uses it.
    Used,
    /// Lies inside this used or picked folder, so it is covered already.
    IncludedIn(String),
    /// Holds `count` folders a source already uses, `first` the first of them
    /// by path; can't be picked (its tracks would come twice), only opened.
    ContainsUsed { first: String, count: usize },
}

impl FolderState {
    /// Shown ticked (picked, used or covered).
    pub fn ticked(&self) -> bool {
        matches!(self, Self::Picked | Self::Used | Self::IncludedIn(_))
    }

    /// The user may tick or untick it.
    pub fn pickable(&self) -> bool {
        matches!(self, Self::Free | Self::Picked)
    }
}

/// Whether `path` lies inside `folder` (the root `""` holds every folder).
pub fn is_inside(path: &str, folder: &str) -> bool {
    path.len() > folder.len() && path.starts_with(folder) && path[folder.len()..].starts_with('/')
}

/// The outermost of `folders` that `path` lies inside.
fn outermost<'a>(path: &str, folders: impl IntoIterator<Item = &'a String>) -> Option<&'a String> {
    folders
        .into_iter()
        .filter(|f| is_inside(path, f))
        .min_by_key(|f| f.len())
}

/// The used folders inside `path`, sorted by path.
fn used_inside<'a>(path: &str, used: &'a HashSet<String>) -> Vec<&'a String> {
    let mut inside: Vec<&String> = used.iter().filter(|u| is_inside(u, path)).collect();
    inside.sort();
    inside
}

/// The state of `path` with the folders `picked` so far and those `used` by
/// sources of the same connection.
pub fn state(path: &str, picked: &BTreeSet<String>, used: &HashSet<String>) -> FolderState {
    if used.contains(path) {
        return FolderState::Used;
    }
    if let Some(folder) = outermost(path, used).or_else(|| outermost(path, picked)) {
        return FolderState::IncludedIn(folder.clone());
    }
    let inside = used_inside(path, used);
    if let Some(first) = inside.first() {
        return FolderState::ContainsUsed {
            first: (*first).clone(),
            count: inside.len(),
        };
    }
    if picked.contains(path) {
        FolderState::Picked
    } else {
        FolderState::Free
    }
}

/// Picks `path` unless it is used or covered, and drops the picks inside it.
/// `true` when the picks changed.
pub fn pick(picked: &mut BTreeSet<String>, used: &HashSet<String>, path: &str) -> bool {
    if !state(path, picked, used).pickable() || picked.contains(path) {
        return false;
    }
    picked.retain(|p| !is_inside(p, path));
    picked.insert(path.to_string());
    true
}

/// Drops the pick of `path`. `true` when it was picked.
pub fn unpick(picked: &mut BTreeSet<String>, path: &str) -> bool {
    picked.remove(path)
}

/// Drops the picks a source turned out to use, that lie inside one or that
/// hold one.
pub fn prune(picked: &mut BTreeSet<String>, used: &HashSet<String>) {
    picked.retain(|p| {
        !used.contains(p) && outermost(p, used).is_none() && used_inside(p, used).is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set<T: FromIterator<String>>(paths: &[&str]) -> T {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn inside_means_below_a_whole_segment() {
        assert!(is_inside("/Music/Rock", "/Music"));
        assert!(is_inside("/Music/Rock/80s", "/Music"));
        assert!(is_inside("/Music", ""));
        assert!(!is_inside("/Music", "/Music"));
        assert!(!is_inside("/Music2", "/Music"));
        assert!(!is_inside("/Musi", "/Music"));
        assert!(!is_inside("", ""));
    }

    #[test]
    fn folders_inside_used_or_picked_ones_are_covered() {
        let used: HashSet<String> = set(&["/Music", "/Music/Rock"]);
        let picked: BTreeSet<String> = set(&["/Audiobooks"]);
        assert_eq!(state("/Music", &picked, &used), FolderState::Used);
        // The outermost covering folder is named.
        assert_eq!(
            state("/Music/Rock/80s", &picked, &used),
            FolderState::IncludedIn("/Music".into())
        );
        assert_eq!(
            state("/Audiobooks/Kids", &picked, &used),
            FolderState::IncludedIn("/Audiobooks".into())
        );
        assert_eq!(state("/Audiobooks", &picked, &used), FolderState::Picked);
        assert_eq!(state("/Podcasts", &picked, &used), FolderState::Free);
        // A source of the whole cloud covers every folder.
        let all: HashSet<String> = set(&[""]);
        assert_eq!(
            state("/Podcasts", &BTreeSet::new(), &all),
            FolderState::IncludedIn(String::new())
        );
    }

    #[test]
    fn states_say_how_a_row_looks() {
        assert!(!FolderState::Free.ticked());
        assert!(FolderState::Free.pickable());
        assert!(FolderState::Picked.ticked() && FolderState::Picked.pickable());
        assert!(FolderState::Used.ticked() && !FolderState::Used.pickable());
        let covered = FolderState::IncludedIn("/Music".into());
        assert!(covered.ticked() && !covered.pickable());
        let parent = FolderState::ContainsUsed {
            first: "/Music/Rock".into(),
            count: 1,
        };
        assert!(!parent.ticked() && !parent.pickable());
    }

    #[test]
    fn parents_of_used_folders_cannot_be_picked() {
        let used: HashSet<String> = set(&["/Music/Rock", "/Music/Jazz/Live", "/Podcasts"]);
        let mut picked: BTreeSet<String> = BTreeSet::new();
        assert_eq!(
            state("/Music", &picked, &used),
            FolderState::ContainsUsed {
                first: "/Music/Jazz/Live".into(),
                count: 2
            }
        );
        assert_eq!(
            state("/Music/Jazz", &picked, &used),
            FolderState::ContainsUsed {
                first: "/Music/Jazz/Live".into(),
                count: 1
            }
        );
        // A sibling with a similar name holds nothing used.
        assert_eq!(
            state("/Music/Rockabilly", &picked, &used),
            FolderState::Free
        );
        assert!(!pick(&mut picked, &used, "/Music"));
        assert!(picked.is_empty());
        // Its other subfolders stay pickable.
        assert!(pick(&mut picked, &used, "/Music/Pop"));
        // Picks only of this round are no obstacle: their parent takes them over.
        assert!(pick(&mut picked, &used, "/Audiobooks/Kids"));
        assert!(pick(&mut picked, &used, "/Audiobooks"));
        assert_eq!(
            picked,
            set::<BTreeSet<String>>(&["/Audiobooks", "/Music/Pop"])
        );
    }

    #[test]
    fn picking_a_parent_drops_the_picks_inside_it() {
        let used: HashSet<String> = set(&["/Music"]);
        let mut picked: BTreeSet<String> =
            set(&["/Audiobooks/Kids", "/Audiobooks/Crime", "/Podcasts"]);
        assert!(pick(&mut picked, &used, "/Audiobooks"));
        assert_eq!(
            picked,
            set::<BTreeSet<String>>(&["/Audiobooks", "/Podcasts"])
        );
        // Covered, used or already picked folders do not change anything.
        assert!(!pick(&mut picked, &used, "/Audiobooks/Kids"));
        assert!(!pick(&mut picked, &used, "/Music"));
        assert!(!pick(&mut picked, &used, "/Music/Rock"));
        assert!(!pick(&mut picked, &used, "/Podcasts"));
        assert_eq!(picked.len(), 2);
        // Unticking a parent frees its subfolders again.
        assert!(unpick(&mut picked, "/Audiobooks"));
        assert!(!unpick(&mut picked, "/Audiobooks"));
        assert_eq!(state("/Audiobooks/Kids", &picked, &used), FolderState::Free);
    }

    #[test]
    fn picks_a_source_turns_out_to_use_are_dropped() {
        let mut picked: BTreeSet<String> = set(&[
            "/Music",
            "/Music2",
            "/Audiobooks/Kids",
            "/Podcasts",
            "/Videos",
        ]);
        let used: HashSet<String> = set(&["/Music", "/Audiobooks", "/Videos/Clips"]);
        prune(&mut picked, &used);
        assert_eq!(picked, set::<BTreeSet<String>>(&["/Music2", "/Podcasts"]));
    }
}
