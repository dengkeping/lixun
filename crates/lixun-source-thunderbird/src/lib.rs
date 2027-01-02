//! Thunderbird source plugin: gloda-SQLite messages + mbox attachments.
//!
//! Daemon loads this plugin only when the user config contains a
//! `[thunderbird]` section. ThunderbirdFactory parses the section and
//! produces one or two `IndexerSource` instances (gloda plus, optionally,
//! tb_attachments). Profile auto-discovery is internal to this crate —
//! neither the daemon nor any other crate needs to call find_profile.

pub mod attachments;
pub mod gloda;
pub mod mbox;

mod factory;

pub use attachments::ThunderbirdAttachmentsSource;
pub use factory::ThunderbirdFactory;
pub use gloda::GlodaSource;

/// Only dot-atom Message-IDs are shared across stores. Local keys are
/// mailbox-specific and the local part of a Message-ID is case-sensitive.
fn message_identity(id: &str) -> Option<String> {
    let (local, domain) = id.split_once('@')?;
    let valid_atom = |atom: &str| {
        !atom.is_empty()
            && atom
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b))
    };
    local
        .split('.')
        .chain(domain.split('.'))
        .all(valid_atom)
        .then(|| format!("mid:{local}@{}", domain.to_ascii_lowercase()))
}

/// Strip at most one pair so malformed brackets cannot turn into a valid ID.
fn strip_angle_brackets(s: String) -> String {
    let trimmed = s.trim();
    trimmed
        .strip_prefix('<')
        .and_then(|id| id.strip_suffix('>'))
        .unwrap_or(trimmed)
        .to_owned()
}

#[cfg(test)]
mod test_support {
    use lixun_sources::source::{Mutation, MutationSink};

    #[derive(Default)]
    pub struct Capture(pub std::sync::Mutex<Vec<Mutation>>);

    impl MutationSink for Capture {
        fn emit(&self, mutation: Mutation) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(mutation);
            Ok(())
        }
    }
}
