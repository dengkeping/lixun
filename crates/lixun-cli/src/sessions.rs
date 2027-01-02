//! Named selections resolved against the current index on every opening.
use crate::dashboard::ui::sources::display;
use crate::send_request;
use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command, value_parser};
use lixun_core::{Action, paths::canonical_fs_doc_id};
use lixun_ipc::{
    Request, Response, SessionSuggestion, WorkSession, WorkSessionCommand as Operation,
    WorkSessionEntry, WorkSessionSummary, can_reopen,
};
use std::path::PathBuf;

pub fn command() -> Command {
    let named = |verb: &'static str, help: &'static str| {
        Command::new(verb)
            .about(help)
            .arg(Arg::new("name").required(true).value_name("NAME").add(
                clap_complete::ArgValueCandidates::new(crate::completions::sessions),
            ))
    };
    Command::new("sessions")
        .about("List saved work sessions or manage their items")
        .subcommand(Command::new("list").about("List session names and item counts"))
        .subcommand(
            named("add", "Add an indexed item, creating the session if needed")
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .value_hint(clap::ValueHint::AnyPath)
                        .value_parser(value_parser!(PathBuf)),
                )
                .arg(
                    Arg::new("id").long("id").value_name("DOC_ID").help(
                        "Use a document ID from `search QUERY --ids` or `sessions suggest NAME`",
                    ),
                )
                .group(ArgGroup::new("item").args(["path", "id"]).required(true)),
        )
        .subcommand(named(
            "show",
            "Show saved items, their keys and current availability",
        ))
        .subcommand(named(
            "suggest",
            "List related items and documents opened close in time without changing the session",
        ))
        .subcommand(
            named(
                "open",
                "Open available items that have not changed since they were saved",
            )
            .arg(
                Arg::new("include-changed")
                    .long("include-changed")
                    .action(ArgAction::SetTrue)
                    .help("Also open the current versions of changed items"),
            ),
        )
        .subcommand(
            named(
                "remove",
                "Remove one saved reference using its key from `sessions show`",
            )
            .arg(
                Arg::new("key")
                    .value_name("KEY")
                    .required(true)
                    .value_parser(value_parser!(u64)),
            ),
        )
        .subcommand(
            named("rename", "Rename a work session")
                .arg(Arg::new("new-name").value_name("NEW_NAME").required(true)),
        )
        .subcommand(
            named(
                "delete",
                "Preview session removal. Original documents are always kept",
            )
            .arg(
                Arg::new("apply")
                    .long("apply")
                    .action(ArgAction::SetTrue)
                    .help("Read the current session and delete it if it stays unchanged"),
            ),
        )
}

enum Output {
    Report,
    PreviewDeletion,
    ApplyDeletion { name: String },
    Open { include_changed: bool },
}

fn operation(args: &ArgMatches) -> Result<(Operation, Output)> {
    let Some((verb, args)) = args.subcommand() else {
        return Ok((Operation::List, Output::Report));
    };
    if verb == "list" {
        return Ok((Operation::List, Output::Report));
    }
    let name = args
        .get_one::<String>("name")
        .context("Missing session name")?
        .trim()
        .to_owned();
    let command = match verb {
        "add" => {
            let doc_id = match args.get_one::<PathBuf>("path") {
                Some(path) => canonical_fs_doc_id(&std::path::absolute(path)?),
                None => args
                    .get_one::<String>("id")
                    .context("Missing document ID")?
                    .clone(),
            };
            Operation::Add { name, doc_id }
        }
        "show" => Operation::Inspect { name },
        "suggest" => Operation::Suggest { name },
        "remove" => Operation::Remove {
            name,
            key: *args.get_one::<u64>("key").context("Missing item key")?,
        },
        "rename" => Operation::Rename {
            name,
            new_name: args
                .get_one::<String>("new-name")
                .context("Missing new name")?
                .trim()
                .to_owned(),
        },
        "delete" if args.get_flag("apply") => {
            return Ok((
                Operation::Inspect { name: name.clone() },
                Output::ApplyDeletion { name },
            ));
        }
        "delete" => return Ok((Operation::Inspect { name }, Output::PreviewDeletion)),
        "open" => {
            return Ok((
                Operation::Inspect { name },
                Output::Open {
                    include_changed: args.get_flag("include-changed"),
                },
            ));
        }
        _ => bail!("Unknown session command"),
    };
    Ok((command, Output::Report))
}

async fn fetch(command: Operation) -> Result<Response> {
    tokio::time::timeout(
        lixun_ipc::SEARCH_CLIENT_TIMEOUT,
        send_request(Request::WorkSessions { command }),
    )
    .await
    .context("Session request timed out. Check the saved sessions before retrying")?
}

async fn request(command: Operation) -> Result<(Vec<WorkSessionSummary>, Option<WorkSession>)> {
    let Response::WorkSessions { sessions, selected } = fetch(command).await? else {
        bail!("Expected a work session response from lixund");
    };
    Ok((sessions, selected))
}

fn guarded_delete(name: &str, preview: Option<WorkSession>) -> Result<Operation> {
    let session = preview.context("Session unavailable")?;
    ensure!(session.name == name, "Unexpected session preview");
    Ok(Operation::Delete {
        name: session.name,
        expected_revision: session.revision,
    })
}

pub async fn run(args: &ArgMatches) -> Result<()> {
    let (command, output) = operation(args)?;
    if let Operation::Suggest { ref name } = command {
        let Response::SessionSuggestions {
            name: returned,
            items,
            truncated,
            ..
        } = fetch(command.clone()).await?
        else {
            bail!("Expected session suggestions from lixund");
        };
        ensure!(&returned == name, "Unexpected session name in suggestions");
        print_suggestions(name, &items, truncated);
        return Ok(());
    }
    let (sessions, selected) = request(command).await?;
    match output {
        Output::Report => print(&sessions, selected.as_ref()),
        Output::PreviewDeletion => {
            let session = selected.context("Session unavailable")?;
            print(&sessions, Some(&session));
            println!(
                "To delete this session, repeat the command with --apply. Original documents are kept."
            );
        }
        Output::ApplyDeletion { name } => {
            let command = guarded_delete(&name, selected)?;
            let (remaining, selected) = request(command).await?;
            ensure!(
                selected.is_none() && remaining.iter().all(|session| session.name != name),
                "Session removal was not confirmed. Check the saved sessions before retrying"
            );
            println!("Deleted the work session. Original documents are kept.");
        }
        Output::Open { include_changed } => {
            let session = selected.context("Session unavailable")?;
            open(
                &session,
                include_changed,
                lixun_preview::launch::launch_document,
            )?;
        }
    }
    Ok(())
}

fn available(entry: &WorkSessionEntry) -> Option<&lixun_core::Hit> {
    entry.hit.as_ref().filter(|hit| can_reopen(&hit.action))
}

fn describe(entry: &WorkSessionEntry) -> String {
    let Some(hit) = available(entry) else {
        return format!("{}\tunavailable", entry.key);
    };
    let state = if entry.changed { "changed" } else { "ready" };
    format!(
        "{}\t{state}\t{}\t{}",
        entry.key,
        display(&hit.title),
        display(&hit.subtitle)
    )
}

fn suggestion_row(item: &SessionSuggestion) -> String {
    format!(
        "{}\t{}\t{}\t{}",
        display(&item.doc_id),
        display(&item.title),
        display(&item.subtitle),
        display(&item.explanation()),
    )
}

pub fn print_suggestions(name: &str, items: &[SessionSuggestion], truncated: bool) {
    if items.is_empty() {
        println!("No suggestions for {}.", display(name));
    } else {
        println!("Suggestions for {}", display(name));
        println!("DOC_ID\tTITLE\tDETAILS\tREASON");
        for item in items {
            println!("{}", suggestion_row(item));
        }
        println!("To save an item, run `lixun-cli sessions add NAME --id DOC_ID`.");
    }
    if truncated {
        println!("Partial list. More suggestions may be available.");
    }
}

pub fn print(sessions: &[WorkSessionSummary], selected: Option<&WorkSession>) {
    if let Some(session) = selected {
        let count = session.entries.len();
        let unit = if count == 1 { "item" } else { "items" };
        println!("{}  ({count} {unit})", display(&session.name));
        if !session.entries.is_empty() {
            println!("KEY\tSTATUS\tTITLE\tDETAILS");
            for entry in &session.entries {
                println!("{}", describe(entry));
            }
        }
    } else if sessions.is_empty() {
        println!("No saved sessions. Use `lixun-cli sessions add NAME PATH` to create one.");
    } else {
        println!("ITEMS\tSESSION");
        for row in sessions {
            println!("{}\t{}", row.count, display(&row.name));
        }
    }
}

fn open(
    session: &WorkSession,
    include_changed: bool,
    mut launch: impl FnMut(&Action, Option<&str>) -> Result<()>,
) -> Result<()> {
    let (mut started, mut unavailable, mut changed, mut failed) = (0, 0, 0, 0);
    for entry in &session.entries {
        let Some(hit) = available(entry) else {
            unavailable += 1;
            continue;
        };
        if entry.changed && !include_changed {
            changed += 1;
            continue;
        }
        match launch(&hit.action, entry.payload_digest.as_deref()) {
            Ok(()) => started += 1,
            Err(error) => {
                failed += 1;
                eprintln!(
                    "Could not open item {}. {}",
                    entry.key,
                    display(&error.to_string())
                );
            }
        }
    }
    println!(
        "Launches started={started}  unavailable={unavailable}  skipped changed={changed}  failed={failed}"
    );
    if changed > 0 {
        println!("Use --include-changed to include changed items.");
    }
    ensure!(failed == 0, "One or more items failed to open");
    ensure!(started > 0, "No items opened");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> (Operation, Output) {
        operation(&command().try_get_matches_from(argv).unwrap()).unwrap()
    }

    #[test]
    fn suggestions_require_a_name_and_only_request_a_listing() {
        assert!(matches!(
            parse(&["sessions", "suggest", " 资料 "]),
            (Operation::Suggest { name }, Output::Report) if name == "资料"
        ));
        for argv in [
            vec!["sessions", "suggest"],
            vec!["sessions", "suggest", "Notes", "--apply"],
            vec!["sessions", "suggest", "Notes", "--id", "source:42"],
        ] {
            assert!(command().try_get_matches_from(argv).is_err());
        }
    }

    #[test]
    fn suggestion_output_escapes_all_columns_and_omits_the_token() {
        let item = SessionSuggestion {
            doc_id: "source:42\t".into(),
            title: "Notes\n".into(),
            subtitle: "Folder\u{1b}[31m".into(),
            anchor_title: "Reference\u{202e}".into(),
            reason: lixun_ipc::SuggestionReason::ExactCopy,
            token: "internal-token".into(),
        };
        let row = suggestion_row(&item);
        assert_eq!(
            row.split('\t').collect::<Vec<_>>(),
            [
                display(&item.doc_id),
                display(&item.title),
                display(&item.subtitle),
                display(&item.explanation()),
            ]
        );
        assert!(row.contains("Reference"));
        assert!(!row.contains(['\n', '\u{1b}', '\u{202e}']));
        assert!(!row.contains(&item.token));
    }

    #[test]
    fn adding_requires_one_reference_and_resolves_relative_paths() {
        let (Operation::Add { name, doc_id }, _) = parse(&["sessions", "add", " Notes ", "."])
        else {
            panic!()
        };
        assert_eq!(name, "Notes");
        assert_eq!(doc_id, canonical_fs_doc_id(std::path::Path::new(".")));
        let (Operation::Add { name, doc_id }, _) =
            parse(&["sessions", "add", "资料", "--id", "source:42"])
        else {
            panic!()
        };
        assert_eq!(name, "资料");
        assert_eq!(doc_id, "source:42");
        for argv in [
            vec!["sessions", "add", "Notes"],
            vec!["sessions", "add", "Notes", ".", "--id", "source:42"],
            vec!["sessions", "remove", "Notes", "invalid"],
            vec!["sessions", "delete", "--apply"],
        ] {
            assert!(command().try_get_matches_from(argv).is_err());
        }
    }

    #[test]
    fn reads_and_deletion_preview_never_issue_delete() {
        assert!(matches!(parse(&["sessions"]), (Operation::List, _)));
        assert!(matches!(
            parse(&["sessions", "delete", "Notes"]),
            (Operation::Inspect { .. }, Output::PreviewDeletion)
        ));
        assert!(matches!(
            parse(&["sessions", "open", "Notes"]),
            (
                Operation::Inspect { .. },
                Output::Open {
                    include_changed: false
                }
            )
        ));
        assert!(matches!(
            parse(&["sessions", "open", "Notes", "--include-changed"]),
            (
                Operation::Inspect { .. },
                Output::Open {
                    include_changed: true
                }
            )
        ));
        assert!(matches!(
            parse(&["sessions", "remove", "Notes", "45"]),
            (Operation::Remove { key: 45, .. }, _)
        ));
        assert!(
            matches!(parse(&["sessions", "rename", "Notes", "New"]), (Operation::Rename{name,new_name}, _) if name=="Notes" && new_name=="New")
        );
    }

    #[test]
    fn deletion_requires_a_matching_fresh_preview_and_carries_its_revision() {
        let (inspect, Output::ApplyDeletion { name }) =
            parse(&["sessions", "delete", "Notes", "--apply"])
        else {
            panic!()
        };
        assert_eq!(
            inspect,
            Operation::Inspect {
                name: "Notes".into()
            }
        );
        let preview = WorkSession {
            name: "Notes".into(),
            revision: 47,
            entries: vec![],
        };
        assert!(guarded_delete(&name, None).is_err());
        assert!(guarded_delete("Other", Some(preview.clone())).is_err());
        assert_eq!(
            guarded_delete(&name, Some(preview)).unwrap(),
            Operation::Delete {
                name,
                expected_revision: 47
            }
        );
    }

    fn entry(key: u64, changed: bool, action: Action) -> WorkSessionEntry {
        let hit = lixun_core::Hit {
            id: lixun_core::DocId(key.to_string()),
            category: lixun_core::Category::File,
            title: "Name\n\u{1b}[31m".into(),
            subtitle: "Detail\t\u{2028}\u{202e}".into(),
            icon_name: None,
            kind_label: None,
            score: 0.0,
            action,
            extract_fail: false,
            sender: None,
            recipients: None,
            body: None,
            secondary_action: None,
            source_instance: "example".into(),
            row_menu: lixun_core::RowMenuDef::empty(),
            mime: None,
            timestamp: None,
            size: None,
        };
        WorkSessionEntry {
            key,
            changed,
            hit: Some(hit),
            payload_digest: None,
        }
    }

    #[test]
    fn embedded_launch_receives_the_indexed_payload_digest() {
        let mut saved = entry(
            1,
            false,
            Action::OpenEmbedded {
                container: "/container".into(),
                byte_offset: 2,
                length: 7,
                mime: "text/plain".into(),
                encoding: "binary".into(),
                suggested_filename: "note.txt".into(),
            },
        );
        saved.payload_digest = lixun_core::RelationKeys::content_digest(b"payload");
        let session = WorkSession {
            name: "Notes".into(),
            revision: 1,
            entries: vec![saved],
        };
        open(&session, false, |action, digest| {
            assert!(matches!(action, Action::OpenEmbedded { .. }));
            assert_eq!(
                digest.unwrap(),
                session.entries[0].payload_digest.as_deref().unwrap()
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn opening_skips_unavailable_and_unsafe_actions_and_respects_changes() {
        let session = WorkSession {
            name: "Notes".into(),
            revision: 1,
            entries: vec![
                entry(
                    1,
                    false,
                    Action::OpenFile {
                        path: "/one".into(),
                    },
                ),
                entry(
                    2,
                    true,
                    Action::OpenFile {
                        path: "/two".into(),
                    },
                ),
                WorkSessionEntry {
                    key: 3,
                    changed: false,
                    hit: None,
                    payload_digest: None,
                },
                entry(
                    4,
                    false,
                    Action::Exec {
                        cmdline: vec!["tool".into()],
                        working_dir: None,
                        terminal: false,
                    },
                ),
                entry(
                    5,
                    false,
                    Action::OpenFile {
                        path: "/three".into(),
                    },
                ),
            ],
        };
        let row = describe(&session.entries[0]);
        assert_eq!(row.split('\t').count(), 4);
        assert!(!row.contains(['\n', '\u{1b}', '\u{2028}', '\u{202e}']));
        assert_eq!(describe(&session.entries[2]), "3\tunavailable");
        assert_eq!(describe(&session.entries[3]), "4\tunavailable");
        for include in [false, true] {
            let mut paths = Vec::new();
            let result = open(&session, include, |action, digest| {
                assert!(digest.is_none());
                let Action::OpenFile { path } = action else {
                    panic!("unexpected action")
                };
                paths.push(path.clone());
                ensure!(include || paths.len() != 1, "simulated launch failure");
                Ok(())
            });
            assert_eq!(result.is_ok(), include);
            let expected = if include {
                vec!["/one", "/two", "/three"]
            } else {
                vec!["/one", "/three"]
            };
            assert_eq!(
                paths,
                expected.into_iter().map(PathBuf::from).collect::<Vec<_>>()
            );
        }
    }
}
