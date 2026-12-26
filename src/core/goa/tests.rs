//! Tests of the GOA client: the pure parsing of `GetManagedObjects`, and the
//! D-Bus exchange against a fake GOA served on a private peer-to-peer
//! connection or on a private bus daemon whose session bus only a child
//! process uses (never the user's session bus, never real credentials).

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use zbus::blocking::connection::Builder;
use zbus::names::OwnedInterfaceName;
use zbus::zvariant::{OwnedObjectPath, Value};

use super::*;

// ---------------------------------------------------------------------------
// Pure parts
// ---------------------------------------------------------------------------

#[test]
fn base_url_drops_the_webdav_endpoint() {
    let cases = [
        (
            "https://cloud.example.com/remote.php/webdav",
            "https://cloud.example.com",
        ),
        (
            "https://cloud.example.com/remote.php/webdav/",
            "https://cloud.example.com",
        ),
        (
            "https://example.com/nextcloud/remote.php/webdav",
            "https://example.com/nextcloud",
        ),
        (
            "https://cloud.example.com/remote.php/dav",
            "https://cloud.example.com",
        ),
        (
            "davs://cloud.example.com/remote.php/webdav",
            "https://cloud.example.com",
        ),
        (
            "davs://alice@cloud.example.com/remote.php/webdav",
            "https://cloud.example.com",
        ),
        (
            "davs://alice%40example.com@cloud.example.com/nextcloud/remote.php/webdav",
            "https://cloud.example.com/nextcloud",
        ),
        (
            "dav://alice@192.0.2.7:8080/remote.php/webdav",
            "http://192.0.2.7:8080",
        ),
        (
            "dav://192.0.2.7:8080/remote.php/webdav",
            "http://192.0.2.7:8080",
        ),
        ("http://192.0.2.7/remote.php/webdav", "http://192.0.2.7"),
        (" HTTPS://cloud.example.com ", "https://cloud.example.com"),
    ];
    for (uri, want) in cases {
        assert_eq!(base_url_from_files_uri(uri).as_deref(), Some(want), "{uri}");
    }
    for bad in [
        "",
        "cloud.example.com",
        "ftp://cloud.example.com",
        "https://",
        "https:///x",
        "davs://alice@/remote.php/webdav",
    ] {
        assert_eq!(base_url_from_files_uri(bad), None, "{bad}");
    }
}

#[test]
fn source_references_carry_the_account_id() {
    assert_eq!(source_ref("account_1_0"), "goa:account_1_0");
    assert_eq!(account_of_ref("goa:account_1_0"), Some("account_1_0"));
    assert_eq!(account_of_ref("goa:"), None);
    assert_eq!(account_of_ref("secret-tool:3"), None);
    assert_eq!(account_of_ref("plain password"), None);

    let mut s = Source {
        id: 1,
        kind: "webdav".into(),
        name: "cloud".into(),
        position: 0,
        path: None,
        base_url: Some("https://cloud.example.com".into()),
        username: Some("goa:account_1_0".into()),
        password: Some("goa:account_1_0".into()),
        music_path: Some("/Music".into()),
    };
    assert_eq!(source_account(&s), Some("account_1_0"));
    s.password = Some("secret-tool:1".into());
    assert_eq!(source_account(&s), None);
    s.password = None;
    assert_eq!(source_account(&s), None);
}

fn value(v: impl Into<Value<'static>>) -> OwnedValue {
    OwnedValue::try_from(v.into()).unwrap()
}

/// A GOA object as `GetManagedObjects` reports it.
#[derive(Clone)]
struct Obj {
    path: String,
    account: Vec<(&'static str, OwnedValue)>,
    files: Option<Vec<(&'static str, OwnedValue)>>,
}

fn nextcloud(id: &str, identity: &str, host: &str) -> Obj {
    Obj {
        path: format!("{MANAGER_PATH}/Accounts/{id}"),
        account: vec![
            ("Id", value(id.to_string())),
            ("ProviderType", value("owncloud")),
            ("ProviderName", value("Nextcloud")),
            ("Identity", value(identity.to_string())),
            ("PresentationIdentity", value(format!("{identity}@{host}"))),
            ("FilesDisabled", value(false)),
            ("AttentionNeeded", value(false)),
        ],
        files: Some(vec![
            // What GOA really hands out: GVfs's scheme, the login in it
            (
                "Uri",
                value(format!(
                    "davs://{}@{host}/remote.php/webdav",
                    identity.replace('@', "%40")
                )),
            ),
            ("AcceptSslErrors", value(false)),
        ]),
    }
}

fn set(props: &mut Vec<(&'static str, OwnedValue)>, key: &'static str, v: OwnedValue) {
    props.retain(|(k, _)| *k != key);
    props.push((key, v));
}

fn objects(objs: &[Obj]) -> ManagedObjects {
    let mut out = ManagedObjects::new();
    for o in objs {
        let mut ifaces = HashMap::new();
        let props = |p: &Vec<(&'static str, OwnedValue)>| -> HashMap<String, OwnedValue> {
            p.iter()
                .map(|(k, v)| (k.to_string(), v.try_clone().unwrap()))
                .collect()
        };
        ifaces.insert(
            OwnedInterfaceName::try_from(ACCOUNT_IFACE).unwrap(),
            props(&o.account),
        );
        if let Some(f) = &o.files {
            ifaces.insert(OwnedInterfaceName::try_from(FILES_IFACE).unwrap(), props(f));
        }
        out.insert(OwnedObjectPath::try_from(o.path.clone()).unwrap(), ifaces);
    }
    out
}

#[test]
fn only_nextcloud_accounts_with_files_on_are_offered() {
    let usable = nextcloud("account_1", "alice", "cloud.example.com");

    let mut files_off = nextcloud("account_2", "bob", "cloud.example.com");
    set(&mut files_off.account, "FilesDisabled", value(true));

    let mut no_files_iface = nextcloud("account_3", "carol", "cloud.example.com");
    no_files_iface.files = None;

    let mut google = nextcloud("account_4", "dave", "cloud.example.com");
    set(&mut google.account, "ProviderType", value("google"));

    let mut bad_uri = nextcloud("account_5", "erin", "cloud.example.com");
    set(bad_uri.files.as_mut().unwrap(), "Uri", value("not a url"));

    let mut no_uri = nextcloud("account_6", "frank", "cloud.example.com");
    no_uri.files.as_mut().unwrap().retain(|(k, _)| *k != "Uri");

    let accounts = accounts_from_objects(&objects(&[
        usable,
        files_off,
        no_files_iface,
        google,
        bad_uri,
        no_uri,
    ]));
    assert_eq!(
        accounts,
        vec![GoaAccount {
            id: "account_1".into(),
            identity: "alice".into(),
            presentation_identity: "alice@cloud.example.com".into(),
            base_url: "https://cloud.example.com".into(),
            state: AccountState::Usable,
        }]
    );
    assert!(accounts[0].is_usable());
}

#[test]
fn accounts_needing_attention_are_listed_but_marked() {
    let mut attention = nextcloud("account_1", "alice", "a.example.com");
    set(&mut attention.account, "AttentionNeeded", value(true));
    // Attention wins over the certificate: signing in again comes first.
    set(
        attention.files.as_mut().unwrap(),
        "AcceptSslErrors",
        value(true),
    );

    let mut untrusted = nextcloud("account_2", "bob", "b.example.com");
    set(
        untrusted.files.as_mut().unwrap(),
        "AcceptSslErrors",
        value(true),
    );

    let accounts = accounts_from_objects(&objects(&[untrusted, attention]));
    let states: Vec<_> = accounts.iter().map(|a| (a.id.as_str(), a.state)).collect();
    assert_eq!(
        states,
        vec![
            ("account_1", AccountState::AttentionNeeded),
            ("account_2", AccountState::UntrustedCertificate),
        ]
    );
    assert!(accounts.iter().all(|a| !a.is_usable()));
}

#[test]
fn missing_names_fall_back_and_the_list_is_sorted() {
    // No Id property → the last path segment; no presentation → the identity.
    let mut bare = nextcloud("account_9", "Zoe", "z.example.com");
    bare.account
        .retain(|(k, _)| !matches!(*k, "Id" | "PresentationIdentity" | "FilesDisabled"));
    let mut empty_id = nextcloud("account_8", "yann", "y.example.com");
    set(&mut empty_id.account, "Id", value(""));
    let alice = nextcloud("account_1", "alice", "cloud.example.com");
    let alice_again = nextcloud("account_0", "alice", "cloud.example.com");

    let accounts = accounts_from_objects(&objects(&[bare, empty_id, alice, alice_again]));
    let ids: Vec<_> = accounts
        .iter()
        .map(|a| (a.id.as_str(), a.presentation_identity.as_str()))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("account_0", "alice@cloud.example.com"),
            ("account_1", "alice@cloud.example.com"),
            ("account_8", "yann@y.example.com"),
            ("account_9", "Zoe"),
        ]
    );
}

#[test]
fn objects_without_an_account_interface_are_ignored() {
    let mut out = ManagedObjects::new();
    let mut ifaces = HashMap::new();
    ifaces.insert(
        OwnedInterfaceName::try_from("org.gnome.OnlineAccounts.Manager").unwrap(),
        HashMap::new(),
    );
    out.insert(
        OwnedObjectPath::try_from(format!("{MANAGER_PATH}/Manager")).unwrap(),
        ifaces,
    );
    assert!(accounts_from_objects(&out).is_empty());
}

#[test]
fn errors_read_as_what_to_do() {
    let cases = [
        (GoaError::Unavailable("x".into()), "not available: x"),
        (GoaError::AccountRemoved, "account removed"),
        (GoaError::FilesDisabled, "Files switched off"),
        (GoaError::AttentionNeeded, "sign in again"),
        (GoaError::UntrustedCertificate, "certificate"),
        (GoaError::Password("locked".into()), "password: locked"),
    ];
    for (e, needle) in cases {
        assert!(e.to_string().contains(needle), "{e}");
    }
}

#[test]
fn logins_never_print_their_password() {
    let login = GoaLogin {
        user: "alice".into(),
        password: "app-pass".into(),
        base_url: "https://cloud.example.com".into(),
    };
    let text = format!("{login:?}");
    assert!(
        text.contains("alice") && !text.contains("app-pass"),
        "{text}"
    );
    let link = GoaLink::with_fetcher("account_1", Arc::new(move |_| Ok(login.clone())));
    link.login().unwrap();
    let text = format!("{link:?}");
    assert!(
        text.contains("account_1") && !text.contains("app-pass"),
        "{text}"
    );
}

#[test]
fn accounts_or_none_hides_a_missing_service() {
    assert!(accounts_or_none(Err(GoaError::Unavailable("no bus".into()))).is_empty());
    let one = accounts_from_objects(&objects(&[nextcloud("a", "alice", "cloud.example.com")]));
    assert_eq!(accounts_or_none(Ok(one.clone())), one);
}

// ---------------------------------------------------------------------------
// GoaLink
// ---------------------------------------------------------------------------

fn login(password: &str) -> GoaLogin {
    GoaLogin {
        user: "alice".into(),
        password: password.into(),
        base_url: "https://cloud.example.com".into(),
    }
}

/// A link whose fake GOA hands out `answers` in turn (the last one repeats)
/// and counts the fetches.
fn scripted(answers: Vec<Result<GoaLogin, GoaError>>) -> (GoaLink, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let link = GoaLink::with_fetcher(
        "account_1",
        Arc::new(move |id| {
            assert_eq!(id, "account_1");
            let n = counter.fetch_add(1, Ordering::SeqCst);
            answers[n.min(answers.len() - 1)].clone()
        }),
    );
    (link, calls)
}

#[test]
fn a_link_fetches_once_and_shares_the_login_with_its_clones() {
    let (link, calls) = scripted(vec![Ok(login("one")), Ok(login("two"))]);
    assert_eq!(link.account_id(), "account_1");
    let clone = link.clone();
    assert_eq!(link.login().unwrap().password, "one");
    assert_eq!(clone.login().unwrap().password, "one");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_failed_fetch_sticks_without_asking_again() {
    let (link, calls) = scripted(vec![Err(GoaError::AccountRemoved), Ok(login("late"))]);
    for _ in 0..5 {
        assert_eq!(link.login(), Err(GoaError::AccountRemoved));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_rejected_login_is_fetched_again_exactly_once() {
    let (link, calls) = scripted(vec![Ok(login("old")), Ok(login("new"))]);
    let used = link.login().unwrap();
    assert_eq!(link.refresh_after_rejection(&used), Ok(Some(login("new"))));
    // A clone that was rejected with the old login takes the renewed one
    // without another fetch …
    assert_eq!(
        link.clone().refresh_after_rejection(&used),
        Ok(Some(login("new")))
    );
    // … and once the new one is rejected too, there is nothing left to try.
    assert_eq!(link.refresh_after_rejection(&login("new")), Ok(None));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(link.login(), Ok(login("new")));
}

#[test]
fn an_unchanged_or_failed_refetch_ends_the_attempts() {
    let (link, _) = scripted(vec![Ok(login("same"))]);
    let used = link.login().unwrap();
    assert_eq!(link.refresh_after_rejection(&used), Ok(None));

    let (link, _) = scripted(vec![Ok(login("old")), Err(GoaError::FilesDisabled)]);
    let used = link.login().unwrap();
    assert_eq!(
        link.refresh_after_rejection(&used),
        Err(GoaError::FilesDisabled)
    );
    // The failure sticks for the other clones as well.
    assert_eq!(
        link.refresh_after_rejection(&used),
        Err(GoaError::FilesDisabled)
    );
    assert_eq!(link.login(), Err(GoaError::FilesDisabled));
}

#[test]
fn a_failure_is_noted_once_until_it_changes() {
    let id = "account_log_test";
    assert!(!note_state(id, None), "nothing to report yet");
    assert!(note_state(id, Some(&GoaError::AccountRemoved)));
    assert!(!note_state(id, Some(&GoaError::AccountRemoved)));
    assert!(note_state(id, Some(&GoaError::FilesDisabled)));
    assert!(note_state(id, None), "back to normal");
    assert!(note_state(id, Some(&GoaError::FilesDisabled)));
    assert!(!note_state("account_log_other", None));
}

#[test]
fn a_renewed_link_asks_again() {
    let (link, calls) = scripted(vec![Err(GoaError::FilesDisabled), Ok(login("back"))]);
    assert_eq!(link.login(), Err(GoaError::FilesDisabled));
    let renewed = link.renewed();
    assert_eq!(renewed.account_id(), "account_1");
    assert_eq!(renewed.login(), Ok(login("back")));
    // The old link keeps its answer.
    assert_eq!(link.login(), Err(GoaError::FilesDisabled));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn a_refresh_before_any_login_has_nothing_to_compare() {
    // Only reachable through a clone race; the link stays consistent anyway.
    let (link, calls) = scripted(vec![Ok(login("x"))]);
    link.lock().refetched = true;
    assert_eq!(link.refresh_after_rejection(&login("x")), Ok(None));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// Fake GOA on a private peer-to-peer connection
// ---------------------------------------------------------------------------

struct FakeAccount {
    id: String,
    provider: String,
    identity: String,
    files_disabled: bool,
    attention: bool,
}

#[zbus::interface(name = "org.gnome.OnlineAccounts.Account")]
impl FakeAccount {
    #[zbus(property, name = "Id")]
    fn id(&self) -> String {
        self.id.clone()
    }
    #[zbus(property, name = "ProviderType")]
    fn provider_type(&self) -> String {
        self.provider.clone()
    }
    #[zbus(property, name = "ProviderName")]
    fn provider_name(&self) -> String {
        "Nextcloud".into()
    }
    #[zbus(property, name = "Identity")]
    fn identity(&self) -> String {
        self.identity.clone()
    }
    #[zbus(property, name = "PresentationIdentity")]
    fn presentation_identity(&self) -> String {
        format!("{}@cloud.example.com", self.identity)
    }
    #[zbus(property, name = "FilesDisabled")]
    fn files_disabled(&self) -> bool {
        self.files_disabled
    }
    #[zbus(property, name = "AttentionNeeded")]
    fn attention_needed(&self) -> bool {
        self.attention
    }
}

struct FakeFiles {
    uri: String,
    accept_ssl_errors: bool,
}

#[zbus::interface(name = "org.gnome.OnlineAccounts.Files")]
impl FakeFiles {
    #[zbus(property, name = "Uri")]
    fn uri(&self) -> String {
        self.uri.clone()
    }
    #[zbus(property, name = "AcceptSslErrors")]
    fn accept_ssl_errors(&self) -> bool {
        self.accept_ssl_errors
    }
}

struct FakePassword {
    password: Option<String>,
    calls: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.gnome.OnlineAccounts.PasswordBased")]
impl FakePassword {
    fn get_password(&self, id: &str) -> zbus::fdo::Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if id != "password" {
            return Err(zbus::fdo::Error::InvalidArgs(format!("unknown id {id}")));
        }
        self.password
            .clone()
            .ok_or_else(|| zbus::fdo::Error::Failed("keyring locked".into()))
    }
}

/// A broken `PasswordBased`: answers with a number instead of the password.
struct FakeOddPassword;

#[zbus::interface(name = "org.gnome.OnlineAccounts.PasswordBased")]
impl FakeOddPassword {
    fn get_password(&self, _id: &str) -> u32 {
        7
    }
}

/// One account of the fake GOA.
struct Fake {
    id: &'static str,
    provider: &'static str,
    files: bool,
    files_disabled: bool,
    attention: bool,
    accept_ssl_errors: bool,
    password: Option<&'static str>,
    /// `GetPassword` answers with the wrong type.
    odd_reply: bool,
}

impl Fake {
    fn nextcloud(id: &'static str) -> Self {
        Self {
            id,
            provider: "owncloud",
            files: true,
            files_disabled: false,
            attention: false,
            accept_ssl_errors: false,
            password: Some("app-pass-of-alice"),
            odd_reply: false,
        }
    }
}

/// Adds GOA's object manager at `manager_path` and `accounts` below it to `b`;
/// `GetPassword` calls are counted in `calls`.
fn with_fake_accounts<'a>(
    mut b: Builder<'a>,
    manager_path: &'static str,
    accounts: Vec<Fake>,
    calls: &Arc<AtomicUsize>,
) -> Builder<'a> {
    b = b.serve_at(manager_path, zbus::fdo::ObjectManager).unwrap();
    for a in accounts {
        let path =
            zbus::zvariant::ObjectPath::try_from(format!("{MANAGER_PATH}/Accounts/{}", a.id))
                .unwrap();
        b = b
            .serve_at(
                path.clone(),
                FakeAccount {
                    id: a.id.into(),
                    provider: a.provider.into(),
                    identity: "alice".into(),
                    files_disabled: a.files_disabled,
                    attention: a.attention,
                },
            )
            .unwrap();
        b = if a.odd_reply {
            b.serve_at(path.clone(), FakeOddPassword).unwrap()
        } else {
            b.serve_at(
                path.clone(),
                FakePassword {
                    password: a.password.map(str::to_string),
                    calls: calls.clone(),
                },
            )
            .unwrap()
        };
        if a.files {
            b = b
                .serve_at(
                    path.clone(),
                    FakeFiles {
                        uri: "https://cloud.example.com/remote.php/webdav/".into(),
                        accept_ssl_errors: a.accept_ssl_errors,
                    },
                )
                .unwrap();
        }
    }
    b
}

/// Serves the object manager (when `manager`) and `accounts` on one end of a
/// socket pair; returns the client end, the server connection (keep it alive)
/// and the counter of `GetPassword` calls. (`unix_stream` is deprecated only in
/// favour of an `async-io` type this crate does not depend on.)
#[allow(deprecated)]
fn serve(
    accounts: Vec<Fake>,
    manager: bool,
) -> (
    impl FnOnce() -> zbus::Result<Connection> + Send + 'static,
    std::thread::JoinHandle<Connection>,
    Arc<AtomicUsize>,
) {
    let (server_end, client_end) = UnixStream::pair().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server = std::thread::spawn(move || {
        let b = Builder::unix_stream(server_end)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p();
        // Without GOA's object manager, something else answers on the peer
        // (as the bus daemon would for a missing service), so the call fails
        // at once instead of timing out.
        let manager_path = if manager {
            MANAGER_PATH
        } else {
            "/org/example/Other"
        };
        with_fake_accounts(b, manager_path, accounts, &counter)
            .build()
            .unwrap()
    });
    let connect = move || {
        Builder::unix_stream(client_end)
            .p2p()
            .method_timeout(TIMEOUT)
            .build()
    };
    (connect, server, calls)
}

/// A client connection to a fake GOA (built on this thread).
fn fake_goa(accounts: Vec<Fake>) -> (Connection, Connection, Arc<AtomicUsize>) {
    let (connect, server, calls) = serve(accounts, true);
    let client = connect().unwrap();
    (client, server.join().unwrap(), calls)
}

#[test]
fn discovery_reads_the_fake_service() {
    let mut files_off = Fake::nextcloud("account_2");
    files_off.files = false;
    let mut google = Fake::nextcloud("account_3");
    google.provider = "google";
    let (client, _server, calls) = fake_goa(vec![Fake::nextcloud("account_1"), files_off, google]);
    let accounts = accounts_on(&client).unwrap();
    assert_eq!(
        accounts,
        vec![GoaAccount {
            id: "account_1".into(),
            identity: "alice".into(),
            presentation_identity: "alice@cloud.example.com".into(),
            base_url: "https://cloud.example.com".into(),
            state: AccountState::Usable,
        }]
    );
    // Discovery never asks for a password.
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn the_login_comes_from_get_password() {
    let (client, _server, calls) = fake_goa(vec![Fake::nextcloud("account_1")]);
    let login = login_on(&client, "account_1").unwrap();
    assert_eq!(login.user, "alice");
    assert_eq!(login.password, "app-pass-of-alice");
    assert_eq!(login.base_url, "https://cloud.example.com");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn unusable_accounts_hand_out_no_login() {
    let mut files_disabled = Fake::nextcloud("off");
    files_disabled.files_disabled = true;
    let mut attention = Fake::nextcloud("attention");
    attention.attention = true;
    let mut untrusted = Fake::nextcloud("untrusted");
    untrusted.accept_ssl_errors = true;
    let mut locked = Fake::nextcloud("locked");
    locked.password = None;
    let mut empty = Fake::nextcloud("empty");
    empty.password = Some("");
    let mut odd = Fake::nextcloud("odd");
    odd.odd_reply = true;
    let (client, _server, calls) = fake_goa(vec![
        files_disabled,
        attention,
        untrusted,
        locked,
        empty,
        odd,
    ]);

    assert_eq!(login_on(&client, "gone"), Err(GoaError::AccountRemoved));
    assert_eq!(login_on(&client, "off"), Err(GoaError::FilesDisabled));
    assert_eq!(
        login_on(&client, "attention"),
        Err(GoaError::AttentionNeeded)
    );
    assert_eq!(
        login_on(&client, "untrusted"),
        Err(GoaError::UntrustedCertificate)
    );
    // Only the two usable accounts were asked for their password.
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        matches!(login_on(&client, "locked"), Err(GoaError::Password(e)) if e.contains("keyring locked"))
    );
    assert!(matches!(
        login_on(&client, "empty"),
        Err(GoaError::Password(_))
    ));
    assert!(matches!(
        login_on(&client, "odd"),
        Err(GoaError::Password(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn a_missing_service_means_no_accounts() {
    let (connect, server, _) = serve(Vec::new(), false);
    let client = connect().unwrap();
    let _server = server.join().unwrap();
    assert!(matches!(
        accounts_on(&client),
        Err(GoaError::Unavailable(_))
    ));
    assert!(matches!(
        login_on(&client, "account_1"),
        Err(GoaError::Unavailable(_))
    ));
}

#[test]
fn bounded_runs_the_exchange_on_a_helper_thread() {
    let (connect, server, _) = serve(vec![Fake::nextcloud("account_1")], true);
    let accounts = bounded(TIMEOUT, connect, accounts_on).unwrap();
    let _server = server.join().unwrap();
    assert_eq!(accounts.len(), 1);

    let (connect, server, calls) = serve(vec![Fake::nextcloud("account_1")], true);
    let login = bounded(TIMEOUT, connect, |c| login_on(c, "account_1")).unwrap();
    let _server = server.join().unwrap();
    assert_eq!(login.password, "app-pass-of-alice");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn bounded_gives_up_on_a_bus_that_does_not_answer_or_connect() {
    let slow = bounded(
        Duration::from_millis(50),
        || {
            std::thread::sleep(Duration::from_millis(500));
            Err(zbus::Error::Unsupported)
        },
        |_| Ok(()),
    );
    assert!(matches!(slow, Err(GoaError::Unavailable(e)) if e.contains("in time")));

    let refused: Result<(), _> = bounded(
        TIMEOUT,
        || Builder::address("unix:path=/nonexistent/emilia-test-bus")?.build(),
        |_| Ok(()),
    );
    assert!(matches!(refused, Err(GoaError::Unavailable(_))));
}

// ---------------------------------------------------------------------------
// The session-bus entry points, on a private bus in a child process
// ---------------------------------------------------------------------------

/// Set only in the child process of [`the_session_bus_entry_points_ask_the_session_bus`]:
/// the address of the private bus its session bus points at.
const PRIVATE_BUS_ENV: &str = "EMILIA_TEST_PRIVATE_SESSION_BUS";
/// What the child is to find there: `accounts` (the fake GOA runs) or `none`.
const EXPECT_ENV: &str = "EMILIA_TEST_PRIVATE_SESSION_BUS_EXPECT";

/// A `dbus-daemon` of its own on an abstract socket, stopped when dropped. Its
/// configuration has no service directories, so nothing — no real GOA — can
/// be activated on it.
struct PrivateBus {
    daemon: std::process::Child,
    dir: PathBuf,
    address: String,
}

impl PrivateBus {
    /// `None` where no `dbus-daemon` can be started.
    fn start() -> Option<Self> {
        let unique = format!(
            "emilia-goa-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        );
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).ok()?;
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:abstract={unique}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#
            ),
        )
        .ok()?;
        let daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--nopidfile", "--print-address=1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(daemon) = daemon else {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        };
        let mut bus = Self {
            daemon,
            dir,
            address: String::new(),
        };
        let mut line = String::new();
        BufReader::new(bus.daemon.stdout.take()?)
            .read_line(&mut line)
            .ok()?;
        bus.address = line.trim().to_string();
        (!bus.address.is_empty()).then_some(bus)
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs [`session_bus_child`] in a child process whose session bus is the
/// private bus at `address`.
fn run_child(address: &str, expect: &str) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "core::goa::tests::session_bus_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env(PRIVATE_BUS_ENV, address)
        .env(EXPECT_ENV, expect)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_session_bus_entry_points_ask_the_session_bus() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("no dbus-daemon here: the session bus entry points stay untested");
        return;
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let goa = with_fake_accounts(
        Builder::address(bus.address.as_str())
            .unwrap()
            .name(BUS_NAME)
            .unwrap(),
        MANAGER_PATH,
        vec![Fake::nextcloud("account_1")],
        &calls,
    )
    .build()
    .unwrap();
    run_child(&bus.address, "accounts");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // GOA gone from the bus: no accounts, no login.
    drop(goa);
    run_child(&bus.address, "none");
}

/// The child half of [`the_session_bus_entry_points_ask_the_session_bus`]. Does
/// nothing unless its session bus is the private bus the parent started, so
/// running ignored tests by hand never reaches the user's session bus.
#[test]
#[ignore = "runs only as the child of the_session_bus_entry_points_ask_the_session_bus"]
fn session_bus_child() {
    let Ok(address) = std::env::var(PRIVATE_BUS_ENV) else {
        return;
    };
    if std::env::var("DBUS_SESSION_BUS_ADDRESS").ok() != Some(address) {
        return;
    }
    if std::env::var(EXPECT_ENV).as_deref() == Ok("accounts") {
        let accounts = nextcloud_accounts();
        let ids: Vec<&str> = accounts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["account_1"]);
        assert_eq!(
            fetch_login("account_1").map(|l| l.password).as_deref(),
            Ok("app-pass-of-alice")
        );
        assert_eq!(fetch_login("gone"), Err(GoaError::AccountRemoved));
    } else {
        assert!(nextcloud_accounts().is_empty());
        assert!(matches!(
            fetch_login("account_1"),
            Err(GoaError::Unavailable(_))
        ));
    }
}
