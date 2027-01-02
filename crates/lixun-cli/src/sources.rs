//! Source status and explicit, single-instance refresh requests.
use crate::dashboard::ui::sources::{activity, display};
use crate::{format_unix_ts, send_request};
use anyhow::{Context, Result, bail};
use clap::{Arg, ArgMatches, Command};
use lixun_ipc::{Request, Response, SourceStatus};
use std::time::Duration;

pub fn command() -> Command {
    Command::new("sources")
        .about("List source instances, activity and last sync outcomes")
        .subcommand(
            Command::new("sync")
                .about("Queue a refresh of one source instance")
                .arg(
                    Arg::new("instance")
                        .required(true)
                        .value_name("INSTANCE")
                        .add(clap_complete::ArgValueCandidates::new(
                            crate::completions::sources,
                        )),
                ),
        )
}

async fn request(request: Request) -> Result<Response> {
    tokio::time::timeout(Duration::from_secs(2), send_request(request))
        .await
        .context("Source request timed out. Check the source list before retrying")?
}

async fn list() -> Result<Vec<SourceStatus>> {
    match request(Request::SourceStatuses).await? {
        Response::SourceStatuses { sources } => Ok(sources),
        _ => bail!("Expected a source list from lixund"),
    }
}

async fn sync(instance_id: String) -> Result<()> {
    match request(Request::SyncSource { instance_id }).await? {
        Response::Ok => Ok(()),
        _ => bail!("Unconfirmed sync request. Check the source list before retrying"),
    }
}

pub async fn run(args: &ArgMatches) -> Result<()> {
    if let Some(("sync", args)) = args.subcommand() {
        let instance = args
            .get_one::<String>("instance")
            .context("Missing instance id")?;
        sync(instance.clone()).await?;
        println!(
            "Sync accepted for {}. Check progress with lixun-cli sources.",
            display(instance)
        );
    } else {
        print_list(&list().await?);
    }
    Ok(())
}

pub fn print_list(sources: &[SourceStatus]) {
    if sources.is_empty() {
        println!("No sources support synchronization.");
    }
    for row in sources {
        let status = activity(row);
        let success = row
            .last_success
            .map(format_unix_ts)
            .unwrap_or_else(|| "never".into());
        println!(
            "{} ({})  {}  queued={}  manual={:?}",
            display(&row.instance_id),
            display(&row.kind),
            status,
            row.queued,
            row.manual
        );
        println!("  Last success: {success}");
        if let Some(message) = &row.last_error {
            let at = row.last_error_at.map(format_unix_ts).unwrap_or_default();
            println!("  Last error: {at}  {}", display(message));
        }
    }
}

pub async fn refresh_dashboard(app: &mut crate::dashboard::App) {
    if let Some(id) = app.sources.take_pending() {
        app.sources
            .sync_result(sync(id).await.map_err(|e| e.to_string()));
    }
    if app.sources.is_open() {
        app.sources.update(list().await.map_err(|e| e.to_string()));
    }
}
