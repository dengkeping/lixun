use lixun_core::paths::canonical_fs_path_str;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

// Older manifests store a single Unix second. Read them without losing
// offline entries, then upgrade each accessible path on its next scan.
#[derive(Debug, Serialize, Deserialize, Copy, Clone, Eq, PartialEq)]
#[serde(untagged)]
enum FileVersion {
    Legacy(i64),
    Exact(i64, u32, u64),
}

impl FileVersion {
    fn time(self) -> (i64, u32) {
        match self {
            Self::Legacy(seconds) => (seconds, 0),
            Self::Exact(seconds, nanos, _) => (seconds, nanos),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Manifest {
    files: HashMap<String, FileVersion>,
    #[serde(default)]
    mounts: BTreeSet<PathBuf>,
}

impl Manifest {
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("manifest.json");
        let raw: Self = match std::fs::read_to_string(&path) {
            Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
            Err(_) => return Self::default(),
        };
        Self::canonicalize_keys(raw)
    }

    fn canonicalize_keys(raw: Self) -> Self {
        let mut migrated: HashMap<String, FileVersion> = HashMap::with_capacity(raw.files.len());
        let mut rewritten: usize = 0;
        for (key, mtime) in raw.files {
            let canon = canonical_fs_path_str(Path::new(&key));
            if canon != key {
                rewritten += 1;
            }
            migrated
                .entry(canon)
                .and_modify(|existing| {
                    if mtime.time() > existing.time() {
                        *existing = mtime;
                    }
                })
                .or_insert(mtime);
        }
        if rewritten > 0 {
            tracing::info!(
                "Manifest: canonicalised {} entries ({} unique after merge)",
                rewritten,
                migrated.len(),
            );
        }
        Self {
            files: migrated,
            mounts: raw.mounts,
        }
    }

    pub fn save(&self, state_dir: &Path) {
        if let Err(error) = self.save_checked(state_dir) {
            tracing::error!(%error, "cannot save filesystem manifest");
        }
    }

    pub fn save_checked(&self, state_dir: &Path) -> anyhow::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(state_dir)?;
        serde_json::to_writer(file.as_file_mut(), self)?;
        file.as_file().sync_all()?;
        file.persist(state_dir.join("manifest.json"))?;
        Ok(())
    }

    /// A detached volume can leave a readable, empty mountpoint. Preserve
    /// its committed documents until the mount reappears, including on restart.
    pub fn offline_mounts(&mut self, roots: &[PathBuf]) -> Vec<PathBuf> {
        let roots: Vec<_> = roots
            .iter()
            .filter_map(|p| p.canonicalize().or_else(|_| std::path::absolute(p)).ok())
            .collect();
        self.mounts.retain(|p| {
            roots
                .iter()
                .any(|root| root.starts_with(p) || p.starts_with(root))
        });
        let Ok(observed) = mounted_areas(&roots) else {
            return self.mounts.iter().cloned().collect();
        };
        let missing = self.mounts.difference(&observed).cloned().collect();
        self.mounts.extend(observed);
        missing
    }

    pub fn is_unchanged(&self, path: &str, mtime: i64) -> bool {
        self.files
            .get(path)
            .is_some_and(|version| version.time().0 == mtime)
    }

    pub fn update(&mut self, path: String, mtime: i64) {
        self.files.insert(path, FileVersion::Legacy(mtime));
    }

    pub(crate) fn matches_version(&self, path: &str, seconds: i64, nanos: u32, size: u64) -> bool {
        self.files.get(path) == Some(&FileVersion::Exact(seconds, nanos, size))
    }

    pub(crate) fn legacy_version(&self, path: &str, seconds: i64) -> bool {
        self.files.get(path) == Some(&FileVersion::Legacy(seconds))
    }

    pub(crate) fn record_version(&mut self, path: String, seconds: i64, nanos: u32, size: u64) {
        self.files
            .insert(path, FileVersion::Exact(seconds, nanos, size));
    }

    /// Watcher updates can commit independently of the last saved walk.
    /// Include these paths in deletion reconciliation even after a restart.
    pub fn include_indexed_paths(&mut self, ids: &std::collections::HashSet<String>) {
        for path in ids.iter().filter_map(|id| id.strip_prefix("fs:")) {
            if !self.files.contains_key(path) {
                self.update(path.to_owned(), i64::MIN);
            }
        }
    }

    pub fn remove(&mut self, path: &str) {
        self.files.remove(path);
    }

    pub fn known_paths(&self) -> impl Iterator<Item = &String> {
        self.files.keys()
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Mount information is read once per scan. Linux escapes delimiters in
/// this table even for paths that contain literal backslashes.
pub(crate) fn mounted_areas(roots: &[PathBuf]) -> std::io::Result<BTreeSet<PathBuf>> {
    use std::os::unix::ffi::OsStringExt;
    let table = std::fs::read("/proc/self/mountinfo")?;
    let mut mounts = BTreeSet::new();
    for path in table
        .split(|&b| b == b'\n')
        .filter_map(|line| line.split(|&b| b == b' ').nth(4))
    {
        let mut decoded = Vec::with_capacity(path.len());
        let mut pos = 0;
        while pos < path.len() {
            if path[pos] == b'\\'
                && let Some(code) = path.get(pos + 1..pos + 4)
                && let Some(byte) = match code {
                    b"040" => Some(b' '),
                    b"011" => Some(b'\t'),
                    b"012" => Some(b'\n'),
                    b"134" => Some(b'\\'),
                    _ => None,
                }
            {
                decoded.push(byte);
                pos += 4;
            } else {
                decoded.push(path[pos]);
                pos += 1;
            }
        }
        let mount = PathBuf::from(std::ffi::OsString::from_vec(decoded));
        if roots
            .iter()
            .any(|root| root.starts_with(&mount) || mount.starts_with(root))
        {
            mounts.insert(mount);
        }
    }
    Ok(mounts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_default_manifest_is_empty() {
        let m = Manifest::default();
        assert_eq!(m.len(), 0);
    }

    #[test]
    fn test_update_and_is_unchanged() {
        let mut m = Manifest::default();
        m.update("/tmp/test.txt".to_string(), 12345);
        assert!(m.is_unchanged("/tmp/test.txt", 12345));
        assert!(!m.is_unchanged("/tmp/test.txt", 99999));
        assert!(!m.is_unchanged("/tmp/other.txt", 12345));
    }

    #[test]
    fn versions_survive_reload_and_observe_subsecond_and_size_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut manifest = Manifest::default();
        manifest.update("/legacy".into(), 100);
        manifest.record_version("/fresh".into(), 100, 23, 10);
        manifest.save_checked(tmp.path()).unwrap();
        let loaded = Manifest::load(tmp.path());
        assert!(loaded.legacy_version("/legacy", 100));
        assert!(!loaded.matches_version("/legacy", 100, 0, 0));
        assert!(loaded.matches_version("/fresh", 100, 23, 10));
        assert!(!loaded.matches_version("/fresh", 100, 24, 10));
        assert!(!loaded.matches_version("/fresh", 100, 23, 11));
    }

    #[test]
    fn test_remove() {
        let mut m = Manifest::default();
        m.update("/tmp/test.txt".to_string(), 12345);
        assert_eq!(m.len(), 1);
        m.remove("/tmp/test.txt");
        assert_eq!(m.len(), 0);
        assert!(!m.is_unchanged("/tmp/test.txt", 12345));
    }

    #[test]
    fn test_known_paths() {
        let mut m = Manifest::default();
        m.update("/a.txt".to_string(), 1);
        m.update("/b.txt".to_string(), 2);
        m.update("/c.txt".to_string(), 3);
        let paths: Vec<_> = m.known_paths().collect();
        assert_eq!(paths.len(), 3);
    }

    #[test]
    fn test_save_and_load_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = Manifest::default();
        m.update("/tmp/a.txt".to_string(), 100);
        m.update("/tmp/b.txt".to_string(), 200);
        m.save(tmp.path());

        let loaded = Manifest::load(tmp.path());
        assert!(loaded.is_unchanged("/tmp/a.txt", 100));
        assert!(loaded.is_unchanged("/tmp/b.txt", 200));
        assert_eq!(loaded.len(), 2);
    }

    #[test]
    fn test_load_nonexistent_returns_default() {
        let tmp = tempfile::tempdir().unwrap();
        let m = Manifest::load(tmp.path());
        assert_eq!(m.len(), 0);
    }

    #[test]
    fn test_load_corrupt_json_returns_default() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("manifest.json"), "not json").unwrap();
        let m = Manifest::load(tmp.path());
        assert_eq!(m.len(), 0);
    }

    #[test]
    fn test_update_overwrites_mtime() {
        let mut m = Manifest::default();
        m.update("/tmp/test.txt".to_string(), 100);
        m.update("/tmp/test.txt".to_string(), 200);
        assert!(m.is_unchanged("/tmp/test.txt", 200));
        assert!(!m.is_unchanged("/tmp/test.txt", 100));
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn load_canonicalises_symlinked_keys_and_merges_duplicates() {
        use std::os::unix::fs as unix_fs;

        let tmp = tempfile::tempdir().unwrap();

        let real_dir = tmp.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        let real_file = real_dir.join("doc.txt");
        fs::write(&real_file, b"x").unwrap();

        let link_dir = tmp.path().join("link");
        unix_fs::symlink(&real_dir, &link_dir).unwrap();
        let aliased = link_dir.join("doc.txt");

        let canonical = canonical_fs_path_str(&real_file);
        let aliased_str = aliased.to_string_lossy().into_owned();
        let raw_stored = fs::canonicalize(&real_file)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_ne!(
            aliased_str, canonical,
            "symlink alias must differ from canonical"
        );

        let mut pre = Manifest::default();
        pre.update(aliased_str.clone(), 100);
        pre.update(raw_stored.clone(), 200);
        pre.save(tmp.path());

        let loaded = Manifest::load(tmp.path());
        assert_eq!(
            loaded.len(),
            1,
            "alias + canonical keys must collapse to one"
        );
        assert!(
            loaded.is_unchanged(&canonical, 200),
            "merged mtime must be the newest of the two aliases"
        );
    }

    #[test]
    fn load_is_idempotent_on_canonical_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.txt");
        fs::write(&file, b"x").unwrap();
        let canonical = canonical_fs_path_str(&file);

        let mut pre = Manifest::default();
        pre.update(canonical.clone(), 42);
        pre.save(tmp.path());

        let first = Manifest::load(tmp.path());
        first.save(tmp.path());
        let second = Manifest::load(tmp.path());

        assert_eq!(second.len(), 1);
        assert!(second.is_unchanged(&canonical, 42));
    }
}
