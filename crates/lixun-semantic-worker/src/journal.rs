use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS progress (
    doc_id      TEXT PRIMARY KEY,
    channel     TEXT NOT NULL,
    embedded_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS backfill_meta (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
);
";

pub struct EmbeddingVersion {
    pub channel: String,
    pub mtime: i64,
    pub fingerprint: Option<Vec<u8>>,
}

pub struct BackfillJournal {
    conn: Connection,
}

impl BackfillJournal {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating journal dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening backfill journal at {}", path.display()))?;
        conn.execute_batch(SCHEMA)
            .context("initializing backfill journal schema")?;
        ensure_mtime_column(&conn)?;
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('progress') WHERE name = 'fingerprint'")?
            .exists([])?
        {
            // A missing fingerprint makes old rows stale on their first update.
            conn.execute("ALTER TABLE progress ADD COLUMN fingerprint BLOB", [])?;
        }
        Ok(Self { conn })
    }

    pub fn record(
        &mut self,
        doc_id: &str,
        channel: &str,
        embedded_at: i64,
        mtime: i64,
        fingerprint: &[u8],
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO progress (doc_id, channel, embedded_at, mtime, fingerprint) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![doc_id, channel, embedded_at, mtime, fingerprint],
            )
            .context("backfill journal: record progress")?;
        Ok(())
    }

    pub fn version(&self, doc_id: &str) -> Result<Option<EmbeddingVersion>> {
        self.conn
            .query_row(
                "SELECT channel, mtime, fingerprint FROM progress WHERE doc_id = ?1",
                [doc_id],
                |row| {
                    Ok(EmbeddingVersion {
                        channel: row.get(0)?,
                        mtime: row.get(1)?,
                        fingerprint: row.get(2)?,
                    })
                },
            )
            .optional()
            .context("backfill journal: reading embedding version")
    }

    pub fn forget(&mut self, doc_id: &str) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM progress WHERE doc_id = ?1",
                rusqlite::params![doc_id],
            )
            .context("backfill journal: forget doc")?;
        Ok(())
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        match self.conn.query_row(
            "SELECT v FROM backfill_meta WHERE k = ?1",
            rusqlite::params![key],
            |row| row.get::<_, String>(0),
        ) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e).context("backfill journal: meta_get"),
        }
    }

    pub fn meta_set(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO backfill_meta (k, v) VALUES (?1, ?2)",
                rusqlite::params![key, value],
            )
            .context("backfill journal: meta_set")?;
        Ok(())
    }
}

/// Adds the `mtime` column to journals created before staleness
/// tracking existed. Rows migrated this way have an unknown version.
fn ensure_mtime_column(conn: &Connection) -> Result<()> {
    let has_column = conn
        .prepare("SELECT 1 FROM pragma_table_info('progress') WHERE name = 'mtime'")
        .context("backfill journal: inspecting progress schema")?
        .exists([])
        .context("backfill journal: checking mtime column")?;
    if !has_column {
        conn.execute(
            "ALTER TABLE progress ADD COLUMN mtime INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .context("backfill journal: adding mtime column")?;
    }
    Ok(())
}

/// Default location: `$XDG_STATE_HOME/lixun/semantic-backfill.sqlite`,
/// falling back to `$XDG_DATA_HOME/state/lixun/...` on platforms where
/// `dirs::state_dir()` returns `None` (notably non-Linux).
pub fn default_journal_path() -> Result<PathBuf> {
    let state = dirs::state_dir().or_else(|| dirs::data_local_dir().map(|p| p.join("state")));
    let base = state.context("XDG state directory unavailable")?;
    Ok(base.join("lixun").join("semantic-backfill.sqlite"))
}
