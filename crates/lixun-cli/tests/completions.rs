use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;

fn cli(runtime: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lixun-cli"));
    cmd.current_dir(runtime)
        .env("XDG_RUNTIME_DIR", runtime)
        .env_remove("LIXUN_CLI_COMPLETE");
    cmd
}

fn candidates(runtime: &Path, shell: &str, words: &[&str]) -> Vec<String> {
    let output = cli(runtime)
        .env("LIXUN_CLI_COMPLETE", shell)
        .env("_CLAP_COMPLETE_INDEX", words.len().to_string())
        .env_remove("_CLAP_IFS")
        .args(["--", "lixun-cli"])
        .args(words)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| line.split('\t').next().unwrap().to_owned())
        .collect()
}

#[test]
fn scripts_and_builtin_values_work_without_contacting_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let socket = UnixListener::bind(path.join("lixun.sock")).unwrap();
    socket.set_nonblocking(true).unwrap();
    for (shell, marker) in [
        ("bash", "COMPREPLY"),
        ("fish", "complete "),
        ("zsh", "#compdef lixun-cli"),
        ("elvish", "edit:completion:arg-completer"),
        ("powershell", "Register-ArgumentCompleter"),
    ] {
        let output = cli(path).args(["completions", shell]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let script = String::from_utf8(output.stdout).unwrap();
        assert!(script.contains(marker) && script.contains("LIXUN_CLI_COMPLETE"));
        assert!(!script.contains(env!("CARGO_BIN_EXE_lixun-cli")));
        assert_eq!(candidates(path, shell, &["impact", "set", "m"]), ["medium"]);
    }
    assert!(matches!(socket.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    let bad = cli(path).args(["completions", "invalid"]).output().unwrap();
    assert!(!bad.status.success() && bad.stdout.is_empty());
}

#[test]
fn fish_completes_nested_verbs_flags_choices_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let fish = |words: &[&str]| candidates(path, "fish", words);
    assert_eq!(fish(&["sessions", "sug"]), ["suggest"]);
    assert_eq!(fish(&["search", "--ex"]), ["--explain"]);
    assert_eq!(fish(&["forget", "--period", "w"]), ["week"]);
    assert_eq!(fish(&["completions", "f"]), ["fish"]);
    std::fs::write(path.join("sample file"), "").unwrap();
    std::fs::create_dir(path.join("sample dir")).unwrap();
    assert_eq!(fish(&["preview-root", "sam"]), ["sample dir/"]);
    assert!(fish(&["related", "--compare", "sam"]).contains(&"sample file".to_string()));
    assert!(fish(&["sessions", "open", "sam"]).is_empty());
}

#[test]
fn stalled_plugin_discovery_falls_back_to_builtin_commands() {
    let dir = tempfile::tempdir().unwrap();
    let _socket = UnixListener::bind(dir.path().join("lixun.sock")).unwrap();
    assert_eq!(candidates(dir.path(), "fish", &["sea"]), ["search"]);
}
