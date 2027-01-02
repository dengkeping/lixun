//! Two-step history cleanup. Only the exact preview on screen can be applied.

use std::cell::Cell;
use std::rc::Rc;

use gtk::prelude::*;
use lixun_ipc::{HistoryPeriod, HistorySummary, Request, Response};

use crate::ipc::request_async;
use crate::window::LauncherController;

pub(crate) fn install(
    app: &gtk::Application,
    entry: &gtk::Entry,
    open: Rc<Cell<u32>>,
    controller: &Rc<LauncherController>,
) {
    let action = gtk::gio::SimpleAction::new("forget-history", None);
    let controller = Rc::downgrade(controller);
    let entry = entry.clone();
    action.connect_activate(move |action, _| {
        if !controller.upgrade().is_some_and(|c| c.is_visible()) {
            return;
        }
        let pop = gtk::Popover::new();
        pop.set_widget_name("forget-history");
        pop.set_parent(&entry);
        let panel = Panel::new(&pop);
        panel.add_periods();
        panel.connect_apply(&pop);
        let initial = panel.periods.first_child();
        action.set_enabled(false);
        let action = action.clone();
        let open = open.clone();
        open.set(open.get() + 1);
        pop.connect_closed(move |pop| {
            panel.invalidate();
            open.set(open.get().saturating_sub(1));
            pop.unparent();
            action.set_enabled(true);
        });
        pop.popup();
        if let Some(initial) = initial {
            initial.grab_focus();
        }
    });
    app.add_action(&action);
}

struct Panel {
    periods: gtk::Box,
    counts: [gtk::Label; 3],
    notice: gtk::Label,
    cancel: gtk::Button,
    apply: gtk::Button,
    generation: Cell<u64>,
    preview: Cell<Option<HistorySummary>>,
}

fn line(text: &str) -> gtk::Label {
    gtk::Label::builder().label(text).xalign(0.0).build()
}

impl Panel {
    fn new(pop: &gtk::Popover) -> Rc<Self> {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let title = line("Forget history");
        title.add_css_class("heading");
        content.append(&title);
        let periods = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        content.append(&periods);
        content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let counts = ["Search queries", "Clicks", "Query–result links"].map(|name| {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&line(name));
            let count = gtk::Label::builder()
                .label("—")
                .hexpand(true)
                .xalign(1.0)
                .build();
            row.append(&count);
            content.append(&row);
            count
        });
        content.append(&line("Each link is removed in full based on its last use."));
        content.append(&line("Saved searches, quotes and hidden results are kept."));
        // Keep the mapped Wayland popup the same size across replies.
        let notice = gtk::Label::builder()
            .width_chars(50)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .build();
        content.append(&notice);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let popup = pop.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(pop) = popup.upgrade() {
                pop.popdown();
            }
        });
        let apply = gtk::Button::with_label("Forget history");
        apply.set_sensitive(false);
        apply.add_css_class("destructive-action");
        actions.append(&cancel);
        actions.append(&apply);
        content.append(&actions);
        pop.set_child(Some(&content));

        Rc::new(Self {
            periods,
            counts,
            notice,
            cancel,
            apply,
            generation: Cell::new(0),
            preview: Cell::new(None),
        })
    }

    fn connect_apply(self: &Rc<Self>, pop: &gtk::Popover) {
        let weak = Rc::downgrade(self);
        let popup = pop.downgrade();
        self.apply.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.submit(popup.clone());
            }
        });
    }

    fn add_periods(self: &Rc<Self>) {
        let mut group = None;
        for (period, name) in [
            (HistoryPeriod::Hour, "Last hour"),
            (HistoryPeriod::Day, "Last 24 hours"),
            (HistoryPeriod::Week, "Last 7 days"),
            (HistoryPeriod::All, "All time"),
        ] {
            let choice = gtk::CheckButton::with_label(name);
            choice.set_group(group.as_ref());
            let weak = Rc::downgrade(self);
            choice.connect_toggled(move |choice| {
                if choice.is_active()
                    && let Some(panel) = weak.upgrade()
                {
                    panel.load(period);
                }
            });
            self.periods.append(&choice);
            if group.is_none() {
                choice.set_active(true);
                group = Some(choice);
            }
        }
    }

    fn invalidate(&self) {
        self.generation.set(self.generation.get() + 1);
        self.preview.set(None);
        self.apply.set_sensitive(false);
        for count in &self.counts {
            count.set_text("—");
        }
    }

    fn load(self: &Rc<Self>, period: HistoryPeriod) {
        self.invalidate();
        let generation = self.generation.get();
        self.notice.set_text("Checking history…");
        let weak = Rc::downgrade(self);
        request_async(Request::PreviewHistory { period }, move |reply| {
            if let Some(panel) = weak.upgrade() {
                panel.receive(generation, period, reply);
            }
        });
    }

    fn receive(&self, generation: u64, period: HistoryPeriod, reply: Option<Response>) {
        if self.generation.get() != generation {
            return;
        }
        let summary = match reply {
            Some(Response::HistoryPreview(summary)) if summary.period == period => summary,
            _ => {
                self.notice
                    .set_text("History unavailable. Update or restart the daemon.");
                return;
            }
        };
        let totals = [summary.queries, summary.clicks, summary.associations];
        for (label, total) in self.counts.iter().zip(totals) {
            label.set_text(&total.to_string());
        }
        let mut message = if summary.is_empty() {
            String::from("Nothing to forget.")
        } else {
            self.preview.set(Some(summary));
            self.apply.set_sensitive(true);
            String::from("This cannot be undone.")
        };
        match summary.undated_kept {
            0 => (),
            1 => message.push_str(" Keeping 1 undated query."),
            n => message.push_str(&format!(" Keeping {n} undated queries.")),
        }
        self.notice.set_text(&message);
        let [queries, clicks, links] = totals;
        self.notice.announce(
            &format!("{queries} queries, {clicks} clicks, {links} query–result links. {message}"),
            gtk::AccessibleAnnouncementPriority::Medium,
        );
    }

    fn submit(self: &Rc<Self>, popup: glib::WeakRef<gtk::Popover>) {
        let Some(preview) = self.preview.take() else {
            return;
        };
        self.cancel.set_label("Close");
        self.cancel.grab_focus();
        self.apply.set_sensitive(false);
        self.periods.set_sensitive(false);
        self.notice.set_text("Removing history…");
        let weak = Rc::downgrade(self);
        request_async(Request::ForgetHistory { preview }, move |reply| {
            if matches!(reply, Some(Response::HistoryForgotten(done)) if done == preview) {
                if let Some(pop) = popup.upgrade() {
                    pop.popdown();
                }
            } else if let Some(panel) = weak.upgrade() {
                panel.invalidate();
                panel.periods.set_sensitive(true);
                panel
                    .notice
                    .set_text("Removal unconfirmed. Reopen to check history.");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_nonempty_preview_can_be_applied() {
        crate::test_gtk::run_gtk(|| {
            let pop = gtk::Popover::new();
            let panel = Panel::new(&pop);
            let period = HistoryPeriod::Hour;
            let summary = HistorySummary {
                period,
                queries: 3,
                clicks: 2,
                associations: 1,
                undated_kept: 4,
                as_of: 1_800_000_000,
                revision: 7,
            };
            let reply = || Some(Response::HistoryPreview(summary));
            assert!(!panel.apply.is_sensitive());
            panel.receive(0, period, reply());
            assert_eq!(panel.preview.get(), Some(summary));
            assert!(panel.apply.is_sensitive());
            assert_eq!(
                panel.counts.each_ref().map(|c| c.text().to_string()),
                ["3", "2", "1"]
            );
            assert!(panel.notice.text().contains("4 undated queries"));

            panel.invalidate();
            panel.receive(0, period, reply());
            assert!(!panel.apply.is_sensitive());
            assert!(panel.preview.get().is_none());
            panel.receive(1, HistoryPeriod::All, reply());
            assert!(!panel.apply.is_sensitive());
            panel.invalidate();
            panel.receive(2, period, None);
            assert!(!panel.apply.is_sensitive());
            panel.invalidate();
            let empty = HistorySummary {
                queries: 0,
                clicks: 0,
                associations: 0,
                ..summary
            };
            panel.receive(3, period, Some(Response::HistoryPreview(empty)));
            assert!(panel.notice.text().contains("Nothing to forget"));
            assert!(panel.notice.text().contains("4 undated queries"));
            assert!(panel.preview.get().is_none());
            assert!(!panel.apply.is_sensitive());
        });
    }
}
