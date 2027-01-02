//! Bounded, line-oriented comparison of two indexed text bodies.

use std::collections::HashMap;
use std::iter::Peekable;

use lixun_ipc::{ComparisonKind as Kind, ComparisonLine, Response};

const CONTEXT: usize = 2;
const MAX_ROWS: usize = 1024;
const MAX_LINE_BYTES: usize = 2048;
// Leave room for JSON escaping, field names and framing even on the legacy wire.
const MAX_OUTPUT_LINES: usize = 256;
const MAX_OUTPUT_BYTES: usize = 48 * 1024;

pub(super) fn compare(left: &str, right: &str) -> Response {
    let mut left = lines(left).peekable();
    let mut right = lines(right).peekable();
    let prefix = trim_shared(&mut left, &mut right);
    if left.peek().is_none() && right.peek().is_none() {
        return Response::Comparison {
            lines: Vec::new(),
            truncated: false,
        };
    }

    // Trim both ends before applying the row budget so a small edit anywhere
    // in a large document can still be shown in full.
    let mut left = left.rev().peekable();
    let mut right = right.rev().peekable();
    let suffix = trim_shared(&mut left, &mut right);
    let (left, left_cut) = bounded_rows(left.rev());
    let (right, right_cut) = bounded_rows(right.rev());
    let truncated = left_cut || right_cut;
    let mut edits = Vec::new();
    edits.extend(prefix.into_iter().flatten().map(|s| (Kind::Context, s)));
    diff(&left, &right, &mut edits);
    if !truncated {
        edits.extend(
            suffix
                .into_iter()
                .rev()
                .flatten()
                .map(|s| (Kind::Context, s)),
        );
    }
    render(&edits, truncated)
}

fn lines(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    // Accept LF, CRLF and bare CR without copying or splitting a CRLF pair.
    text.split_inclusive('\n').flat_map(|line| {
        line.strip_suffix("\r\n")
            .or_else(|| line.strip_suffix(['\r', '\n']))
            .unwrap_or(line)
            .split('\r')
    })
}

fn trim_shared<'a>(
    left: &mut Peekable<impl Iterator<Item = &'a str>>,
    right: &mut Peekable<impl Iterator<Item = &'a str>>,
) -> [Option<&'a str>; CONTEXT] {
    let mut tail = [None; CONTEXT];
    while left.peek().is_some() && left.peek() == right.peek() {
        tail.rotate_left(1);
        tail[CONTEXT - 1] = left.next();
        right.next();
    }
    tail
}

fn bounded_rows<'a>(mut rows: impl Iterator<Item = &'a str>) -> (Vec<&'a str>, bool) {
    let kept = rows.by_ref().take(MAX_ROWS).collect();
    (kept, rows.next().is_some())
}

fn diff<'a>(left: &[&'a str], right: &[&'a str], edits: &mut Vec<(Kind, &'a str)>) {
    // Intern exact lines once. Repeated long paragraphs should cost one
    // integer comparison per cell of the longest common subsequence table.
    let mut ids = HashMap::new();
    let mut intern = |&line: &&'a str| {
        let id = ids.len();
        *ids.entry(line).or_insert(id)
    };
    let a: Vec<_> = left.iter().map(&mut intern).collect();
    let b: Vec<_> = right.iter().map(intern).collect();
    let width = b.len() + 1;
    let mut lengths = vec![0_u16; (a.len() + 1) * width];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            let pos = i * width + j;
            lengths[pos] = if a[i] == b[j] {
                1 + lengths[pos + width + 1]
            } else {
                lengths[pos + width].max(lengths[pos + 1])
            };
        }
    }

    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let pos = i * width + j;
        if a[i] == b[j] {
            edits.push((Kind::Context, left[i]));
            i += 1;
            j += 1;
        } else if lengths[pos + width] >= lengths[pos + 1] {
            edits.push((Kind::Removed, left[i]));
            i += 1;
        } else {
            edits.push((Kind::Added, right[j]));
            j += 1;
        }
    }
    edits.extend(left[i..].iter().map(|&s| (Kind::Removed, s)));
    edits.extend(right[j..].iter().map(|&s| (Kind::Added, s)));
}

fn render(edits: &[(Kind, &str)], mut truncated: bool) -> Response {
    let mut lines = Vec::new();
    let mut remaining = MAX_OUTPUT_BYTES;
    let mut start = 0;
    for run in edits.chunk_by(|a, b| a.0 == b.0) {
        for line in render_run(edits, start, run.len(), &mut truncated) {
            if lines.len() == MAX_OUTPUT_LINES || line.text.len() > remaining {
                return Response::Comparison {
                    lines,
                    truncated: true,
                };
            }
            remaining -= line.text.len();
            lines.push(line);
        }
        start += run.len();
    }
    Response::Comparison { lines, truncated }
}

fn render_run(
    edits: &[(Kind, &str)],
    start: usize,
    len: usize,
    truncated: &mut bool,
) -> Vec<ComparisonLine> {
    let mut lines = Vec::new();
    let mut bytes = 0;
    for i in 0..len {
        if edits[start].0 == Kind::Context && i >= CONTEXT && len - i > CONTEXT {
            if i == CONTEXT {
                lines.push(gap());
            }
            continue;
        }
        let line = display_line(edits, start + i, truncated);
        // Leave space for additions after a large block of removals.
        bytes += line.text.len();
        if bytes > MAX_OUTPUT_BYTES / 2 || lines.len() == MAX_OUTPUT_LINES / 2 {
            *truncated = true;
            lines.push(gap());
            break;
        }
        lines.push(line);
    }
    lines
}

fn gap() -> ComparisonLine {
    ComparisonLine {
        kind: Kind::Gap,
        text: "…".into(),
    }
}

// For an adjacent replacement, keep the first changed character in view
// even when the shared beginning of the paragraph is longer than the budget.
fn excerpt_start(edits: &[(Kind, &str)], index: usize) -> usize {
    let (kind, row) = edits[index];
    let peer = match kind {
        Kind::Removed => edits.get(index + 1).filter(|e| e.0 == Kind::Added),
        Kind::Added if index > 0 => edits.get(index - 1).filter(|e| e.0 == Kind::Removed),
        _ => None,
    };
    let Some(&(_, other)) = peer else { return 0 };
    if row.len().max(other.len()) <= MAX_LINE_BYTES {
        return 0;
    }
    let shared = row
        .bytes()
        .zip(other.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    row.floor_char_boundary(shared.saturating_sub(MAX_LINE_BYTES / 3))
}

fn display_line(edits: &[(Kind, &str)], index: usize, truncated: &mut bool) -> ComparisonLine {
    let (kind, row) = edits[index];
    let start = excerpt_start(edits, index);
    let mut text = String::new();
    if start > 0 {
        text.push('…');
        *truncated = true;
    }
    for ch in row[start..].chars() {
        if ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            text.extend(ch.escape_default());
        } else {
            text.push(ch);
        }
        if text.len() > MAX_LINE_BYTES {
            text.truncate(text.floor_char_boundary(MAX_LINE_BYTES - '…'.len_utf8()));
            text.push('…');
            *truncated = true;
            break;
        }
    }
    ComparisonLine { kind, text }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Kind::{Added, Context, Gap, Removed};

    fn result(left: &str, right: &str) -> (Vec<ComparisonLine>, bool) {
        let Response::Comparison { lines, truncated } = compare(left, right) else {
            panic!("unexpected comparison response");
        };
        (lines, truncated)
    }

    #[test]
    fn equal_text_ignores_line_endings_but_keeps_blank_lines() {
        for (a, b) in [("", ""), ("首\r\n中\r尾\r", "首\n中\n尾"), ("\n", "\r\n")] {
            let (lines, truncated) = result(a, b);
            assert!(lines.is_empty());
            assert!(!truncated);
        }
        let (lines, _) = result("", "\n");
        assert_eq!(lines[0].kind, Added);
        assert!(lines[0].text.is_empty());
    }

    #[test]
    fn aligns_edits_and_collapses_distant_context() {
        let (lines, truncated) = result("a\nb\nc\nd\ne\nf\ng\nh", "A\nb\nc\nd\ne\nf\nextra\ng");
        assert!(!truncated);
        let rows: Vec<_> = lines.iter().map(|s| (s.kind, s.text.as_str())).collect();
        assert_eq!(
            rows,
            [
                (Removed, "a"),
                (Added, "A"),
                (Context, "b"),
                (Context, "c"),
                (Gap, "…"),
                (Context, "e"),
                (Context, "f"),
                (Added, "extra"),
                (Context, "g"),
                (Removed, "h"),
            ]
        );
    }

    #[test]
    fn finds_change_between_large_unchanged_regions() {
        let shared = "a\nb\nc\n".repeat(MAX_ROWS);
        let (lines, truncated) = result(
            &format!("{shared}old\n{shared}"),
            &format!("{shared}new\n{shared}"),
        );
        assert!(!truncated);
        let rows: Vec<_> = lines.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(rows, ["b", "c", "old", "new", "a", "b"]);
    }

    #[test]
    fn long_lines_are_compared_in_full_and_clipped_on_character_boundaries() {
        let shared = "文".repeat(MAX_LINE_BYTES);
        let (lines, truncated) = result(&format!("{shared}a"), &format!("{shared}b"));
        assert!(truncated);
        assert_eq!(lines[0].kind, Removed);
        assert_eq!(lines[1].kind, Added);
        assert!(lines[0].text.ends_with('a'));
        assert!(lines[1].text.ends_with('b'));
        assert!(
            lines
                .iter()
                .all(|l| l.text.len() <= MAX_LINE_BYTES && l.text.starts_with('…'))
        );
    }

    #[test]
    fn skipped_unchanged_rows_are_distinct_from_unexamined_changes() {
        let shared = "middle\n".repeat(MAX_ROWS - 2);
        let left = format!("old\n{shared}end");
        let right = format!("new\n{shared}last");
        let (lines, truncated) = result(&left, &right);
        assert!(!truncated);
        assert_eq!(lines.iter().filter(|l| l.kind == Gap).count(), 1);
        let (lines, truncated) = result(&format!("{left}\nmore"), &format!("{right}\nnewer"));
        assert!(truncated);
        assert!(lines.iter().any(|l| l.kind == Added));
    }

    #[test]
    fn escapes_terminal_and_direction_controls() {
        let (lines, _) = result("", "\x1b[31m\0\u{202e}end");
        assert_eq!(lines[0].text, r"\u{1b}[31m\u{0}\u{202e}end");
    }

    #[test]
    fn caps_large_replacements_even_with_json_escaping() {
        let left = format!("{}\n", "\\".repeat(MAX_LINE_BYTES)).repeat(MAX_ROWS + 1);
        let right = format!("{}\n", "\"".repeat(MAX_LINE_BYTES)).repeat(MAX_ROWS + 1);
        let response = compare(&left, &right);
        assert!(serde_json::to_vec(&response).unwrap().len() <= 128 * 1024);
        let Response::Comparison { lines, truncated } = response else {
            unreachable!()
        };
        assert!(truncated);
        assert!(lines.iter().any(|l| l.kind == Removed));
        assert!(lines.iter().any(|l| l.kind == Added));
    }
}
