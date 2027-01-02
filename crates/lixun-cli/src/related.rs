//! Inspect source links, duplicates and revision candidates from the terminal.
use crate::dashboard::ui::sources::display;
use crate::{handle_response, send_request};
use anyhow::{Context, Result};
use clap::{Arg, ArgGroup, ArgMatches, Command};
use lixun_core::paths::canonical_fs_doc_id;
use lixun_ipc::{ComparisonKind, ComparisonLine, RelatedItem, RelationReason, Request};
use std::path::Path;

pub fn command() -> Command {
    Command::new("related")
        .about("Find related items or compare indexed text with a possible version")
        .arg(
            Arg::new("path")
                .value_name("PATH")
                .value_hint(clap::ValueHint::AnyPath),
        )
        .arg(
            Arg::new("id")
                .long("id")
                .value_name("DOC_ID")
                .help("Use an indexed document id"),
        )
        .group(
            ArgGroup::new("selected")
                .args(["path", "id"])
                .required(true),
        )
        .arg(
            Arg::new("compare")
                .long("compare")
                .value_name("OTHER_PATH")
                .value_hint(clap::ValueHint::AnyPath),
        )
        .arg(
            Arg::new("compare-id")
                .long("compare-id")
                .value_name("OTHER_DOC_ID"),
        )
        .group(ArgGroup::new("revision").args(["compare", "compare-id"]))
}

fn document(args: &ArgMatches, path: &str, id: &str) -> Result<Option<String>> {
    if let Some(value) = args.get_one::<String>(id) {
        return Ok(Some(value.clone()));
    }
    args.get_one::<String>(path)
        .map(|value| Ok(canonical_fs_doc_id(&std::path::absolute(Path::new(value))?)))
        .transpose()
}

fn request(args: &ArgMatches) -> Result<Request> {
    let doc_id = document(args, "path", "id")?.context("Select an indexed item")?;
    Ok(match document(args, "compare", "compare-id")? {
        Some(other_id) => Request::CompareRelated { doc_id, other_id },
        None => Request::Related { doc_id },
    })
}

pub async fn run(args: &ArgMatches) -> Result<()> {
    let response = tokio::time::timeout(
        lixun_ipc::SEARCH_CLIENT_TIMEOUT,
        send_request(request(args)?),
    )
    .await
    .context("Timed out waiting for related items")??;
    handle_response(response, false);
    Ok(())
}

pub fn print_items(items: &[RelatedItem], truncated: bool) {
    if items.is_empty() && !truncated {
        println!("No related items found.");
    }
    for item in items {
        let reason = match item.reason {
            RelationReason::Parent => "Parent item",
            RelationReason::Child => "Contained item",
            RelationReason::ExactCopy => "Identical copy",
            RelationReason::ParentOfCopy => "Parent of an identical copy",
            RelationReason::PossibleVersion => "Possible version (similar name)",
        };
        let compare = if item.can_compare {
            " · text available for comparison"
        } else {
            ""
        };
        println!(
            "{reason}{compare}\n  {}  {}\n  {}",
            display(&item.hit.title),
            display(&item.hit.subtitle),
            display(&item.hit.id.0)
        );
    }
    if truncated {
        println!("Partial list. More items may be available.");
    }
}

pub fn print_comparison(lines: &[ComparisonLine], truncated: bool) {
    if lines.is_empty() && !truncated {
        println!("No differences in indexed text.");
        return;
    }
    println!("Indexed text  (- selected, + other)");
    for line in lines {
        let prefix = match line.kind {
            ComparisonKind::Removed => "- ",
            ComparisonKind::Added => "+ ",
            ComparisonKind::Context => "  ",
            ComparisonKind::Gap => "",
        };
        println!("{prefix}{}", display(&line.text));
    }
    if truncated {
        println!("Partial comparison. Some changes may be omitted.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_opaque_ids_can_be_mixed() {
        let args = command()
            .try_get_matches_from(["related", ".", "--compare-id", "item:42"])
            .unwrap();
        let Request::CompareRelated { doc_id, other_id } = request(&args).unwrap() else {
            panic!()
        };
        assert_eq!(doc_id, canonical_fs_doc_id(Path::new(".")));
        assert_eq!(other_id, "item:42");
        let args = command()
            .try_get_matches_from(["related", "--id", "item:42"])
            .unwrap();
        assert!(
            matches!(request(&args).unwrap(), Request::Related { doc_id } if doc_id=="item:42")
        );
    }

    #[test]
    fn requires_an_unambiguous_pair() {
        for args in [
            vec!["related"],
            vec!["related", "one", "--id", "two"],
            vec![
                "related",
                "one",
                "--compare",
                "two",
                "--compare-id",
                "three",
            ],
        ] {
            assert!(command().try_get_matches_from(args).is_err());
        }
    }
}
