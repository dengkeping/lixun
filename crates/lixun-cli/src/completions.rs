//! Shell hooks consult the same command tree as the parser. Scripts contain
//! no local paths, session names, or configuration from the build machine.
use crate::{add_plugin_verbs, root_command, send_request};
use anyhow::{Context, Result, ensure};
use clap::{Arg, ArgMatches, Command, value_parser};
use clap_complete::{CompletionCandidate, Shell, env::Shells};
use lixun_ipc::{Request, Response, WorkSessionCommand};
use std::io::{self, Write};
use std::time::Duration;

pub const ENV: &str = "LIXUN_CLI_COMPLETE";
const BIN: &str = env!("CARGO_BIN_NAME");

pub fn command() -> Command {
    Command::new("completions")
        .about("Print a shell completion script")
        .arg(
            Arg::new("shell")
                .required(true)
                .value_parser(value_parser!(Shell)),
        )
}

pub fn register(args: &ArgMatches) -> Result<()> {
    let shell = args.get_one::<Shell>("shell").context("Missing shell")?;
    write_script(*shell, &mut io::stdout().lock())
}

fn write_script(shell: Shell, out: &mut dyn Write) -> Result<()> {
    if shell == Shell::PowerShell {
        // Pass argument tokens directly, without evaluating the command line.
        out.write_all(include_bytes!("completions.ps1"))?;
        return Ok(());
    }
    Shells::builtins()
        .completer(&shell.to_string())
        .context("Unsupported shell")?
        .write_registration(ENV, BIN, BIN, BIN, out)?;
    if shell == Shell::Zsh {
        // When loaded from fpath the first Tab is already inside the
        // autoloaded function. Dispatch it to the newly registered handler.
        writeln!(
            out,
            r#"if [[ $funcstack[1] == _lixun-cli ]]; then "${{_comps[lixun-cli]}}" "$@"; fi"#
        )?;
    }
    Ok(())
}

/// Run before the normal CLI runtime. Never parse or execute an unfinished
/// command as an invocation, even when it contains an action flag.
pub fn complete(shell: &str) -> Result<()> {
    let shells = Shells::builtins();
    let adapter = shells.completer(shell).context("Unsupported shell")?;
    let mut args = std::env::args_os().skip(1);
    ensure!(
        args.next().is_some_and(|arg| arg == "--"),
        "Missing completion arguments"
    );
    let words: Vec<_> = args.collect();
    ensure!(!words.is_empty(), "Missing command name");
    // A known command only needs its own value providers. The root and
    // plugin subtrees also need the running daemon's verb manifest.
    let mut cmd = root_command();
    let builtin = words
        .get(1)
        .and_then(|w| w.to_str())
        .is_some_and(|name| cmd.find_subcommand(name).is_some());
    if !builtin && let Some(Response::PluginManifest(manifest)) = lookup(Request::EnumeratePlugins)
    {
        cmd = add_plugin_verbs(cmd, &manifest.verbs);
    }
    let dir = std::env::current_dir().ok();
    let mut output = Vec::new();
    adapter.write_complete(&mut cmd, words, dir.as_deref(), &mut output)?;
    io::stdout().write_all(&output)?;
    Ok(())
}

// Called lazily by synchronous completers, only for read-only metadata.
// A missing or busy daemon must not hold up interactive typing.
#[tokio::main(flavor = "current_thread")]
async fn lookup(request: Request) -> Option<Response> {
    tokio::time::timeout(Duration::from_millis(100), send_request(request))
        .await
        .ok()?
        .ok()
}

pub fn sources() -> Vec<CompletionCandidate> {
    let Some(Response::SourceStatuses { sources }) = lookup(Request::SourceStatuses) else {
        return Vec::new();
    };
    sources
        .into_iter()
        .filter(|s| !s.instance_id.contains(char::is_control))
        .map(|s| CompletionCandidate::new(s.instance_id).help(Some(s.kind.into())))
        .collect()
}

pub fn sessions() -> Vec<CompletionCandidate> {
    let Some(Response::WorkSessions { sessions, .. }) = lookup(Request::WorkSessions {
        command: WorkSessionCommand::List,
    }) else {
        return Vec::new();
    };
    sessions
        .into_iter()
        .filter(|s| !s.name.contains(char::is_control))
        .map(|s| CompletionCandidate::new(s.name))
        .collect()
}
