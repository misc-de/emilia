//! Voice memos page. Two tabs:
//! - **Recent**: every memo, newest first (a flat list).
//! - **Category**: a tree — categories sorted alphanumerically, each an
//!   expander holding the memos assigned to it (plus a "General" node for the
//!   unassigned ones). A "+" in the tab bar adds a category; each category node
//!   carries rename/delete actions.
//!
//! Recording itself runs through [`crate::core::mic::MicRecorder`]; the record
//! button lives in the player bar (built in `app.rs`). New memos start
//! uncategorised ("General"); a category is assigned afterwards.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use adw::prelude::*;
use relm4::prelude::*;
use relm4::{adw, gtk};

use crate::core::mic::MicRecorder;
use crate::i18n::{gettext, ngettext_n};
use crate::model::{MemoCategory, MemoItem};
use crate::ui::app::{App, MemoView, Msg, fmt_duration};
use crate::ui::app_dialogs::CtxMsg;
use crate::ui::app_rec_edit::EditMsg;
use crate::ui::app_streaming::StreamMsg;
use crate::ui::widgets::{action_row, detail_box, present_detail};

/// Stand-in category id for the "General" (unassigned) node in
/// [`MemoState::expanded_cats`]; real category ids are positive DB keys.
const GENERAL_CAT: i64 = -1;

/// Memo page state, grouped off the `App` god-object (mirrors `StreamingState`).
pub(crate) struct MemoState {
    /// All memos (newest first); the Recent list shows these flat and the
    /// Category tree groups them by `category_id`.
    pub(crate) memo_items: Vec<MemoItem>,
    /// All categories (for the tree and the assignment menu).
    pub(crate) categories: Vec<MemoCategory>,
    /// Which tab is shown: Recent or Category.
    pub(crate) view: MemoView,
    pub(crate) memos_list: gtk::ListBox,
    /// Play controls of the memo rows, so a play/pause elsewhere flips them
    /// without the list being rebuilt (see [`crate::ui::play_mark::Marks`]).
    pub(crate) marks: crate::ui::play_mark::Marks,
    /// Category ids the user has expanded in the Category tree (the "General"
    /// node uses [`GENERAL_CAT`]). The tree is torn down and rebuilt on every
    /// reload (e.g. after a sort change), so this remembers which expanders were
    /// open and restores them, instead of collapsing everything.
    pub(crate) expanded_cats: Rc<RefCell<HashSet<i64>>>,
    /// Active microphone recording; `None` when idle.
    pub(crate) recorder: Option<MicRecorder>,
    /// Whether a recording is in progress (drives the `#[watch]` player-bar
    /// record button without borrowing the recorder).
    pub(crate) recording: bool,
    /// Live input levels (0.0–1.0) per channel, smoothed for the recording
    /// meter; read by the meter's draw function, written by the poll timeout.
    pub(crate) rec_level_l: Rc<Cell<f32>>,
    pub(crate) rec_level_r: Rc<Cell<f32>>,
    /// Source channel count (1 = mono → a single bar; ≥2 → two bars).
    pub(crate) rec_channels: Rc<Cell<u32>>,
    /// The recording-level meter (horizontal level bars), redrawn each poll tick.
    pub(crate) rec_meter: gtk::DrawingArea,
    /// The running poll timeout while recording; removed on stop.
    rec_tick: Option<gtk::glib::SourceId>,
    /// Title / category an MCP request asked for, applied when the running
    /// recording is saved (a plain button recording leaves it `None`).
    pub(crate) pending_meta: Option<(Option<String>, Option<i64>)>,
    /// Counts recordings, so an automatic stop only ends the one it was armed for.
    pub(crate) rec_generation: u64,
    /// Start of the running recording (Unix seconds).
    pub(crate) rec_started_at: Option<i64>,
}

impl MemoState {
    /// Initial (empty) state. `memos_list` and `rec_meter` are the widgets bound
    /// by `#[local_ref]` in the view macro; the meter's draw function is wired up
    /// here against the shared level/frame cells.
    pub(crate) fn new(memos_list: gtk::ListBox, rec_meter: gtk::DrawingArea) -> Self {
        let rec_level_l = Rc::new(Cell::new(0.0_f32));
        let rec_level_r = Rc::new(Cell::new(0.0_f32));
        let rec_channels = Rc::new(Cell::new(1_u32));
        {
            let (l, r, ch) = (
                rec_level_l.clone(),
                rec_level_r.clone(),
                rec_channels.clone(),
            );
            rec_meter.set_draw_func(move |_, cr, w, h| {
                draw_meter(cr, w, h, l.get(), r.get(), ch.get());
            });
        }
        MemoState {
            memo_items: Vec::new(),
            categories: Vec::new(),
            view: MemoView::Recent,
            memos_list,
            marks: Default::default(),
            expanded_cats: Rc::new(RefCell::new(HashSet::new())),
            recorder: None,
            recording: false,
            rec_level_l,
            rec_level_r,
            rec_channels,
            rec_meter,
            rec_tick: None,
            pending_meta: None,
            rec_generation: 0,
            rec_started_at: None,
        }
    }
}

/// Restores the remembered open/closed state of a category expander and keeps
/// [`MemoState::expanded_cats`] in sync as the user toggles it, so a rebuild
/// (e.g. after a sort change) reopens what was open. Set the state before wiring
/// the handler, so the restore itself doesn't re-enter the borrowed set.
fn bind_expanded(exp: &adw::ExpanderRow, id: i64, set: &Rc<RefCell<HashSet<i64>>>) {
    exp.set_expanded(set.borrow().contains(&id));
    let set = set.clone();
    exp.connect_expanded_notify(move |e| {
        if e.is_expanded() {
            set.borrow_mut().insert(id);
        } else {
            set.borrow_mut().remove(&id);
        }
    });
}

/// Default title for a fresh memo: "Memo DD.MM.YYYY HH:MM" in local time.
pub(crate) fn memo_default_title() -> String {
    let when = gtk::glib::DateTime::now_local()
        .and_then(|d| d.format("%d.%m.%Y %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default();
    if when.is_empty() {
        gettext("Memo")
    } else {
        format!("{} {}", gettext("Memo"), when)
    }
}

/// Unix seconds → "DD.MM.YYYY HH:MM" (local); falls back to the raw value.
fn fmt_datetime(secs: i64) -> String {
    gtk::glib::DateTime::from_unix_local(secs)
        .and_then(|d| d.format("%d.%m.%Y %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_else(|_| secs.to_string())
}

/// Small text-entry prompt (rename / new category). Calls `on_ok` with the
/// trimmed-non-empty input when confirmed.
fn prompt_text(
    root: &adw::ApplicationWindow,
    heading: &str,
    initial: &str,
    ok_label: &str,
    on_ok: impl Fn(String) + 'static,
) {
    let dialog = adw::AlertDialog::new(Some(heading), None);
    let entry = gtk::Entry::builder()
        .text(initial)
        .activates_default(true)
        .build();
    crate::ui::widgets::no_autofocus(&entry);
    dialog.set_extra_child(Some(&entry));
    dialog.add_responses(&[("cancel", &gettext("Cancel")), ("ok", ok_label)]);
    dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("ok"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, resp| {
        if resp == "ok" {
            let t = entry.text().to_string();
            if !t.trim().is_empty() {
                on_ok(t.trim().to_string());
            }
        }
    });
    dialog.present(Some(root));
}

/// Voice-memo messages, dispatched by [`App::update_memo`]. Grouped out of the
/// flat `Msg` enum (see `app.rs`): memo CRUD + the category tree.
#[derive(Debug)]
pub(crate) enum MemoMsg {
    /// A finished recording was finalized off-thread: new file path (`None` =
    /// failed) + its duration. Creates the memo row.
    RecordSaved {
        path: Option<String>,
        duration_ms: i64,
    },
    /// Timed stop of an MCP recording; only ends recording number `generation`.
    AutoStop(u64),
    /// Switch the memo view: Recent list or Category tree.
    SetView(MemoView),
    /// Open a memo's detail dialog (id) – via long press.
    Open(i64),
    /// Rename a memo.
    Rename { id: i64, title: String },
    /// Assign (or clear, with `None`) a memo's category.
    SetCategory { id: i64, category_id: Option<i64> },
    /// Delete a memo (id) – undo toast; deferred to `DeleteConfirmed`.
    Delete(i64),
    /// Actually delete a memo (after the undo toast expires).
    DeleteConfirmed(i64),
    /// Open the "new category" text prompt (the "+" in the tab bar).
    CategoryAddPrompt,
    /// Add a new memo category (confirmed name).
    CategoryAdd(String),
    /// Open a category's detail dialog (id) – via long press / right click.
    OpenCategory(i64),
    /// Rename a memo category.
    CategoryRename { id: i64, name: String },
    /// Delete a category but keep its memos (they fall back to "General").
    CategoryDeleteKeepMemos(i64),
    /// Delete a category together with all its memos (their files included).
    CategoryDeleteWithMemos(i64),
}

impl App {
    /// Dispatch a [`MemoMsg`] (voice memos + categories). Split out of the
    /// monolithic `App::update` match.
    pub(crate) fn update_memo(
        &mut self,
        msg: MemoMsg,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        match msg {
            MemoMsg::RecordSaved { path, duration_ms } => {
                let (title, category_id) = self.memo.pending_meta.take().unwrap_or_default();
                match path {
                    Some(p) => {
                        let title = title
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(memo_default_title);
                        let saved = self.library.add_memo(&p, &title, category_id, duration_ms);
                        self.reload_memos(sender);
                        self.toast(&gettext("Memo saved"));
                        self.publish_memo_event(
                            saved.ok().map(|id| crate::core::mcp::state::SavedMemo {
                                id,
                                title,
                                path: p,
                                duration_ms,
                                category_id,
                            }),
                            None,
                        );
                    }
                    None => {
                        self.toast(&gettext("Recording failed"));
                        self.publish_memo_event(None, Some("recording failed".into()));
                    }
                }
            }
            MemoMsg::AutoStop(generation) => {
                if generation == self.memo.rec_generation && self.memo.recorder.is_some() {
                    self.stop_memo_record(sender);
                }
            }
            MemoMsg::SetView(view) => {
                if self.memo.view != view {
                    self.memo.view = view;
                    self.reload_memos(sender);
                }
            }
            MemoMsg::Open(id) => self.open_memo(root, sender, id),
            MemoMsg::Rename { id, title } => {
                let _ = self.library.rename_memo(id, &title);
                self.reload_memos(sender);
            }
            MemoMsg::SetCategory { id, category_id } => {
                let _ = self.library.set_memo_category(id, category_id);
                self.reload_memos(sender);
            }
            MemoMsg::Delete(id) => {
                self.undo_toast(
                    sender,
                    &gettext("Memo deleted"),
                    Msg::Memo(MemoMsg::DeleteConfirmed(id)),
                );
            }
            MemoMsg::DeleteConfirmed(id) => {
                if let Ok(Some(path)) = self.library.delete_memo(id) {
                    // Only ever delete inside the memo store, whatever the row says.
                    crate::core::sync::remove_file_inside(&path, &[crate::core::mic::memos_dir()]);
                }
                self.reload_memos(sender);
            }
            MemoMsg::CategoryAddPrompt => self.prompt_new_memo_category(root, sender),
            MemoMsg::CategoryAdd(name) => {
                let _ = self.library.add_memo_category(&name);
                self.reload_memo_categories(sender);
            }
            MemoMsg::OpenCategory(id) => self.open_memo_category(root, sender, id),
            MemoMsg::CategoryRename { id, name } => {
                let _ = self.library.rename_memo_category(id, &name);
                self.reload_memo_categories(sender);
            }
            MemoMsg::CategoryDeleteKeepMemos(id) => {
                let _ = self.library.delete_memo_category(id);
                self.reload_memo_categories(sender);
                self.toast(&gettext("Category removed"));
            }
            MemoMsg::CategoryDeleteWithMemos(id) => {
                if let Ok(paths) = self.library.delete_memo_category_with_memos(id) {
                    let store = [crate::core::mic::memos_dir()];
                    for p in paths {
                        crate::core::sync::remove_file_inside(&p, &store);
                    }
                }
                self.reload_memo_categories(sender);
                self.toast(&gettext("Category removed"));
            }
        }
    }

    // ---- Recording ----

    /// Player-bar record button: start a new recording or stop the running one.
    pub(crate) fn toggle_memo_record(&mut self, sender: &ComponentSender<Self>) {
        if self.memo.recorder.is_some() {
            self.stop_memo_record(sender);
        } else {
            let _ = self.start_memo_record();
        }
    }

    /// Starts a recording; the error text when the microphone would not open.
    fn start_memo_record(&mut self) -> Result<(), String> {
        match MicRecorder::start(&crate::core::mic::memos_dir()) {
            Ok(rec) => {
                self.start_rec_meter(rec.level_handle());
                self.memo.recorder = Some(rec);
                self.memo.recording = true;
                self.memo.rec_generation += 1;
                self.memo.rec_started_at = Some(crate::core::sync::now_unix() as i64);
                self.toast(&gettext("Recording …"));
                Ok(())
            }
            Err(e) => {
                tracing::warn!("Starting the microphone failed: {e}");
                self.toast(&gettext("Microphone not available"));
                Err(e.to_string())
            }
        }
    }

    /// MCP: start a recording, optionally stopping itself after `stop_after_s`
    /// and saving under `title` / `category_id`. Reports the outcome through the
    /// MCP snapshot.
    pub(crate) fn mcp_start_memo(
        &mut self,
        sender: &ComponentSender<Self>,
        stop_after_s: Option<u32>,
        title: Option<String>,
        category_id: Option<i64>,
    ) {
        if self.memo.recorder.is_some() {
            self.publish_memo_event(None, Some("a memo is already being recorded".into()));
            return;
        }
        if let Err(e) = self.start_memo_record() {
            self.publish_memo_event(None, Some(format!("microphone not available: {e}")));
            return;
        }
        self.memo.pending_meta = Some((title, category_id));
        if let Some(secs) = stop_after_s {
            let (generation, sender) = (self.memo.rec_generation, sender.clone());
            gtk::glib::timeout_add_seconds_local_once(secs, move || {
                sender.input(Msg::Memo(MemoMsg::AutoStop(generation)));
            });
        }
        self.publish_memo_event(None, None);
    }

    /// MCP: stop the running recording; the save arrives as `RecordSaved`.
    pub(crate) fn mcp_stop_memo(
        &mut self,
        sender: &ComponentSender<Self>,
        title: Option<String>,
        category_id: Option<i64>,
    ) {
        if self.memo.recorder.is_none() {
            self.publish_memo_event(None, Some("no memo is being recorded".into()));
            return;
        }
        let (old_title, old_cat) = self.memo.pending_meta.take().unwrap_or_default();
        self.memo.pending_meta = Some((title.or(old_title), category_id.or(old_cat)));
        self.stop_memo_record(sender);
    }

    /// Bumps the MCP memo event counter with the outcome of the latest action.
    fn publish_memo_event(
        &self,
        saved: Option<crate::core::mcp::state::SavedMemo>,
        error: Option<String>,
    ) {
        if let Ok(mut np) = self.mcp.now.lock() {
            np.memo_seq += 1;
            if saved.is_some() {
                np.last_memo = saved;
            }
            np.memo_error = error;
        }
        self.publish_now_playing();
    }

    /// Polls the live mic level (~30 fps) and redraws the meter while recording.
    /// Fast attack / slow release keeps the bars lively without flicker.
    fn start_rec_meter(&mut self, handle: crate::core::mic::MicLevel) {
        self.stop_rec_meter();
        let (left, right, channels, meter) = (
            self.memo.rec_level_l.clone(),
            self.memo.rec_level_r.clone(),
            self.memo.rec_channels.clone(),
            self.memo.rec_meter.clone(),
        );
        let id = gtk::glib::timeout_add_local(std::time::Duration::from_millis(33), move || {
            let (raw_l, raw_r, ch) = handle.read();
            // Jump up instantly, ease down gently — per channel.
            let smooth = |cell: &Rc<Cell<f32>>, raw: f32| {
                let prev = cell.get();
                cell.set(if raw > prev {
                    raw
                } else {
                    prev * 0.80 + raw * 0.20
                });
            };
            smooth(&left, raw_l);
            smooth(&right, raw_r);
            channels.set(ch);
            meter.queue_draw();
            gtk::glib::ControlFlow::Continue
        });
        self.memo.rec_tick = Some(id);
    }

    /// Stops the meter poll and clears the levels so the next recording starts flat.
    fn stop_rec_meter(&mut self) {
        if let Some(id) = self.memo.rec_tick.take() {
            id.remove();
        }
        self.memo.rec_level_l.set(0.0);
        self.memo.rec_level_r.set(0.0);
        self.memo.rec_meter.queue_draw();
    }

    /// Stops the recording and finalizes the file off-thread (the EOS wait would
    /// otherwise block the UI); the result arrives as [`Msg::MemoRecordSaved`].
    fn stop_memo_record(&mut self, sender: &ComponentSender<Self>) {
        let Some(rec) = self.memo.recorder.take() else {
            return;
        };
        self.memo.recording = false;
        self.memo.rec_started_at = None;
        self.stop_rec_meter();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(rec.stop());
        });
        let sender = sender.clone();
        gtk::glib::spawn_future_local(async move {
            let (path, duration_ms) = match rx.recv().await {
                Ok(Ok((p, d))) => (Some(p.to_string_lossy().into_owned()), d),
                Ok(Err(e)) => {
                    tracing::warn!("Finalizing the memo failed: {e}");
                    (None, 0)
                }
                Err(_) => (None, 0),
            };
            sender.input(Msg::Memo(MemoMsg::RecordSaved { path, duration_ms }));
        });
    }

    // ---- List + categories ----

    /// Reloads the categories from the DB, then rebuilds the list/tree.
    pub(crate) fn reload_memo_categories(&mut self, sender: &ComponentSender<Self>) {
        self.memo.categories = self.library.memo_categories().unwrap_or_default();
        self.reload_memos(sender);
    }

    /// Rebuilds the memo list for the current view (Recent flat list, or the
    /// Category tree).
    pub(crate) fn reload_memos(&mut self, sender: &ComponentSender<Self>) {
        self.memo.memo_items = self.library.memos().unwrap_or_default();

        // Backfill the playback length for rows stored without one. Use the
        // decode-based probe, not lofty's header read: memos are short Ogg/Opus
        // clips whose headers make lofty report 0 (which is what left these rows
        // at 0 in the first place).
        for m in &mut self.memo.memo_items {
            if m.duration_ms <= 0
                && let Some(ms) =
                    crate::core::scanner::probe_duration_ms(std::path::Path::new(&m.path))
            {
                let _ = self.library.set_memo_duration(m.id, ms);
                m.duration_ms = ms;
            }
        }
        // Apply the section's chosen sort (drives the Recent list and the order
        // of memos within each category in the tree).
        self.sort_memos();

        while let Some(child) = self.memo.memos_list.first_child() {
            self.memo.memos_list.remove(&child);
        }
        // The controls of the old rows are gone with them.
        self.memo.marks.clear();

        match self.memo.view {
            MemoView::Recent => {
                // Alphabetical headings (by name) for the flat Recent list; none
                // for the date/length sorts or when grouping is off.
                *self.libview.memo_headers.borrow_mut() = self.memo_section_headers();
                for m in &self.memo.memo_items {
                    let row = self.build_memo_row(m, sender, true);
                    self.memo.memos_list.append(&row);
                }
            }
            MemoView::Category => {
                // The category tree is its own grouping → no alphabetical headings.
                *self.libview.memo_headers.borrow_mut() = None;
                self.build_memo_tree(sender);
            }
        }
        self.memo.memos_list.invalidate_headers();
    }

    /// Builds the Category tree: a "General" node for unassigned memos (only if
    /// any) followed by the categories sorted alphanumerically, each an expander
    /// of its assigned memos.
    fn build_memo_tree(&self, sender: &ComponentSender<Self>) {
        // General (unassigned) first, if there are any.
        let unassigned: Vec<MemoItem> = self
            .memo
            .memo_items
            .iter()
            .filter(|m| m.category_id.is_none())
            .cloned()
            .collect();
        if !unassigned.is_empty() {
            let exp = adw::ExpanderRow::builder()
                .title(gettext("General"))
                .build();
            exp.add_suffix(&count_label(unassigned.len()));
            for m in &unassigned {
                exp.add_row(&self.build_memo_row(m, sender, false));
            }
            bind_expanded(&exp, GENERAL_CAT, &self.memo.expanded_cats);
            self.memo.memos_list.append(&exp);
        }

        let mut cats = self.memo.categories.clone();
        cats.sort_by_key(|c| c.name.to_lowercase());
        for c in cats {
            let items: Vec<MemoItem> = self
                .memo
                .memo_items
                .iter()
                .filter(|m| m.category_id == Some(c.id))
                .cloned()
                .collect();
            let exp = adw::ExpanderRow::builder()
                .title(gtk::glib::markup_escape_text(&c.name))
                .build();
            exp.add_suffix(&count_label(items.len()));
            for m in &items {
                exp.add_row(&self.build_memo_row(m, sender, false));
            }
            bind_expanded(&exp, c.id, &self.memo.expanded_cats);
            // Long press (touch) / right click (mouse) → category detail dialog.
            // Only real categories carry this; the "General" node above is a label
            // for the unassigned memos and cannot be edited or removed.
            let cid = c.id;
            crate::ui::app::on_secondary_click(&exp, {
                let sender = sender.clone();
                move || sender.input(Msg::Memo(MemoMsg::OpenCategory(cid)))
            });
            crate::ui::app::on_long_press(&exp, {
                let sender = sender.clone();
                move || sender.input(Msg::Memo(MemoMsg::OpenCategory(cid)))
            });
            self.memo.memos_list.append(&exp);
        }
    }

    /// One memo row: title + (date, optional category, duration), a play button,
    /// tap to play, long press for the detail dialog. `show_category` adds the
    /// category name to the subtitle (used in the flat Recent list, redundant in
    /// the tree).
    fn build_memo_row(
        &self,
        m: &MemoItem,
        sender: &ComponentSender<Self>,
        show_category: bool,
    ) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(gtk::glib::markup_escape_text(&m.title))
            .activatable(true)
            .build();
        // Note: no "emilia-flush" here on purpose — the default row padding gives
        // the prefix icon the same gap from the frame as the suffixes on the right.
        let mut sub: Vec<String> = vec![fmt_datetime(m.recorded_at)];
        if show_category
            && let Some(name) = m.category_id.and_then(|cid| {
                self.memo
                    .categories
                    .iter()
                    .find(|c| c.id == cid)
                    .map(|c| c.name.clone())
            })
        {
            sub.push(name);
        }
        row.set_subtitle(&gtk::glib::markup_escape_text(&sub.join(" · ")));
        row.add_prefix(&gtk::Image::from_icon_name(
            "audio-input-microphone-symbolic",
        ));
        // Duration + play button grouped so the runtime sits directly to the
        // left of the play button (reuses the recording playback path — both are
        // files).
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        controls.set_valign(gtk::Align::Center);
        if m.duration_ms > 0 {
            let dur = gtk::Label::new(Some(&fmt_duration(m.duration_ms)));
            dur.set_valign(gtk::Align::Center);
            dur.set_css_classes(&["dim-label", "numeric"]);
            controls.append(&dur);
        }
        // A memo that is the one playing shows a pause icon, like a track does
        // in every other list; `play_recording` already toggles pause/resume for
        // the file that is loaded, so the button matches what pressing it does.
        let play_btn = crate::ui::play_mark::button(
            &gettext("Play"),
            self.entry_is_active("track", &m.path, None),
            self.mini.playing,
        );
        self.memo.marks.add(
            crate::ui::app_favorites::mark_key("track", &m.path),
            &play_btn,
        );
        {
            let sender = sender.clone();
            let path = m.path.clone();
            play_btn.connect_clicked(move |_| {
                sender.input(Msg::Stream(StreamMsg::PlayRecording(path.clone())))
            });
        }
        controls.append(&play_btn);
        row.add_suffix(&controls);
        {
            let sender = sender.clone();
            let path = m.path.clone();
            row.connect_activated(move |_| {
                sender.input(Msg::Stream(StreamMsg::PlayRecording(path.clone())))
            });
        }
        // Long press (touch) / right click (mouse) → detail dialog.
        crate::ui::app::on_secondary_click(&row, {
            let sender = sender.clone();
            let id = m.id;
            move || sender.input(Msg::Memo(MemoMsg::Open(id)))
        });
        crate::ui::app::on_long_press(&row, {
            let sender = sender.clone();
            let id = m.id;
            move || sender.input(Msg::Memo(MemoMsg::Open(id)))
        });
        row
    }

    /// "+" in the tab bar: prompt for a new category name.
    pub(crate) fn prompt_new_memo_category(
        &self,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
    ) {
        let sender = sender.clone();
        prompt_text(
            root,
            &gettext("New category"),
            "",
            &gettext("Add"),
            move |name| sender.input(Msg::Memo(MemoMsg::CategoryAdd(name))),
        );
    }

    /// Detail dialog of a memo: metadata, category assignment, and the
    /// play/edit/rename/delete actions. Reached via long press in the list.
    pub(crate) fn open_memo(
        &self,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
        id: i64,
    ) {
        let Some(m) = self.memo.memo_items.iter().find(|m| m.id == id).cloned() else {
            return;
        };
        let dialog = adw::Dialog::builder().title(&m.title).build();
        self.adapt_detail_dialog(&dialog);
        let content = detail_box();

        // Header.
        let info = adw::PreferencesGroup::new();
        let head = adw::ActionRow::builder()
            .title(gtk::glib::markup_escape_text(&m.title))
            .build();
        let cat_name = m
            .category_id
            .and_then(|cid| {
                self.memo
                    .categories
                    .iter()
                    .find(|c| c.id == cid)
                    .map(|c| c.name.clone())
            })
            .unwrap_or_else(|| gettext("General"));
        head.set_subtitle(&gtk::glib::markup_escape_text(&cat_name));
        head.add_prefix(&gtk::Image::from_icon_name(
            "audio-input-microphone-symbolic",
        ));
        info.add(&head);
        content.append(&info);

        // Metadata.
        let details = adw::PreferencesGroup::new();
        let info_row = |label: &str, value: &str| {
            let r = adw::ActionRow::builder().title(label).build();
            r.set_subtitle(&gtk::glib::markup_escape_text(value));
            r.add_css_class("property");
            r
        };
        details.add(&info_row(
            &gettext("Recorded"),
            &fmt_datetime(m.recorded_at),
        ));
        if m.duration_ms > 0 {
            details.add(&info_row(&gettext("Length"), &fmt_duration(m.duration_ms)));
        }
        content.append(&details);

        // Category assignment as a pulldown (AdwComboRow), like the song
        // properties: General + one entry per category, single-select.
        let catgrp = adw::PreferencesGroup::new();
        let mut option_ids: Vec<Option<i64>> = vec![None];
        let mut labels: Vec<String> = vec![gettext("General")];
        for c in &self.memo.categories {
            option_ids.push(Some(c.id));
            labels.push(c.name.clone());
        }
        let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let selected = option_ids
            .iter()
            .position(|o| *o == m.category_id)
            .unwrap_or(0) as u32;
        let combo = adw::ComboRow::builder()
            .title(gettext("Category"))
            .model(&gtk::StringList::new(&label_refs))
            .selected(selected)
            .build();
        {
            let sender = sender.clone();
            combo.connect_selected_notify(move |c| {
                let category_id = option_ids.get(c.selected() as usize).copied().flatten();
                sender.input(Msg::Memo(MemoMsg::SetCategory { id, category_id }));
            });
        }
        catgrp.add(&combo);
        content.append(&catgrp);

        // Actions.
        let actions = adw::PreferencesGroup::new();
        let play = action_row(&gettext("Play"), "media-playback-start-symbolic");
        {
            let (sender, dialog, path) = (sender.clone(), dialog.clone(), m.path.clone());
            play.connect_activated(move |_| {
                sender.input(Msg::Stream(StreamMsg::PlayRecording(path.clone())));
                dialog.close();
            });
        }
        actions.add(&play);
        let edit = action_row(&gettext("Edit"), "document-edit-symbolic");
        {
            let (sender, dialog) = (sender.clone(), dialog.clone());
            edit.connect_activated(move |_| {
                sender.input(Msg::Edit(EditMsg::EditMemo(id)));
                dialog.close();
            });
        }
        actions.add(&edit);
        let rename = action_row(&gettext("Rename"), "text-editor-symbolic");
        {
            let (sender, dialog, root, cur) = (
                sender.clone(),
                dialog.clone(),
                root.clone(),
                m.title.clone(),
            );
            rename.connect_activated(move |_| {
                dialog.close();
                let sender = sender.clone();
                prompt_text(
                    &root,
                    &gettext("Rename memo"),
                    &cur,
                    &gettext("Rename"),
                    move |title| sender.input(Msg::Memo(MemoMsg::Rename { id, title })),
                );
            });
        }
        actions.add(&rename);
        // Share the memo (audio + title + category) over device sync.
        let share = action_row(&gettext("Share"), "emilia-share-symbolic");
        {
            let (sender, dialog) = (sender.clone(), dialog.clone());
            share.connect_activated(move |_| {
                sender.input(Msg::Ctx(CtxMsg::ShareItems(Box::new(
                    crate::core::sync::share::Selection {
                        memos: vec![id],
                        ..Default::default()
                    },
                ))));
                dialog.close();
            });
        }
        actions.add(&share);
        let remove = action_row(&gettext("Delete memo"), "user-trash-symbolic");
        {
            let sender = sender.clone();
            let (overlay, dialog) = (self.toast_overlay.clone(), dialog.clone());
            remove.connect_activated(move |_| {
                dialog.close();
                crate::ui::app::confirm_destructive(
                    &overlay,
                    &gettext("Delete this memo?"),
                    &gettext("Delete"),
                    sender.clone(),
                    Msg::Memo(MemoMsg::Delete(id)),
                );
            });
        }
        actions.add(&remove);
        content.append(&actions);

        present_detail(&dialog, &content, root);
    }

    /// Detail dialog of a memo category: metadata (creation date, memo count),
    /// rename, and remove (with the two-step delete flow). Reached via long
    /// press / right click on a category node in the Category tree.
    pub(crate) fn open_memo_category(
        &self,
        root: &adw::ApplicationWindow,
        sender: &ComponentSender<Self>,
        id: i64,
    ) {
        let Some(c) = self.memo.categories.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        let count = self
            .memo
            .memo_items
            .iter()
            .filter(|m| m.category_id == Some(id))
            .count();

        let dialog = adw::Dialog::builder().title(&c.name).build();
        self.adapt_detail_dialog(&dialog);
        let content = detail_box();

        // Header: just the memo count — the category name is already the dialog
        // title, so repeating it as the row's primary text would be redundant.
        let info = adw::PreferencesGroup::new();
        let head = adw::ActionRow::builder()
            .title(ngettext_n("{n} memo", "{n} memos", count as u32))
            .build();
        head.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));
        info.add(&head);
        content.append(&info);

        // Metadata: creation date (only if known — older rows may lack it).
        if let Some(created) = c.created_at {
            let details = adw::PreferencesGroup::new();
            let row = adw::ActionRow::builder().title(gettext("Created")).build();
            row.set_subtitle(&fmt_datetime(created));
            row.add_css_class("property");
            details.add(&row);
            content.append(&details);
        }

        // Actions: rename + remove.
        let actions = adw::PreferencesGroup::new();
        let rename = action_row(&gettext("Rename"), "text-editor-symbolic");
        {
            let (sender, dialog, root, cur) =
                (sender.clone(), dialog.clone(), root.clone(), c.name.clone());
            rename.connect_activated(move |_| {
                dialog.close();
                let sender = sender.clone();
                prompt_text(
                    &root,
                    &gettext("Rename category"),
                    &cur,
                    &gettext("Rename"),
                    move |name| sender.input(Msg::Memo(MemoMsg::CategoryRename { id, name })),
                );
            });
        }
        actions.add(&rename);
        let remove = action_row(&gettext("Remove category"), "user-trash-symbolic");
        {
            let (sender, dialog, root) = (sender.clone(), dialog.clone(), root.clone());
            remove.connect_activated(move |_| {
                dialog.close();
                confirm_remove_category(&root, &sender, id, count);
            });
        }
        actions.add(&remove);
        content.append(&actions);

        present_detail(&dialog, &content, root);
    }
}

/// Two-step delete confirmation for a category. First asks whether to delete at
/// all; if the category still holds memos, a second dialog asks whether the
/// memos should be deleted too or kept (moved to "General").
fn confirm_remove_category(
    root: &adw::ApplicationWindow,
    sender: &ComponentSender<App>,
    id: i64,
    count: usize,
) {
    let first = adw::AlertDialog::new(Some(&gettext("Delete this category?")), None);
    first.add_response("cancel", &gettext("Cancel"));
    first.add_response("ok", &gettext("Delete"));
    first.set_response_appearance("ok", adw::ResponseAppearance::Destructive);
    first.set_default_response(Some("cancel"));
    first.set_close_response("cancel");
    let sender = sender.clone();
    let parent = root.clone();
    first.connect_response(None, move |_, resp| {
        if resp != "ok" {
            return;
        }
        // No memos → nothing to ask, just remove the (empty) category.
        if count == 0 {
            sender.input(Msg::Memo(MemoMsg::CategoryDeleteKeepMemos(id)));
            return;
        }
        // Memos present → ask whether to delete them too or keep them (General).
        let body = ngettext_n(
            "The category contains {n} memo. Delete it too, or move it to General?",
            "The category contains {n} memos. Delete them too, or move them to General?",
            count as u32,
        );
        let second = adw::AlertDialog::new(Some(&gettext("Delete the memos too?")), Some(&body));
        second.add_response("cancel", &gettext("Cancel"));
        second.add_response("general", &gettext("Move to General"));
        second.add_response("delete", &gettext("Delete memos"));
        second.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        second.set_default_response(Some("general"));
        second.set_close_response("cancel");
        let sender = sender.clone();
        second.connect_response(None, move |_, resp| match resp {
            "general" => sender.input(Msg::Memo(MemoMsg::CategoryDeleteKeepMemos(id))),
            "delete" => sender.input(Msg::Memo(MemoMsg::CategoryDeleteWithMemos(id))),
            _ => {}
        });
        second.present(Some(&parent));
    });
    first.present(Some(root));
}

/// Draws the recording level meter like a hardware audio meter: a horizontal
/// bar that fills from the left with the live input level, coloured
/// green→yellow→red along its length. Mono shows a single bar; stereo shows two
/// stacked bars (left over right). The fill clips a fixed full-width gradient,
/// so a point's colour is constant (low level = green only, loud = into the red).
fn draw_meter(cr: &gtk::cairo::Context, w: i32, h: i32, left: f32, right: f32, channels: u32) {
    let (w, h) = (w as f64, h as f64);
    if channels >= 2 {
        let gap = 3.0;
        let bar_h = ((h - gap) / 2.0).max(2.0);
        draw_level_bar(cr, w, 0.0, bar_h, left as f64);
        draw_level_bar(cr, w, bar_h + gap, bar_h, right as f64);
    } else {
        // Mono: a single, vertically centred bar (one channel → one bar).
        let bar_h = (h * 0.55).clamp(6.0, h);
        draw_level_bar(cr, w, (h - bar_h) / 2.0, bar_h, left as f64);
    }
}

/// One horizontal meter bar of width `w`, height `h` at vertical offset `y`,
/// filled to `level` (0.0–1.0) over a dim track.
fn draw_level_bar(cr: &gtk::cairo::Context, w: f64, y: f64, h: f64, level: f64) {
    let level = level.clamp(0.0, 1.0);
    // Dim track behind the bar.
    cr.rectangle(0.0, y, w, h);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.10);
    let _ = cr.fill();
    if level <= 0.0 {
        return;
    }
    // Green→yellow→red gradient fixed over the FULL width, drawn only up to the
    // level — so each position keeps its colour instead of stretching.
    let grad = gtk::cairo::LinearGradient::new(0.0, 0.0, w, 0.0);
    grad.add_color_stop_rgb(0.0, 0.18, 0.78, 0.35); // green
    grad.add_color_stop_rgb(0.55, 0.85, 0.80, 0.20); // yellow
    grad.add_color_stop_rgb(0.78, 0.95, 0.55, 0.15); // orange
    grad.add_color_stop_rgb(1.0, 0.90, 0.22, 0.20); // red
    let _ = cr.set_source(&grad);
    cr.rectangle(0.0, y, (w * level).max(1.0), h);
    let _ = cr.fill();
}

/// A small dim count label (suffix on a category expander).
fn count_label(n: usize) -> gtk::Label {
    let label = gtk::Label::new(Some(&n.to_string()));
    label.set_valign(gtk::Align::Center);
    label.set_css_classes(&["dim-label", "numeric"]);
    label
}
