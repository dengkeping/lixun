//! Hand-picked work sessions. Only the daemon resolves a saved reference
//! into an action, including a fresh check just before opening documents.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::gdk::{Key, ModifierType};
use gtk::prelude::*;
use lixun_core::{Action, Hit};
use lixun_ipc::{
    Request, Response, SessionSuggestion, WorkSession, WorkSessionCommand as Command,
    WorkSessionEntry, WorkSessionSummary, can_reopen,
};

use crate::ipc::request_async;
use crate::item_panel::{self, Contents, line, set_line};
use crate::window::LauncherController;

pub(crate) const SHORTCUT: &str = "<Control><Shift>w";

pub(crate) fn install(
    app: &gtk::Application,
    entry: &gtk::Entry,
    open: Rc<Cell<u32>>,
    controller: &Rc<LauncherController>,
) {
    item_panel::install(
        app,
        entry,
        open,
        controller,
        "work-sessions",
        false,
        |pop, entry, controller| {
            controller.work_sessions.set(Some(pop));
            let anchor = controller
                .selected_result()
                .filter(|hit| can_reopen(&hit.action));
            Some(Panel::new(pop, entry, anchor))
        },
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Restore {
    One(u64),
    All,
}

enum Intent {
    Review,
    Restore(Restore),
    Added(String),
    Suggest,
}

fn available(item: &WorkSessionEntry) -> Option<&Hit> {
    item.hit.as_ref().filter(|hit| can_reopen(&hit.action))
}

fn ready(item: &WorkSessionEntry) -> bool {
    !item.changed && available(item).is_some()
}

// A second client may have edited the session or a source may have
// refreshed while this panel was visible. Only launch reviewed targets.
fn planned_actions(
    shown: &WorkSession,
    fresh: &WorkSession,
    restore: Restore,
) -> Vec<(Action, Option<String>)> {
    if fresh.name != shown.name {
        return vec![];
    }
    shown
        .entries
        .iter()
        .filter_map(|before| {
            match restore {
                Restore::One(key) if before.key != key => return None,
                Restore::All if !ready(before) => return None,
                _ => {}
            }
            let after = fresh.entries.iter().find(|entry| entry.key == before.key)?;
            let (a, b) = (available(before)?, available(after)?);
            (before.changed == after.changed
                && before.payload_digest == after.payload_digest
                && a.id == b.id
                && a.source_instance == b.source_instance
                && a.timestamp == b.timestamp
                && a.size == b.size
                && a.action == b.action)
                .then(|| (b.action.clone(), after.payload_digest.clone()))
        })
        .collect()
}

fn item_row(item: &WorkSessionEntry) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let (title, subtitle) = match available(item) {
        Some(hit) => (hit.title.as_str(), hit.subtitle.as_str()),
        None => ("Unavailable item", "Hidden, missing or no longer indexed"),
    };
    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let name = line(title);
    name.add_css_class("heading");
    heading.append(&name);
    if item.changed && available(item).is_some() {
        let changed = gtk::Label::new(Some("Changed"));
        changed.add_css_class("removed");
        heading.append(&changed);
    }
    row.append(&heading);
    let detail = line(subtitle);
    detail.add_css_class("lixun-subtitle");
    row.append(&detail);
    row
}

fn suggestion_row(item: &SessionSuggestion) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let title = line(&item.title);
    title.add_css_class("heading");
    row.append(&title);
    row.append(&line(&item.explanation()));
    if !item.subtitle.is_empty() {
        let detail = line(&item.subtitle);
        detail.add_css_class("lixun-subtitle");
        row.append(&detail);
    }
    row
}

fn count_label(count: usize) -> String {
    if count == 1 {
        "1 item".into()
    } else {
        format!("{count} items")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Sessions,
    Items,
    Suggestions { previous: usize },
    Rename,
    Delete,
}

struct Panel {
    pop: glib::WeakRef<gtk::Popover>,
    host: glib::WeakRef<gtk::Entry>,
    anchor: Option<Hit>,
    mode: Cell<Mode>,
    busy: Cell<bool>,
    dismissed: Cell<bool>,
    sessions: RefCell<Vec<WorkSessionSummary>>,
    current: RefCell<Option<WorkSession>>,
    suggestions: RefCell<Vec<SessionSuggestion>>,
    title: gtk::Label,
    subtitle: gtk::Label,
    tools: gtk::Box,
    list: gtk::ListBox,
    pages: gtk::Stack,
    empty: gtk::Label,
    empty_hint: gtk::Label,
    notice: gtk::Label,
    footer: gtk::Box,
    name: gtk::Entry,
    open_selected: gtk::Button,
    suggest_items: gtk::Button,
    primary: gtk::Button,
    secondary: gtk::Button,
    back: gtk::Button,
}

impl Contents for Panel {
    fn present(self: &Rc<Self>) {
        self.back.grab_focus();
        self.request(Command::List, None);
    }

    fn dismissed(&self) {
        self.dismissed.set(true);
    }
}

impl Panel {
    fn new(pop: &gtk::Popover, host: &gtk::Entry, anchor: Option<Hit>) -> Rc<Self> {
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let title = line("Work sessions");
        title.add_css_class("heading");
        let subtitle = line("");
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        tools.set_height_request(36);
        let list = gtk::ListBox::builder()
            .activate_on_single_click(false)
            .selection_mode(gtk::SelectionMode::Single)
            .show_separators(true)
            .build();
        let pages = gtk::Stack::new();
        let placeholder = gtk::Box::new(gtk::Orientation::Vertical, 8);
        placeholder.set_valign(gtk::Align::Center);
        let icon = gtk::Image::from_icon_name("folder-new-symbolic");
        icon.set_pixel_size(34);
        icon.add_css_class("added");
        placeholder.append(&icon);
        let empty = gtk::Label::new(Some("Loading sessions…"));
        empty.add_css_class("heading");
        let empty_hint = gtk::Label::new(None);
        empty_hint.add_css_class("lixun-subtitle");
        empty_hint.set_wrap(true);
        empty_hint.set_justify(gtk::Justification::Center);
        placeholder.append(&empty);
        placeholder.append(&empty_hint);
        pages.add_named(&placeholder, Some("empty"));
        let scroll = gtk::ScrolledWindow::builder()
            .width_request(490)
            .min_content_height(218)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .has_frame(true)
            .child(&list)
            .build();
        pages.add_named(&scroll, Some("list"));
        let notice = line("");
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let back = gtk::Button::with_label("Close");
        let suggest_items = gtk::Button::with_label("Suggestions (S)");
        suggest_items.set_visible(false);
        let primary = gtk::Button::with_label("View items");
        let secondary = gtk::Button::with_label("Add to session");
        secondary.set_visible(false);
        primary.set_sensitive(false);
        secondary.set_sensitive(false);
        footer.append(&back);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        footer.append(&spacer);
        footer.append(&suggest_items);
        footer.append(&secondary);
        footer.append(&primary);
        body.append(&title);
        body.append(&subtitle);
        body.append(&tools);
        body.append(&pages);
        body.append(&notice);
        body.append(&footer);
        pop.set_child(Some(&body));
        let name = gtk::Entry::builder()
            .placeholder_text("New session name")
            .max_length(80)
            .hexpand(true)
            .build();
        let panel = Rc::new(Self {
            pop: pop.downgrade(),
            host: host.downgrade(),
            anchor,
            mode: Cell::new(Mode::Sessions),
            busy: Cell::new(false),
            dismissed: Cell::new(false),
            sessions: RefCell::default(),
            current: RefCell::default(),
            suggestions: RefCell::default(),
            title,
            subtitle,
            tools,
            list,
            pages,
            empty,
            empty_hint,
            notice,
            footer,
            name,
            open_selected: gtk::Button::with_label("Open selected"),
            suggest_items,
            primary,
            secondary,
            back,
        });
        panel.connect(pop);
        panel
    }

    fn connect(self: &Rc<Self>, pop: &gtk::Popover) {
        self.on_button(&self.back, Self::back);
        self.on_button(&self.open_selected, Self::open_row);
        self.on_button(&self.suggest_items, Self::suggest);
        self.on_button(&self.primary, Self::primary_action);
        self.on_button(&self.secondary, Self::secondary_action);
        let weak = Rc::downgrade(self);
        self.name.connect_activate(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.submit_name();
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_selected(move |_, _| {
            if let Some(panel) = weak.upgrade() {
                panel.update_selection();
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |list, row| {
            if let Some(panel) = weak.upgrade() {
                list.select_row(Some(row));
                panel.open_row();
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(panel) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if panel.key(key, state & gtk::accelerator_get_default_mod_mask()) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        pop.add_controller(keys);
    }

    fn key(self: &Rc<Self>, key: Key, state: ModifierType) -> bool {
        if key == Key::Escape {
            self.back();
            return true;
        }
        if self.busy.get() {
            return true;
        }
        let in_list = self.list.selected_row().is_some_and(|row| row.has_focus());
        match (self.mode.get(), key.to_lower(), state) {
            (Mode::Sessions, Key::n, ModifierType::CONTROL_MASK) if self.anchor.is_some() => {
                self.name.grab_focus();
            }
            (Mode::Items, Key::Return | Key::KP_Enter, ModifierType::CONTROL_MASK) => {
                self.primary_action()
            }
            (Mode::Sessions, Key::a, mods) if mods.is_empty() && in_list => self.secondary_action(),
            (Mode::Items, Key::Delete, mods) if mods.is_empty() && in_list => {
                self.secondary_action()
            }
            (Mode::Items, Key::F2, mods) if mods.is_empty() => self.edit(Mode::Rename),
            (Mode::Items, Key::s, mods) if mods.is_empty() => self.suggest(),
            (Mode::Suggestions { .. }, Key::a, mods) if mods.is_empty() && in_list => {
                self.primary_action()
            }
            (Mode::Suggestions { .. }, Key::Return | Key::KP_Enter, mods) if !mods.is_empty() => {}
            _ => return false,
        }
        true
    }

    fn on_button(self: &Rc<Self>, button: &gtk::Button, action: fn(&Rc<Self>)) {
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade()
                && !panel.busy.get()
            {
                action(&panel);
            }
        });
    }

    fn tool(self: &Rc<Self>, label: &str, action: fn(&Rc<Self>)) -> gtk::Button {
        let button = gtk::Button::with_label(label);
        self.on_button(&button, action);
        self.tools.append(&button);
        button
    }

    fn message(&self, text: &str) {
        set_line(&self.notice, text);
        self.notice
            .announce(text, gtk::AccessibleAnnouncementPriority::Medium);
    }

    fn selected(&self) -> Option<usize> {
        Some(self.list.selected_row()?.index() as usize)
    }

    fn session_name(&self) -> Option<String> {
        if self.mode.get() == Mode::Sessions {
            self.sessions
                .borrow()
                .get(self.selected()?)
                .map(|s| s.name.clone())
        } else {
            self.current.borrow().as_ref().map(|s| s.name.clone())
        }
    }

    fn selected_key(&self) -> Option<u64> {
        Some(
            self.current
                .borrow()
                .as_ref()?
                .entries
                .get(self.selected()?)?
                .key,
        )
    }

    fn prepare(self: &Rc<Self>, mode: Mode) {
        self.suggestions.borrow_mut().clear();
        self.mode.set(mode);
        self.suggest_items.set_visible(mode == Mode::Items);
        while let Some(child) = self.tools.first_child() {
            self.tools.remove(&child);
        }
        let editing = matches!(mode, Mode::Rename | Mode::Delete);
        self.list.set_sensitive(!editing);
        self.footer.set_sensitive(!editing);
        self.back.set_label(if mode == Mode::Sessions {
            "Close"
        } else {
            "Back"
        });
    }

    fn edit(self: &Rc<Self>, mode: Mode) {
        let Some(name) = self.session_name() else {
            return;
        };
        self.prepare(mode);
        if mode == Mode::Rename {
            self.name.set_placeholder_text(Some("Session name"));
            self.name.set_text(&name);
            self.tools.append(&self.name);
            self.tool("Save", Self::submit_name);
            self.tool("Cancel", Self::back);
            self.name.grab_focus();
            self.name.select_region(0, -1);
            self.message("Enter to save the name · Esc to cancel");
        } else {
            self.tools.append(&line("Delete this session?"));
            let cancel = self.tool("Cancel", Self::back);
            self.tool("Delete session", Self::confirm_delete)
                .add_css_class("removed");
            cancel.grab_focus();
            self.message("The original documents will be kept.");
        }
    }

    fn overview(self: &Rc<Self>, selected: usize) {
        self.prepare(Mode::Sessions);
        self.list.remove_all();
        self.current.replace(None);
        set_line(&self.title, "Work sessions");
        self.primary.set_label("View items");
        self.secondary.set_label("Add to session");
        let any = !self.sessions.borrow().is_empty();
        self.secondary.set_visible(any && self.anchor.is_some());
        self.primary.set_visible(any);
        if let Some(hit) = &self.anchor {
            set_line(&self.subtitle, &format!("Selected · {}", hit.title));
            self.name.set_placeholder_text(Some("New session name"));
            self.name.set_text("");
            self.tools.append(&self.name);
            self.tool("Create and add", Self::submit_name);
            self.message(if !any {
                "Enter  Create and add · Esc  Close"
            } else {
                "A  Add to session · Enter  View items · Ctrl+N  New"
            });
        } else {
            set_line(
                &self.subtitle,
                "Select a document in search to start a session or add an item.",
            );
            self.tools.append(&line("Saved sessions"));
            self.message(if any {
                "↑ ↓ Select · Enter View items · Esc Close"
            } else {
                "Esc  Close"
            });
        }
        self.empty.set_text("No work sessions yet");
        self.empty_hint.set_text(if self.anchor.is_some() {
            "Name this session to save the selected item.\nYou can add more documents from search."
        } else {
            "Choose a result, then press Ctrl+Shift+W."
        });
        for session in self.sessions.borrow().iter() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&line(&session.name));
            let count = gtk::Label::new(Some(&count_label(session.count)));
            count.add_css_class("lixun-subtitle");
            row.append(&count);
            self.list.append(&row);
        }
        self.focus_row(selected);
    }

    fn details(self: &Rc<Self>, selected: usize) {
        let current = self.current.borrow();
        let Some(session) = current.as_ref() else {
            return;
        };
        self.prepare(Mode::Items);
        self.list.remove_all();
        set_line(&self.title, &session.name);
        let count = session.entries.iter().filter(|item| ready(item)).count();
        let total = session.entries.len();
        set_line(
            &self.subtitle,
            &format!("{} · {count} ready to open", count_label(total)),
        );
        self.tool("Rename", |panel| panel.edit(Mode::Rename));
        self.tool("Delete session…", |panel| panel.edit(Mode::Delete));
        self.suggest_items.set_sensitive(count > 0);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        self.tools.append(&spacer);
        self.tools.append(&self.open_selected);
        self.primary.set_visible(true);
        self.primary.set_label("Open all");
        self.primary.set_sensitive(count > 0);
        self.secondary.set_label("Remove");
        self.secondary.set_visible(true);
        self.empty.set_text("This session is empty");
        self.empty_hint
            .set_text("Add a document from search to reopen it here.");
        for entry in &session.entries {
            self.list.append(&item_row(entry));
        }
        self.message(if total == 0 {
            "Esc  Back to work sessions"
        } else if total > count {
            "Open all skips changed and unavailable items."
        } else {
            "Enter  Open · Ctrl+Enter  Open all · Delete  Remove"
        });
        self.focus_row(selected);
    }

    fn suggest(self: &Rc<Self>) {
        let current = self.current.borrow();
        if let Some(session) = current.as_ref()
            && session.entries.iter().any(ready)
        {
            self.request(
                Command::Suggest {
                    name: session.name.clone(),
                },
                None,
            );
        }
    }

    fn show_suggestions(
        self: &Rc<Self>,
        name: String,
        revision: u64,
        items: Vec<SessionSuggestion>,
        truncated: bool,
    ) {
        if !self
            .current
            .borrow()
            .as_ref()
            .is_some_and(|s| s.name == name && s.revision == revision)
        {
            self.overview(0);
            self.message("Session changed. Reopen it to see fresh suggestions.");
            return;
        }
        self.prepare(Mode::Suggestions {
            previous: self.selected().unwrap_or_default(),
        });
        self.list.remove_all();
        set_line(&self.title, &format!("Suggestions for {name}"));
        set_line(
            &self.subtitle,
            "Based on indexed links and items opened close together.",
        );
        let label = match (truncated, items.len()) {
            (true, _) => "Partial list · More suggestions may be available".to_owned(),
            (false, 0) => String::new(),
            (false, 1) => "1 suggestion".to_owned(),
            (false, count) => format!("{count} suggestions"),
        };
        self.tools.append(&line(&label));
        self.primary.set_label("Add selected");
        self.primary.set_visible(!items.is_empty());
        self.secondary.set_visible(false);
        self.empty.set_text("No suggestions found");
        self.empty_hint
            .set_text("Try again after opening related documents.");
        for item in &items {
            self.list.append(&suggestion_row(item));
        }
        self.message(if items.is_empty() {
            "Esc  Back to session"
        } else {
            "↑ ↓  Select · A or Enter  Add selected · Esc  Back"
        });
        self.suggestions.replace(items);
        self.focus_row(0);
    }

    fn suggested_add(&self) -> Option<Command> {
        if !matches!(self.mode.get(), Mode::Suggestions { .. }) {
            return None;
        }
        let current = self.current.borrow();
        let session = current.as_ref()?;
        let suggestions = self.suggestions.borrow();
        let item = suggestions.get(self.selected()?)?;
        Some(Command::AddSuggested {
            name: session.name.clone(),
            expected_revision: session.revision,
            doc_id: item.doc_id.clone(),
            token: item.token.clone(),
        })
    }

    fn focus_row(&self, index: usize) {
        self.pages
            .set_visible_child_name(if self.list.row_at_index(0).is_some() {
                "list"
            } else {
                "empty"
            });
        if let Some(row) = self
            .list
            .row_at_index(index as i32)
            .or_else(|| self.list.row_at_index(0))
        {
            self.list.select_row(Some(&row));
            row.grab_focus();
        } else if self.mode.get() == Mode::Sessions && self.anchor.is_some() {
            self.name.grab_focus();
        } else {
            self.back.grab_focus();
        }
        self.update_selection();
    }

    fn update_selection(&self) {
        let selected = self.selected();
        self.secondary.set_sensitive(selected.is_some());
        if matches!(self.mode.get(), Mode::Sessions | Mode::Suggestions { .. }) {
            self.primary.set_sensitive(selected.is_some());
        } else if self.mode.get() == Mode::Items {
            let current = self.current.borrow();
            self.open_selected.set_sensitive(
                current
                    .as_ref()
                    .and_then(|s| s.entries.get(selected?))
                    .and_then(available)
                    .is_some(),
            );
        }
    }

    fn close(&self) {
        if let Some(pop) = self.pop.upgrade() {
            pop.popdown();
        }
    }

    fn back(self: &Rc<Self>) {
        if self.busy.get() {
            self.close();
            return;
        }
        match self.mode.get() {
            Mode::Sessions => self.close(),
            Mode::Items => {
                let name = self.session_name();
                let pos = self
                    .sessions
                    .borrow()
                    .iter()
                    .position(|s| Some(&s.name) == name.as_ref());
                self.overview(pos.unwrap_or_default());
            }
            Mode::Suggestions { previous } => self.details(previous),
            Mode::Rename | Mode::Delete => self.details(self.selected().unwrap_or_default()),
        }
    }

    fn add(self: &Rc<Self>, name: String) {
        if let Some(hit) = &self.anchor {
            self.request(
                Command::Add {
                    name,
                    doc_id: hit.id.0.clone(),
                },
                None,
            );
        }
    }

    fn submit_name(self: &Rc<Self>) {
        let new_name = self.name.text().trim().to_owned();
        if new_name.is_empty() {
            self.message("Enter a session name.");
            return;
        }
        match self.mode.get() {
            Mode::Sessions => {
                if self.sessions.borrow().iter().any(|s| s.name == new_name) {
                    self.message("Session already exists. Select it and use Add to session.");
                    return;
                }
                self.add(new_name);
            }
            Mode::Rename => {
                if let Some(name) = self.session_name() {
                    self.request(Command::Rename { name, new_name }, None);
                }
            }
            _ => {}
        }
    }

    fn delete_request(&self) -> Option<Command> {
        if self.mode.get() != Mode::Delete {
            return None;
        }
        let current = self.current.borrow();
        let shown = current.as_ref()?;
        Some(Command::Delete {
            name: shown.name.clone(),
            expected_revision: shown.revision,
        })
    }

    fn confirm_delete(self: &Rc<Self>) {
        if let Some(command) = self.delete_request() {
            self.request(command, None);
        }
    }

    fn primary_action(self: &Rc<Self>) {
        if !self.primary.is_sensitive() {
            return;
        }
        if self.mode.get() == Mode::Items {
            if let Some(name) = self.session_name() {
                self.request(Command::Inspect { name }, Some(Restore::All));
            }
        } else {
            self.open_row();
        }
    }

    fn secondary_action(self: &Rc<Self>) {
        let Some(name) = self.session_name() else {
            return;
        };
        if self.mode.get() == Mode::Sessions {
            self.add(name);
        } else if self.mode.get() == Mode::Items
            && let Some(key) = self.selected_key()
        {
            self.request(Command::Remove { name, key }, None);
        }
    }

    fn open_row(self: &Rc<Self>) {
        let Some(name) = self.session_name() else {
            return;
        };
        let restore = match self.mode.get() {
            Mode::Sessions => None,
            Mode::Items => self.selected_key().map(Restore::One),
            Mode::Suggestions { .. } => {
                if let Some(command) = self.suggested_add() {
                    self.request(command, None);
                }
                return;
            }
            _ => return,
        };
        self.request(Command::Inspect { name }, restore);
    }

    fn request(self: &Rc<Self>, command: Command, restore: Option<Restore>) {
        if self.dismissed.get() || self.busy.replace(true) {
            return;
        }
        let intent = match &command {
            Command::Suggest { .. } => Intent::Suggest,
            Command::Add { doc_id, .. } | Command::AddSuggested { doc_id, .. } => {
                Intent::Added(doc_id.clone())
            }
            _ => restore.map_or(Intent::Review, Intent::Restore),
        };
        self.message(match intent {
            Intent::Restore(_) => "Checking available items…",
            Intent::Suggest => "Finding suggestions…",
            _ => "Updating…",
        });
        let weak = Rc::downgrade(self);
        request_async(Request::WorkSessions { command }, move |reply| {
            if let Some(panel) = weak.upgrade() {
                panel.receive(reply, intent);
            }
        });
    }

    fn request_failed(self: &Rc<Self>, message: &str) {
        if matches!(self.mode.get(), Mode::Suggestions { .. }) {
            // An interrupted add may have succeeded. Never offer a stale retry.
            self.overview(0);
        }
        if self.mode.get() == Mode::Delete {
            // A timeout may also mean deletion succeeded. Discard the old
            // confirmation and require a fresh inspection before retrying.
            self.overview(0);
            self.message("Deletion unconfirmed. Reopen the session and review its items.");
            return;
        }
        if self.sessions.borrow().is_empty() {
            self.empty.set_text("Unable to load sessions");
            self.empty_hint.set_text("");
        }
        self.message(message);
    }

    fn receive(self: &Rc<Self>, reply: Option<Response>, intent: Intent) {
        if self.dismissed.get() {
            return;
        }
        self.busy.set(false);
        let (sessions, selected) = match reply {
            Some(Response::SessionSuggestions {
                name,
                revision,
                items,
                truncated,
            }) if matches!(intent, Intent::Suggest) && self.mode.get() == Mode::Items => {
                return self.show_suggestions(name, revision, items, truncated);
            }
            Some(Response::WorkSessions { sessions, selected })
                if !matches!(intent, Intent::Suggest) =>
            {
                (sessions, selected)
            }
            Some(Response::Error(message)) => return self.request_failed(&message),
            _ => {
                return self
                    .request_failed("Session request failed. Reopen work sessions to retry.");
            }
        };
        self.sessions.replace(sessions);
        let Some(selected) = selected else {
            self.overview(0);
            return;
        };
        let actions = if let Intent::Restore(restore) = intent {
            self.current
                .borrow()
                .as_ref()
                .map(|shown| planned_actions(shown, &selected, restore))
        } else {
            None
        };
        let position = if let Intent::Added(doc_id) = intent {
            selected
                .entries
                .iter()
                .position(|e| available(e).is_some_and(|h| h.id.0 == doc_id))
        } else if self.mode.get() != Mode::Sessions {
            self.selected()
        } else {
            None
        };
        self.current.replace(Some(selected));
        self.details(position.unwrap_or_default());
        if let Some(actions) = actions {
            self.open(actions);
        }
    }

    fn open(self: &Rc<Self>, actions: Vec<(Action, Option<String>)>) {
        if actions.is_empty() {
            self.message("No matching item is still available. Review the updated list.");
            return;
        }
        self.busy.set(true);
        self.message("Opening documents…");
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Some(panel) = weak.upgrade().filter(|panel| !panel.dismissed.get()) else {
                return;
            };
            let result = crate::run_io(move || {
                let failed = actions
                    .iter()
                    .filter(|(action, digest)| {
                        lixun_preview::launch::launch_document(action, digest.as_deref()).is_err()
                    })
                    .count();
                Ok(failed)
            })
            .await;
            panel.busy.set(false);
            if panel.dismissed.get() {
                return;
            }
            match result {
                Ok(0) => {
                    panel.close();
                    if let Some(entry) = panel.host.upgrade() {
                        let _ = entry.activate_action("app.clear-and-hide-launcher", None);
                    }
                }
                Ok(failed) => panel.message(&format!("Could not open {}.", count_label(failed))),
                Err(_) => panel.message("Opening documents was interrupted."),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: u64) -> WorkSessionEntry {
        let name = format!("record-{key}");
        let mut hit = crate::factory::layout_retry_hit(name.clone(), None);
        hit.id.0 = name.clone();
        hit.action = Action::OpenFile {
            path: std::path::Path::new("/tmp").join(name),
        };
        WorkSessionEntry {
            key,
            hit: Some(hit),
            changed: false,
            payload_digest: None,
        }
    }

    fn session(entries: Vec<WorkSessionEntry>) -> WorkSession {
        WorkSession {
            name: "Notes".into(),
            revision: 7,
            entries,
        }
    }

    #[test]
    fn group_restore_skips_missing_changed_and_unreviewed_items() {
        let mut shown = session((1..=7).map(entry).collect());
        shown.entries[1].hit = None;
        shown.entries[2].changed = true;
        let mut fresh = shown.clone();
        fresh.entries[1] = entry(2);
        fresh.entries[3].changed = true;
        fresh.entries[4].hit = None;
        fresh.entries[5].hit.as_mut().unwrap().action = Action::OpenUri {
            uri: "item:other".into(),
        };
        fresh.entries[6].hit.as_mut().unwrap().timestamp = Some(99);
        fresh.entries.push(entry(8));
        assert_eq!(
            planned_actions(&shown, &fresh, Restore::All),
            [(entry(1).hit.unwrap().action, None)]
        );
        assert_eq!(
            planned_actions(&shown, &fresh, Restore::One(3)),
            [(entry(3).hit.unwrap().action, None)]
        );
        for key in [2, 4, 5, 6, 7, 8] {
            assert!(planned_actions(&shown, &fresh, Restore::One(key)).is_empty());
        }
        fresh.name = "Other".into();
        assert!(planned_actions(&shown, &fresh, Restore::All).is_empty());
    }

    #[test]
    fn opening_requires_the_same_reviewed_payload() {
        let mut shown = session(vec![entry(1)]);
        shown.entries[0].payload_digest = Some("first".into());
        let mut fresh = shown.clone();
        assert_eq!(
            planned_actions(&shown, &fresh, Restore::All),
            [(entry(1).hit.unwrap().action, Some("first".into()))]
        );
        for digest in [Some("replacement".into()), None] {
            fresh.entries[0].payload_digest = digest;
            assert!(planned_actions(&shown, &fresh, Restore::One(1)).is_empty());
            assert!(planned_actions(&shown, &fresh, Restore::All).is_empty());
        }
    }

    #[test]
    fn only_reopenable_targets_can_launch_from_the_panel() {
        let mut item = entry(4);
        item.hit.as_mut().unwrap().action = Action::Exec {
            cmdline: vec!["true".into()],
            working_dir: None,
            terminal: false,
        };
        let data = session(vec![item]);
        assert!(planned_actions(&data, &data, Restore::One(4)).is_empty());
        assert!(planned_actions(&data, &data, Restore::All).is_empty());
    }

    fn response(selected: Option<WorkSession>) -> Option<Response> {
        let sessions = selected
            .as_ref()
            .map(|s| WorkSessionSummary {
                name: s.name.clone(),
                count: s.entries.len(),
            })
            .into_iter()
            .collect();
        Some(Response::WorkSessions { sessions, selected })
    }

    fn suggestions(revision: u64, count: usize) -> Option<Response> {
        let items = (3..3 + count)
            .map(|n| SessionSuggestion {
                doc_id: format!("record-{n}"),
                title: format!("Document {n}"),
                subtitle: "Folder".into(),
                anchor_title: "Document 1".into(),
                reason: lixun_ipc::SuggestionReason::ExactCopy,
                token: format!("proof-{n}"),
            })
            .collect();
        Some(Response::SessionSuggestions {
            name: "Notes".into(),
            revision,
            items,
            truncated: count > 1,
        })
    }

    #[test]
    fn only_selected_suggestion_can_be_added_and_back_restores_the_previous_row() {
        crate::test_gtk::run_gtk(|| {
            let pop = gtk::Popover::new();
            let host = gtk::Entry::new();
            let panel = Panel::new(&pop, &host, None);
            panel.receive(
                response(Some(session(vec![entry(1), entry(2)]))),
                Intent::Review,
            );
            panel.list.select_row(panel.list.row_at_index(1).as_ref());
            panel.receive(suggestions(7, 2), Intent::Suggest);
            assert!(
                panel
                    .tools
                    .first_child()
                    .and_downcast::<gtk::Label>()
                    .unwrap()
                    .text()
                    .contains("Partial")
            );
            assert!(panel.key(Key::Return, ModifierType::CONTROL_MASK));
            assert!(!panel.busy.get());
            panel.list.select_row(panel.list.row_at_index(1).as_ref());
            assert_eq!(
                panel.suggested_add(),
                Some(Command::AddSuggested {
                    name: "Notes".into(),
                    expected_revision: 7,
                    doc_id: "record-4".into(),
                    token: "proof-4".into(),
                })
            );
            panel.key(Key::Escape, ModifierType::empty());
            assert_eq!(panel.selected_key(), Some(2));
            assert!(panel.suggested_add().is_none());
            assert!(panel.suggestions.borrow().is_empty());
            panel.receive(suggestions(7, 1), Intent::Suggest);
            panel.receive(
                response(Some(session((1..=3).map(entry).collect()))),
                Intent::Added("record-3".into()),
            );
            assert_eq!(panel.selected_key(), Some(3));
            assert!(!panel.busy.get());
        });
    }

    #[test]
    fn empty_stale_and_unconfirmed_suggestions_cannot_be_accepted() {
        crate::test_gtk::run_gtk(|| {
            let pop = gtk::Popover::new();
            let host = gtk::Entry::new();
            let panel = Panel::new(&pop, &host, None);
            let data = session(vec![entry(1)]);
            panel.receive(response(Some(data.clone())), Intent::Review);
            panel.receive(suggestions(7, 0), Intent::Suggest);
            assert_eq!(panel.pages.visible_child_name().as_deref(), Some("empty"));
            assert!(!panel.primary.is_sensitive());
            assert!(panel.suggested_add().is_none());
            panel.back();
            panel.receive(suggestions(8, 1), Intent::Suggest);
            assert!(panel.notice.text().contains("changed"));
            assert!(panel.suggested_add().is_none());
            panel.receive(response(Some(data.clone())), Intent::Review);
            panel.receive(suggestions(7, 1), Intent::Suggest);
            panel.receive(None, Intent::Added("record-3".into()));
            assert!(panel.suggested_add().is_none());
            panel.receive(response(Some(data)), Intent::Review);
            panel.dismissed();
            panel.receive(suggestions(7, 1), Intent::Suggest);
            assert!(panel.suggested_add().is_none());
        });
    }

    #[test]
    fn editing_and_deletion_require_an_explicit_commit() {
        crate::test_gtk::run_gtk(|| {
            let pop = gtk::Popover::new();
            let host = gtk::Entry::new();
            let panel = Panel::new(&pop, &host, entry(1).hit);
            panel.receive(response(None), Intent::Review);
            assert_eq!(panel.pages.visible_child_name().as_deref(), Some("empty"));
            assert!(!panel.primary.is_visible());
            assert!(panel.notice.text().contains("Create and add"));
            panel.name.set_text(" ");
            panel.submit_name();
            assert!(!panel.busy.get());
            assert!(panel.notice.text().contains("Enter a session name"));
            let mut changed = entry(1);
            changed.changed = true;
            let mut missing = entry(2);
            missing.hit = None;
            let data = session(vec![changed, missing]);
            panel.receive(response(Some(data)), Intent::Added("record-1".into()));
            assert_eq!(panel.pages.visible_child_name().as_deref(), Some("list"));
            assert_eq!(panel.selected_key(), Some(1));
            assert!(!panel.primary.is_sensitive());
            assert!(panel.open_selected.is_sensitive());
            panel.list.select_row(panel.list.row_at_index(1).as_ref());
            assert!(!panel.open_selected.is_sensitive());
            assert!(panel.secondary.is_sensitive());
            panel.edit(Mode::Rename);
            assert_eq!(panel.name.text(), "Notes");
            panel.name.set_text("New name");
            panel.back();
            assert_eq!(panel.session_name().as_deref(), Some("Notes"));
            panel.edit(Mode::Delete);
            assert!(!panel.list.is_sensitive());
            assert!(!panel.footer.is_sensitive());
            panel.back();
            assert_eq!(panel.selected_key(), Some(2));
            panel.back();
            assert_eq!(panel.session_name().as_deref(), Some("Notes"));
            assert!(panel.notice.text().contains("Add to session"));
            panel.dismissed();
            panel.receive(response(None), Intent::Review);
            assert_eq!(panel.session_name().as_deref(), Some("Notes"));
        });
    }

    #[test]
    fn stale_or_unconfirmed_deletion_requires_new_inspection_and_confirmation() {
        crate::test_gtk::run_gtk(|| {
            for failure in [Some(Response::Error("Session changed".into())), None] {
                let pop = gtk::Popover::new();
                let host = gtk::Entry::new();
                let panel = Panel::new(&pop, &host, None);
                let mut data = session(vec![entry(1)]);
                panel.receive(response(Some(data.clone())), Intent::Review);
                panel.edit(Mode::Delete);
                assert_eq!(
                    panel.delete_request(),
                    Some(Command::Delete {
                        name: data.name.clone(),
                        expected_revision: 7,
                    })
                );
                panel.receive(failure, Intent::Review);
                assert!(panel.current.borrow().is_none());
                assert!(panel.delete_request().is_none());
                assert!(panel.notice.text().contains("Reopen"));
                data.entries.push(entry(2));
                data.revision = 8;
                panel.receive(response(Some(data)), Intent::Review);
                assert!(panel.delete_request().is_none());
                panel.edit(Mode::Delete);
                assert!(matches!(
                    panel.delete_request(),
                    Some(Command::Delete {
                        expected_revision: 8,
                        ..
                    })
                ));
            }
        });
    }

    #[test]
    fn reviewing_saved_sessions_needs_no_active_search() {
        crate::test_gtk::run_gtk(|| {
            let pop = gtk::Popover::new();
            let host = gtk::Entry::new();
            let panel = Panel::new(&pop, &host, None);
            panel.receive(response(Some(session(vec![]))), Intent::Review);
            assert!(!panel.primary.is_sensitive());
            assert!(!panel.open_selected.is_sensitive());
            panel.back();
            assert!(panel.current.borrow().is_none());
            assert!(panel.primary.is_sensitive());
            assert!(!panel.secondary.is_visible());
            assert!(panel.name.parent().is_none());
            assert!(!panel.key(Key::n, ModifierType::CONTROL_MASK));
        });
    }
}
