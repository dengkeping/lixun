//! Shared desktop launch semantics for the launcher and default preview actions.
use anyhow::Result;
use gio_unix::DesktopAppInfo;
use gtk::gio;
use gtk::prelude::*;
use lixun_core::Action;

use crate::reaper::spawn_reaped;

pub(crate) fn file_uri(abs: &std::path::Path) -> String {
    let mut out = String::from("file://");
    let s = abs.to_string_lossy();
    let mut first = true;
    for seg in s.split('/') {
        if !first {
            out.push('/');
        }
        first = false;
        for b in seg.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
    }
    out
}

/// How to spawn a terminal-mode app: which binary to invoke and what
/// argv to prepend before the user command's tokens. Encodes the
/// three-way fallback below.
#[derive(Debug, PartialEq, Eq)]
struct TerminalSpawn {
    program: String,
    args_before_exec: Vec<&'static str>,
}

/// Resolve how to spawn a terminal emulator for
/// `Action::Launch { terminal: true, .. }`. Three-tier fallback:
/// 1. `xdg-terminal-exec` — freedesktop's proposed Default Terminal
///    Execution spec; honours user's `xdg-terminals.list`. Takes the
///    command directly (no `-e` prefix).
/// 2. `$TERMINAL` env var — widely-supported de-facto convention.
///    Invoked as `$TERMINAL -e <cmd>`.
/// 3. `xterm -e <cmd>` — universal last-resort fallback.
///
/// Split from `terminal_spawn()` so it can be unit-tested without
/// mutating `$TERMINAL` or `$PATH` (Rust 2024 makes `env::set_var`
/// unsafe). Caller supplies the two environmental inputs.
fn resolve_terminal_spawn(
    xdg_terminal_exec_on_path: bool,
    env_terminal: Option<&str>,
) -> TerminalSpawn {
    if xdg_terminal_exec_on_path {
        return TerminalSpawn {
            program: "xdg-terminal-exec".to_string(),
            args_before_exec: vec![],
        };
    }
    if let Some(t) = env_terminal.filter(|v| !v.is_empty()) {
        return TerminalSpawn {
            program: t.to_string(),
            args_before_exec: vec!["-e"],
        };
    }
    TerminalSpawn {
        program: "xterm".to_string(),
        args_before_exec: vec!["-e"],
    }
}

fn launch_argv(exec: &[String]) -> Option<(&str, &[String])> {
    exec.split_first().map(|(p, a)| (p.as_str(), a))
}

fn terminal_spawn() -> TerminalSpawn {
    let on_path = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|p| p.join("xdg-terminal-exec").is_file()))
        .unwrap_or(false);
    resolve_terminal_spawn(on_path, std::env::var("TERMINAL").ok().as_deref())
}

fn show_in_file_manager(path: &std::path::Path) -> Result<()> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let conn = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    conn.call_sync(
        Some("org.freedesktop.FileManager1"),
        "/org/freedesktop/FileManager1",
        "org.freedesktop.FileManager1",
        "ShowItems",
        Some(&(vec![file_uri(&abs)], "").to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        1000,
        gio::Cancellable::NONE,
    )?;
    Ok(())
}

/// Construct a `Command` invoking `xdg-open <target>` without any
/// separator argument.
///
/// The xdg-utils `xdg-open` shell script does NOT accept `--` as an
/// option terminator. Its argument parser rejects any argument
/// starting with `-` (including `--`) with `exit_failure_syntax`,
/// printing `xdg-open: unexpected option '--'` and exiting non-zero.
/// All call sites must invoke `xdg-open <target>` directly.
///
/// Bare-target invocation is safe: indexed paths from lixun sources
/// are absolute (begin with `/`), extracted embedded payloads live
/// under `$XDG_RUNTIME_DIR/lixun/embedded/...` (also absolute), and URI
/// schemes always begin with ALPHA per RFC 3986, so no target value
/// can collide with a flag-shaped argument.
fn xdg_open_command(target: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut c = std::process::Command::new("xdg-open");
    c.arg(target.as_ref());
    c
}

/// Whether a desktop action can complete without an interactive launcher.
pub fn can_launch(action: &Action) -> bool {
    !matches!(
        action,
        Action::ReplaceQuery { .. } | Action::ExecCapture { .. } | Action::CopyText { .. }
    )
}

/// Start a generic external action and reap any child owned by this process.
pub fn launch_action(action: &Action) -> Result<()> {
    launch(action, None)
}

/// A session can only reopen document targets. Validate an embedded
/// payload again on the same bytes that will be written to the temp file.
pub fn launch_document(action: &Action, payload_digest: Option<&str>) -> Result<()> {
    anyhow::ensure!(lixun_core::can_reopen(action), "Cannot reopen this action");
    anyhow::ensure!(
        !matches!(action, Action::OpenEmbedded { .. }) || payload_digest.is_some(),
        "Missing document identity"
    );
    launch(action, payload_digest)
}

fn launch(action: &Action, payload_digest: Option<&str>) -> Result<()> {
    match action {
        Action::Launch {
            exec,
            terminal,
            desktop_id,
            desktop_file,
            working_dir,
        } => {
            if !terminal && working_dir.is_none() {
                if let Some(id) = desktop_id.as_deref()
                    && let Some(app) = DesktopAppInfo::new(id)
                {
                    app.launch(&[], None::<&gio::AppLaunchContext>)?;
                    return Ok(());
                }
                if let Some(path) = desktop_file.as_ref()
                    && let Some(app) = DesktopAppInfo::from_filename(path)
                {
                    app.launch(&[], None::<&gio::AppLaunchContext>)?;
                    return Ok(());
                }
            }

            launch_command(exec, *terminal, working_dir.as_deref())
        }
        Action::OpenFile { path } => {
            let mut builder = xdg_open_command(path);
            spawn_reaped(&mut builder)?;
            Ok(())
        }
        Action::ShowInFileManager { path } => reveal_in_file_manager(path),
        Action::OpenEmbedded {
            container,
            byte_offset,
            length,
            mime: _,
            encoding,
            suggested_filename,
        } => {
            let target = lixun_core::embedded::extract_checked(
                container,
                *byte_offset,
                *length,
                encoding,
                suggested_filename,
                payload_digest,
            )?;
            let mut builder = xdg_open_command(&target);
            spawn_reaped(&mut builder)?;
            Ok(())
        }
        Action::OpenUri { uri } => {
            let mut builder = xdg_open_command(uri);
            spawn_reaped(&mut builder)?;
            Ok(())
        }
        Action::Exec {
            cmdline,
            working_dir,
            terminal,
        } => launch_command(cmdline, *terminal, working_dir.as_deref()),
        Action::ReplaceQuery { .. } | Action::ExecCapture { .. } | Action::CopyText { .. } => {
            anyhow::bail!("action requires an interactive launcher")
        }
    }
}

fn launch_command(
    exec: &[String],
    terminal: bool,
    working_dir: Option<&std::path::Path>,
) -> Result<()> {
    let mut command = build_command(exec, terminal.then(terminal_spawn), working_dir)?;
    spawn_reaped(&mut command)?;
    Ok(())
}

fn build_command(
    exec: &[String],
    terminal: Option<TerminalSpawn>,
    working_dir: Option<&std::path::Path>,
) -> Result<std::process::Command> {
    let Some((program, args)) = launch_argv(exec) else {
        anyhow::bail!("empty command line");
    };
    let mut builder = if let Some(spawn) = terminal {
        let mut wrapper = std::process::Command::new(spawn.program);
        wrapper.args(spawn.args_before_exec).arg(program);
        wrapper
    } else {
        std::process::Command::new(program)
    };
    builder.args(args);
    if let Some(dir) = working_dir {
        builder.current_dir(dir);
    }
    Ok(builder)
}

fn reveal_in_file_manager(path: &std::path::Path) -> Result<()> {
    if path.is_dir() {
        let mut builder = xdg_open_command(path);
        spawn_reaped(&mut builder)?;
    } else {
        match show_in_file_manager(path) {
            Ok(()) => {}
            Err(e) => {
                tracing::debug!("FileManager1 DBus call failed: {e}; falling back to xdg-open");
                if let Some(parent) = path.parent() {
                    let mut builder = xdg_open_command(parent);
                    spawn_reaped(&mut builder)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{file_uri, launch_argv, resolve_terminal_spawn};
    use std::path::Path;

    #[test]
    fn terminal_and_direct_launch_preserve_argv_and_working_directory() {
        let exec = vec!["tool".to_string(), "one argument".to_string()];
        let dir = Some(Path::new("/tmp/test dir"));
        let term = resolve_terminal_spawn(false, Some("my-terminal"));
        let wrapped = super::build_command(&exec, Some(term), dir).unwrap();
        assert_eq!(wrapped.get_program(), "my-terminal");
        assert_eq!(wrapped.get_current_dir(), dir);
        assert!(wrapped.get_args().eq(["-e", "tool", "one argument"]));
        let direct = super::build_command(&exec, None, dir).unwrap();
        assert_eq!(direct.get_program(), "tool");
        assert_eq!(direct.get_current_dir(), dir);
        assert!(direct.get_args().eq(["one argument"]));
        assert!(super::build_command(&[], None, dir).is_err());
    }

    #[test]
    fn dispatch_launch_uses_vec_directly_no_split() {
        let exec: Vec<String> = vec!["echo".into(), "hello world".into()];
        let (program, args) = launch_argv(&exec).expect("non-empty exec");
        assert_eq!(program, "echo");
        assert_eq!(args, &["hello world".to_string()]);
    }

    #[test]
    fn launch_argv_returns_none_for_empty() {
        let exec: Vec<String> = Vec::new();
        assert!(launch_argv(&exec).is_none());
    }

    #[test]
    fn terminal_prefers_xdg_terminal_exec_when_present() {
        let spawn = resolve_terminal_spawn(true, Some("foot"));
        assert_eq!(spawn.program, "xdg-terminal-exec");
        assert!(spawn.args_before_exec.is_empty());
    }

    #[test]
    fn terminal_xdg_exec_wins_even_if_no_env() {
        let spawn = resolve_terminal_spawn(true, None);
        assert_eq!(spawn.program, "xdg-terminal-exec");
        assert!(spawn.args_before_exec.is_empty());
    }

    #[test]
    fn terminal_uses_env_value_when_xdg_exec_absent() {
        let spawn = resolve_terminal_spawn(false, Some("foot"));
        assert_eq!(spawn.program, "foot");
        assert_eq!(spawn.args_before_exec, vec!["-e"]);
    }

    #[test]
    fn terminal_falls_back_to_xterm_when_all_absent() {
        let spawn = resolve_terminal_spawn(false, None);
        assert_eq!(spawn.program, "xterm");
        assert_eq!(spawn.args_before_exec, vec!["-e"]);
    }

    #[test]
    fn terminal_falls_back_to_xterm_when_env_empty() {
        let spawn = resolve_terminal_spawn(false, Some(""));
        assert_eq!(spawn.program, "xterm");
        assert_eq!(spawn.args_before_exec, vec!["-e"]);
    }

    #[test]
    fn test_file_uri_ascii() {
        assert_eq!(file_uri(Path::new("/tmp/foo.txt")), "file:///tmp/foo.txt");
    }

    #[test]
    fn test_file_uri_spaces() {
        assert_eq!(
            file_uri(Path::new("/tmp/hello world.txt")),
            "file:///tmp/hello%20world.txt"
        );
    }

    #[test]
    fn test_file_uri_utf8() {
        assert_eq!(
            file_uri(Path::new("/home/u/Café.pdf")),
            "file:///home/u/Caf%C3%A9.pdf"
        );
    }

    #[test]
    fn test_file_uri_preserves_separators() {
        let result = file_uri(Path::new("/a/b/c/d/e.txt"));
        assert!(!result.contains("%2F"));
        assert!(!result.contains("%2f"));
        assert_eq!(result, "file:///a/b/c/d/e.txt");
    }

    #[test]
    fn xdg_open_command_omits_unsupported_separator() {
        use super::xdg_open_command;
        use std::ffi::OsStr;
        let cmd = xdg_open_command("/tmp/foo.pdf");
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert!(
            !args.iter().any(|a| *a == "--"),
            "xdg-open (xdg-utils) rejects `--` with 'unexpected option'; the helper must not pass it"
        );
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(strs, vec!["/tmp/foo.pdf".to_string()]);
    }

    #[test]
    fn xdg_open_command_passes_pathbuf_through_unchanged() {
        use super::xdg_open_command;
        use std::ffi::OsStr;
        use std::path::PathBuf;
        let p = PathBuf::from("/home/user/Documents/spec.pdf");
        let cmd = xdg_open_command(&p);
        let args: Vec<&OsStr> = cmd.get_args().collect();
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(strs, vec!["/home/user/Documents/spec.pdf".to_string()]);
    }
}
