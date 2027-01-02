//! Work sessions only accept references. Clients never supply launch actions.
use lixun_core::Hit;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkSessionCommand {
    List,
    Inspect {
        name: String,
    },
    Add {
        name: String,
        doc_id: String,
    },
    Remove {
        name: String,
        key: u64,
    },
    Rename {
        name: String,
        new_name: String,
    },
    Delete {
        name: String,
        expected_revision: u64,
    },
    Suggest {
        name: String,
    },
    AddSuggested {
        name: String,
        expected_revision: u64,
        doc_id: String,
        token: String,
    },
}

/// A suggestion is display-only. Opening a document still requires resolving
/// a saved reference through the normal work session path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSuggestion {
    pub doc_id: String,
    pub title: String,
    pub subtitle: String,
    pub anchor_title: String,
    pub reason: SuggestionReason,
    /// Opaque version of the reviewed target and evidence.
    pub token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SuggestionReason {
    Parent,
    Child,
    ExactCopy,
    ParentOfCopy,
    OpenedNearby { seconds: u32 },
}

impl SessionSuggestion {
    pub fn explanation(&self) -> String {
        use SuggestionReason::*;
        let anchor = &self.anchor_title;
        match self.reason {
            Parent => format!("Contains “{anchor}”"),
            Child => format!("Part of “{anchor}”"),
            ExactCopy => format!("Exact copy of “{anchor}”"),
            ParentOfCopy => format!("Contains an exact copy of “{anchor}”"),
            OpenedNearby { seconds: 0..=60 } => {
                format!("Opened within a minute of “{anchor}”")
            }
            OpenedNearby { seconds } => {
                format!(
                    "Opened within {} minutes of “{anchor}”",
                    seconds.div_ceil(60)
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSessionSummary {
    pub name: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkSession {
    pub revision: u64,
    pub name: String,
    pub entries: Vec<WorkSessionEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkSessionEntry {
    /// Remains valid if another client removes or adds items.
    pub key: u64,
    /// Missing and hidden items have no identifying information on the wire.
    pub hit: Option<Hit>,
    pub changed: bool,
    /// Only embedded targets need byte verification at launch.
    pub payload_digest: Option<String>,
}

pub use lixun_core::can_reopen;

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_core::Action;
    #[test]
    fn only_reopens_documents_with_valid_targets() {
        assert!(can_reopen(&Action::OpenFile {
            path: "/tmp/notes".into()
        }));
        assert!(!can_reopen(&Action::OpenFile {
            path: "relative".into()
        }));
        assert!(can_reopen(&Action::OpenUri {
            uri: "example+doc:42".into()
        }));
        for uri in ["", ":x", "example:", "--option:x", "a:\n"] {
            assert!(!can_reopen(&Action::OpenUri { uri: uri.into() }));
        }
        assert!(!can_reopen(&Action::Exec {
            cmdline: vec!["true".into()],
            working_dir: None,
            terminal: false
        }));
        assert!(!can_reopen(&Action::ReplaceQuery { q: "q".into() }));
    }
}
