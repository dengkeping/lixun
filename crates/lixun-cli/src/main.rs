//! lixun-cli — thin CLI client for the Lixun daemon.

use anyhow::{Context, Result};
use bytes::{BufMut, BytesMut};
use clap::{Arg, ArgMatches, Command};
use lixun_core::SystemImpact;
use lixun_ipc::{
    DaemonInfo, HistoryPeriod, HistorySummary, HotkeyStatus, ImpactProfileWire, PROTOCOL_VERSION,
    Phase, Request, Response, SemanticStatus,
};
use lixun_mutation::CliVerb;
use std::path::PathBuf;
use std::str::FromStr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

mod completions;
mod dashboard;
mod diagnose;
mod related;
mod scope;
mod sessions;
mod sources;

async fn open_daemon_stream() -> Result<UnixStream> {
    let socket_path = lixun_ipc::socket_path();
    let stream = UnixStream::connect(&socket_path).await.with_context(|| {
        format!(
            "lixund not running; start with: systemctl --user start lixund\n(socket: {:?})",
            socket_path
        )
    })?;
    Ok(stream)
}

static PEER_VERSION: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(lixun_ipc::PROTOCOL_VERSION_LEGACY);

async fn write_request(stream: &mut UnixStream, req: &Request) -> Result<()> {
    let version = PEER_VERSION.load(std::sync::atomic::Ordering::Relaxed);
    let payload = lixun_ipc::encode_request_for_version(version, req)
        .context("encode request for protocol version")?;
    let total_len = (2 + payload.len()) as u32;
    let mut buf = BytesMut::with_capacity(4 + 2 + payload.len());
    buf.put_u32(total_len);
    buf.put_u16(version);
    buf.put_slice(&payload);
    stream.write_all(&buf).await?;
    Ok(())
}

async fn read_response_frame(stream: &mut UnixStream) -> Result<Response> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    let resp_len = u32::from_be_bytes(header) as usize;
    if resp_len < 2 {
        anyhow::bail!("response frame too short");
    }
    if resp_len > lixun_ipc::MAX_FRAME_LEN {
        anyhow::bail!(
            "response frame length {} exceeds maximum {}",
            resp_len,
            lixun_ipc::MAX_FRAME_LEN
        );
    }
    let mut version_buf = [0u8; 2];
    stream.read_exact(&mut version_buf).await?;
    let version = u16::from_be_bytes(version_buf);
    let mut resp_buf = vec![0u8; resp_len - 2];
    stream.read_exact(&mut resp_buf).await?;
    let resp = lixun_ipc::decode_response(version, &resp_buf)
        .with_context(|| format!("decode response payload (version {})", version))?;
    Ok(resp)
}

async fn send_request(req: Request) -> Result<Response> {
    let mut stream = open_daemon_stream().await?;
    write_request(&mut stream, &req).await?;
    match read_response_frame(&mut stream).await? {
        Response::Error(message) => anyhow::bail!("{message}"),
        response => Ok(response),
    }
}

async fn run_search(query: String, limit: u32, explain: bool) -> Result<Response> {
    tokio::time::timeout(lixun_ipc::SEARCH_CLIENT_TIMEOUT, async {
        let mut stream = open_daemon_stream().await?;
        write_request(
            &mut stream,
            &Request::Search {
                q: query,
                limit,
                explain,
                epoch: 1,
                category: None,
            },
        )
        .await?;
        read_final_search(&mut stream).await
    })
    .await
    .context("timed out waiting for search results")?
}

/// Both CLI views use a fresh connection for one query. Initial is a
/// provisional snapshot, and Final replaces it even if it is empty.
async fn read_final_search(stream: &mut UnixStream) -> Result<Response> {
    loop {
        let frame = read_response_frame(stream).await?;
        match frame {
            Response::SearchChunk {
                phase: Phase::Initial,
                epoch: 1,
                ..
            } => continue,
            Response::SearchChunk {
                phase: Phase::Final,
                epoch: 1,
                ..
            } => return Ok(frame),
            Response::Error(message) => anyhow::bail!("{message}"),
            Response::Cancelled { .. } => anyhow::bail!("search cancelled"),
            _ => anyhow::bail!("unexpected search response"),
        }
    }
}

/// Recursively translate one [`CliVerb`] into the [`Command`] tree
/// that clap will parse. Verb names that collide with built-in
/// subcommands are dropped with a warning so the host always wins
/// — preserves the AGENTS.md §1 invariant that built-in verbs
/// remain stable regardless of which plugins are loaded.
fn build_command_from_verb(verb: &CliVerb) -> Command {
    let mut cmd = Command::new(leak_string(&verb.name)).about(verb.about.clone());
    for sub in &verb.subverbs {
        cmd = cmd.subcommand(build_command_from_verb(sub));
    }
    for arg in &verb.args {
        let name: &'static str = leak_string(&arg.name);
        cmd = cmd.arg(
            Arg::new(name)
                .long(name)
                .required(arg.required)
                .help(arg.help.clone()),
        );
    }
    cmd
}

/// Clap's builder takes `&'static str` for ids and long flags. Verb
/// names arrive at runtime over IPC, so we leak each unique string
/// once into the program's global allocation table — bounded by the
/// daemon's manifest size, which is itself bounded by the registered
/// plugin count.
fn leak_string(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

fn root_command() -> Command {
    Command::new(env!("CARGO_BIN_NAME"))
        .version(env!("CARGO_PKG_VERSION"))
        .about("Spotlight-like launcher for Linux")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(Command::new("toggle").about("Toggle the launcher window."))
        .subcommand(Command::new("show").about("Show the launcher window."))
        .subcommand(Command::new("hide").about("Hide the launcher window."))
        .subcommand(
            Command::new("search")
                .about("Search (for CLI usage, not GUI).")
                .arg(Arg::new("query").required(true))
                .arg(
                    Arg::new("limit")
                        .short('l')
                        .long("limit")
                        .help("Maximum number of results")
                        .default_value("20")
                        .value_parser(clap::value_parser!(u32)),
                )
                .arg(
                    Arg::new("explain")
                        .long("explain")
                        .action(clap::ArgAction::SetTrue)
                        .help("Print a per-hit score breakdown under each result."),
                )
                .arg(
                    Arg::new("ids")
                        .long("ids")
                        .action(clap::ArgAction::SetTrue)
                        .conflicts_with("explain")
                        .help("Print tab-separated document IDs, titles and subtitles for sessions and related items."),
                ),
        )
        .subcommand(
            Command::new("reindex").about("Trigger a reindex.").arg(
                Arg::new("paths")
                    .num_args(0..)
                    .value_hint(clap::ValueHint::AnyPath)
                    .value_parser(clap::value_parser!(PathBuf)),
            ),
        )
        .subcommand(
            Command::new("status").about("Show daemon status.").arg(
                Arg::new("ocr")
                    .long("ocr")
                    .action(clap::ArgAction::SetTrue)
                    .help("Print only the OCR queue + worker observability block."),
            ),
        )
        .subcommand(
            Command::new("impact")
                .about("Get/set the global system-impact preset.")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(Command::new("get").about("Print the current impact level."))
                .subcommand(
                    Command::new("set")
                        .about("Switch to a new impact level.")
                        .arg(
                            Arg::new("level")
                                .required(true)
                                .value_parser(clap::builder::PossibleValuesParser::new([
                                    "unlimited",
                                    "high",
                                    "medium",
                                    "low",
                                ]))
                                .help("One of: unlimited, high, medium, low."),
                        )
                        .arg(
                            Arg::new("persist")
                                .long("persist")
                                .action(clap::ArgAction::SetTrue)
                                .help("Also write the level into ~/.config/lixun/config.toml."),
                        ),
                )
                .subcommand(
                    Command::new("explain")
                        .about("Print the resolved profile knob table for the current level."),
                ),
        )
        .subcommand(
            Command::new("preview-root")
                .about("Preview the indexing scope before adding a directory.")
                .arg(
                    Arg::new("path")
                        .required(true)
                        .value_hint(clap::ValueHint::DirPath)
                        .value_parser(clap::value_parser!(PathBuf)),
                ),
        )
        .subcommand(
            Command::new("check-exclude")
                .about("Explain path exclusions, indexed text, hidden results and OCR status.")
                .arg(
                    Arg::new("path")
                        .required(true)
                        .value_hint(clap::ValueHint::AnyPath)
                        .value_parser(clap::value_parser!(PathBuf))
                        .help("Path to check"),
                ),
        )
        .subcommand(
            Command::new("forget")
                .about("Preview or remove search history, clicks and learned associations.")
                .arg(
                    Arg::new("period")
                        .long("period")
                        .required(true)
                        .value_parser(["hour", "day", "week", "all"])
                        .help("Last hour, 24 hours, 7 days, or all time including undated queries"),
                )
                .arg(
                    Arg::new("apply")
                        .long("apply")
                        .action(clap::ArgAction::SetTrue)
                        .help("Remove matching records. Without this flag, only show counts"),
                ),
        )
        .subcommand(
            Command::new("clean-private-history")
                .about(
                    "Count stored entries excluded by active sources, or remove them with --apply",
                )
                .arg(
                    Arg::new("apply")
                        .long("apply")
                        .action(clap::ArgAction::SetTrue),
                ),
        )
        .subcommand(completions::command())
        .subcommand(sources::command())
        .subcommand(related::command())
        .subcommand(sessions::command())
        .subcommand(Command::new("dashboard").about("Launch btop-style TUI dashboard"))
        .subcommand(
            Command::new("hidden")
                .about("Inspect and undo \"Hide from results\" (ranking blocklist).")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(Command::new("list").about("List every doc id hidden from results."))
                .subcommand(
                    Command::new("unhide")
                        .about("Remove a doc id from the blocklist so it appears again.")
                        .arg(
                            Arg::new("doc-id")
                                .required(true)
                                .help("Doc id as printed by `hidden list` (e.g. fs:/home/u/x)."),
                        ),
                ),
        )
}

fn add_plugin_verbs(mut root: Command, plugin_verbs: &[CliVerb]) -> Command {
    for verb in plugin_verbs {
        if verb.name == "help" || root.find_subcommand(&verb.name).is_some() {
            eprintln!(
                "warning: command '{}' already exists; ignoring plugin verb",
                verb.name
            );
            continue;
        }
        root = root.subcommand(build_command_from_verb(verb));
    }
    root
}

/// Walk the matched subcommand chain (`A -> B -> C`) producing the
/// `verb_path` slice the daemon expects and a JSON object of every
/// leaf-level argument keyed by name. Booleans and integers are
/// preserved as JSON booleans / numbers; everything else stringifies.
fn collect_plugin_invocation(head: &str, matches: &ArgMatches) -> (Vec<String>, serde_json::Value) {
    let mut path = vec![head.to_string()];
    let mut current = matches;
    while let Some((sub, sub_m)) = current.subcommand() {
        path.push(sub.to_string());
        current = sub_m;
    }
    let mut args = serde_json::Map::new();
    for id in current.ids() {
        let name = id.as_str().to_string();
        if let Some(value) = current.get_one::<String>(&name) {
            args.insert(name, serde_json::Value::String(value.clone()));
        } else if let Some(value) = current.get_one::<bool>(&name) {
            args.insert(name, serde_json::Value::Bool(*value));
        } else if let Some(value) = current.get_one::<u64>(&name) {
            args.insert(name, serde_json::Value::Number((*value).into()));
        }
    }
    (path, serde_json::Value::Object(args))
}

async fn discover_plugin_verbs() -> Vec<CliVerb> {
    // A local inspection must also work while the daemon is starting or stuck.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "check-exclude" || arg == "completions")
    {
        return Vec::new();
    }
    if PROTOCOL_VERSION != lixun_ipc::PROTOCOL_VERSION_LEGACY
        && let Ok(Ok(Response::Capabilities { versions, .. })) = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            send_request(Request::Capabilities),
        )
        .await
    {
        PEER_VERSION.store(
            lixun_ipc::client_version(&versions),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    match tokio::time::timeout(
        std::time::Duration::from_secs(2),
        send_request(Request::EnumeratePlugins),
    )
    .await
    {
        Ok(Ok(Response::PluginManifest(manifest))) => manifest.verbs,
        Ok(Ok(Response::PluginError(msg))) => {
            eprintln!("warning: plugin enumeration error: {msg}");
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn main() -> Result<()> {
    if let Ok(shell) = std::env::var(completions::ENV) {
        return completions::complete(&shell);
    }
    run()
}

#[tokio::main]
async fn run() -> Result<()> {
    let plugin_verbs = discover_plugin_verbs().await;
    let cmd = add_plugin_verbs(root_command(), &plugin_verbs);
    let matches = cmd.get_matches();
    let (sub_name, sub_matches) = matches
        .subcommand()
        .expect("clap subcommand_required is set");

    match sub_name {
        "completions" => completions::register(sub_matches)?,
        "toggle" => handle_response(send_request(Request::Toggle).await?, false),
        "show" => handle_response(send_request(Request::Show).await?, false),
        "hide" => handle_response(send_request(Request::Hide).await?, false),
        "search" => search_command(sub_matches).await?,
        "reindex" => {
            let paths: Vec<PathBuf> = sub_matches
                .get_many::<PathBuf>("paths")
                .map(|it| it.cloned().collect())
                .unwrap_or_default();
            let resp = send_request(Request::Reindex { paths }).await?;
            if matches!(resp, Response::Status { .. }) {
                println!("Reindex started in background. Check progress with: lixun-cli status");
            } else {
                handle_response(resp, false);
            }
        }
        "sources" => sources::run(sub_matches).await?,
        "related" => related::run(sub_matches).await?,
        "sessions" => sessions::run(sub_matches).await?,
        "status" => {
            let ocr_only = sub_matches.get_flag("ocr");
            let resp = send_request(Request::Status).await?;
            handle_response(resp, ocr_only);
        }
        "impact" => impact_command(sub_matches).await?,
        "forget" => tokio::time::timeout(
            std::time::Duration::from_secs(15),
            forget_history(sub_matches),
        )
        .await
        .context("History request timed out. Check the preview again")??,
        "clean-private-history" => {
            let apply = sub_matches.get_flag("apply");
            let response = send_request(Request::CleanPrivateHistory { apply }).await?;
            if !apply {
                println!("Preview only. Use --apply to remove these entries.");
            }
            handle_response(response, false);
        }
        "preview-root" => scope::preview(sub_matches.get_one::<PathBuf>("path").unwrap())?,
        "check-exclude" => diagnose::check(sub_matches.get_one::<PathBuf>("path").unwrap())?,
        "dashboard" => {
            dashboard_main().await?;
        }
        "hidden" => hidden_command(sub_matches).await?,
        other => {
            let (verb_path, args) = collect_plugin_invocation(other, sub_matches);
            let resp = send_request(Request::PluginCommand { verb_path, args }).await?;
            handle_plugin_response(resp);
        }
    }

    Ok(())
}

async fn search_command(args: &ArgMatches) -> Result<()> {
    let config = lixun_daemon::config::Config::load()
        .unwrap_or_else(|_| lixun_daemon::config::Config::default());
    let query = args.get_one::<String>("query").cloned().unwrap_or_default();
    let limit = *args.get_one::<u32>("limit").unwrap_or(&config.max_results);
    let explain = args.get_flag("explain");
    let resp = run_search(query, limit, explain).await?;
    if let Response::SearchChunk { hits, .. } = &resp
        && args.get_flag("ids")
    {
        use dashboard::ui::sources::display;
        for hit in hits {
            println!(
                "{}\t{}\t{}",
                display(&hit.id.0),
                display(&hit.title),
                display(&hit.subtitle)
            );
        }
    } else {
        handle_response(resp, false);
    }
    Ok(())
}

async fn hidden_command(args: &ArgMatches) -> Result<()> {
    let (hidden_sub, hidden_m) = args.subcommand().expect("clap subcommand_required is set");
    match hidden_sub {
        "list" => match send_request(Request::ListHiddenDocs).await? {
            Response::HiddenDocs(ids) => {
                if ids.is_empty() {
                    println!("No hidden results.");
                } else {
                    for id in ids {
                        println!("{id}");
                    }
                }
            }
            other => handle_response(other, false),
        },
        "unhide" => {
            let doc_id = hidden_m
                .get_one::<String>("doc-id")
                .expect("clap required arg")
                .clone();
            match send_request(Request::SetDocHidden {
                doc_id: doc_id.clone(),
                hidden: false,
            })
            .await?
            {
                Response::Ok => println!("Unhidden: {doc_id}"),
                other => handle_response(other, false),
            }
        }
        other => anyhow::bail!("unknown hidden subcommand: {}", other),
    }
    Ok(())
}

async fn impact_command(args: &ArgMatches) -> Result<()> {
    let (impact_sub, impact_m) = args.subcommand().expect("clap subcommand_required is set");
    match impact_sub {
        "get" => {
            let resp = send_request(Request::ImpactGet).await?;
            handle_impact_response(resp, ImpactRender::Get);
        }
        "explain" => {
            let resp = send_request(Request::ImpactExplain).await?;
            handle_impact_response(resp, ImpactRender::Explain);
        }
        "set" => {
            let level_str = impact_m
                .get_one::<String>("level")
                .expect("clap required arg")
                .clone();
            let level = SystemImpact::from_str(&level_str)
                .map_err(|e| anyhow::anyhow!("error: invalid level \"{}\"; {}", level_str, e))?;
            let persist = impact_m.get_flag("persist");
            let resp = send_request(Request::ImpactSet { level, persist }).await?;
            handle_impact_response(resp, ImpactRender::Set);
        }
        other => anyhow::bail!("unknown impact subcommand: {}", other),
    }
    Ok(())
}

async fn forget_history(args: &ArgMatches) -> Result<()> {
    let period = match args.get_one::<String>("period").map(String::as_str) {
        Some("hour") => HistoryPeriod::Hour,
        Some("day") => HistoryPeriod::Day,
        Some("week") => HistoryPeriod::Week,
        Some("all") => HistoryPeriod::All,
        _ => anyhow::bail!("Choose a history period"),
    };
    let Response::HistoryPreview(preview) =
        send_request(Request::PreviewHistory { period }).await?
    else {
        anyhow::bail!("Expected a history preview from lixund");
    };
    anyhow::ensure!(preview.period == period, "Unexpected history period");
    print_history_summary(preview);
    if !args.get_flag("apply") {
        println!("Preview only. Use --apply to remove matching records.");
    } else if preview.is_empty() {
        println!("No matching records.");
    } else {
        let response = send_request(Request::ForgetHistory { preview }).await?;
        anyhow::ensure!(
            matches!(response, Response::HistoryForgotten(done) if done == preview),
            "History removal was not confirmed. Check the preview again"
        );
        println!("Removed the matching records.");
    }
    Ok(())
}

fn print_history_summary(summary: HistorySummary) {
    let period = match summary.period {
        HistoryPeriod::Hour => "last hour",
        HistoryPeriod::Day => "last 24 hours",
        HistoryPeriod::Week => "last 7 days",
        HistoryPeriod::All => "all time",
    };
    println!("Period: {period}");
    println!("Search queries (last use): {}", summary.queries);
    println!("Individual clicks: {}", summary.clicks);
    println!(
        "Whole query-result associations (last use): {}",
        summary.associations
    );
    if summary.undated_kept > 0 {
        println!(
            "Undated queries kept: {} (included only with --period all)",
            summary.undated_kept
        );
    }
}

async fn dashboard_main() -> Result<()> {
    use dashboard::{App, EventHandler, event::Event, tui, ui};
    use std::time::Duration;
    use tokio::sync::mpsc;

    let config = lixun_daemon::config::Config::load()
        .unwrap_or_else(|_| lixun_daemon::config::Config::default());

    tui::install_panic_hook();
    let mut terminal = tui::enter_tui()?;

    let (log_tx, log_rx) = mpsc::unbounded_channel();

    let _journal = follow_dashboard_logs(log_tx);

    let mut events = EventHandler::new(Duration::from_millis(250), Some(log_rx));
    let mut app = App::new();

    let mut stream = open_daemon_stream().await?;
    write_request(&mut stream, &Request::Status).await?;
    if let Response::Status {
        indexed_docs,
        memory,
        watcher,
        writer,
        ocr,
        ..
    } = read_response_frame(&mut stream).await?
    {
        app.indexed_docs = indexed_docs;
        app.memory = memory;
        app.watcher = watcher;
        app.writer = writer;
        app.ocr_stats = ocr;
        app.connected = true;
    }
    app.update_semantic_status();

    loop {
        terminal.draw(|frame| ui::render_dashboard(frame, &mut app))?;

        match events.next().await? {
            Event::Key(key) => {
                app.handle_key(key);
                if app.should_quit {
                    break;
                }
            }
            Event::Mouse(mouse) => {
                app.handle_mouse(mouse);
            }
            Event::LogLine(line) => {
                app.push_log(line);
            }
            Event::Tick => {
                sources::refresh_dashboard(&mut app).await;
                if app.reindex_pending {
                    app.reindex_pending = false;
                    if let Ok(mut s) = open_daemon_stream().await {
                        let _ = write_request(&mut s, &Request::Reindex { paths: vec![] }).await;
                    }
                }

                if app.restart_pending && !restart_from_dashboard(&mut app).await {
                    continue;
                }

                if app.search_pending {
                    run_dashboard_search(&mut app, config.max_results).await;
                }

                refresh_dashboard_status(&mut app).await;
            }
            _ => {}
        }
    }

    tui::exit_tui(&mut terminal)?;
    Ok(())
}

enum ImpactRender {
    Get,
    Set,
    Explain,
}

fn handle_impact_response(resp: Response, render: ImpactRender) {
    match resp {
        Response::ImpactSnapshot {
            level,
            profile,
            applied_hot,
            requires_restart,
            persisted,
        } => match render {
            ImpactRender::Get => {
                println!("level: {}", level);
            }
            ImpactRender::Set => {
                println!("level: {}", level);
                if applied_hot.is_empty() {
                    println!("applied_hot: (none)");
                } else {
                    println!("applied_hot:");
                    for k in &applied_hot {
                        println!("  {}", k);
                    }
                }
                if requires_restart.is_empty() {
                    println!("requires_restart: (none)");
                } else {
                    println!("requires_restart:");
                    for k in &requires_restart {
                        println!("  {}", k);
                    }
                }
                if persisted {
                    let path = dirs::config_dir()
                        .map(|p| p.join("lixun/config.toml"))
                        .unwrap_or_else(|| PathBuf::from("~/.config/lixun/config.toml"));
                    println!("persisted to: {}", path.display());
                }
            }
            ImpactRender::Explain => {
                print!("{}", format_impact_table(&profile));
            }
        },
        Response::Error(msg) => {
            eprintln!("Error: {}", msg);
            std::process::exit(1);
        }
        other => {
            eprintln!("Error: unexpected response shape: {:?}", other);
            std::process::exit(1);
        }
    }
}

fn format_impact_table(p: &ImpactProfileWire) -> String {
    let rows: [(&str, String); 19] = [
        ("level", p.level.to_string()),
        ("tokio_worker_threads", p.tokio_worker_threads.to_string()),
        ("onnx_intra_threads", p.onnx_intra_threads.to_string()),
        ("onnx_inter_threads", p.onnx_inter_threads.to_string()),
        ("rayon_threads", p.rayon_threads.to_string()),
        ("tantivy_heap_bytes", p.tantivy_heap_bytes.to_string()),
        ("tantivy_num_threads", p.tantivy_num_threads.to_string()),
        ("embed_batch_hint", p.embed_batch_hint.to_string()),
        (
            "embed_concurrency_hint",
            match p.embed_concurrency_hint {
                Some(n) => n.to_string(),
                None => "none".to_string(),
            },
        ),
        ("ocr_jobs_per_tick", p.ocr_jobs_per_tick.to_string()),
        ("ocr_adaptive_throttle", p.ocr_adaptive_throttle.to_string()),
        ("ocr_nice_level", p.ocr_nice_level.to_string()),
        ("ocr_io_class_idle", p.ocr_io_class_idle.to_string()),
        (
            "ocr_worker_interval_secs",
            p.ocr_worker_interval_secs.to_string(),
        ),
        (
            "extract_cache_max_bytes",
            p.extract_cache_max_bytes.to_string(),
        ),
        ("max_file_size_bytes", p.max_file_size_bytes.to_string()),
        ("gloda_batch_size", p.gloda_batch_size.to_string()),
        ("daemon_nice", p.daemon_nice.to_string()),
        ("daemon_sched_idle", p.daemon_sched_idle.to_string()),
    ];
    let key_width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let mut out = String::new();
    out.push_str(&format!("level: {}\n", p.level));
    out.push_str(&format!(
        "{:width$}  {}\n",
        "knob",
        "value",
        width = key_width
    ));
    out.push_str(&format!(
        "{:-<width$}  {:-<10}\n",
        "",
        "",
        width = key_width
    ));
    for (k, v) in &rows {
        out.push_str(&format!("{:width$}  {}\n", k, v, width = key_width));
    }
    out
}

fn handle_plugin_response(resp: Response) {
    match resp {
        Response::PluginResult(value) => match value {
            serde_json::Value::Null => {}
            serde_json::Value::String(s) => println!("{s}"),
            other => match serde_json::to_string_pretty(&other) {
                Ok(s) => println!("{s}"),
                Err(e) => eprintln!("Error: failed to render plugin response: {e}"),
            },
        },
        Response::PluginError(msg) => {
            eprintln!("Error: {msg}");
            std::process::exit(1);
        }
        Response::Error(msg) => {
            eprintln!("Error: {msg}");
            std::process::exit(1);
        }
        other => {
            eprintln!("Error: unexpected response shape: {:?}", other);
            std::process::exit(1);
        }
    }
}

fn handle_response(resp: Response, ocr_only: bool) {
    match resp {
        Response::Ok => {}
        Response::SearchChunk {
            hits,
            calculation,
            explanations,
            ..
        } => {
            if let Some(c) = calculation {
                println!("= {} = {}", c.expr, c.result);
            }
            for (i, hit) in hits.iter().enumerate() {
                println!(
                    "{:.2} | {:?} | {} | {}",
                    hit.score, hit.category, hit.title, hit.subtitle
                );
                if let Some(expl) = explanations.get(i)
                    && !expl.is_empty()
                {
                    println!("    {}", expl);
                }
            }
        }
        Response::Status {
            indexed_docs,
            last_reindex,
            errors,
            watcher,
            writer,
            memory,
            reindex_in_progress,
            reindex_started,
            ocr,
            semantic,
            hotkey,
            daemon,
        } => {
            if ocr_only {
                print!("{}", format_ocr_block(ocr.as_ref()));
                return;
            }
            println!("Indexed documents: {}", indexed_docs);
            println!(
                "Last reindex: {}",
                format_opt_datetime(last_reindex.as_ref())
            );
            println!("Errors: {}", errors);
            if reindex_in_progress {
                println!(
                    "Reindex: RUNNING (started {})",
                    format_opt_datetime(reindex_started.as_ref())
                );
            }
            if let Some(w) = watcher {
                println!(
                    "Watcher: {} directories ({} excluded, {} errors, {} overflow events)",
                    w.directories, w.excluded, w.errors, w.overflow_events
                );
            }
            if let Some(w) = writer {
                println!(
                    "Writer: {} commits, last latency {} ms, generation {}",
                    w.commits, w.last_commit_latency_ms, w.generation
                );
            }
            if let Some(m) = memory {
                println!(
                    "Memory: RSS {}, VmPeak {}, VmSize {}, VmSwap {}",
                    format_bytes(m.rss_bytes),
                    format_bytes(m.vm_peak_bytes),
                    format_bytes(m.vm_size_bytes),
                    format_bytes(m.vm_swap_bytes),
                );
            }
            print!("{}", format_daemon_block(daemon.as_ref()));
            if let Some(line) = format_semantic_line(semantic.as_ref()) {
                println!("{}", line);
            }
            if let Some(line) = format_hotkey_line(hotkey.as_ref()) {
                println!("{}", line);
            }
        }
        Response::Visibility { visible } => {
            println!("{}", if visible { "show" } else { "hide" });
        }
        Response::Queries(queries) => {
            for q in queries {
                println!("{}", q);
            }
        }
        Response::PluginManifest(_) | Response::PluginResult(_) | Response::PluginError(_) => {
            eprintln!("Error: plugin response routed to built-in handler");
        }
        Response::ImpactSnapshot { .. } => {
            eprintln!("Error: impact response routed to built-in handler");
        }
        Response::ClaimedPrefixes(prefixes) => {
            for p in prefixes {
                println!("{}", p);
            }
        }
        // CLI is single-shot; supersede never happens, so this is defensive.
        Response::Cancelled { .. } => {}
        // Recents is a GUI-only request; defensive routing guard.
        Response::Recents { .. } => {
            eprintln!("Error: recents response routed to built-in handler");
        }
        Response::SourceStatuses { sources } => sources::print_list(&sources),
        Response::WorkSessions { sessions, selected } => {
            sessions::print(&sessions, selected.as_ref())
        }
        Response::SessionSuggestions {
            name,
            items,
            truncated,
            ..
        } => sessions::print_suggestions(&name, &items, truncated),
        Response::Related { items, truncated } => related::print_items(&items, truncated),
        Response::Comparison { lines, truncated } => related::print_comparison(&lines, truncated),
        Response::HistoryPreview(summary) | Response::HistoryForgotten(summary) => {
            print_history_summary(summary);
        }
        Response::PrivateHistory {
            queries,
            clicks,
            associations,
        } => {
            println!(
                "Queries: {queries}, click records: {clicks}, query associations: {associations}"
            );
        }
        Response::Capabilities { .. } => {}
        Response::HiddenDocs(ids) => {
            for id in ids {
                println!("{id}");
            }
        }
        Response::Error(msg) => {
            eprintln!("Error: {}", msg);
        }
    }
}

/// "never" for `None`, RFC3339 otherwise. Replaces the old
/// debug-formatted `Some(2026-…)`/`None` output (O8).
fn format_opt_datetime(dt: Option<&chrono::DateTime<chrono::Utc>>) -> String {
    match dt {
        Some(dt) => dt.to_rfc3339(),
        None => "never".to_string(),
    }
}

/// Config identity, registered plugin list, and startup warnings
/// (O2/O8). Empty string when the daemon predates the field.
fn format_daemon_block(daemon: Option<&DaemonInfo>) -> String {
    let Some(d) = daemon else {
        return String::new();
    };
    let mut out = String::new();
    match &d.config_path {
        Some(path) => out.push_str(&format!("Config: {}\n", path)),
        None => out.push_str("Config: defaults (no file)\n"),
    }
    if let Some(err) = &d.config_error {
        out.push_str(&format!(
            "  ! config failed to parse; running on defaults: {}\n",
            err
        ));
    }
    if d.plugins.is_empty() {
        out.push_str("Plugins: none registered\n");
    } else {
        out.push_str(&format!("Plugins: {}\n", d.plugins.join(", ")));
    }
    for w in &d.startup_warnings {
        out.push_str(&format!("  ! {}\n", w));
    }
    out
}

/// One-line semantic availability (F6). `None` when the daemon
/// predates the field — the caller omits the line entirely.
fn format_semantic_line(semantic: Option<&SemanticStatus>) -> Option<String> {
    let s = semantic?;
    Some(if s.enabled {
        format!("Semantic: on ({})", s.state)
    } else {
        "Semantic: off".to_string()
    })
}

/// One-line hotkey listener state (O7).
fn format_hotkey_line(hotkey: Option<&HotkeyStatus>) -> Option<String> {
    let h = hotkey?;
    let backend = h.backend.as_deref();
    Some(if h.bound {
        format!(
            "Hotkey: {} via {} (bound)",
            h.trigger,
            backend.unwrap_or("unknown backend")
        )
    } else if let Some(err) = &h.error {
        format!("Hotkey: {} — FAILED: {}", h.trigger, err)
    } else {
        format!("Hotkey: {} (starting)", h.trigger)
    })
}

fn format_ocr_block(ocr: Option<&lixun_ipc::OcrStats>) -> String {
    let Some(s) = ocr else {
        return "OCR: disabled\n".to_string();
    };
    let last = match s.last_drain_at {
        Some(ts) if ts > 0 => format_unix_ts(ts),
        _ => "never".to_string(),
    };
    format!(
        "OCR:\n  queue depth: {} (pending: {}, failed: {})\n  drained: {}\n  last drain: {}\n",
        s.queue_total, s.queue_pending, s.queue_failed, s.drained_total, last
    )
}

fn format_unix_ts(ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| format!("ts={ts}"))
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", bytes, UNITS[i])
    } else {
        format!("{:.1} {}", v, UNITS[i])
    }
}

async fn restart_from_dashboard(app: &mut dashboard::App) -> bool {
    app.restart_pending = false;
    app.restart_status = dashboard::app::RestartStatus::Restarting;
    app.connected = false;
    app.push_log_message(
        "Restarting daemon...".to_string(),
        dashboard::LogLevel::Info,
    );

    let restart_result = tokio::process::Command::new("systemctl")
        .args(["--user", "restart", "lixund.service"])
        .output()
        .await;

    if let Err(e) = restart_result {
        app.restart_status =
            dashboard::app::RestartStatus::Failed(format!("systemctl failed: {}", e));
        app.push_log_message(
            format!("Failed to restart daemon: {}", e),
            dashboard::LogLevel::Error,
        );
        return false;
    }

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    app.restart_status = dashboard::app::RestartStatus::Reconnecting;
    let mut reconnected = false;
    for attempt in 1..=30 {
        app.push_log_message(
            format!("Reconnecting... (attempt {}/30)", attempt),
            dashboard::LogLevel::Info,
        );
        if refresh_dashboard_status(app).await {
            app.restart_status = dashboard::app::RestartStatus::Idle;
            app.update_semantic_status();
            app.push_log_message(
                "Daemon restarted successfully".to_string(),
                dashboard::LogLevel::Info,
            );
            reconnected = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    if !reconnected {
        // One last probe before declaring failure: the
        // daemon may have come up in the instant after
        // attempt 30's sleep elapsed.
        let mut final_probe_ok = false;
        if let Ok(mut s) = open_daemon_stream().await
            && write_request(&mut s, &Request::Status).await.is_ok()
            && matches!(
                read_response_frame(&mut s).await,
                Ok(Response::Status { .. })
            )
        {
            final_probe_ok = true;
        }
        if final_probe_ok {
            app.connected = true;
            app.restart_status = dashboard::app::RestartStatus::Idle;
            app.push_log_message(
                "Daemon restarted successfully (final probe)".to_string(),
                dashboard::LogLevel::Info,
            );
        } else {
            app.restart_status =
                dashboard::app::RestartStatus::Failed("timeout waiting for daemon".to_string());
            app.push_log_message(
                "Failed to reconnect after 30 attempts".to_string(),
                dashboard::LogLevel::Error,
            );
        }
    }
    true
}

async fn refresh_dashboard_status(app: &mut dashboard::App) -> bool {
    if let Ok(mut s) = open_daemon_stream().await {
        if write_request(&mut s, &Request::Status).await.is_err() {
            return false;
        }
        if let Ok(Response::Status {
            indexed_docs,
            memory,
            watcher,
            writer,
            ocr,
            ..
        }) = read_response_frame(&mut s).await
        {
            app.indexed_docs = indexed_docs;
            app.memory = memory;
            app.watcher = watcher;
            app.writer = writer;
            app.ocr_stats = ocr;
            app.connected = true;
            return true;
        }
    }
    false
}

async fn run_dashboard_search(app: &mut dashboard::App, limit: u32) {
    app.search_pending = false;
    match run_search(app.query_input.clone(), limit, false).await {
        Ok(Response::SearchChunk { hits, .. }) => app.set_search_results(hits),
        Err(error) => {
            app.set_search_results(Vec::new());
            app.push_log_message(
                format!("Search failed: {error}"),
                dashboard::LogLevel::Error,
            );
        }
        Ok(_) => unreachable!("read_final_search validates the terminal response"),
    }
}

fn follow_dashboard_logs(
    log_tx: tokio::sync::mpsc::UnboundedSender<dashboard::LogEntry>,
) -> Option<tokio::process::Child> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = tokio::process::Command::new("journalctl")
        .args([
            "--user",
            "-u",
            "lixund",
            "--follow",
            "--lines=100",
            "--output=json",
            "--output-fields=MESSAGE,PRIORITY",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();

    if let Ok(ref mut child) = child {
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(entry) = dashboard::LogEntry::parse(&line)
                        && log_tx.send(entry).is_err()
                    {
                        break;
                    }
                }
            });
        }
    } else {
        eprintln!("Failed to spawn journalctl subprocess; logs will be unavailable");
    }
    child.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lixun_ipc::{OcrStats, SemanticWorkerState};

    #[test]
    fn work_sessions_and_id_search_are_available_without_plugins() {
        let root = root_command();
        root.clone().debug_assert();
        let matches = root
            .clone()
            .try_get_matches_from(["lixun-cli", "sessions", "add", "Notes", "--id", "item:1"])
            .unwrap();
        let add = matches
            .subcommand_matches("sessions")
            .unwrap()
            .subcommand_matches("add")
            .unwrap();
        assert_eq!(add.get_one::<String>("id").unwrap(), "item:1");
        let matches = root
            .try_get_matches_from(["lixun-cli", "search", "notes", "--ids"])
            .unwrap();
        assert!(
            matches
                .subcommand_matches("search")
                .unwrap()
                .get_flag("ids")
        );
    }

    async fn send_test_response(stream: &mut UnixStream, response: Response) {
        let (version, payload) = lixun_ipc::encode_response(&response).unwrap();
        stream.write_u32(payload.len() as u32 + 2).await.unwrap();
        stream.write_u16(version).await.unwrap();
        stream.write_all(&payload).await.unwrap();
    }

    fn search_snapshot(phase: Phase) -> Response {
        Response::SearchChunk {
            phase,
            epoch: 1,
            hits: vec![],
            calculation: None,
            top_hit: None,
            explanations: vec![format!("{phase:?}")],
            claimed: false,
        }
    }

    #[tokio::test]
    async fn cli_views_use_only_the_final_snapshot() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        send_test_response(&mut server, search_snapshot(Phase::Initial)).await;
        send_test_response(&mut server, search_snapshot(Phase::Final)).await;
        server.shutdown().await.unwrap();
        let Response::SearchChunk {
            phase,
            explanations,
            ..
        } = read_final_search(&mut client).await.unwrap()
        else {
            panic!("missing final result")
        };
        assert_eq!(phase, Phase::Final);
        assert_eq!(explanations, ["Final"]);
    }

    #[tokio::test]
    async fn cli_views_surface_errors_after_an_initial_snapshot() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        send_test_response(&mut server, search_snapshot(Phase::Initial)).await;
        send_test_response(&mut server, Response::search_error(1, "index unavailable")).await;
        server.shutdown().await.unwrap();
        let error = read_final_search(&mut client).await.unwrap_err();
        assert!(error.to_string().contains("index unavailable"));
    }

    #[test]
    fn format_opt_datetime_none_is_never() {
        assert_eq!(format_opt_datetime(None), "never");
    }

    #[test]
    fn format_opt_datetime_some_is_rfc3339() {
        let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let out = format_opt_datetime(Some(&dt));
        assert!(out.starts_with("2023-"), "expected RFC3339, got {out}");
        assert!(!out.contains("Some"), "debug formatting leaked: {out}");
    }

    #[test]
    fn format_daemon_block_defaults_and_plugins() {
        let d = DaemonInfo {
            config_path: None,
            config_error: None,
            plugins: vec!["builtin:fs".into(), "calc.0".into()],
            startup_warnings: vec![],
        };
        let out = format_daemon_block(Some(&d));
        assert!(out.contains("Config: defaults (no file)"));
        assert!(out.contains("Plugins: builtin:fs, calc.0"));
    }

    #[test]
    fn format_daemon_block_error_and_warnings() {
        let d = DaemonInfo {
            config_path: Some("/home/u/.config/lixun/config.toml".into()),
            config_error: Some("expected `]` at line 3".into()),
            plugins: vec![],
            startup_warnings: vec!["plugin 'x' failed to build and was skipped: bad path".into()],
        };
        let out = format_daemon_block(Some(&d));
        assert!(out.contains("Config: /home/u/.config/lixun/config.toml"));
        assert!(out.contains("! config failed to parse; running on defaults: expected `]`"));
        assert!(out.contains("Plugins: none registered"));
        assert!(out.contains("! plugin 'x' failed to build"));
    }

    #[test]
    fn format_daemon_block_absent_field_is_empty() {
        assert_eq!(format_daemon_block(None), "");
    }

    #[test]
    fn format_semantic_line_states() {
        assert_eq!(format_semantic_line(None), None);
        let on = SemanticStatus {
            enabled: true,
            state: SemanticWorkerState::Ready,
        };
        assert_eq!(
            format_semantic_line(Some(&on)).unwrap(),
            "Semantic: on (ready)"
        );
        let missing = SemanticStatus {
            enabled: true,
            state: SemanticWorkerState::NotFound,
        };
        assert_eq!(
            format_semantic_line(Some(&missing)).unwrap(),
            "Semantic: on (worker binary not found)"
        );
        let off = SemanticStatus {
            enabled: false,
            state: SemanticWorkerState::Disabled,
        };
        assert_eq!(format_semantic_line(Some(&off)).unwrap(), "Semantic: off");
    }

    #[test]
    fn format_hotkey_line_states() {
        assert_eq!(format_hotkey_line(None), None);
        let bound = HotkeyStatus {
            backend: Some("portal".into()),
            trigger: "Super+space".into(),
            bound: true,
            error: None,
        };
        assert_eq!(
            format_hotkey_line(Some(&bound)).unwrap(),
            "Hotkey: Super+space via portal (bound)"
        );
        let failed = HotkeyStatus {
            backend: Some("portal".into()),
            trigger: "Super+space".into(),
            bound: false,
            error: Some("portal unavailable".into()),
        };
        assert_eq!(
            format_hotkey_line(Some(&failed)).unwrap(),
            "Hotkey: Super+space — FAILED: portal unavailable"
        );
        let probing = HotkeyStatus {
            backend: None,
            trigger: "Super+space".into(),
            bound: false,
            error: None,
        };
        assert_eq!(
            format_hotkey_line(Some(&probing)).unwrap(),
            "Hotkey: Super+space (starting)"
        );
    }

    #[test]
    fn format_ocr_block_reports_disabled_when_none() {
        assert_eq!(format_ocr_block(None), "OCR: disabled\n");
    }

    #[test]
    fn format_ocr_block_reports_never_when_sentinel() {
        let stats = OcrStats {
            queue_total: 12,
            queue_pending: 10,
            queue_failed: 2,
            drained_total: 0,
            last_drain_at: None,
        };
        let out = format_ocr_block(Some(&stats));
        assert!(out.contains("queue depth: 12 (pending: 10, failed: 2)"));
        assert!(out.contains("drained: 0"));
        assert!(out.contains("last drain: never"));
    }

    #[test]
    fn format_ocr_block_renders_timestamp_when_present() {
        let stats = OcrStats {
            queue_total: 3,
            queue_pending: 1,
            queue_failed: 2,
            drained_total: 77,
            last_drain_at: Some(1_700_000_000),
        };
        let out = format_ocr_block(Some(&stats));
        assert!(out.contains("drained: 77"));
        assert!(!out.contains("last drain: never"));
        assert!(out.contains("last drain: 2023-"));
    }

    #[test]
    fn format_ocr_block_treats_zero_timestamp_as_never() {
        let stats = OcrStats {
            queue_total: 0,
            queue_pending: 0,
            queue_failed: 0,
            drained_total: 0,
            last_drain_at: Some(0),
        };
        assert!(format_ocr_block(Some(&stats)).contains("last drain: never"));
    }

    #[tokio::test]
    async fn cli_decodes_postcard_response_when_negotiated_to_binary() {
        let (server, mut client) = UnixStream::pair().expect("unix pair");

        let writer = tokio::spawn(async move {
            let resp = Response::Visibility { visible: true };
            let payload =
                lixun_ipc::encode_response_for_version(lixun_ipc::PROTOCOL_VERSION_BINARY, &resp)
                    .expect("encode v5 response");
            let total_len = (2 + payload.len()) as u32;
            let mut server = server;
            server
                .write_all(&total_len.to_be_bytes())
                .await
                .expect("write len");
            server
                .write_all(&lixun_ipc::PROTOCOL_VERSION_BINARY.to_be_bytes())
                .await
                .expect("write version");
            server.write_all(&payload).await.expect("write payload");
            server.shutdown().await.expect("shutdown");
        });

        let resp = read_response_frame(&mut client)
            .await
            .expect("CLI must decode postcard response when daemon negotiates v5");
        match resp {
            Response::Visibility { visible } => assert!(visible),
            other => panic!("expected Visibility(true), got {:?}", other),
        }
        writer.await.expect("writer join");
    }
}
