//! Folder chooser of a Nextcloud/WebDAV server as a standalone relm4 component:
//! the server's folders level by level (one `adw::NavigationView` page per
//! folder; back goes up), each with a check button to pick it as a music folder
//! and a tap to open its subfolders. Picks are kept across levels and added in
//! one go — one source per folder. Folders a source of the same server and
//! Nextcloud user already uses, and folders inside a used or picked one, are
//! shown ticked and cannot be picked ([`crate::core::folder_pick`]).
//!
//! Generic over [`Creds`]: it serves a GNOME Online Accounts account as well as
//! a saved, typed or scanned login. Listing runs on workers; a failure (offline,
//! rejected login, untrusted certificate) is shown on the page itself.

use std::collections::{BTreeSet, HashSet};

use adw::prelude::*;
use relm4::prelude::*;
use relm4::{adw, gtk};

use crate::core::db::Library;
use crate::core::folder_pick::{self, FolderState};
use crate::core::goa::GoaError;
use crate::core::source;
use crate::core::webdav::{self, Creds, DavFailure, DavFolder};
use crate::i18n::{gettext, gettext_f};

/// One open folder level.
struct Page {
    /// Folder path from the user's root (`""` = root).
    path: String,
    stack: gtk::Stack,
    list: gtk::ListBox,
    error: adw::StatusPage,
    /// The check button and row of every listed subfolder, by path.
    rows: Vec<(String, gtk::CheckButton, adw::ActionRow)>,
}

#[derive(Default)]
pub(crate) struct FolderChooser {
    dialog: Option<adw::Dialog>,
    nav: Option<adw::NavigationView>,
    add_btn: Option<gtk::Button>,
    creds: Option<Creds>,
    /// The folders picked so far (paths from the user's root).
    selected: BTreeSet<String>,
    /// Folders already used by a source of this server and Nextcloud user.
    used: HashSet<String>,
    /// The open levels, root first.
    pages: Vec<Page>,
    /// Bumped on every open, so an answer meant for an earlier dialog is dropped.
    generation: u64,
}

#[derive(Debug)]
pub(crate) enum ChooserInput {
    /// Open the chooser over `parent` for the server of `creds` (its music
    /// path is ignored). `title` heads the root page; `user` is the login
    /// name, which stands in for the Nextcloud user id when that can't be
    /// resolved (to recognize the folders a source already uses).
    Open {
        parent: gtk::Widget,
        creds: Creds,
        title: String,
        user: String,
    },
    /// Open the subfolders of `path`.
    Enter { path: String, name: String },
    /// A page was left (back): its navigation tag.
    Popped(String),
    /// A folder's check button changed.
    Toggle { path: String, active: bool },
    /// List the folder of a page again after a failure.
    Retry(String),
    /// Add the picked folders.
    Add,
    /// The dialog of that open (generation) was closed.
    Closed(u64),
}

#[derive(Debug)]
pub(crate) enum ChooserOutput {
    /// The user picked these folders (paths from the user's root) on the server
    /// of `creds`.
    Picked { creds: Creds, paths: Vec<String> },
}

#[derive(Debug)]
pub(crate) enum ChooserCmd {
    Used {
        generation: u64,
        used: HashSet<String>,
    },
    Listed {
        generation: u64,
        path: String,
        result: Result<Vec<DavFolder>, String>,
    },
}

/// Navigation tag of the page of `path` (tags must not be empty).
fn page_tag(path: &str) -> String {
    format!("folder:{path}")
}

/// Label of the add button for `n` picked folders.
fn add_label(n: usize) -> String {
    if n == 0 {
        gettext("Add")
    } else {
        gettext_f("Add ({n})", &[("n", &n.to_string())])
    }
}

/// User-facing text for a failure of a source coupled to GNOME Online
/// Accounts; `None` when `err` did not come from GOA.
pub(crate) fn goa_failure_text(err: &anyhow::Error) -> Option<String> {
    Some(match err.downcast_ref::<GoaError>()? {
        GoaError::AccountRemoved => gettext("Account removed in Settings › Online Accounts"),
        GoaError::FilesDisabled => gettext("Files switched off in Settings › Online Accounts"),
        GoaError::AttentionNeeded => gettext("Sign in again in Settings › Online Accounts"),
        GoaError::UntrustedCertificate => gettext("The server's certificate is not trusted"),
        GoaError::Unavailable(_) => gettext("Online Accounts is not available"),
        GoaError::Password(_) => gettext("Online Accounts did not hand out the password"),
    })
}

/// User-facing text for a failed connection to a Nextcloud server. `coupled`:
/// the login comes from Online Accounts, so a rejected one is renewed there.
pub(crate) fn connection_failure_text(err: &anyhow::Error, coupled: bool) -> String {
    if let Some(text) = goa_failure_text(err) {
        return text;
    }
    match webdav::failure(err) {
        Some(DavFailure::Unauthorized) if coupled => {
            gettext("Sign in again in Settings › Online Accounts")
        }
        Some(DavFailure::Unauthorized) => {
            gettext("The server rejected the login – check the user name and app password")
        }
        Some(DavFailure::Certificate) => gettext("The server's certificate is not trusted"),
        Some(DavFailure::Unreachable) => {
            gettext("The server cannot be reached – check the address and your connection")
        }
        Some(DavFailure::Status(404)) => gettext("This folder no longer exists on the server"),
        _ => err.to_string(),
    }
}

#[relm4::component(pub(crate))]
impl Component for FolderChooser {
    type Init = ();
    type Input = ChooserInput;
    type Output = ChooserOutput;
    type CommandOutput = ChooserCmd;

    view! {
        // Hidden placeholder: the component only manages a *presented* dialog.
        #[root]
        gtk::Box {}
    }

    fn init(
        _init: Self::Init,
        root: Self::Root,
        _sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let model = FolderChooser::default();
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: ChooserInput, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            ChooserInput::Open {
                parent,
                creds,
                title,
                user,
            } => self.open(&parent, creds, &title, user, &sender),
            ChooserInput::Enter { path, name } => self.push_page(&path, &name, &sender),
            ChooserInput::Popped(tag) => self.pages.retain(|p| page_tag(&p.path) != tag),
            ChooserInput::Toggle { path, active } => {
                // Rows set by `show_states` echo here too; they change nothing.
                let changed = if active {
                    folder_pick::pick(&mut self.selected, &self.used, &path)
                } else {
                    folder_pick::unpick(&mut self.selected, &path)
                };
                if changed {
                    self.show_states();
                }
            }
            ChooserInput::Retry(path) => {
                if let Some(page) = self.pages.iter().find(|p| p.path == path) {
                    page.stack.set_visible_child_name("loading");
                }
                // Ask Online Accounts afresh: the account may have been fixed
                // in Settings meanwhile (a link keeps its failure otherwise).
                if let Some(c) = self.creds.as_mut()
                    && let Some(link) = &c.goa
                {
                    c.goa = Some(link.renewed());
                }
                self.list(&path, &sender);
            }
            ChooserInput::Add => {
                if let Some(creds) = self.creds.clone()
                    && !self.selected.is_empty()
                {
                    let paths = std::mem::take(&mut self.selected).into_iter().collect();
                    let _ = sender.output(ChooserOutput::Picked { creds, paths });
                }
                if let Some(d) = self.dialog.take() {
                    d.close();
                }
            }
            ChooserInput::Closed(generation) if generation == self.generation => {
                self.dialog = None;
                self.nav = None;
                self.add_btn = None;
                self.creds = None;
                self.pages.clear();
                self.selected.clear();
                self.used.clear();
            }
            ChooserInput::Closed(_) => {} // an earlier dialog
        }
    }

    fn update_cmd(&mut self, cmd: ChooserCmd, sender: ComponentSender<Self>, _root: &Self::Root) {
        match cmd {
            ChooserCmd::Used { generation, used } if generation == self.generation => {
                self.used = used;
                // A folder picked before its source turned up is taken now.
                folder_pick::prune(&mut self.selected, &self.used);
                self.show_states();
            }
            ChooserCmd::Listed {
                generation,
                path,
                result,
            } if generation == self.generation => self.fill_page(&path, result, &sender),
            _ => {} // meant for an earlier dialog
        }
    }
}

/// Shows a folder's state on its row: ticked when picked, used or covered,
/// and locked with the reason when it can't be picked (the row still opens
/// the folder).
fn show_state(check: &gtk::CheckButton, row: &adw::ActionRow, state: &FolderState) {
    check.set_active(state.ticked());
    check.set_sensitive(state.pickable());
    row.set_subtitle(&match state {
        FolderState::Used => gettext("Already added"),
        FolderState::IncludedIn(folder) => gtk::glib::markup_escape_text(&gettext_f(
            "Included in {folder}",
            &[("folder", if folder.is_empty() { "/" } else { folder })],
        ))
        .to_string(),
        FolderState::ContainsUsed { first, count: 1 } => gtk::glib::markup_escape_text(&gettext_f(
            "Contains {folder}, already added",
            &[("folder", first)],
        ))
        .to_string(),
        FolderState::ContainsUsed { .. } => gettext("Contains folders already added"),
        FolderState::Free | FolderState::Picked => String::new(),
    });
}

impl FolderChooser {
    fn open(
        &mut self,
        parent: &gtk::Widget,
        creds: Creds,
        title: &str,
        user: String,
        sender: &ComponentSender<Self>,
    ) {
        if let Some(d) = self.dialog.take() {
            d.close();
        }
        self.generation += 1;
        self.selected.clear();
        self.used.clear();
        self.pages.clear();

        let dialog = crate::ui::widgets::form_modal(&gettext("Choose music folders"), 480);
        dialog.set_content_height(600);
        let nav = adw::NavigationView::new();
        {
            let sender = sender.clone();
            nav.connect_popped(move |_, page| {
                if let Some(tag) = page.tag() {
                    sender.input(ChooserInput::Popped(tag.to_string()));
                }
            });
        }
        let outer = adw::ToolbarView::new();
        outer.set_content(Some(&nav));
        let add_btn = gtk::Button::builder()
            .label(add_label(0))
            .sensitive(false)
            .halign(gtk::Align::Center)
            .margin_top(6)
            .margin_bottom(12)
            .css_classes(["pill", "suggested-action"])
            .build();
        {
            let sender = sender.clone();
            add_btn.connect_clicked(move |_| sender.input(ChooserInput::Add));
        }
        outer.add_bottom_bar(&add_btn);
        dialog.set_child(Some(&outer));
        {
            let sender = sender.clone();
            let generation = self.generation;
            dialog.connect_closed(move |_| sender.input(ChooserInput::Closed(generation)));
        }
        dialog.present(Some(parent));

        self.dialog = Some(dialog);
        self.nav = Some(nav);
        self.add_btn = Some(add_btn);

        // The folders already in use, read on a worker: the user ids of this
        // login and of the other sources on the server are asked from the
        // server (once per run), their logins from the keyring or GOA.
        let generation = self.generation;
        let account = creds.goa.as_ref().map(|l| l.account_id().to_string());
        let connection = creds.clone();
        sender.spawn_oneshot_command(move || {
            let sources = Library::open()
                .and_then(|lib| lib.list_sources())
                .unwrap_or_default();
            let uid = if source::has_webdav_source_on(&sources, &connection.base_url) {
                webdav::user_id(&connection).unwrap_or(user)
            } else {
                user // nothing on this server to compare with
            };
            let used = source::used_webdav_folders(
                &sources,
                &connection.base_url,
                &uid,
                account.as_deref(),
                source::webdav_source_uid,
            );
            ChooserCmd::Used { generation, used }
        });
        self.creds = Some(creds);
        self.push_page("", title, sender);
    }

    /// Opens the page of `path` and lists its subfolders.
    fn push_page(&mut self, path: &str, title: &str, sender: &ComponentSender<Self>) {
        let Some(nav) = self.nav.clone() else {
            return;
        };
        if self.pages.iter().any(|p| p.path == path) {
            return; // already open (a double tap)
        }
        let stack = gtk::Stack::builder().vexpand(true).build();
        let spinner = gtk::Spinner::builder()
            .spinning(true)
            .width_request(32)
            .height_request(32)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        stack.add_named(&spinner, Some("loading"));

        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .valign(gtk::Align::Start)
            .margin_top(6)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .css_classes(["boxed-list"])
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        stack.add_named(&scroller, Some("list"));

        let empty = adw::StatusPage::builder()
            .icon_name("folder-symbolic")
            .title(gettext("No subfolders"))
            .css_classes(["compact"])
            .build();
        stack.add_named(&empty, Some("empty"));

        let error = adw::StatusPage::builder()
            .icon_name("network-error-symbolic")
            .title(gettext("Could not load the folders"))
            .css_classes(["compact"])
            .build();
        let retry = gtk::Button::builder()
            .label(gettext("Retry"))
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        {
            let sender = sender.clone();
            let path = path.to_string();
            retry.connect_clicked(move |_| sender.input(ChooserInput::Retry(path.clone())));
        }
        error.set_child(Some(&retry));
        stack.add_named(&error, Some("error"));
        stack.set_visible_child_name("loading");

        let header = adw::HeaderBar::new();
        if path.is_empty() {
            // The root level says what the dialog is for, under it the server.
            header.set_title_widget(Some(&adw::WindowTitle::new(
                &gettext("Choose music folders"),
                title,
            )));
        }
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&stack));
        let page = adw::NavigationPage::builder()
            .title(title)
            .tag(page_tag(path))
            .child(&toolbar)
            .build();
        nav.push(&page);
        self.pages.push(Page {
            path: path.to_string(),
            stack,
            list,
            error,
            rows: Vec::new(),
        });
        self.list(path, sender);
    }

    /// Lists the subfolders of `path` on a worker.
    fn list(&self, path: &str, sender: &ComponentSender<Self>) {
        let Some(creds) = self.creds.clone() else {
            return;
        };
        let generation = self.generation;
        let path = path.to_string();
        sender.spawn_oneshot_command(move || {
            let coupled = creds.goa.is_some();
            let result = webdav::list_folders(&creds, &path)
                .map_err(|e| connection_failure_text(&e, coupled));
            ChooserCmd::Listed {
                generation,
                path,
                result,
            }
        });
    }

    /// Shows the listing of `path` (or why it failed) on its page.
    fn fill_page(
        &mut self,
        path: &str,
        result: Result<Vec<DavFolder>, String>,
        sender: &ComponentSender<Self>,
    ) {
        let Some(page) = self.pages.iter_mut().find(|p| p.path == path) else {
            return; // left meanwhile
        };
        let folders = match result {
            Ok(folders) => folders,
            Err(text) => {
                tracing::info!("Nextcloud folder listing failed: {text}");
                page.error.set_description(Some(&text));
                page.stack.set_visible_child_name("error");
                return;
            }
        };
        while let Some(child) = page.list.first_child() {
            page.list.remove(&child);
        }
        page.rows.clear();
        if folders.is_empty() {
            page.stack.set_visible_child_name("empty");
            return;
        }
        for folder in folders {
            let row = adw::ActionRow::builder()
                .title(gtk::glib::markup_escape_text(&folder.name))
                .activatable(true)
                .build();
            let check = gtk::CheckButton::builder()
                .valign(gtk::Align::Center)
                .tooltip_text(gettext("Add this folder"))
                .build();
            show_state(
                &check,
                &row,
                &folder_pick::state(&folder.path, &self.selected, &self.used),
            );
            {
                let sender = sender.clone();
                let path = folder.path.clone();
                check.connect_toggled(move |c| {
                    sender.input(ChooserInput::Toggle {
                        path: path.clone(),
                        active: c.is_active(),
                    });
                });
            }
            row.add_prefix(&check);
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            {
                let sender = sender.clone();
                let (path, name) = (folder.path.clone(), folder.name.clone());
                row.connect_activated(move |_| {
                    sender.input(ChooserInput::Enter {
                        path: path.clone(),
                        name: name.clone(),
                    });
                });
            }
            page.list.append(&row);
            page.rows.push((folder.path, check, row));
        }
        page.stack.set_visible_child_name("list");
    }

    /// Shows the state of every listed folder (after a pick, an unpick or the
    /// used folders arriving) and the count on the add button.
    fn show_states(&self) {
        for page in &self.pages {
            for (path, check, row) in &page.rows {
                show_state(
                    check,
                    row,
                    &folder_pick::state(path, &self.selected, &self.used),
                );
            }
        }
        self.update_add_button();
    }

    fn update_add_button(&self) {
        if let Some(b) = &self.add_btn {
            b.set_label(&add_label(self.selected.len()));
            b.set_sensitive(!self.selected.is_empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_tags_are_never_empty() {
        assert_eq!(page_tag(""), "folder:");
        assert_eq!(page_tag("/Music"), "folder:/Music");
    }

    #[test]
    fn the_add_button_counts_the_picks() {
        assert_eq!(add_label(0), "Add");
        assert_eq!(add_label(3), "Add (3)");
    }

    #[test]
    fn online_accounts_failures_say_what_to_do_in_settings() {
        let cases = [
            (
                GoaError::AccountRemoved,
                "Account removed in Settings › Online Accounts",
            ),
            (
                GoaError::FilesDisabled,
                "Files switched off in Settings › Online Accounts",
            ),
            (
                GoaError::AttentionNeeded,
                "Sign in again in Settings › Online Accounts",
            ),
            (
                GoaError::UntrustedCertificate,
                "The server's certificate is not trusted",
            ),
            (
                GoaError::Unavailable("x".into()),
                "Online Accounts is not available",
            ),
            (
                GoaError::Password("x".into()),
                "Online Accounts did not hand out the password",
            ),
        ];
        for (e, want) in cases {
            let err = anyhow::Error::new(e);
            assert_eq!(goa_failure_text(&err).as_deref(), Some(want));
            assert_eq!(connection_failure_text(&err, true), want);
        }
        assert_eq!(goa_failure_text(&anyhow::anyhow!("other")), None);
    }

    #[test]
    fn connection_failures_are_named() {
        use crate::core::webdav::DavError;
        let err = |k| anyhow::Error::new(DavError::of_kind(k));
        assert_eq!(
            connection_failure_text(&err(DavFailure::Unauthorized), true),
            "Sign in again in Settings › Online Accounts"
        );
        assert!(
            connection_failure_text(&err(DavFailure::Unauthorized), false).contains("app password")
        );
        assert_eq!(
            connection_failure_text(&err(DavFailure::Certificate), false),
            "The server's certificate is not trusted"
        );
        assert!(connection_failure_text(&err(DavFailure::Unreachable), false).contains("reached"));
        assert!(
            connection_failure_text(&err(DavFailure::Status(404)), false).contains("no longer")
        );
        assert_eq!(
            connection_failure_text(&err(DavFailure::Status(500)), false),
            "PROPFIND failed: test"
        );
        assert_eq!(
            connection_failure_text(&anyhow::anyhow!("odd"), false),
            "odd"
        );
    }
}
