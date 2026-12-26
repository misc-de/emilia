//! GNOME Online Accounts (GOA): the Nextcloud accounts set up in Settings ›
//! Online Accounts, read over the session bus with the blocking `zbus` API.
//!
//! A source coupled to such an account keeps only the account id (a `goa:<id>`
//! reference in its username/password fields) and the server URL. The login is
//! asked from GOA whenever the source connects ([`GoaLink`]), so removing or
//! re-signing the account in Settings is followed without Emilia ever keeping a
//! copy of the password. Where GOA is missing (another desktop, a phone without
//! GNOME, a Flatpak without the bus permission) every call fails quietly and
//! there simply are no accounts.
//!
//! Everything here blocks on D-Bus round trips and belongs on worker threads.

use std::collections::HashMap;
use std::fmt;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use zbus::blocking::Connection;
use zbus::fdo::ManagedObjects;
use zbus::zvariant::OwnedValue;

use crate::model::Source;

/// Well-known bus name of the GOA daemon (D-Bus activatable where installed).
pub const BUS_NAME: &str = "org.gnome.OnlineAccounts";
/// Object path of GOA's object manager; accounts live below it.
pub const MANAGER_PATH: &str = "/org/gnome/OnlineAccounts";
const OBJECT_MANAGER_IFACE: &str = "org.freedesktop.DBus.ObjectManager";
const ACCOUNT_IFACE: &str = "org.gnome.OnlineAccounts.Account";
const FILES_IFACE: &str = "org.gnome.OnlineAccounts.Files";
const PASSWORD_IFACE: &str = "org.gnome.OnlineAccounts.PasswordBased";
/// GOA's provider type of Nextcloud (it predates the rename from ownCloud).
const NEXTCLOUD_PROVIDER: &str = "owncloud";
/// Credential id `GetPassword` takes for the account's (app) password.
const PASSWORD_ID: &str = "password";
/// Upper bound for one GOA exchange, connecting to the bus included: a missing
/// or wedged service must not hold up indexing, playback or the suggestion.
pub const TIMEOUT: Duration = Duration::from_secs(3);

/// Prefix of the reference a coupled source keeps in its username/password
/// fields instead of the login: `goa:<account-id>`.
pub const REF_PREFIX: &str = "goa:";

/// Whether an account can be used right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    Usable,
    /// GOA wants the user to sign in again (expired or revoked login).
    AttentionNeeded,
    /// The account accepts the server's certificate although it is not
    /// trusted. Emilia keeps strict TLS, so it cannot connect.
    UntrustedCertificate,
}

/// A Nextcloud account from Settings › Online Accounts whose "Files" switch is
/// on. Holds no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoaAccount {
    /// GOA's account id (the last segment of its object path).
    pub id: String,
    /// The login name.
    pub identity: String,
    /// `user@host`, for display.
    pub presentation_identity: String,
    /// Server base URL without the WebDAV endpoint, e.g.
    /// `https://cloud.example.com` or `https://example.com/nextcloud`.
    pub base_url: String,
    pub state: AccountState,
}

impl GoaAccount {
    pub fn is_usable(&self) -> bool {
        self.state == AccountState::Usable
    }
}

/// The login of a coupled source, as GOA hands it out at connect time. Lives in
/// memory only; never written anywhere.
#[derive(Clone, PartialEq, Eq)]
pub struct GoaLogin {
    pub user: String,
    pub password: String,
    pub base_url: String,
}

impl fmt::Debug for GoaLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoaLogin")
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// Why GOA could not hand out a login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoaError {
    /// No GOA on this system or bus, or not reachable from the sandbox.
    Unavailable(String),
    /// The account no longer exists in Settings › Online Accounts.
    AccountRemoved,
    /// The account's "Files" switch is off.
    FilesDisabled,
    /// GOA wants the user to sign in again.
    AttentionNeeded,
    /// GOA accepts the server's untrusted certificate; Emilia does not.
    UntrustedCertificate,
    /// GOA did not hand out the password (e.g. a locked keyring).
    Password(String),
}

impl fmt::Display for GoaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(e) => write!(f, "GNOME Online Accounts is not available: {e}"),
            Self::AccountRemoved => f.write_str("account removed in Settings › Online Accounts"),
            Self::FilesDisabled => f.write_str("Files switched off in Settings › Online Accounts"),
            Self::AttentionNeeded => f.write_str("sign in again in Settings › Online Accounts"),
            Self::UntrustedCertificate => f.write_str("the server's certificate is not trusted"),
            Self::Password(e) => write!(f, "Online Accounts did not hand out the password: {e}"),
        }
    }
}

impl std::error::Error for GoaError {}

// ---------------------------------------------------------------------------
// Source references
// ---------------------------------------------------------------------------

/// The reference a source coupled to account `account_id` stores in place of
/// its username and password.
pub fn source_ref(account_id: &str) -> String {
    format!("{REF_PREFIX}{account_id}")
}

/// The account id of a stored `goa:` reference (`None` for anything else).
pub fn account_of_ref(stored: &str) -> Option<&str> {
    stored.strip_prefix(REF_PREFIX).filter(|id| !id.is_empty())
}

/// The GOA account a source is coupled to, if any.
pub fn source_account(s: &Source) -> Option<&str> {
    s.password.as_deref().and_then(account_of_ref)
}

// ---------------------------------------------------------------------------
// Parsing GetManagedObjects
// ---------------------------------------------------------------------------

/// Server base URL from GOA's `Files.Uri`, which GOA builds for GVfs:
/// `davs://<login>@host[:port][/subpath]/remote.php/webdav` (`dav://` without
/// TLS, the login URL-encoded). The scheme becomes `https://`/`http://`, the
/// login and the WebDAV endpoint are cut off; plain `https://` addresses are
/// taken the same way. `None` for anything that is not a URL.
pub fn base_url_from_files_uri(uri: &str) -> Option<String> {
    let uri = uri.trim().trim_end_matches('/');
    let (scheme, rest) = uri.split_once("://")?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "https" | "davs" => "https",
        "http" | "dav" => "http",
        _ => return None,
    };
    let rest = ["/remote.php/webdav", "/remote.php/dav"]
        .iter()
        .find_map(|endpoint| rest.strip_suffix(endpoint))
        .unwrap_or(rest)
        .trim_end_matches('/');
    // GOA's Files address carries the login, GVFS-style
    // (`davs://alice@cloud.example.com/…`); Emilia signs in itself, so only
    // host, port and sub-path are kept.
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host.is_empty() {
        return None;
    }
    Some(if path.is_empty() {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}/{path}")
    })
}

type Props = HashMap<String, OwnedValue>;

fn prop_str(props: &Props, key: &str) -> Option<String> {
    let v = props.get(key)?;
    <&str>::try_from(&**v).ok().map(str::to_string)
}

fn prop_bool(props: &Props, key: &str) -> Option<bool> {
    bool::try_from(&**props.get(key)?).ok()
}

/// One object of GOA's object manager, read as a Nextcloud account.
#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    /// Not an account, or not a Nextcloud one.
    Other,
    /// A Nextcloud account whose files cannot be used (switch off, no URL).
    FilesOff {
        id: String,
    },
    Account(GoaAccount),
}

fn parse_object(path: &str, ifaces: &HashMap<String, &Props>) -> Parsed {
    let Some(account) = ifaces.get(ACCOUNT_IFACE) else {
        return Parsed::Other;
    };
    if prop_str(account, "ProviderType").as_deref() != Some(NEXTCLOUD_PROVIDER) {
        return Parsed::Other;
    }
    let id = prop_str(account, "Id")
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path).to_string());
    // The Files interface is only attached while the switch is on; a missing
    // one or `FilesDisabled` both mean "switched off".
    let files = ifaces.get(FILES_IFACE);
    let base_url = files.and_then(|f| {
        prop_str(f, "Uri")
            .as_deref()
            .and_then(base_url_from_files_uri)
    });
    let (Some(files), Some(base_url), false) = (
        files,
        base_url,
        prop_bool(account, "FilesDisabled").unwrap_or(false),
    ) else {
        return Parsed::FilesOff { id };
    };
    let identity = prop_str(account, "Identity").unwrap_or_default();
    let presentation_identity = prop_str(account, "PresentationIdentity")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| identity.clone());
    let state = if prop_bool(account, "AttentionNeeded").unwrap_or(false) {
        AccountState::AttentionNeeded
    } else if prop_bool(files, "AcceptSslErrors").unwrap_or(false) {
        AccountState::UntrustedCertificate
    } else {
        AccountState::Usable
    };
    Parsed::Account(GoaAccount {
        id,
        identity,
        presentation_identity,
        base_url,
        state,
    })
}

/// Every object of a `GetManagedObjects` reply, parsed, with its path.
fn parse_objects(objects: &ManagedObjects) -> Vec<(String, Parsed)> {
    let mut out: Vec<(String, Parsed)> = objects
        .iter()
        .map(|(path, ifaces)| {
            let ifaces: HashMap<String, &Props> = ifaces
                .iter()
                .map(|(name, props)| (name.as_str().to_string(), props))
                .collect();
            (
                path.as_str().to_string(),
                parse_object(path.as_str(), &ifaces),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The Nextcloud accounts with files switched on, sorted for display. Accounts
/// that need a new sign-in or accept an untrusted certificate are included
/// (marked by their [`AccountState`]) so the UI can say why they can't be used.
pub fn accounts_from_objects(objects: &ManagedObjects) -> Vec<GoaAccount> {
    let mut out: Vec<GoaAccount> = parse_objects(objects)
        .into_iter()
        .filter_map(|(_, p)| match p {
            Parsed::Account(a) => Some(a),
            _ => None,
        })
        .collect();
    out.sort_by(|a, b| {
        a.presentation_identity
            .to_lowercase()
            .cmp(&b.presentation_identity.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Account `account_id` with its object path, or why it can't be used.
fn find_account(
    objects: &ManagedObjects,
    account_id: &str,
) -> Result<(String, GoaAccount), GoaError> {
    for (path, parsed) in parse_objects(objects) {
        match parsed {
            Parsed::Account(a) if a.id == account_id => {
                return match a.state {
                    AccountState::Usable => Ok((path, a)),
                    AccountState::AttentionNeeded => Err(GoaError::AttentionNeeded),
                    AccountState::UntrustedCertificate => Err(GoaError::UntrustedCertificate),
                };
            }
            Parsed::FilesOff { id } if id == account_id => return Err(GoaError::FilesDisabled),
            _ => {}
        }
    }
    Err(GoaError::AccountRemoved)
}

// ---------------------------------------------------------------------------
// D-Bus
// ---------------------------------------------------------------------------

fn unavailable(e: impl fmt::Display) -> GoaError {
    GoaError::Unavailable(e.to_string())
}

fn managed_objects(conn: &Connection) -> Result<ManagedObjects, GoaError> {
    let reply = conn
        .call_method(
            Some(BUS_NAME),
            MANAGER_PATH,
            Some(OBJECT_MANAGER_IFACE),
            "GetManagedObjects",
            &(),
        )
        .map_err(unavailable)?;
    reply
        .body()
        .deserialize::<ManagedObjects>()
        .map_err(unavailable)
}

/// The Nextcloud accounts GOA offers on `conn` (see [`accounts_from_objects`]).
pub fn accounts_on(conn: &Connection) -> Result<Vec<GoaAccount>, GoaError> {
    Ok(accounts_from_objects(&managed_objects(conn)?))
}

/// The current login of account `account_id` on `conn`: the account must still
/// exist, have files switched on and need no new sign-in.
pub fn login_on(conn: &Connection, account_id: &str) -> Result<GoaLogin, GoaError> {
    let (path, account) = find_account(&managed_objects(conn)?, account_id)?;
    let reply = conn
        .call_method(
            Some(BUS_NAME),
            path.as_str(),
            Some(PASSWORD_IFACE),
            "GetPassword",
            &(PASSWORD_ID,),
        )
        .map_err(|e| GoaError::Password(e.to_string()))?;
    let password: String = reply
        .body()
        .deserialize()
        .map_err(|e| GoaError::Password(e.to_string()))?;
    if password.is_empty() {
        return Err(GoaError::Password("empty password".into()));
    }
    Ok(GoaLogin {
        user: account.identity,
        password,
        base_url: account.base_url,
    })
}

/// Runs `f` on a connection from `connect`, on a helper thread, waiting at most
/// `timeout` for the whole exchange (connecting included): a wedged bus must not
/// hold up the caller. A late answer is dropped with the detached thread.
fn bounded<T: Send + 'static>(
    timeout: Duration,
    connect: impl FnOnce() -> zbus::Result<Connection> + Send + 'static,
    f: impl FnOnce(&Connection) -> Result<T, GoaError> + Send + 'static,
) -> Result<T, GoaError> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("online-accounts".into())
        .spawn(move || {
            let _ = tx.send(connect().map_err(unavailable).and_then(|c| f(&c)));
        })
        .map_err(unavailable)?;
    rx.recv_timeout(timeout)
        .unwrap_or_else(|_| Err(GoaError::Unavailable("no answer in time".into())))
}

/// A session-bus connection whose calls give up after [`TIMEOUT`].
fn session() -> zbus::Result<Connection> {
    zbus::blocking::connection::Builder::session()?
        .method_timeout(TIMEOUT)
        .build()
}

/// The Nextcloud accounts of Settings › Online Accounts. Empty where GOA is not
/// available, logged at debug level only: most systems simply have none.
pub fn nextcloud_accounts() -> Vec<GoaAccount> {
    accounts_or_none(bounded(TIMEOUT, session, accounts_on))
}

fn accounts_or_none(result: Result<Vec<GoaAccount>, GoaError>) -> Vec<GoaAccount> {
    result.unwrap_or_else(|e| {
        tracing::debug!("no Online Accounts: {e}");
        Vec::new()
    })
}

/// The current login of account `account_id` from the session bus' GOA.
pub fn fetch_login(account_id: &str) -> Result<GoaLogin, GoaError> {
    let id = account_id.to_string();
    bounded(TIMEOUT, session, move |c| login_on(c, &id))
}

// ---------------------------------------------------------------------------
// The coupling of a source
// ---------------------------------------------------------------------------

/// Records the outcome of a login fetch for `account_id`; `true` when it
/// differs from the previous one. Every connection asks GOA afresh (the
/// reachability check every 45 s included), so a removed account is logged
/// when its state changes, not on every attempt.
fn note_state(account_id: &str, error: Option<&GoaError>) -> bool {
    static LAST: Mutex<Option<HashMap<String, GoaError>>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    let last = last.get_or_insert_with(HashMap::new);
    let changed = last.get(account_id) != error;
    match error {
        Some(e) => last.insert(account_id.to_string(), e.clone()),
        None => last.remove(account_id),
    };
    changed
}

/// How a [`GoaLink`] obtains a login (the session bus' GOA, or a fake in tests).
pub type LoginFetcher = Arc<dyn Fn(&str) -> Result<GoaLogin, GoaError> + Send + Sync>;

#[derive(Default)]
struct LinkState {
    /// The answer of the last fetch, shared by every clone of the link.
    login: Option<Result<GoaLogin, GoaError>>,
    /// The one re-fetch after a rejected login has been spent.
    refetched: bool,
}

/// The coupling of one source connection to a GOA account: the login is
/// fetched on first use and then shared by all clones (one indexing run, one
/// streamed file …), so a long operation asks GOA once. A failed fetch sticks
/// for the link's lifetime, and a login the server rejects is fetched again
/// only once: a removed account or a revoked password never turns into a storm
/// of D-Bus calls. The next connection (a new link) asks GOA afresh.
#[derive(Clone)]
pub struct GoaLink {
    account_id: String,
    fetch: LoginFetcher,
    state: Arc<Mutex<LinkState>>,
}

impl fmt::Debug for GoaLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoaLink")
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

impl GoaLink {
    /// A link that asks the session bus' GOA.
    pub fn new(account_id: &str) -> Self {
        Self::with_fetcher(account_id, Arc::new(fetch_login))
    }

    /// A link that asks `fetch` (tests use a fake GOA).
    pub fn with_fetcher(account_id: &str, fetch: LoginFetcher) -> Self {
        Self {
            account_id: account_id.to_string(),
            fetch,
            state: Arc::default(),
        }
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    /// A new link to the same account that asks GOA afresh (for a retry after
    /// the account was fixed in Settings).
    pub fn renewed(&self) -> Self {
        Self::with_fetcher(&self.account_id, self.fetch.clone())
    }

    fn lock(&self) -> MutexGuard<'_, LinkState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn fetch_into(&self, state: &mut LinkState) -> Result<GoaLogin, GoaError> {
        let result = (self.fetch)(&self.account_id);
        if note_state(&self.account_id, result.as_ref().err())
            && let Err(e) = &result
        {
            tracing::info!("Online Accounts login of {}: {e}", self.account_id);
        }
        state.login = Some(result.clone());
        result
    }

    /// The account's login: fetched on first use, then reused.
    pub fn login(&self) -> Result<GoaLogin, GoaError> {
        let mut state = self.lock();
        match &state.login {
            Some(result) => result.clone(),
            None => self.fetch_into(&mut state),
        }
    }

    /// The server rejected `used`: fetch the login once more, since it may just
    /// have been renewed in Settings. `Some` is a different login worth one more
    /// try; `None` means there is nothing new (already re-fetched, or GOA still
    /// hands out the same password).
    pub fn refresh_after_rejection(&self, used: &GoaLogin) -> Result<Option<GoaLogin>, GoaError> {
        let mut state = self.lock();
        let fresh = if state.refetched {
            // Another clone already spent the re-fetch; its answer may be new.
            match &state.login {
                Some(result) => result.clone()?,
                None => return Ok(None),
            }
        } else {
            state.refetched = true;
            self.fetch_into(&mut state)?
        };
        Ok((fresh != *used).then_some(fresh))
    }
}

#[cfg(test)]
mod tests;
