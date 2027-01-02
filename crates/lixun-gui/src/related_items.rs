//! Explore links from one selected result without replacing the launcher model.

use std::cell::{Cell, OnceCell};
use std::rc::Rc;

use gtk::prelude::*;
use lixun_core::Hit;
use lixun_ipc::{ComparisonKind, ComparisonLine, RelatedItem, RelationReason, Request, Response};

use crate::actions::{Activation, activate_hit};
use crate::factory::absolute_date;
use crate::ipc::request_async;
use crate::item_panel::{line, set_line};
use crate::status::StatusBar;
use crate::window::LauncherController;

pub(crate) const SHORTCUT: &str = "<Control><Shift>r";

pub(crate) fn install(
    app: &gtk::Application,
    entry: &gtk::Entry,
    open: Rc<Cell<u32>>,
    controller: &Rc<LauncherController>,
    status: &Rc<StatusBar>,
) {
    let status = status.clone();
    crate::item_panel::install(
        app,
        entry,
        open,
        controller,
        "related-items",
        true,
        move |pop, entry, controller| {
            let Some(anchor) = controller.selected_result() else {
                status.show_toast("Select a search result to see related items.");
                return None;
            };
            let panel = Panel::new(pop, &anchor);
            panel.connect_open(pop, entry, &status);
            Some(panel)
        },
    );
}

impl crate::item_panel::Contents for Panel {
    fn present(self: &Rc<Self>) {
        self.close.grab_focus();
        self.load(Request::Related {
            doc_id: self.doc_id.clone(),
        });
    }

    fn dismissed(&self) {
        self.invalidate();
    }
}

fn reason(reason: RelationReason) -> &'static str {
    match reason {
        RelationReason::ExactCopy => "Exact copy · Same content",
        RelationReason::PossibleVersion => "Possible version · Similar name",
        RelationReason::Parent => "Contains the selected item",
        RelationReason::Child => "Included in the selected item",
        RelationReason::ParentOfCopy => "Contains an exact copy",
    }
}

fn caption(hit: &Hit) -> String {
    match hit.timestamp.and_then(absolute_date) {
        Some(date) => format!("{} · {date}", hit.title),
        None => hit.title.clone(),
    }
}

fn item_row(item: &RelatedItem) -> gtk::Box {
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .margin_start(8)
        .margin_end(8)
        .margin_top(5)
        .margin_bottom(5)
        .build();
    let title = line(&caption(&item.hit));
    title.add_css_class("heading");
    content.append(&title);
    content.append(&line(reason(item.reason)));
    if !item.hit.subtitle.is_empty() {
        let subtitle = line(&item.hit.subtitle);
        subtitle.add_css_class("lixun-subtitle");
        content.append(&subtitle);
    }
    content
}

// Fixed scroll areas and homogeneous pages keep the mapped Wayland popup
// the same size when replies arrive and when switching to a comparison.
fn scroll(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        // GTK ignores min_content_width when horizontal scrolling is disabled.
        .width_request(480)
        .min_content_height(260)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .has_frame(true)
        .child(child)
        .build()
}

fn diff_text(lines: &[ComparisonLine]) -> String {
    let mut text = String::new();
    for line in lines {
        let prefix = match line.kind {
            ComparisonKind::Context => "  ",
            ComparisonKind::Removed => "- ",
            ComparisonKind::Added => "+ ",
            ComparisonKind::Gap => {
                text.push_str("…\n");
                continue;
            }
        };
        text.push_str(prefix);
        text.push_str(&line.text.replace(['\0', '\n', '\r'], "\u{fffd}"));
        text.push('\n');
    }
    text
}

struct Panel {
    doc_id: String,
    generation: Cell<u64>,
    items: OnceCell<Vec<RelatedItem>>,
    pages: gtk::Stack,
    list: gtk::ListBox,
    notice: gtk::Label,
    close: gtk::Button,
    compare: gtk::Button,
    open: gtk::Button,
    source: gtk::Label,
    target: gtk::Label,
    diff: gtk::TextView,
    diff_notice: gtk::Label,
}

impl Panel {
    fn new(pop: &gtk::Popover, anchor: &Hit) -> Rc<Self> {
        let pages = gtk::Stack::new();
        let overview = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let title = line("Related items");
        title.add_css_class("heading");
        overview.append(&title);
        overview.append(&line(&caption(anchor)));
        let list = gtk::ListBox::builder()
            .activate_on_single_click(false)
            .selection_mode(gtk::SelectionMode::Single)
            .show_separators(true)
            .build();
        overview.append(&scroll(&list));
        let notice = line("Finding related items…");
        overview.append(&notice);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        let close = gtk::Button::with_label("Close");
        let compare = gtk::Button::with_label("Compare text (C)");
        let open = gtk::Button::with_label("Open");
        compare.set_sensitive(false);
        open.set_sensitive(false);
        actions.append(&close);
        actions.append(&compare);
        actions.append(&open);
        overview.append(&actions);
        pages.add_named(&overview, Some("items"));

        let comparison = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let source = line(&format!("- {}", caption(anchor)));
        source.add_css_class("removed");
        comparison.append(&source);
        let target = line("");
        target.add_css_class("added");
        comparison.append(&target);
        let diff = gtk::TextView::builder()
            .editable(false)
            .accepts_tab(false)
            .monospace(true)
            .left_margin(12)
            .right_margin(12)
            .top_margin(10)
            .bottom_margin(10)
            .pixels_below_lines(3)
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        comparison.append(&scroll(&diff));
        let diff_notice = line("");
        comparison.append(&diff_notice);
        let back = gtk::Button::with_label("Back to related items");
        back.set_halign(gtk::Align::End);
        comparison.append(&back);
        pages.add_named(&comparison, Some("comparison"));
        pop.set_child(Some(&pages));

        let panel = Rc::new(Self {
            doc_id: anchor.id.0.clone(),
            generation: Cell::new(0),
            items: OnceCell::new(),
            pages,
            list,
            notice,
            close,
            compare,
            open,
            source,
            target,
            diff,
            diff_notice,
        });
        panel.connect_navigation(pop, &back);
        panel
    }

    fn connect_navigation(self: &Rc<Self>, pop: &gtk::Popover, back: &gtk::Button) {
        let popup = pop.downgrade();
        self.close.connect_clicked(move |_| {
            if let Some(pop) = popup.upgrade() {
                pop.popdown();
            }
        });
        let weak = Rc::downgrade(self);
        back.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.back();
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_selected(move |_, _| {
            if let Some(panel) = weak.upgrade() {
                let item = panel.selected();
                panel.open.set_sensitive(item.is_some());
                panel
                    .compare
                    .set_sensitive(item.is_some_and(|i| i.can_compare));
            }
        });
        let weak = Rc::downgrade(self);
        self.compare.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade()
                && let Some(request) = panel.begin_comparison()
            {
                panel.load(request);
            }
        });
        self.connect_shortcuts(pop);
    }

    fn connect_shortcuts(self: &Rc<Self>, pop: &gtk::Popover) {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            use gtk::gdk::Key;
            let Some(panel) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == Key::Escape {
                if panel.comparing() {
                    panel.back();
                } else {
                    panel.close.emit_clicked();
                }
            } else if !panel.comparing()
                && key.to_lower() == Key::c
                && (state & gtk::accelerator_get_default_mod_mask()).is_empty()
                && panel.compare.is_sensitive()
            {
                panel.compare.emit_clicked();
            } else {
                return glib::Propagation::Proceed;
            }
            glib::Propagation::Stop
        });
        pop.add_controller(keys);
    }

    fn connect_open(
        self: &Rc<Self>,
        pop: &gtk::Popover,
        entry: &gtk::Entry,
        status: &Rc<StatusBar>,
    ) {
        let (popup, weak) = (pop.downgrade(), Rc::downgrade(self));
        let (entry, status) = (entry.clone(), status.clone());
        self.open.connect_clicked(move |_| {
            if let Some(pop) = popup.upgrade()
                && let Some(panel) = weak.upgrade()
                && let Some(item) = panel.selected()
            {
                pop.popdown();
                activate_hit(&item.hit, Activation::Primary, &entry, &status);
            }
        });
        let open = self.open.clone();
        self.list.connect_row_activated(move |list, row| {
            list.select_row(Some(row));
            open.emit_clicked();
        });
    }

    fn selected(&self) -> Option<&RelatedItem> {
        let row = self.list.selected_row()?;
        self.items.get()?.get(row.index() as usize)
    }

    fn comparing(&self) -> bool {
        self.pages.visible_child_name().as_deref() == Some("comparison")
    }

    fn begin_comparison(&self) -> Option<Request> {
        if self.comparing() {
            return None;
        }
        let item = self.selected().filter(|i| i.can_compare)?;
        set_line(&self.target, &format!("+ {}", caption(&item.hit)));
        set_line(&self.diff_notice, "Comparing indexed text…");
        self.pages.set_visible_child_name("comparison");
        self.diff.grab_focus();
        Some(Request::CompareRelated {
            doc_id: self.doc_id.clone(),
            other_id: item.hit.id.0.clone(),
        })
    }

    fn invalidate(&self) {
        self.generation.set(self.generation.get() + 1);
        self.diff.buffer().set_text("");
        set_line(&self.target, "");
    }

    fn back(&self) {
        self.invalidate();
        self.pages.set_visible_child_name("items");
        if let Some(row) = self.list.selected_row() {
            row.grab_focus();
        }
    }

    fn load(self: &Rc<Self>, request: Request) {
        let generation = self.generation.get();
        let weak = Rc::downgrade(self);
        request_async(request, move |reply| {
            if let Some(panel) = weak.upgrade() {
                panel.receive(generation, reply);
            }
        });
    }

    fn receive(&self, generation: u64, reply: Option<Response>) {
        if self.generation.get() != generation {
            return;
        }
        let (label, message) = if self.comparing() {
            (&self.diff_notice, self.render_diff(reply))
        } else {
            (&self.notice, self.render_items(reply))
        };
        set_line(label, message);
        label.announce(message, gtk::AccessibleAnnouncementPriority::Medium);
    }

    fn render_items(&self, reply: Option<Response>) -> &'static str {
        let Some(Response::Related { items, truncated }) = reply else {
            return "Related items unavailable. Refresh the search to retry.";
        };
        for item in self.items.get_or_init(|| items) {
            self.list.append(&item_row(item));
        }
        if let Some(first) = self.list.row_at_index(0) {
            self.list.select_row(Some(&first));
            first.grab_focus();
        } else if !truncated {
            return "No related items found.";
        }
        if truncated {
            "Only a subset of related items is shown."
        } else {
            "↑ ↓ Select · Enter Open · Esc Close"
        }
    }

    fn render_diff(&self, reply: Option<Response>) -> &'static str {
        let Some(Response::Comparison { lines, truncated }) = reply else {
            return "Comparison unavailable. Refresh the search to retry.";
        };
        self.show_diff(&lines);
        if truncated {
            "Partial comparison. Some changes may be omitted."
        } else if lines.is_empty() {
            "The indexed text is identical."
        } else {
            "Indexed text · − removed · + added · … skipped"
        }
    }

    fn show_diff(&self, lines: &[ComparisonLine]) {
        // Use the same theme colours as the two document labels. Text tags
        // keep the copied text plain, including the +/- markers.
        let buffer = gtk::TextBuffer::builder()
            .enable_undo(false)
            .text(diff_text(lines))
            .build();
        let [removed, added] = [&self.source, &self.target].map(|label| {
            let tag = gtk::TextTag::builder()
                .foreground_rgba(&label.color())
                .build();
            buffer.tag_table().add(&tag);
            tag
        });
        for (index, line) in lines.iter().enumerate() {
            let tag = match line.kind {
                ComparisonKind::Removed => &removed,
                ComparisonKind::Added => &added,
                _ => continue,
            };
            if let Some(start) = buffer.iter_at_line(index as i32)
                && let Some(end) = buffer.iter_at_line(index as i32 + 1)
            {
                buffer.apply_tag(tag, &start, &end);
            }
        }
        buffer.select_range(&buffer.start_iter(), &buffer.start_iter());
        self.diff.set_buffer(Some(&buffer));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str) -> Hit {
        let mut hit = crate::factory::layout_retry_hit(id.into(), None);
        hit.id.0 = id.into();
        hit.timestamp = Some(1_800_000_000);
        hit
    }

    fn change(kind: ComparisonKind, text: &str) -> ComparisonLine {
        ComparisonLine {
            kind,
            text: text.into(),
        }
    }

    #[test]
    fn comparison_marks_each_line_and_preserves_plain_text() {
        let lines = [
            change(ComparisonKind::Context, "Пример"),
            change(ComparisonKind::Removed, "<b>before</b>"),
            change(ComparisonKind::Added, "after\n- injected"),
            change(ComparisonKind::Gap, ""),
            change(ComparisonKind::Context, "新版"),
        ];
        assert_eq!(
            diff_text(&lines),
            "  Пример\n- <b>before</b>\n+ after\u{fffd}- injected\n…\n  新版\n",
        );
        assert_eq!(
            caption(&hit("base")),
            format!("base · {}", absolute_date(1_800_000_000).unwrap())
        );
    }

    #[test]
    fn comparison_requires_an_eligible_selection_and_ignores_late_replies() {
        crate::test_gtk::run_gtk(|| {
            let pop = gtk::Popover::new();
            let panel = Panel::new(&pop, &hit("base"));
            assert!(!panel.open.is_sensitive());
            assert!(panel.begin_comparison().is_none());
            let items = vec![
                RelatedItem {
                    hit: hit("copy"),
                    reason: RelationReason::ExactCopy,
                    can_compare: false,
                },
                RelatedItem {
                    hit: hit("revision"),
                    reason: RelationReason::PossibleVersion,
                    can_compare: true,
                },
            ];
            panel.receive(
                0,
                Some(Response::Related {
                    items,
                    truncated: true,
                }),
            );
            assert!(panel.notice.text().contains("subset"));
            assert_eq!(panel.selected().unwrap().hit.id.0, "copy");
            assert!(panel.open.is_sensitive());
            assert!(!panel.compare.is_sensitive());
            assert!(panel.begin_comparison().is_none());

            panel.list.select_row(panel.list.row_at_index(1).as_ref());
            assert!(panel.compare.is_sensitive());
            assert!(matches!(
                panel.begin_comparison(),
                Some(Request::CompareRelated {doc_id, other_id}) if doc_id == "base" && other_id == "revision"
            ));
            panel.back();
            assert!(!panel.comparing());
            assert_eq!(panel.selected().unwrap().hit.id.0, "revision");
            panel.begin_comparison().unwrap();
            let reply = || {
                Some(Response::Comparison {
                    lines: vec![change(ComparisonKind::Added, "new")],
                    truncated: true,
                })
            };
            panel.receive(0, reply());
            assert_eq!(panel.diff.buffer().char_count(), 0);
            panel.receive(1, reply());
            assert!(panel.diff_notice.text().contains("Partial comparison"));
            assert_eq!(panel.diff.buffer().char_count(), 6);
            panel.back();
            assert_eq!(panel.diff.buffer().char_count(), 0);
            assert!(panel.target.text().is_empty());
        });
    }

    #[test]
    fn no_matches_and_identical_text_are_distinct_from_incomplete_replies() {
        crate::test_gtk::run_gtk(|| {
            let pop = gtk::Popover::new();
            let panel = Panel::new(&pop, &hit("base"));
            panel.receive(
                0,
                Some(Response::Related {
                    items: vec![],
                    truncated: false,
                }),
            );
            assert!(panel.notice.text().contains("No related items"));
            assert!(!panel.open.is_sensitive());
            assert!(panel.render_items(None).contains("unavailable"));
            assert!(panel.render_diff(None).contains("unavailable"));
            let empty = |truncated| {
                Some(Response::Comparison {
                    lines: vec![],
                    truncated,
                })
            };
            assert!(panel.render_diff(empty(false)).contains("identical"));
            assert!(
                panel
                    .render_diff(empty(true))
                    .contains("Partial comparison")
            );
        });
    }
}
