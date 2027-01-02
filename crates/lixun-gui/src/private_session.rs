//! The search entry is shared by every activation path. Keep the session
//! flag there so the input method and the launcher's history policy agree.
use gtk::prelude::*;

pub(crate) const SHORTCUT: &str = "<Control><Shift>p";

pub(crate) fn active(entry: &gtk::Entry) -> bool {
    entry.input_hints().contains(gtk::InputHints::PRIVATE)
}

/// An empty query is an ordinary click from Recents. None suppresses the
/// entire selection, including both messages sent to older daemons.
pub(crate) fn selection_query(entry: &gtk::Entry) -> Option<glib::GString> {
    (!active(entry)).then(|| entry.text())
}

pub(crate) fn set_active(entry: &gtk::Entry, private: bool) {
    // Keep the private hint set while clearing. The empty-entry handler
    // must not start a Recents request on either side of the transition.
    entry.reset_im_context();
    entry.set_enable_undo(false);
    let hints = entry.input_hints();
    entry.set_input_hints(hints | gtk::InputHints::PRIVATE);
    // A new buffer also invalidates asynchronous query replacements.
    entry.set_buffer(&gtk::EntryBuffer::default());
    if !private {
        entry.set_input_hints(hints - gtk::InputHints::PRIVATE);
        entry.set_enable_undo(true);
    }
}

pub(crate) fn indicator(entry: &gtk::Entry) -> gtk::Label {
    let banner = gtk::Label::builder()
        .label("Private session · Lixun won’t save searches or clicks")
        .css_classes(["lixun-status-label"])
        .halign(gtk::Align::Start)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .margin_start(10)
        .margin_bottom(8)
        .visible(false)
        .build();
    let label = banner.clone();
    entry.connect_input_hints_notify(move |entry| {
        let private = active(entry);
        label.set_visible(private);
        let name = if private { "Private search" } else { "Search" };
        entry.update_property(&[gtk::accessible::Property::Label(name)]);
    });
    banner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_input_has_no_selection_record_or_undo_across_sessions() {
        crate::test_gtk::run_gtk(|| {
            let entry = gtk::Entry::new();
            let banner = indicator(&entry);
            assert_eq!(selection_query(&entry).as_deref(), Some(""));
            entry.set_text("before");
            set_active(&entry, true);
            assert!(banner.is_visible());
            assert!(entry.text().is_empty());
            assert!(!entry.enables_undo());
            assert!(selection_query(&entry).is_none());
            let buffer = entry.buffer();
            entry.set_text("example");
            assert!(selection_query(&entry).is_none());
            set_active(&entry, false);
            assert!(!banner.is_visible());
            assert_ne!(buffer, entry.buffer());
            assert!(entry.enables_undo());
            assert!(entry.text().is_empty());
            entry.set_text("after");
            assert_eq!(selection_query(&entry).as_deref(), Some("after"));
        });
    }
}
