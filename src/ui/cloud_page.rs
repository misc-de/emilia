//! Setup dialog for a Nextcloud/WebDAV source as a standalone relm4 component:
//! credentials via login QR code (the Nextcloud app's default) **or** manually,
//! plus a connection test. Extracted from the `App` god-object.
//!
//! A Nextcloud account from Settings › Online Accounts (GNOME Online Accounts)
//! is offered on top: picking it opens the folder chooser
//! ([`crate::ui::folder_chooser`]) and couples the new sources to the account,
//! so Emilia never stores its password. Files › + › Nextcloud first asks
//! whether to use such an account when one is not used yet
//! ([`CloudInput::Open`]); on the very first run Emilia also asks once, right
//! after the setup assistant ([`CloudInput::AskAfterSetup`]).
//!
//! WebDAV logic lives in [`crate::core::webdav`]. The component owns the dialog
//! + camera; it emits `SourcesChanged` (a new source was saved → parent reloads
//! tabs/views) and `Indexed` (the cloud library finished indexing → parent
//! rebuilds albums/artists).

use adw::prelude::*;
use relm4::prelude::*;
use relm4::{adw, gtk};

use crate::core::db::Library;
use crate::core::goa::{self, AccountState, GoaAccount, GoaLink};
use crate::core::source;
use crate::core::sync::scanner::Scanner;
use crate::core::webdav::{self, Creds};
use crate::i18n::{gettext, gettext_f};
use crate::model::Source;
use crate::ui::folder_chooser::{ChooserInput, ChooserOutput, FolderChooser};

/// The Nextcloud-connect component (owns the dialog + camera scanner).
#[derive(Default)]
pub(crate) struct CloudPage {
    dialog: Option<adw::Dialog>,
    /// Running webcam scanner pipeline (dropping it stops the camera).
    scanner: Option<Scanner>,
    cam: Option<gtk::Picture>,
    url_row: Option<adw::EntryRow>,
    user_row: Option<adw::EntryRow>,
    pass_row: Option<adw::PasswordEntryRow>,
    path_row: Option<adw::EntryRow>,
    status: Option<gtk::Label>,
    /// Already-connected Nextcloud servers offered for reuse (a second music
    /// folder on the same server, without scanning/typing the login again).
    existing: Vec<Source>,
    /// The server picked for reuse (`None` = set up a brand-new connection).
    chosen_source: Option<Source>,
    /// New-connection area (mode chooser + QR + manual). Hidden while a saved
    /// server is reused, and (with saved servers) until "New connection" is
    /// picked from the list.
    new_section: Option<gtk::Box>,
    /// Camera + hint – the QR sub-mode of a new connection.
    qr_box: Option<gtk::Box>,
    /// Manual-entry group – the manual sub-mode of a new connection. QR and
    /// manual are mutually exclusive (never both visible at once).
    manual_group: Option<adw::PreferencesGroup>,
    /// QR/manual chooser. `manual_btn` drives the sub-mode (its `toggled`
    /// emits `SetManual`); `qr_btn` is kept to reselect QR programmatically.
    qr_btn: Option<gtk::ToggleButton>,
    manual_btn: Option<gtk::ToggleButton>,
    /// Music folder + status + buttons. Revealed once a choice has been made.
    details: Option<gtk::Box>,
    /// Saved servers + "New connection" (hidden while there is nothing to
    /// choose between).
    conn_group: Option<adw::PreferencesGroup>,
    /// "From Online Accounts": the Nextcloud accounts of GNOME Online Accounts.
    goa_group: Option<adw::PreferencesGroup>,
    goa_list: Option<gtk::ListBox>,
    /// The accounts listed in `goa_group`.
    goa_accounts: Vec<GoaAccount>,
    /// Picks the music folders on the server (several at once).
    chooser: Option<Controller<FolderChooser>>,
    /// The main window and its page stack, for the startup question.
    window: Option<adw::ApplicationWindow>,
    nav: Option<adw::NavigationView>,
    /// The account the open startup question is about.
    suggestion: Option<GoaAccount>,
    /// The first-run question while it is open (never two at once).
    question: Option<adw::AlertDialog>,
    /// The first-run question is due as soon as the window is known.
    ask_after_setup: bool,
    /// Files › + › Nextcloud: the window and saved servers of the request
    /// while the accounts are looked up and asked about.
    open_request: Option<(adw::ApplicationWindow, Vec<Source>)>,
    /// The accounts the + › Nextcloud question offers.
    offer: Vec<GoaAccount>,
}

#[derive(Debug)]
pub(crate) enum CloudInput {
    /// Files › + › Nextcloud: first ask whether to use an Online Accounts
    /// Nextcloud that no source uses yet, else (or on No) open the dialog on
    /// `window` (a centered modal, also on the phone). `existing` are
    /// already-connected Nextcloud servers offered for reuse.
    Open {
        window: adw::ApplicationWindow,
        existing: Vec<Source>,
    },
    /// Reuse the saved server `existing[idx]` – only the music folder is asked.
    ReuseServer(usize),
    /// Set up a brand-new connection (then choose QR scan or manual entry).
    NewConnection,
    /// New-connection sub-mode: `true` = manual entry, `false` = scan QR.
    SetManual(bool),
    QrDecoded(String),
    Test,
    Save,
    Closed,
    /// After startup: the main window and its page stack. With `ask` the
    /// first-run question left over from the last run is asked; otherwise the
    /// accounts are only looked up (D-Bus, no question), so + › Nextcloud
    /// finds Online Accounts awake.
    Startup {
        window: adw::ApplicationWindow,
        nav: adw::NavigationView,
        ask: bool,
    },
    /// The first-run setup assistant finished: ask once per account whether
    /// to use a Nextcloud of Online Accounts that no source uses yet.
    AskAfterSetup,
    /// The first-run question was answered (`true` = Yes: choose its folders).
    Answered(bool),
    /// The + › Nextcloud question was answered: the offered account to use,
    /// or `None` (No) for a connection by hand.
    OfferAnswered(Option<usize>),
    /// Use `goa_accounts[idx]` – pick its folders.
    UseGoaAccount(usize),
    /// Browse the server's folders instead of typing the music folder.
    Browse,
    /// The folder chooser returned: add one source per folder.
    FoldersPicked {
        creds: Creds,
        paths: Vec<String>,
    },
}

#[derive(Debug)]
pub(crate) enum CloudOutput {
    /// A source (id) was saved → parent reloads sources/tabs, switches to the
    /// new tab and reloads views.
    SourcesChanged(i64),
    /// The cloud library finished indexing → parent rebuilds albums/artists.
    Indexed,
}

#[derive(Debug)]
pub(crate) enum CloudCmd {
    Tested(Result<(), String>),
    Indexed,
    /// Accounts of Online Accounts for the open dialog.
    GoaAccounts(Vec<GoaAccount>),
    /// The account the first-run question is about, if any.
    Suggestion(Option<GoaAccount>),
    /// The unused accounts for + › Nextcloud (`None`: no answer in time).
    Offer(Option<Vec<GoaAccount>>),
    /// The startup lookup answered (that many accounts).
    Warmed(usize),
}

#[relm4::component(pub(crate))]
impl Component for CloudPage {
    type Init = ();
    type Input = CloudInput;
    type Output = CloudOutput;
    type CommandOutput = CloudCmd;

    view! {
        // Hidden placeholder: the component only manages *presented* dialogs.
        #[root]
        gtk::Box {}
    }

    fn init(
        _init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let chooser = FolderChooser::builder()
            .launch(())
            .forward(sender.input_sender(), |out| match out {
                ChooserOutput::Picked { creds, paths } => {
                    CloudInput::FoldersPicked { creds, paths }
                }
            });
        let model = CloudPage {
            chooser: Some(chooser),
            ..CloudPage::default()
        };
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: CloudInput, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            CloudInput::Open { window, existing } => {
                // One request at a time; the dialog itself is modal.
                if self.open_request.is_none() && self.dialog.is_none() {
                    self.open_request = Some((window, existing));
                    sender.spawn_oneshot_command(|| CloudCmd::Offer(offer_check()));
                }
            }
            CloudInput::ReuseServer(idx) => self.reuse_server(idx),
            CloudInput::NewConnection => self.new_connection(&sender),
            CloudInput::SetManual(manual) => self.set_manual(manual, &sender),
            CloudInput::QrDecoded(code) => self.handle_qr(&code),
            CloudInput::Test => self.test(&sender),
            CloudInput::Save => self.save(&sender),
            CloudInput::Closed => {
                self.scanner = None;
                self.dialog = None;
                self.goa_group = None;
                self.goa_list = None;
                self.conn_group = None;
            }
            CloudInput::Startup { window, nav, ask } => {
                self.window = Some(window);
                self.nav = Some(nav);
                if ask || std::mem::take(&mut self.ask_after_setup) {
                    sender.spawn_oneshot_command(|| CloudCmd::Suggestion(find_suggestion()));
                } else {
                    sender.spawn_oneshot_command(|| {
                        CloudCmd::Warmed(goa::nextcloud_accounts().len())
                    });
                }
            }
            CloudInput::AskAfterSetup => {
                if self.window.is_some() {
                    sender.spawn_oneshot_command(|| CloudCmd::Suggestion(find_suggestion()));
                } else {
                    self.ask_after_setup = true; // asked once the window is known
                }
            }
            CloudInput::Answered(yes) => self.answered(yes),
            CloudInput::OfferAnswered(choice) => self.offer_answered(choice, &sender),
            CloudInput::UseGoaAccount(idx) => {
                if let (Some(account), Some(dialog)) =
                    (self.goa_accounts.get(idx).cloned(), self.dialog.clone())
                {
                    self.scanner = None;
                    self.open_chooser_for_account(&account, dialog.upcast_ref());
                }
            }
            CloudInput::Browse => self.browse(),
            CloudInput::FoldersPicked { creds, paths } => self.add_folders(creds, paths, &sender),
        }
    }

    fn update_cmd(&mut self, cmd: CloudCmd, sender: ComponentSender<Self>, _root: &Self::Root) {
        match cmd {
            CloudCmd::Tested(Ok(())) => self.status(&gettext("Connection works")),
            CloudCmd::Tested(Err(_)) => {
                self.status(&gettext("Connection failed – check the details"))
            }
            CloudCmd::Indexed => {
                let _ = sender.output(CloudOutput::Indexed);
            }
            CloudCmd::GoaAccounts(accounts) => self.show_goa_accounts(accounts, &sender),
            CloudCmd::Suggestion(Some(account)) => self.ask(account, &sender),
            CloudCmd::Suggestion(None) => {
                // Nothing to ask about: the first-run question is done.
                if let Err(e) =
                    Library::open().and_then(|lib| source::set_first_run_question(&lib, false))
                {
                    tracing::warn!("could not settle the Online Accounts question: {e}");
                }
            }
            CloudCmd::Offer(offer) => self.offer_ready(offer, &sender),
            CloudCmd::Warmed(n) => tracing::debug!("{n} Nextcloud account(s) in Online Accounts"),
        }
    }
}

/// How long + › Nextcloud waits for the check whether an account is in use
/// (user ids may be asked from the server) before it opens the dialog anyway.
const OFFER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(4);

/// Runs `f` on a helper thread and waits at most `deadline` for its answer.
fn within<T: Send + 'static>(
    deadline: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("nextcloud-offer".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .ok()?;
    rx.recv_timeout(deadline).ok()
}

/// The Online Accounts Nextclouds + › Nextcloud offers: usable ones no source
/// uses yet (see [`source::unused_goa_accounts`]). `None` when the check took
/// too long. Blocks: worker only.
fn offer_check() -> Option<Vec<GoaAccount>> {
    let accounts = goa::nextcloud_accounts();
    if !accounts.iter().any(GoaAccount::is_usable) {
        return Some(Vec::new());
    }
    within(OFFER_DEADLINE, move || {
        let sources = Library::open()
            .and_then(|lib| lib.list_sources())
            .unwrap_or_default();
        source::unused_goa_accounts(
            &accounts,
            &sources,
            source::goa_account_uid,
            source::webdav_source_uid,
        )
    })
}

/// The responses of the + › Nextcloud question as `(id, label)`, "No" first:
/// Yes for one account, "Use {account}" for each of several.
fn offer_responses(accounts: &[GoaAccount]) -> Vec<(String, String)> {
    let mut out = vec![("no".to_string(), gettext("No"))];
    if let [_] = accounts {
        out.push(("yes".into(), gettext("Yes")));
    } else {
        for (i, account) in accounts.iter().enumerate() {
            out.push((
                format!("use-{i}"),
                gettext_f(
                    "Use {account}",
                    &[("account", &account.presentation_identity)],
                ),
            ));
        }
    }
    out
}

/// The offered account a response of [`offer_responses`] picks (`None`: No).
fn offer_choice(response: &str) -> Option<usize> {
    match response {
        "yes" => Some(0),
        other => other.strip_prefix("use-")?.parse().ok(),
    }
}

/// The account the first-run question is about (see [`source::goa_offer`]);
/// it is remembered as asked once the question shows. Blocks on D-Bus, the
/// keyring and, where a source shares the account's server, the server:
/// worker only.
fn find_suggestion() -> Option<GoaAccount> {
    let accounts = goa::nextcloud_accounts();
    if accounts.is_empty() {
        return None;
    }
    let lib = Library::open().ok()?;
    source::goa_offer(
        &lib,
        &accounts,
        source::goa_account_uid,
        source::webdav_source_uid,
    )
}

/// Subtitle of an Online Accounts row: the server, or why it can't be used.
fn goa_row_subtitle(account: &GoaAccount) -> String {
    match account.state {
        AccountState::Usable => account.base_url.clone(),
        AccountState::AttentionNeeded => gettext("Sign in again in Settings › Online Accounts"),
        AccountState::UntrustedCertificate => gettext("The server's certificate is not trusted"),
    }
}

impl CloudPage {
    /// Opens the "Add Nextcloud" dialog. With saved servers it first shows the
    /// list (reuse one, or "New connection" at the bottom); only after picking
    /// "New connection" does it offer the QR scan or manual entry – never both
    /// at once. Without any saved server it starts straight in new-connection
    /// (QR) mode.
    fn open_dialog(
        &mut self,
        window: &adw::ApplicationWindow,
        existing: Vec<Source>,
        with_accounts: bool,
        sender: &ComponentSender<Self>,
    ) {
        // Sources coupled to Online Accounts are reached through their account
        // (listed below), not as a saved login.
        self.existing = existing
            .into_iter()
            .filter(|s| goa::source_account(s).is_none())
            .collect();
        self.chosen_source = None;
        self.goa_accounts.clear();
        // A centered modal like the "+" that opened it, also on the phone.
        let dialog = crate::ui::widgets::form_modal(&gettext("Connect to Nextcloud"), 560);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(6)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();

        // 0) Nextcloud accounts of Settings › Online Accounts, filled in once
        //    the lookup (a worker) answers; hidden while there are none. Left
        //    out after the user said No to using one.
        if with_accounts {
            let goa_group = adw::PreferencesGroup::builder()
                .title(gettext("From Online Accounts"))
                .visible(false)
                .build();
            let goa_list = gtk::ListBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .css_classes(["boxed-list"])
                .build();
            goa_group.add(&goa_list);
            content.append(&goa_group);
            sender.spawn_oneshot_command(|| CloudCmd::GoaAccounts(goa::nextcloud_accounts()));
            self.goa_group = Some(goa_group);
            self.goa_list = Some(goa_list);
        }

        // 1) Already-connected servers: list each (reuse → just a new music
        //    folder), with "New connection" as the last entry. Shown when there
        //    is something to choose between (saved servers or accounts).
        {
            let conn_group = adw::PreferencesGroup::builder()
                .title(gettext("Connection"))
                .visible(!self.existing.is_empty())
                .build();
            let list = gtk::ListBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .css_classes(["boxed-list"])
                .build();
            for (i, s) in self.existing.iter().enumerate() {
                let row = adw::ActionRow::builder()
                    .title(gtk::glib::markup_escape_text(&s.name))
                    .subtitle(gtk::glib::markup_escape_text(
                        s.base_url.as_deref().unwrap_or(""),
                    ))
                    .activatable(true)
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name("network-server-symbolic"));
                row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                let sender = sender.clone();
                row.connect_activated(move |_| sender.input(CloudInput::ReuseServer(i)));
                list.append(&row);
            }
            let new_row = adw::ActionRow::builder()
                .title(gettext("New connection"))
                .activatable(true)
                .build();
            new_row.add_prefix(&gtk::Image::from_icon_name("list-add-symbolic"));
            new_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            {
                let sender = sender.clone();
                new_row.connect_activated(move |_| sender.input(CloudInput::NewConnection));
            }
            list.append(&new_row);
            conn_group.add(&list);
            content.append(&conn_group);
            self.conn_group = Some(conn_group);
        }

        // 2) New connection: a QR/manual chooser (mutually exclusive) with the
        //    camera or the form below it. Hidden until "New connection" is
        //    picked (or shown right away when there is no saved server).
        let new_section = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .visible(false)
            .build();

        let mode = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .halign(gtk::Align::Center)
            .css_classes(["linked"])
            .build();
        let qr_btn = gtk::ToggleButton::builder()
            .label(gettext("Scan QR code"))
            .active(true)
            .build();
        let manual_btn = gtk::ToggleButton::builder()
            .label(gettext("Enter manually"))
            .build();
        manual_btn.set_group(Some(&qr_btn));
        {
            let sender = sender.clone();
            manual_btn.connect_toggled(move |b| {
                sender.input(CloudInput::SetManual(b.is_active()));
            });
        }
        mode.append(&qr_btn);
        mode.append(&manual_btn);
        new_section.append(&mode);

        // QR sub-mode: camera preview + hint.
        let qr_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        let cam = gtk::Picture::builder()
            .height_request(180)
            .visible(false)
            .build();
        cam.add_css_class("card");
        qr_box.append(&cam);
        let hint = gtk::Label::builder()
            .label(gettext("Point the camera at the Nextcloud login QR code"))
            .wrap(true)
            .xalign(0.5)
            .css_classes(["dim-label"])
            .build();
        qr_box.append(&hint);
        new_section.append(&qr_box);

        // Manual sub-mode: the credential fields (hidden while in QR mode).
        let manual_group = adw::PreferencesGroup::builder().visible(false).build();
        let url_row = adw::EntryRow::builder()
            .title(gettext("Server URL"))
            .build();
        let user_row = adw::EntryRow::builder().title(gettext("User name")).build();
        let pass_row = adw::PasswordEntryRow::builder()
            .title(gettext("App password"))
            .build();
        crate::ui::widgets::no_autofocus(&url_row);
        crate::ui::widgets::no_autofocus(&user_row);
        crate::ui::widgets::no_autofocus(&pass_row);
        manual_group.add(&url_row);
        manual_group.add(&user_row);
        manual_group.add(&pass_row);
        new_section.append(&manual_group);
        content.append(&new_section);

        // 3) Details: the music folder + status + buttons, revealed once a
        //    connection (reuse or new) has been chosen.
        let details = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .visible(false)
            .build();
        let path_group = adw::PreferencesGroup::builder()
            .title(gettext("Music folder to index"))
            .build();
        let path_row = adw::EntryRow::builder()
            .title(gettext("Folder (e.g. /Music)"))
            .build();
        crate::ui::widgets::no_autofocus(&path_row);
        // Pick the folder(s) on the server instead of typing one.
        let browse_btn = gtk::Button::builder()
            .icon_name("folder-open-symbolic")
            .tooltip_text(gettext("Browse"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        {
            let sender = sender.clone();
            browse_btn.connect_clicked(move |_| sender.input(CloudInput::Browse));
        }
        path_row.add_suffix(&browse_btn);
        path_group.add(&path_row);
        details.append(&path_group);

        let status = gtk::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .css_classes(["dim-label"])
            .build();
        details.append(&status);

        let buttons = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .halign(gtk::Align::End)
            .build();
        let test_btn = gtk::Button::builder()
            .label(gettext("Test connection"))
            .build();
        {
            let sender = sender.clone();
            test_btn.connect_clicked(move |_| sender.input(CloudInput::Test));
        }
        let save_btn = gtk::Button::builder()
            .label(gettext("Save"))
            .css_classes(["suggested-action"])
            .build();
        {
            let sender = sender.clone();
            save_btn.connect_clicked(move |_| sender.input(CloudInput::Save));
        }
        buttons.append(&test_btn);
        buttons.append(&save_btn);
        details.append(&buttons);
        content.append(&details);

        toolbar.set_content(Some(&content));
        dialog.set_child(Some(&toolbar));
        {
            let sender = sender.clone();
            dialog.connect_closed(move |_| sender.input(CloudInput::Closed));
        }
        crate::ui::app_helpers::close_on_click_outside(&dialog);
        dialog.present(Some(window));

        self.cam = Some(cam);
        self.url_row = Some(url_row);
        self.user_row = Some(user_row);
        self.pass_row = Some(pass_row);
        self.path_row = Some(path_row);
        self.status = Some(status);
        self.new_section = Some(new_section);
        self.qr_box = Some(qr_box);
        self.manual_group = Some(manual_group);
        self.qr_btn = Some(qr_btn);
        self.manual_btn = Some(manual_btn);
        self.details = Some(details);
        self.dialog = Some(dialog);

        // Without a saved server there is nothing to list → go straight into a
        // new connection (QR mode, camera starts).
        if self.existing.is_empty() {
            self.new_connection(sender);
        }
    }

    /// Reuse a saved server: hide the new-connection area, reveal the details
    /// and ask only for the music folder (login comes from the Secret Service).
    fn reuse_server(&mut self, idx: usize) {
        self.chosen_source = self.existing.get(idx).cloned();
        self.scanner = None;
        if let Some(s) = &self.new_section {
            s.set_visible(false);
        }
        if let Some(d) = &self.details {
            d.set_visible(true);
        }
        let host = self
            .chosen_source
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_default();
        self.status(&gettext_f(
            "Using the saved login of {host} – just set the music folder",
            &[("host", &host)],
        ));
    }

    /// Set up a new connection: reveal the QR/manual chooser + details and
    /// default to QR mode (camera).
    fn new_connection(&mut self, sender: &ComponentSender<Self>) {
        self.chosen_source = None;
        if let Some(s) = &self.new_section {
            s.set_visible(true);
        }
        if let Some(d) = &self.details {
            d.set_visible(true);
        }
        // Reset the chooser to QR (radio: activating QR deactivates manual);
        // then (re)start the camera regardless of whether that flipped state.
        if let Some(b) = &self.qr_btn {
            b.set_active(true);
        }
        self.set_manual(false, sender);
    }

    /// Switches the new-connection sub-mode. QR and manual are mutually
    /// exclusive – only one is ever visible.
    fn set_manual(&mut self, manual: bool, sender: &ComponentSender<Self>) {
        if manual {
            self.scanner = None;
            if let Some(c) = &self.qr_box {
                c.set_visible(false);
            }
            if let Some(m) = &self.manual_group {
                m.set_visible(true);
            }
            self.status("");
        } else {
            if let Some(m) = &self.manual_group {
                m.set_visible(false);
            }
            if let Some(c) = &self.qr_box {
                c.set_visible(true);
            }
            self.start_scan(sender);
        }
    }

    /// Starts the webcam scanner for the login QR code.
    fn start_scan(&mut self, sender: &ComponentSender<Self>) {
        if self.scanner.is_some() {
            return;
        }
        let sender_dec = sender.clone();
        match Scanner::start(move |code| sender_dec.input(CloudInput::QrDecoded(code))) {
            Ok((scanner, paintable)) => {
                if let (Some(cam), Some(p)) = (&self.cam, &paintable) {
                    cam.set_paintable(Some(p));
                    cam.set_visible(true);
                }
                self.scanner = Some(scanner);
                self.status(&gettext("Point the camera at the login QR code"));
            }
            Err(e) => {
                // No camera available → switch straight to manual entry. The
                // toggle is the single source of truth, so flipping it drives
                // the visibility switch via `SetManual`.
                tracing::info!("Nextcloud camera unavailable: {e}");
                if let Some(b) = &self.manual_btn {
                    b.set_active(true);
                }
            }
        }
    }

    /// A QR code was decoded: interpret it as a Nextcloud login code and show
    /// the filled fields (manual mode) so the user can set the path and save.
    fn handle_qr(&mut self, code: &str) {
        let Some((server, user, pass)) = webdav::parse_nc_login(code) else {
            return; // other/invalid code – keep scanning
        };
        self.scanner = None; // stop the camera
        if let Some(b) = &self.manual_btn {
            b.set_active(true);
        }
        if let Some(c) = &self.qr_box {
            c.set_visible(false);
        }
        if let Some(m) = &self.manual_group {
            m.set_visible(true);
        }
        if let Some(r) = &self.url_row {
            r.set_text(&server);
        }
        if let Some(r) = &self.user_row {
            r.set_text(&user);
        }
        if let Some(r) = &self.pass_row {
            r.set_text(&pass);
        }
        self.status(&gettext("Login data scanned – set the music path and save"));
    }

    /// Reads the form fields into credentials (all required except the path).
    /// When a saved server is reused, URL/login come from the Secret Service and
    /// only the music folder is taken from the form.
    fn creds(&self) -> Option<Creds> {
        let path = self.path_row.as_ref()?.text().trim().to_string();
        let mut c = self.connection_creds()?;
        c.music_path = normalize_music_path(&path);
        Some(c)
    }

    /// The chosen connection (saved server or the form's login) with the cloud
    /// root as music folder.
    fn connection_creds(&self) -> Option<Creds> {
        if let Some(src) = &self.chosen_source {
            let mut c = Creds::from_source(src)?;
            c.music_path = String::new();
            return Some(c);
        }
        let url = self.url_row.as_ref()?.text().trim().to_string();
        let user = self.user_row.as_ref()?.text().trim().to_string();
        let pass = self.pass_row.as_ref()?.text().to_string();
        if url.is_empty() || user.is_empty() || pass.is_empty() {
            return None;
        }
        Some(Creds {
            base_url: url.trim_end_matches('/').to_string(),
            user,
            pass,
            music_path: String::new(),
            uid: None,
            goa: None,
        })
    }

    /// The accounts of Online Accounts arrived: list them on top of the dialog.
    /// Without saved servers the dialog started straight into a new connection
    /// (camera on); while nothing was entered yet it steps back to the choice
    /// between the accounts and "New connection".
    fn show_goa_accounts(&mut self, accounts: Vec<GoaAccount>, sender: &ComponentSender<Self>) {
        let (Some(group), Some(list)) = (&self.goa_group, &self.goa_list) else {
            return; // dialog closed meanwhile
        };
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        for (i, account) in accounts.iter().enumerate() {
            let usable = account.is_usable();
            let row = adw::ActionRow::builder()
                .title(gtk::glib::markup_escape_text(
                    &account.presentation_identity,
                ))
                .subtitle(gtk::glib::markup_escape_text(&goa_row_subtitle(account)))
                .activatable(usable)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name(if usable {
                "network-server-symbolic"
            } else {
                "dialog-warning-symbolic"
            }));
            if usable {
                row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                let sender = sender.clone();
                row.connect_activated(move |_| sender.input(CloudInput::UseGoaAccount(i)));
            }
            list.append(&row);
        }
        group.set_visible(!accounts.is_empty());
        let untouched = self.chosen_source.is_none()
            && [&self.url_row, &self.user_row]
                .iter()
                .all(|r| r.as_ref().is_none_or(|r| r.text().is_empty()))
            && self.pass_row.as_ref().is_none_or(|r| r.text().is_empty());
        if accounts.iter().any(GoaAccount::is_usable) && self.existing.is_empty() && untouched {
            self.scanner = None;
            if let Some(g) = &self.conn_group {
                g.set_visible(true);
            }
            if let Some(s) = &self.new_section {
                s.set_visible(false);
            }
            if let Some(d) = &self.details {
                d.set_visible(false);
            }
            self.status("");
        }
        self.goa_accounts = accounts;
    }

    /// Opens the folder chooser for a GOA account over `parent`. The login is
    /// fetched from Online Accounts when the chooser lists the first folder.
    fn open_chooser_for_account(&self, account: &GoaAccount, parent: &gtk::Widget) {
        let creds = Creds::coupled(
            account.base_url.clone(),
            GoaLink::new(&account.id),
            String::new(),
        );
        if let Some(chooser) = &self.chooser {
            chooser.emit(ChooserInput::Open {
                parent: parent.clone(),
                creds,
                title: account.presentation_identity.clone(),
                user: account.identity.clone(),
            });
        }
    }

    /// The first-run question: asks over the main window whether to use
    /// `account`, unless a question, a dialog or a page (e.g. the settings) is
    /// open already — then it stays due for the next start. Asked counts as
    /// suggested: whatever the answer, the account is not asked about again.
    fn ask(&mut self, account: GoaAccount, sender: &ComponentSender<Self>) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let at_root = self
            .nav
            .as_ref()
            .and_then(|nav| nav.visible_page().map(|page| (nav.clone(), page)))
            .is_none_or(|(nav, page)| nav.previous_page(&page).is_none());
        if self.question.is_some()
            || self.dialog.is_some()
            || self.open_request.is_some()
            || window.visible_dialog().is_some()
            || !at_root
        {
            tracing::debug!("Online Accounts question left for later: the window is busy");
            return;
        }
        if let Err(e) = Library::open().and_then(|lib| {
            source::mark_goa_suggested(&lib, &account.id)?;
            source::set_first_run_question(&lib, false)
        }) {
            tracing::warn!("could not remember the Online Accounts question: {e}");
        }
        let question = adw::AlertDialog::new(
            Some(&gettext("Use Nextcloud from Online Accounts?")),
            Some(&gettext_f(
                "Emilia can use your Nextcloud {account} from Settings › Online Accounts. Choose its music folders now?",
                &[("account", &account.presentation_identity)],
            )),
        );
        question.add_responses(&[("no", &gettext("No")), ("yes", &gettext("Yes"))]);
        question.set_response_appearance("yes", adw::ResponseAppearance::Suggested);
        question.set_default_response(Some("yes"));
        question.set_close_response("no");
        {
            let sender = sender.clone();
            question.connect_response(None, move |_, response| {
                sender.input(CloudInput::Answered(response == "yes"));
            });
        }
        question.present(Some(&window));
        self.question = Some(question);
        self.suggestion = Some(account);
    }

    /// The first-run question was answered: Yes opens the folder chooser of
    /// the account; No (or Escape) does nothing more.
    fn answered(&mut self, yes: bool) {
        self.question = None;
        let Some(account) = self.suggestion.take() else {
            return;
        };
        if let (true, Some(window)) = (yes, self.window.clone()) {
            self.open_chooser_for_account(&account, window.upcast_ref());
        }
    }

    /// The + › Nextcloud check answered: ask about the unused accounts, or
    /// (none, or no answer in time) open the dialog with its "From Online
    /// Accounts" section.
    fn offer_ready(&mut self, offer: Option<Vec<GoaAccount>>, sender: &ComponentSender<Self>) {
        let accounts = offer.unwrap_or_default();
        if accounts.is_empty() {
            if let Some((window, existing)) = self.open_request.take() {
                self.open_dialog(&window, existing, true, sender);
            }
            return;
        }
        let Some((window, _)) = self.open_request.clone() else {
            return;
        };
        let body = match accounts.as_slice() {
            [account] => gettext_f(
                "Your Nextcloud {account} is set up in Settings › Online Accounts. Use it for Emilia?",
                &[("account", &account.presentation_identity)],
            ),
            _ => gettext(
                "Your Nextcloud accounts are set up in Settings › Online Accounts. Use one of them for Emilia?",
            ),
        };
        let question = adw::AlertDialog::new(
            Some(&gettext("Use the existing Nextcloud connection?")),
            Some(&body),
        );
        let responses = offer_responses(&accounts);
        for (id, label) in &responses {
            question.add_response(id, label);
        }
        if let Some((first, _)) = responses.get(1) {
            question.set_response_appearance(first, adw::ResponseAppearance::Suggested);
            question.set_default_response(Some(first));
        }
        question.set_close_response("no");
        {
            let sender = sender.clone();
            question.connect_response(None, move |_, response| {
                sender.input(CloudInput::OfferAnswered(offer_choice(response)));
            });
        }
        question.present(Some(&window));
        self.offer = accounts;
    }

    /// The + › Nextcloud question was answered: the chosen account's folder
    /// chooser, or (No) the dialog for a connection by hand, without the
    /// accounts just declined.
    fn offer_answered(&mut self, choice: Option<usize>, sender: &ComponentSender<Self>) {
        let Some((window, existing)) = self.open_request.take() else {
            return;
        };
        let accounts = std::mem::take(&mut self.offer);
        match choice.and_then(|i| accounts.get(i)) {
            Some(account) => self.open_chooser_for_account(account, window.upcast_ref()),
            None => self.open_dialog(&window, existing, false, sender),
        }
    }

    /// "Browse" next to the music folder: pick the folder(s) on the server of
    /// the chosen connection.
    fn browse(&mut self) {
        let Some(creds) = self.connection_creds() else {
            self.status(&gettext("Please fill in URL, user and app password"));
            return;
        };
        let (Some(dialog), Some(chooser)) = (&self.dialog, &self.chooser) else {
            return;
        };
        self.scanner = None;
        chooser.emit(ChooserInput::Open {
            parent: dialog.clone().upcast(),
            title: source::webdav_display_name(&creds.base_url),
            user: creds.user.clone(),
            creds,
        });
    }

    /// The folder chooser returned: one source per picked folder (each tab
    /// named "Nextcloud", see [`source::add_webdav_source_named`]), then the
    /// dialog closes and the new sources are indexed in the background.
    fn add_folders(&mut self, creds: Creds, paths: Vec<String>, sender: &ComponentSender<Self>) {
        let lib = match Library::open() {
            Ok(lib) => lib,
            Err(e) => {
                tracing::error!("add webdav sources failed: {e}");
                self.status(&gettext("Could not save this source"));
                return;
            }
        };
        let mut added = Vec::new();
        for path in &paths {
            let mut c = creds.clone();
            c.music_path = path.clone();
            match source::add_webdav_source_named(&lib, c, None) {
                Ok(src) => added.push(src),
                Err(e) => tracing::error!("add webdav source failed: {e}"),
            }
        }
        if let Some(link) = &creds.goa {
            // Set up from this account: no need to suggest it any more.
            if let Err(e) = source::mark_goa_suggested(&lib, link.account_id()) {
                tracing::warn!("could not remember the Online Accounts suggestion: {e}");
            }
        }
        let Some(last) = added.last() else {
            self.status(&gettext("Could not save this source"));
            return;
        };
        let _ = sender.output(CloudOutput::SourcesChanged(last.id));
        self.scanner = None;
        if let Some(d) = self.dialog.take() {
            d.close();
        }
        // Index the new folders in the background, one after the other.
        sender.spawn_command(move |out| {
            if let Ok(lib) = Library::open() {
                for src in &added {
                    match crate::core::remote::index_into(&lib, src) {
                        Ok(n) => tracing::info!("Indexed {n} Nextcloud tracks of '{}'", src.name),
                        Err(e) => {
                            tracing::warn!("Nextcloud indexing of '{}' failed: {e}", src.name)
                        }
                    }
                }
            }
            let _ = out.send(CloudCmd::Indexed);
        });
    }

    /// Connection test in the background (PROPFIND on the music root).
    fn test(&mut self, sender: &ComponentSender<Self>) {
        let Some(creds) = self.creds() else {
            self.status(&gettext("Please fill in URL, user and app password"));
            return;
        };
        self.status(&gettext("Testing …"));
        sender.spawn_oneshot_command(move || {
            CloudCmd::Tested(webdav::test_connection(&creds).map_err(|e| e.to_string()))
        });
    }

    /// Saves the source and closes the dialog, then indexes in the background.
    fn save(&mut self, sender: &ComponentSender<Self>) {
        let Some(creds) = self.creds() else {
            self.status(&gettext("Please fill in URL, user and app password"));
            return;
        };
        // Every new tab reads "Nextcloud" (renamed from the tab menu if wanted).
        match Library::open().and_then(|lib| source::add_webdav_source_named(&lib, creds, None)) {
            Ok(src) => {
                let _ = sender.output(CloudOutput::SourcesChanged(src.id));
                self.scanner = None;
                if let Some(d) = self.dialog.take() {
                    d.close();
                }
                // Index the cloud library in the background so the tracks feel
                // like local ones (artists/albums + covers/photos).
                sender.spawn_command(move |out| {
                    if let Ok(lib) = Library::open() {
                        match crate::core::remote::index_into(&lib, &src) {
                            Ok(n) => tracing::info!("Indexed {n} Nextcloud tracks"),
                            Err(e) => tracing::warn!("Nextcloud indexing failed: {e}"),
                        }
                    }
                    let _ = out.send(CloudCmd::Indexed);
                });
            }
            Err(e) => {
                tracing::error!("add webdav source failed: {e}");
                self.status(&gettext("Could not save this source"));
            }
        }
    }

    fn status(&self, msg: &str) {
        if let Some(s) = &self.status {
            s.set_text(msg);
        }
    }
}

/// Normalizes the music subpath (leading slash, no trailing slash;
/// empty = cloud root).
fn normalize_music_path(p: &str) -> String {
    let p = p.trim().trim_end_matches('/');
    if p.is_empty() {
        String::new()
    } else if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/{p}")
    }
}

#[cfg(test)]
mod tests {
    use super::{goa_row_subtitle, normalize_music_path, offer_choice, offer_responses};
    use crate::core::goa::{AccountState, GoaAccount};

    fn nextcloud(id: &str) -> GoaAccount {
        GoaAccount {
            id: id.into(),
            identity: id.into(),
            presentation_identity: format!("{id}@cloud.example.com"),
            base_url: "https://cloud.example.com".into(),
            state: AccountState::Usable,
        }
    }

    #[test]
    fn one_unused_account_is_a_yes_or_no_question() {
        let responses = offer_responses(&[nextcloud("alice")]);
        let ids: Vec<&str> = responses.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["no", "yes"]);
        assert_eq!(responses[0].1, "No");
        assert_eq!(responses[1].1, "Yes");
        assert_eq!(offer_choice("yes"), Some(0));
        assert_eq!(offer_choice("no"), None);
    }

    #[test]
    fn several_unused_accounts_get_a_response_each() {
        let responses = offer_responses(&[nextcloud("alice"), nextcloud("bob")]);
        assert_eq!(
            responses,
            vec![
                ("no".to_string(), "No".to_string()),
                (
                    "use-0".to_string(),
                    "Use alice@cloud.example.com".to_string()
                ),
                ("use-1".to_string(), "Use bob@cloud.example.com".to_string()),
            ]
        );
        assert_eq!(offer_choice("use-1"), Some(1));
        assert_eq!(offer_choice("use-x"), None);
        assert_eq!(offer_choice("close"), None);
    }

    #[test]
    fn online_accounts_rows_name_the_server_or_what_to_fix() {
        let mut account = GoaAccount {
            id: "account_1".into(),
            identity: "alice".into(),
            presentation_identity: "alice@cloud.example.com".into(),
            base_url: "https://cloud.example.com".into(),
            state: AccountState::Usable,
        };
        assert_eq!(goa_row_subtitle(&account), "https://cloud.example.com");
        account.state = AccountState::AttentionNeeded;
        assert_eq!(
            goa_row_subtitle(&account),
            "Sign in again in Settings › Online Accounts"
        );
        account.state = AccountState::UntrustedCertificate;
        assert_eq!(
            goa_row_subtitle(&account),
            "The server's certificate is not trusted"
        );
    }

    #[test]
    fn empty_or_root_paths_mean_the_cloud_root() {
        assert_eq!(normalize_music_path(""), "");
        assert_eq!(normalize_music_path("   "), "");
        assert_eq!(normalize_music_path("/"), "");
        assert_eq!(normalize_music_path("///"), "");
    }

    #[test]
    fn paths_get_a_leading_and_lose_the_trailing_slash() {
        assert_eq!(normalize_music_path("Music"), "/Music");
        assert_eq!(normalize_music_path("/Music"), "/Music");
        assert_eq!(normalize_music_path("Music/"), "/Music");
        assert_eq!(normalize_music_path("/Music/"), "/Music");
        assert_eq!(normalize_music_path(" /Music/ "), "/Music");
        assert_eq!(normalize_music_path("a/b/c//"), "/a/b/c");
    }
}
