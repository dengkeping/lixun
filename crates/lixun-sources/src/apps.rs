//! Applications source — scan .desktop files.

use anyhow::Result;
use lixun_core::{Action, Category, DocId, Document, RowMenuDef, RowMenuItem, RowMenuVerb};
use std::path::{Path, PathBuf};

struct DesktopEntry {
    pub desktop_id: String,
    pub desktop_file: PathBuf,
    pub name: String,
    pub exec: Vec<String>,
    pub terminal: bool,
    pub working_dir: Option<PathBuf>,
    pub icon: Option<String>,
    pub subtitle: String,
}

/// Applications source — scans XDG_DATA_DIRS for .desktop files.
pub struct AppsSource {
    pub search_dirs: Vec<PathBuf>,
}

impl Default for AppsSource {
    fn default() -> Self {
        Self::new()
    }
}

impl AppsSource {
    pub fn new() -> Self {
        let mut dirs = Vec::new();

        if let Ok(xdd) = std::env::var("XDG_DATA_DIRS") {
            for dir in xdd.split(':').filter(|dir| !dir.is_empty()) {
                dirs.push(PathBuf::from(dir).join("applications"));
            }
        } else {
            dirs.push(PathBuf::from("/usr/local/share/applications"));
            dirs.push(PathBuf::from("/usr/share/applications"));
        }

        if let Ok(local) = std::env::var("XDG_DATA_HOME") {
            dirs.insert(0, PathBuf::from(local).join("applications"));
        } else if let Ok(home) = std::env::var("HOME") {
            dirs.insert(0, PathBuf::from(home).join(".local/share/applications"));
        }

        Self { search_dirs: dirs }
    }

    fn desktop_id_from_path(path: &Path) -> Option<String> {
        let stem = path.file_stem()?.to_string_lossy();
        Some(format!("{}.desktop", stem))
    }

    fn parse_desktop_file(path: &Path) -> Option<DesktopEntry> {
        if !path.is_file() {
            return None;
        }
        let content = std::fs::read_to_string(path).ok()?;

        let mut name = String::new();
        let mut exec: Vec<String> = Vec::new();
        let mut terminal = false;
        let mut working_dir = None;
        let mut icon = None;
        let mut generic_name = None;
        let mut comment = None;
        let mut in_desktop_entry = false;

        for line in content.lines() {
            if line.trim() == "[Desktop Entry]" {
                in_desktop_entry = true;
                continue;
            }
            if line.starts_with('[') {
                in_desktop_entry = false;
                continue;
            }
            if !in_desktop_entry {
                continue;
            }

            if let Some((key, val)) = line.split_once('=') {
                match key.trim() {
                    "Name" if name.is_empty() => {
                        name = val.trim().to_string();
                    }
                    "Exec" => {
                        exec = shell_words::split(val.trim())
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|tok| !tok.starts_with('%'))
                            .collect();
                    }
                    "Hidden" | "NoDisplay" if val.trim().eq_ignore_ascii_case("true") => {
                        return None;
                    }
                    "Type" if val.trim() != "Application" => return None,
                    "Path" if !val.trim().is_empty() => {
                        working_dir = Some(PathBuf::from(val.trim()))
                    }
                    "Terminal" => {
                        terminal = val.trim().eq_ignore_ascii_case("true");
                    }
                    "Icon" => {
                        let value = val.trim();
                        if !value.is_empty() {
                            icon = Some(value.to_string());
                        }
                    }
                    "GenericName" => {
                        let value = val.trim();
                        if !value.is_empty() {
                            generic_name = Some(value.to_string());
                        }
                    }
                    "Comment" => {
                        let value = val.trim();
                        if !value.is_empty() {
                            comment = Some(value.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }

        if name.is_empty() || exec.is_empty() {
            return None;
        }

        let desktop_id = Self::desktop_id_from_path(path)?;
        let subtitle = generic_name
            .or(comment)
            .unwrap_or_else(|| desktop_id.clone());

        Some(DesktopEntry {
            desktop_id,
            desktop_file: path.to_path_buf(),
            name,
            exec,
            terminal,
            working_dir,
            icon,
            subtitle,
        })
    }
}

impl AppsSource {
    pub fn index_all(&self) -> Result<Vec<Document>> {
        let mut docs = Vec::new();
        let mut seen = std::collections::HashSet::new();

        for dir in &self.search_dirs {
            if !dir.exists() {
                continue;
            }

            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();

                if !path
                    .extension()
                    .map(|ext| ext == "desktop")
                    .unwrap_or(false)
                {
                    continue;
                }

                // Reserve the desktop ID before parsing. A per-user hidden
                // entry masks a system entry even when it has no Exec line.
                if !seen.insert(entry.file_name()) {
                    continue;
                }
                if let Some(entry) = Self::parse_desktop_file(&path) {
                    docs.push(Document {
                        id: DocId(format!("app:{}", entry.desktop_id)),
                        category: Category::App,
                        title: entry.name,
                        subtitle: entry.subtitle,
                        icon_name: entry.icon,
                        kind_label: Some("Application".into()),
                        body: None,
                        path: path.to_string_lossy().to_string(),
                        mtime: 0,
                        size: 0,
                        secondary_action: None,
                        action: Action::Launch {
                            exec: entry.exec,
                            terminal: entry.terminal,
                            desktop_id: Some(entry.desktop_id.clone()),
                            desktop_file: Some(entry.desktop_file.clone()),
                            working_dir: entry.working_dir,
                        },
                        extract_fail: false,
                        sender: None,
                        recipients: None,
                        source_instance: "builtin:apps".into(),
                        extra: Vec::new(),
                        relations: Default::default(),
                        mime: None,
                    });
                }
            }
        }

        tracing::info!("Applications: indexed {} apps", docs.len());
        Ok(docs)
    }
}

impl crate::source::LiveCatalog for AppsSource {
    fn documents(&self) -> Result<Vec<Document>> {
        self.index_all()
    }
}

impl crate::source::IndexerSource for AppsSource {
    fn live_catalog(&self) -> Option<&dyn crate::source::LiveCatalog> {
        Some(self)
    }

    fn supports_sync(&self) -> bool {
        true
    }

    fn kind(&self) -> &'static str {
        "apps"
    }

    fn row_menu(&self) -> RowMenuDef {
        RowMenuDef {
            items: vec![
                RowMenuItem {
                    label: "Launch".into(),
                    verb: RowMenuVerb::Open,
                    visibility: Default::default(),
                },
                RowMenuItem {
                    label: "Copy name".into(),
                    verb: RowMenuVerb::Copy,
                    visibility: Default::default(),
                },
            ],
        }
    }

    fn watch_paths(
        &self,
        _ctx: &crate::source::SourceContext,
    ) -> Result<Vec<crate::source::WatchSpec>> {
        Ok(self
            .search_dirs
            .iter()
            .filter(|p| p.exists())
            .map(|p| crate::source::WatchSpec {
                path: p.clone(),
                recursive: true,
            })
            .collect())
    }

    fn reconcile_on_startup(&self) -> bool {
        true
    }

    fn on_fs_events(
        &self,
        ctx: &crate::source::SourceContext,
        _events: &[crate::source::SourceEvent],
        sink: &dyn crate::source::MutationSink,
    ) -> Result<()> {
        self.reindex_full(ctx, sink)
    }

    fn reindex_full(
        &self,
        ctx: &crate::source::SourceContext,
        sink: &dyn crate::source::MutationSink,
    ) -> Result<()> {
        let instance_id = ctx.instance_id.to_string();
        let docs = self.index_all()?;
        sink.emit(crate::source::Mutation::DeleteSourceInstance {
            instance_id: instance_id.clone(),
        })?;

        if !docs.is_empty() {
            let mut batch: Vec<Document> = Vec::with_capacity(docs.len());
            for mut doc in docs {
                doc.source_instance = instance_id.clone();
                batch.push(doc);
            }
            sink.emit(crate::source::Mutation::UpsertMany(batch))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn last_app_removed_clears_the_instance() {
        use crate::source::{IndexerSource, Mutation, MutationSink, SourceContext};
        #[derive(Default)]
        struct Capture(std::sync::Mutex<Vec<Mutation>>);
        impl MutationSink for Capture {
            fn emit(&self, m: Mutation) -> Result<()> {
                self.0.lock().unwrap().push(m);
                Ok(())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut source = AppsSource::new();
        source.search_dirs = vec![tmp.path().to_owned()];
        let sink = Capture::default();
        let ctx = SourceContext {
            instance_id: "apps",
            state_dir: tmp.path(),
        };
        let path = tmp.path().join("example.desktop");
        fs::write(
            &path,
            "[Desktop Entry]\nType=Application\nName=Example\nExec=example\n",
        )
        .unwrap();
        assert!(source.supports_sync());
        source.sync(&ctx, &sink).unwrap();
        fs::remove_file(path).unwrap();
        source.on_fs_events(&ctx, &[], &sink).unwrap();
        let mutations = sink.0.into_inner().unwrap();
        assert!(matches!(&mutations[..], [
            Mutation::DeleteSourceInstance { .. }, Mutation::UpsertMany(docs),
            Mutation::DeleteSourceInstance { .. }
        ] if docs.len() == 1));
    }

    #[test]
    fn test_parse_desktop_file_valid() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("firefox.desktop");
        fs::write(
            &path,
            r#"[Desktop Entry]
Name=Firefox
Exec=/usr/bin/firefox %u
Icon=firefox
Type=Application
Terminal=false
"#,
        )
        .unwrap();

        let result = AppsSource::parse_desktop_file(&path);
        assert!(result.is_some());

        let entry = result.unwrap();
        assert_eq!(entry.desktop_id, "firefox.desktop");
        assert_eq!(entry.name, "Firefox");
        assert_eq!(entry.exec, vec!["/usr/bin/firefox".to_string()]);
        assert!(!entry.terminal);
        assert_eq!(entry.icon.as_deref(), Some("firefox"));
    }

    #[test]
    fn test_parse_desktop_file_reads_icon() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("firefox.desktop");
        fs::write(
            &path,
            r#"[Desktop Entry]
Name=Firefox
Exec=/usr/bin/firefox
Icon=firefox
"#,
        )
        .unwrap();

        let entry = AppsSource::parse_desktop_file(&path).unwrap();
        assert_eq!(entry.icon.as_deref(), Some("firefox"));
    }

    #[test]
    fn test_parse_desktop_file_subtitle_precedence() {
        let tmp = tempfile::tempdir().unwrap();

        let generic_path = tmp.path().join("generic.desktop");
        fs::write(
            &generic_path,
            r#"[Desktop Entry]
Name=Generic
Exec=/usr/bin/generic
GenericName=Preferred Subtitle
Comment=Fallback Subtitle
"#,
        )
        .unwrap();
        assert_eq!(
            AppsSource::parse_desktop_file(&generic_path)
                .unwrap()
                .subtitle,
            "Preferred Subtitle"
        );

        let comment_path = tmp.path().join("comment.desktop");
        fs::write(
            &comment_path,
            r#"[Desktop Entry]
Name=Comment
Exec=/usr/bin/comment
Comment=Comment Subtitle
"#,
        )
        .unwrap();
        assert_eq!(
            AppsSource::parse_desktop_file(&comment_path)
                .unwrap()
                .subtitle,
            "Comment Subtitle"
        );

        let fallback_path = tmp.path().join("desktop-id.desktop");
        fs::write(
            &fallback_path,
            r#"[Desktop Entry]
Name=Fallback
Exec=/usr/bin/fallback
"#,
        )
        .unwrap();
        assert_eq!(
            AppsSource::parse_desktop_file(&fallback_path)
                .unwrap()
                .subtitle,
            "desktop-id.desktop"
        );
    }

    #[test]
    fn test_parse_desktop_file_absolute_icon_path() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("absolute.desktop");
        fs::write(
            &path,
            r#"[Desktop Entry]
Name=Firefox
Exec=/usr/bin/firefox
Icon=/usr/share/icons/hicolor/128x128/apps/firefox.png
"#,
        )
        .unwrap();

        let entry = AppsSource::parse_desktop_file(&path).unwrap();
        assert_eq!(
            entry.icon.as_deref(),
            Some("/usr/share/icons/hicolor/128x128/apps/firefox.png")
        );
    }

    #[test]
    fn test_parse_desktop_file_removes_field_codes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.desktop");
        fs::write(
            &path,
            r#"[Desktop Entry]
Name=Test
Exec=/usr/bin/test %f %F %u %U
"#,
        )
        .unwrap();

        let entry = AppsSource::parse_desktop_file(&path).unwrap();
        assert_eq!(entry.exec, vec!["/usr/bin/test".to_string()]);
    }

    #[test]
    fn desktop_exec_preserves_quoted_arg() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("quoted.desktop");
        fs::write(
            &path,
            "[Desktop Entry]\nName=Quoted\nExec=/usr/bin/foo --opt \"hello world\" %f\n",
        )
        .unwrap();

        let entry = AppsSource::parse_desktop_file(&path).unwrap();
        assert_eq!(
            entry.exec,
            vec![
                "/usr/bin/foo".to_string(),
                "--opt".to_string(),
                "hello world".to_string(),
            ]
        );
    }

    #[test]
    fn local_mask_and_launch_directory_override_system_entry() {
        let user = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        let source = AppsSource {
            search_dirs: vec![user.path().to_owned(), system.path().to_owned()],
        };
        let local = user.path().join("example.desktop");
        fs::write(
            system.path().join("example.desktop"),
            "[Desktop Entry]\nName=System\nExec=system\n",
        )
        .unwrap();
        fs::write(&local, "[Desktop Entry]\nHidden=true\n").unwrap();
        assert!(source.index_all().unwrap().is_empty());
        fs::write(
            &local,
            "[Desktop Entry]\nName=Example\nExec=example\nTerminal=true\nPath=/tmp\n",
        )
        .unwrap();
        let docs = source.index_all().unwrap();
        assert_eq!(docs.len(), 1);
        assert!(
            matches!(&docs[0].action, Action::Launch { working_dir: Some(dir), terminal: true, .. } if dir == Path::new("/tmp"))
        );
    }

    #[test]
    fn test_parse_desktop_file_terminal_true() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("terminal.desktop");
        fs::write(
            &path,
            r#"[Desktop Entry]
Name=Terminal
Exec=/usr/bin/terminal
Terminal=true
"#,
        )
        .unwrap();

        let entry = AppsSource::parse_desktop_file(&path).unwrap();
        assert!(entry.terminal);
    }

    #[test]
    fn test_parse_desktop_file_missing_name() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("noname.desktop");
        fs::write(
            &path,
            r#"[Desktop Entry]
Exec=/usr/bin/something
"#,
        )
        .unwrap();

        assert!(AppsSource::parse_desktop_file(&path).is_none());
    }

    #[test]
    fn test_parse_desktop_file_missing_exec() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("noexec.desktop");
        fs::write(
            &path,
            r#"[Desktop Entry]
Name=No Exec
"#,
        )
        .unwrap();

        assert!(AppsSource::parse_desktop_file(&path).is_none());
    }

    #[test]
    fn test_parse_desktop_file_ignores_non_desktop_section() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.desktop");
        fs::write(
            &path,
            r#"[Desktop Action NewWindow]
Name=New Window
Exec=/usr/bin/test --new-window

[Desktop Entry]
Name=Test App
Exec=/usr/bin/test
"#,
        )
        .unwrap();

        let entry = AppsSource::parse_desktop_file(&path).unwrap();
        assert_eq!(entry.name, "Test App");
        assert_eq!(entry.exec, vec!["/usr/bin/test".to_string()]);
    }

    #[test]
    fn test_index_all_with_temp_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let apps_dir = tmp.path().join("applications");
        fs::create_dir_all(&apps_dir).unwrap();

        fs::write(
            apps_dir.join("app1.desktop"),
            r#"[Desktop Entry]
Name=App One
Exec=/usr/bin/app1
"#,
        )
        .unwrap();

        fs::write(
            apps_dir.join("app2.desktop"),
            r#"[Desktop Entry]
Name=App Two
Exec=/usr/bin/app2
"#,
        )
        .unwrap();

        let source = AppsSource {
            search_dirs: vec![apps_dir],
        };

        let docs = source.index_all().unwrap();
        assert_eq!(docs.len(), 2);

        let names: Vec<_> = docs.iter().map(|doc| &doc.title).collect();
        assert!(names.contains(&&"App One".to_string()));
        assert!(names.contains(&&"App Two".to_string()));
        assert!(
            docs.iter()
                .all(|doc| doc.kind_label.as_deref() == Some("Application"))
        );
    }
}
