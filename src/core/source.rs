//! Source creation helpers shared by UI components: insert the row, then move
//! the credentials into the Secret Service (only `secret-tool:` references
//! stay in the database) — identical for Nextcloud, SMB and Google Drive. A
//! Nextcloud source coupled to GNOME Online Accounts stores no credentials at
//! all, only a `goa:` reference to the account.

use std::collections::HashSet;

use anyhow::Result;

use crate::core::db::Library;
use crate::core::gdrive::GdCreds;
use crate::core::goa::{self, GoaAccount};
use crate::core::remote::{self, KIND_GDRIVE, KIND_SMB, KIND_WEBDAV};
use crate::core::smb::SmbCreds;
use crate::core::webdav::{self, Creds};
use crate::model::Source;

/// Keyring item label of a source's credentials.
pub fn secret_label(kind: &str, name: &str) -> String {
    format!("Emilia {} {name}", remote::kind_name(kind))
}

/// Tab label of the first source on a WebDAV server: its host name.
pub fn webdav_display_name(base_url: &str) -> String {
    base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or("Nextcloud")
        .to_string()
}

/// Inserts a remote source whose `username`/`password` fields hold the
/// plaintext credentials, then moves both into the Secret Service when
/// available. Returns the source with its DB id set and the fields replaced
/// by references (or left as they were when no keyring is available).
fn add_remote_source(lib: &Library, mut src: Source) -> Result<Source> {
    let password = src.password.clone();
    let username = src.username.clone();
    let id = lib.add_source(&src)?;
    src.id = id;

    let label = secret_label(&src.kind, &src.name);
    if let Some(password) = password.as_deref().filter(|p| !p.is_empty())
        && crate::core::secrets::store_source_password(id, &label, password)
    {
        let password_ref = crate::core::secrets::source_password_ref(id);
        match lib.set_source_password(id, Some(&password_ref)) {
            Ok(()) => src.password = Some(password_ref),
            Err(e) => {
                tracing::warn!("Secret stored, but source password reference failed: {e}")
            }
        }
    }
    if let Some(username) = username.as_deref().filter(|u| !u.is_empty())
        && crate::core::secrets::store_source_username(id, &label, username)
    {
        let username_ref = crate::core::secrets::source_username_ref(id);
        match lib.set_source_username(id, Some(&username_ref)) {
            Ok(()) => src.username = Some(username_ref),
            Err(e) => {
                tracing::warn!("Secret stored, but source username reference failed: {e}")
            }
        }
    }
    Ok(src)
}

/// Tab label of every newly added WebDAV/Nextcloud source, also of several
/// folders on one server (the tab can be renamed afterwards).
pub const WEBDAV_TAB_NAME: &str = "Nextcloud";

/// Adds a WebDAV/Nextcloud source. `name` is the tab label; `None` gives
/// [`WEBDAV_TAB_NAME`]. Credentials coupled to GNOME Online Accounts are stored
/// as the account reference only — no login goes into the database or the
/// keyring.
pub fn add_webdav_source_named(
    lib: &Library,
    creds: Creds,
    name: Option<String>,
) -> Result<Source> {
    let coupled = creds.goa.as_ref().map(|l| goa::source_ref(l.account_id()));
    let (username, password) = match &coupled {
        Some(reference) => (reference.clone(), reference.clone()),
        None => (creds.user, creds.pass),
    };
    let mut src = Source {
        id: 0,
        kind: KIND_WEBDAV.into(),
        name: name.unwrap_or_else(|| WEBDAV_TAB_NAME.to_string()),
        position: 0,
        path: None,
        base_url: Some(creds.base_url),
        username: Some(username),
        password: Some(password),
        music_path: Some(creds.music_path),
    };
    if coupled.is_some() {
        src.id = lib.add_source(&src)?;
        return Ok(src);
    }
    add_remote_source(lib, src)
}

/// Adds an SMB share source. `name` defaults to the share name.
pub fn add_smb_source(lib: &Library, creds: &SmbCreds, name: Option<String>) -> Result<Source> {
    let src = Source {
        id: 0,
        kind: KIND_SMB.into(),
        name: name.unwrap_or_else(|| creds.share.clone()),
        position: 0,
        path: None,
        base_url: Some(creds.location()),
        username: Some(creds.user.clone()),
        password: Some(creds.pass.clone()),
        music_path: Some(creds.music_path.clone()),
    };
    add_remote_source(lib, src)
}

/// Adds a Google Drive source. `name` defaults to the account e-mail.
pub fn add_gdrive_source(lib: &Library, creds: &GdCreds, name: Option<String>) -> Result<Source> {
    let src = Source {
        id: 0,
        kind: KIND_GDRIVE.into(),
        name: name.unwrap_or_else(|| {
            if creds.account.is_empty() {
                "Google Drive".to_string()
            } else {
                creds.account.clone()
            }
        }),
        position: 0,
        path: None,
        base_url: Some(KIND_GDRIVE.into()),
        username: Some(creds.account.clone()),
        password: Some(creds.refresh_token.clone()),
        music_path: Some(creds.music_path.clone()),
    };
    add_remote_source(lib, src)
}

/// Tab label for a second folder on an already-connected server/account: the
/// folder's last segment, or `fallback` for the root.
pub fn folder_tab_name(music_path: &str, fallback: &str) -> String {
    music_path
        .rsplit('/')
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

/// Whether any WebDAV source lives on the server `base_url`.
pub fn has_webdav_source_on(sources: &[Source], base_url: &str) -> bool {
    let server = webdav::server_key(base_url);
    sources.iter().any(|s| {
        s.kind == KIND_WEBDAV
            && s.base_url.as_deref().map(webdav::server_key).as_ref() == Some(&server)
    })
}

/// Music folders (normalized, `""` = root) already used by a WebDAV source of
/// the same connection — the server `base_url` and the Nextcloud user `uid` —
/// so the folder chooser shows them as taken. A source coupled to the GOA
/// account `goa_account` always counts; for any other source on that server
/// (typed, scanned or coupled to another account) `resolve_uid` gives its user
/// id, so an account and a login typed by hand for the same user are one
/// connection. Call this on a worker ([`webdav_source_uid`] blocks).
pub fn used_webdav_folders(
    sources: &[Source],
    base_url: &str,
    uid: &str,
    goa_account: Option<&str>,
    resolve_uid: impl Fn(&Source) -> Option<String>,
) -> HashSet<String> {
    let server = webdav::server_key(base_url);
    sources
        .iter()
        .filter(|s| s.kind == KIND_WEBDAV)
        .filter(|s| s.base_url.as_deref().map(webdav::server_key).as_ref() == Some(&server))
        .filter(|s| {
            (goa_account.is_some() && goa::source_account(s) == goa_account)
                || (!uid.is_empty() && resolve_uid(s).as_deref() == Some(uid))
        })
        .map(|s| remote::normalize_music_path(s.music_path.as_deref().unwrap_or("")))
        .collect()
}

/// The Nextcloud user id of a WebDAV source's login (see [`webdav::user_id`]):
/// reads the keyring or asks GNOME Online Accounts, and the server once per run.
/// `None` when the source cannot sign in. Blocks.
pub fn webdav_source_uid(s: &Source) -> Option<String> {
    let creds = Creds::from_source(s)?;
    webdav::user_id(&creds)
        .inspect_err(|e| tracing::debug!("no Nextcloud user id for '{}': {e}", s.name))
        .ok()
}

/// The Nextcloud user id of a GOA account's login. Blocks.
pub fn goa_account_uid(account: &GoaAccount) -> Option<String> {
    let creds = Creds::coupled(
        account.base_url.clone(),
        goa::GoaLink::new(&account.id),
        String::new(),
    );
    webdav::user_id(&creds).ok()
}

/// Setting that remembers which GOA accounts were already suggested (one id per
/// line), so the banner offers each account once.
pub const GOA_SUGGESTED_KEY: &str = "goa_suggested_accounts";

/// The GOA account ids already suggested.
pub fn goa_suggested(lib: &Library) -> HashSet<String> {
    lib.get_setting(GOA_SUGGESTED_KEY)
        .ok()
        .flatten()
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Remembers that account `id` was suggested.
pub fn mark_goa_suggested(lib: &Library, id: &str) -> Result<()> {
    let mut ids: Vec<String> = goa_suggested(lib).into_iter().collect();
    if !ids.iter().any(|i| i == id) {
        ids.push(id.to_string());
    }
    ids.sort();
    lib.set_setting(GOA_SUGGESTED_KEY, &ids.join("\n"))
}

/// Whether no source uses the GOA account `a` yet — neither coupled to it nor
/// set up by hand for the same user on its server. Only where a source lives
/// on the account's server are the user ids compared (`account_uid`,
/// `resolve_uid`; a missing account id falls back to the login name), so the
/// usual case needs no network.
fn goa_account_unused(
    a: &GoaAccount,
    sources: &[Source],
    account_uid: &impl Fn(&GoaAccount) -> Option<String>,
    resolve_uid: &impl Fn(&Source) -> Option<String>,
) -> bool {
    if sources
        .iter()
        .any(|s| goa::source_account(s) == Some(a.id.as_str()))
    {
        return false;
    }
    if !has_webdav_source_on(sources, &a.base_url) {
        return true;
    }
    let uid = account_uid(a).unwrap_or_else(|| a.identity.clone());
    used_webdav_folders(sources, &a.base_url, &uid, Some(&a.id), resolve_uid).is_empty()
}

/// The usable accounts no source uses yet (see [`goa_account_unused`]), in
/// their order: what Files › + › Nextcloud offers to use.
pub fn unused_goa_accounts(
    accounts: &[GoaAccount],
    sources: &[Source],
    account_uid: impl Fn(&GoaAccount) -> Option<String>,
    resolve_uid: impl Fn(&Source) -> Option<String>,
) -> Vec<GoaAccount> {
    accounts
        .iter()
        .filter(|a| a.is_usable() && goa_account_unused(a, sources, &account_uid, &resolve_uid))
        .cloned()
        .collect()
}

/// The account the first-run question is about: the first usable one that
/// was not asked about before and that no source uses yet.
pub fn goa_suggestion(
    accounts: &[GoaAccount],
    sources: &[Source],
    suggested: &HashSet<String>,
    account_uid: impl Fn(&GoaAccount) -> Option<String>,
    resolve_uid: impl Fn(&Source) -> Option<String>,
) -> Option<GoaAccount> {
    accounts
        .iter()
        .filter(|a| a.is_usable() && !suggested.contains(&a.id))
        .find(|a| goa_account_unused(a, sources, &account_uid, &resolve_uid))
        .cloned()
}

/// Setting that holds the first-run question about Online Accounts until it
/// was asked: set when the setup assistant finishes, so the question also
/// survives the restart a language change causes.
pub const GOA_FIRST_RUN_KEY: &str = "goa_first_run_question";

/// Whether the first-run question is still to be asked.
pub fn first_run_question_pending(lib: &Library) -> bool {
    lib.get_setting(GOA_FIRST_RUN_KEY).ok().flatten().as_deref() == Some("1")
}

/// Marks the first-run question as due (`true`) or done (`false`).
pub fn set_first_run_question(lib: &Library, pending: bool) -> Result<()> {
    lib.set_setting(GOA_FIRST_RUN_KEY, if pending { "1" } else { "" })
}

/// The account the first-run question is about, with the sources and the
/// accounts already asked about from `lib` (see [`goa_suggestion`]). The
/// caller records it with [`mark_goa_suggested`] once the question is shown,
/// so each account is asked about once — and when the window was too busy,
/// the question comes at the next start. Blocks.
pub fn goa_offer(
    lib: &Library,
    accounts: &[GoaAccount],
    account_uid: impl Fn(&GoaAccount) -> Option<String>,
    resolve_uid: impl Fn(&Source) -> Option<String>,
) -> Option<GoaAccount> {
    let sources = lib.list_sources().unwrap_or_default();
    goa_suggestion(
        accounts,
        &sources,
        &goa_suggested(lib),
        account_uid,
        resolve_uid,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::goa::{AccountState, GoaLink};

    fn webdav(id: i64, base_url: &str, user: &str, music_path: &str) -> Source {
        Source {
            id,
            kind: KIND_WEBDAV.into(),
            name: format!("tab {id}"),
            position: 0,
            path: None,
            base_url: Some(base_url.into()),
            username: Some(user.into()),
            password: Some(if user.starts_with("goa:") {
                user.into()
            } else {
                "secret-tool:x".into()
            }),
            music_path: Some(music_path.into()),
        }
    }

    fn account(id: &str, identity: &str, state: AccountState) -> GoaAccount {
        GoaAccount {
            id: id.into(),
            identity: identity.into(),
            presentation_identity: format!("{identity}@cloud.example.com"),
            base_url: "https://cloud.example.com".into(),
            state,
        }
    }

    /// The user id of a test source: its stored username, `alice@example.com`
    /// being the e-mail login of `alice` (no keyring, no server involved).
    fn plain_uid(s: &Source) -> Option<String> {
        match s.username.as_deref()? {
            "alice@example.com" => Some("alice".into()),
            u if u.starts_with("goa:") => None,
            u => Some(u.into()),
        }
    }

    #[test]
    fn a_coupled_source_stores_only_the_account_reference() {
        let lib = Library::open_in_memory().unwrap();
        let creds = Creds::coupled(
            "cloud.example.com".into(),
            GoaLink::new("account_1"),
            "/Music".into(),
        );
        let src = add_webdav_source_named(&lib, creds, None).unwrap();
        assert!(src.id > 0);
        // A second folder of the same account: its tab reads the same.
        let second = Creds::coupled(
            "cloud.example.com".into(),
            GoaLink::new("account_1"),
            "/Audiobooks".into(),
        );
        add_webdav_source_named(&lib, second, None).unwrap();
        let stored = lib.list_sources().unwrap();
        assert_eq!(stored.len(), 2);
        assert!(stored.iter().all(|s| s.name == "Nextcloud"));
        let s = &stored[0];
        assert_eq!(s.base_url.as_deref(), Some("https://cloud.example.com"));
        assert_eq!(s.username.as_deref(), Some("goa:account_1"));
        assert_eq!(s.password.as_deref(), Some("goa:account_1"));
        assert_eq!(s.music_path.as_deref(), Some("/Music"));
        assert_eq!(goa::source_account(s), Some("account_1"));
    }

    #[test]
    fn used_folders_are_those_of_the_same_server_and_user() {
        let sources = vec![
            webdav(1, "https://cloud.example.com", "goa:account_1", "/Music"),
            webdav(2, "cloud.example.com/", "alice", "Audiobooks/"),
            webdav(3, "https://Cloud.Example.com", "bob", "/Bob"),
            webdav(4, "https://other.example.com", "alice", "/Elsewhere"),
            webdav(
                5,
                "https://cloud.example.com",
                "goa:account_2",
                "/Other account",
            ),
            Source {
                kind: "smb".into(),
                ..webdav(6, "https://cloud.example.com", "alice", "/Share")
            },
            webdav(7, "https://cloud.example.com", "alice", ""),
            // The e-mail login of the same user, typed by hand.
            webdav(8, "https://cloud.example.com", "alice@example.com", "/Mail"),
        ];
        let used = used_webdav_folders(
            &sources,
            "https://cloud.example.com",
            "alice",
            Some("account_1"),
            plain_uid,
        );
        let want: HashSet<String> = ["/Music", "/Audiobooks", "", "/Mail"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(used, want);

        // A typed login without a GOA account: only its own user's sources.
        let used = used_webdav_folders(&sources, "cloud.example.com", "bob", None, plain_uid);
        assert_eq!(used, HashSet::from(["/Bob".to_string()]));
        // Another account of the same user counts once its user id is known.
        let used = used_webdav_folders(
            &sources,
            "cloud.example.com",
            "carol",
            Some("account_3"),
            |s| match goa::source_account(s) {
                Some("account_2") => Some("carol".into()),
                _ => plain_uid(s),
            },
        );
        assert_eq!(used, HashSet::from(["/Other account".to_string()]));
        // An empty user id never matches a source whose id can't be read.
        assert!(used_webdav_folders(&sources, "cloud.example.com", "", None, |_| None).is_empty());
    }

    #[test]
    fn a_server_with_a_source_is_recognized_in_any_spelling() {
        let sources = vec![
            webdav(1, "https://cloud.example.com/", "alice", "/Music"),
            Source {
                kind: "smb".into(),
                ..webdav(2, "https://smb.example.com", "alice", "/Share")
            },
        ];
        assert!(has_webdav_source_on(&sources, "Cloud.Example.com"));
        assert!(!has_webdav_source_on(&sources, "https://smb.example.com"));
        assert!(!has_webdav_source_on(&sources, "https://new.example.com"));
        assert!(!has_webdav_source_on(&[], "https://cloud.example.com"));
    }

    #[test]
    fn suggested_accounts_are_remembered_once() {
        let lib = Library::open_in_memory().unwrap();
        assert!(goa_suggested(&lib).is_empty());
        mark_goa_suggested(&lib, "account_2").unwrap();
        mark_goa_suggested(&lib, "account_1").unwrap();
        mark_goa_suggested(&lib, "account_2").unwrap();
        assert_eq!(
            lib.get_setting(GOA_SUGGESTED_KEY).unwrap().as_deref(),
            Some("account_1\naccount_2")
        );
        assert_eq!(
            goa_suggested(&lib),
            HashSet::from(["account_1".to_string(), "account_2".to_string()])
        );
    }

    #[test]
    fn the_suggestion_is_the_first_unused_usable_account() {
        let accounts = vec![
            account("needs-sign-in", "alice", AccountState::AttentionNeeded),
            account("untrusted", "alice", AccountState::UntrustedCertificate),
            account("seen", "alice", AccountState::Usable),
            account("coupled", "carol", AccountState::Usable),
            account("by-hand", "alice", AccountState::Usable),
            // Signed in with the e-mail address of a user set up by hand.
            account("by-mail", "erin@example.com", AccountState::Usable),
            account("fresh", "dave", AccountState::Usable),
        ];
        let sources = vec![
            webdav(1, "https://cloud.example.com", "goa:coupled", "/Music"),
            webdav(2, "https://cloud.example.com", "alice", "/Music"),
            webdav(3, "https://cloud.example.com", "erin", "/Music"),
        ];
        let account_uid = |a: &GoaAccount| match a.identity.as_str() {
            "erin@example.com" => Some("erin".to_string()),
            _ => None, // not resolvable: the login name stands in
        };
        let suggested = HashSet::from(["seen".to_string()]);
        let pick = goa_suggestion(&accounts, &sources, &suggested, account_uid, plain_uid);
        assert_eq!(pick.map(|a| a.id), Some("fresh".to_string()));
        assert_eq!(
            goa_suggestion(&accounts[..6], &sources, &suggested, account_uid, plain_uid),
            None
        );
        // Without a source on its server an account needs no user id at all.
        let lonely = [account("fresh", "dave", AccountState::Usable)];
        let pick = goa_suggestion(&lonely, &[], &HashSet::new(), |_| unreachable!(), plain_uid);
        assert_eq!(pick.map(|a| a.id), Some("fresh".to_string()));
    }

    #[test]
    fn files_plus_nextcloud_offers_every_unused_usable_account() {
        let accounts = vec![
            account("needs-sign-in", "alice", AccountState::AttentionNeeded),
            account("coupled", "carol", AccountState::Usable),
            account("by-hand", "alice", AccountState::Usable),
            account("by-mail", "erin@example.com", AccountState::Usable),
            account("fresh", "dave", AccountState::Usable),
            account("also-fresh", "frank", AccountState::Usable),
        ];
        let sources = vec![
            webdav(1, "https://cloud.example.com", "goa:coupled", "/Music"),
            webdav(2, "https://cloud.example.com", "alice", "/Music"),
            webdav(3, "https://cloud.example.com", "erin", "/Music"),
        ];
        let account_uid = |a: &GoaAccount| match a.identity.as_str() {
            "erin@example.com" => Some("erin".to_string()),
            _ => None,
        };
        let ids =
            |accounts: Vec<GoaAccount>| accounts.into_iter().map(|a| a.id).collect::<Vec<_>>();
        // Several unused accounts: all of them, in order; asked-about ones too
        // (the question behind + is the user's own).
        assert_eq!(
            ids(unused_goa_accounts(
                &accounts,
                &sources,
                account_uid,
                plain_uid
            )),
            ["fresh", "also-fresh"]
        );
        // Every account in use, or none at all: nothing to offer.
        assert!(unused_goa_accounts(&accounts[..4], &sources, account_uid, plain_uid).is_empty());
        assert!(unused_goa_accounts(&[], &sources, account_uid, plain_uid).is_empty());
        // Without sources an account needs no user id.
        assert_eq!(
            ids(unused_goa_accounts(
                &accounts[4..5],
                &[],
                |_| unreachable!(),
                plain_uid
            )),
            ["fresh"]
        );
    }

    #[test]
    fn the_first_run_question_waits_until_it_was_asked() {
        let lib = Library::open_in_memory().unwrap();
        // Not a first run: nothing pending.
        assert!(!first_run_question_pending(&lib));
        // The setup assistant finished: due, also after a restart.
        set_first_run_question(&lib, true).unwrap();
        assert!(first_run_question_pending(&lib));
        // Asked (or nothing to ask about): done for good.
        set_first_run_question(&lib, false).unwrap();
        assert!(!first_run_question_pending(&lib));
    }

    #[test]
    fn a_suggestion_is_made_once_per_account() {
        let lib = Library::open_in_memory().unwrap();
        let accounts = vec![
            account("account_1", "alice", AccountState::Usable),
            account("account_2", "bob", AccountState::Usable),
        ];
        let offer = || goa_offer(&lib, &accounts, |_| None, plain_uid).map(|a| a.id);
        // Not asked yet (e.g. the window was busy): offered again.
        assert_eq!(offer().as_deref(), Some("account_1"));
        assert_eq!(offer().as_deref(), Some("account_1"));
        // Asked counts as suggested, whatever the answer was.
        mark_goa_suggested(&lib, "account_1").unwrap();
        assert_eq!(offer().as_deref(), Some("account_2"));
        mark_goa_suggested(&lib, "account_2").unwrap();
        assert_eq!(offer(), None);
    }

    #[test]
    fn source_user_ids_come_from_the_server() {
        use std::io::{Read, Write};
        // A login stored in plain text (no keyring) whose principal is `alice`.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            // The first login is rejected, the second one is alice.
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let _ = sock.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            drop(sock);
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let _ = sock.read(&mut buf);
            let body = "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:propstat><d:prop>\
                <d:current-user-principal><d:href>/remote.php/dav/principals/users/alice/</d:href>\
                </d:current-user-principal></d:prop></d:propstat></d:response></d:multistatus>";
            let _ = sock.write_all(
                format!(
                    "HTTP/1.1 207 Multi-Status\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        });
        let rejected = Source {
            password: Some("wrong".into()),
            ..webdav(1, &base, "bob@example.com", "/Music")
        };
        assert_eq!(webdav_source_uid(&rejected), None);
        let src = Source {
            password: Some("app-pass".into()),
            ..webdav(1, &base, "alice@example.com", "/Music")
        };
        assert_eq!(webdav_source_uid(&src).as_deref(), Some("alice"));
        // A source without a server address has none.
        let broken = Source {
            base_url: None,
            ..src
        };
        assert_eq!(webdav_source_uid(&broken), None);
    }
}
