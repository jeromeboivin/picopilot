use std::time::{Duration, Instant};

use similar::{Algorithm, ChangeTag, TextDiff};

const CONTEXT_LINES: usize = 3;

/// A combined one-megabyte input ceiling keeps semantic diff work bounded while
/// leaving the summary available for larger file edits.
pub(crate) const MAX_DIFF_INPUT_BYTES: usize = 1024 * 1024;
pub(crate) const DIFF_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileDiff {
    pub(crate) additions: usize,
    pub(crate) removals: usize,
    pub(crate) hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffHunk {
    pub(crate) rows: Vec<DiffRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffRowKind {
    Context,
    Removed,
    Added,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffRow {
    pub(crate) kind: DiffRowKind,
    pub(crate) number: usize,
    pub(crate) text: String,
    pub(crate) segments: Vec<DiffSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffSegment {
    pub(crate) text: String,
    pub(crate) changed: bool,
}

type InlineSegmentPair = (Vec<DiffSegment>, Vec<DiffSegment>);

pub(crate) fn build_file_diff(old_text: &str, new_text: &str) -> Option<FileDiff> {
    build_file_diff_with_budget(old_text, new_text, DIFF_TIMEOUT)
}

pub(crate) fn build_file_diff_with_budget(
    old_text: &str,
    new_text: &str,
    budget: Duration,
) -> Option<FileDiff> {
    if old_text == new_text {
        return Some(FileDiff {
            additions: 0,
            removals: 0,
            hunks: Vec::new(),
        });
    }

    if old_text.len().saturating_add(new_text.len()) > MAX_DIFF_INPUT_BYTES || budget.is_zero() {
        return degraded_diff(old_text, new_text);
    }

    let started_at = Instant::now();
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .timeout(budget)
        .diff_lines(old_text, new_text);
    if started_at.elapsed() >= budget {
        return None;
    }
    let (additions, removals) = change_counts(&diff);
    if started_at.elapsed() >= budget {
        return Some(FileDiff {
            additions,
            removals,
            hunks: Vec::new(),
        });
    }

    let mut hunks = Vec::new();
    for operations in diff.grouped_ops(CONTEXT_LINES) {
        if started_at.elapsed() >= budget {
            return Some(FileDiff {
                additions,
                removals,
                hunks: Vec::new(),
            });
        }

        let mut rows = Vec::new();
        for operation in operations {
            for change in diff.iter_changes(&operation) {
                let (kind, number) = match change.tag() {
                    ChangeTag::Equal => (
                        DiffRowKind::Context,
                        change.new_index().unwrap_or_default() + 1,
                    ),
                    ChangeTag::Delete => (
                        DiffRowKind::Removed,
                        change.old_index().unwrap_or_default() + 1,
                    ),
                    ChangeTag::Insert => (
                        DiffRowKind::Added,
                        change.new_index().unwrap_or_default() + 1,
                    ),
                };
                let text = strip_line_ending(change.value_ref()).to_string();
                rows.push(DiffRow {
                    kind,
                    number,
                    segments: vec![DiffSegment {
                        text: text.clone(),
                        changed: false,
                    }],
                    text,
                });
            }
        }

        if apply_word_highlighting(&mut rows, started_at, budget).is_err() {
            return Some(FileDiff {
                additions,
                removals,
                hunks: Vec::new(),
            });
        }
        if started_at.elapsed() >= budget {
            return Some(FileDiff {
                additions,
                removals,
                hunks: Vec::new(),
            });
        }
        hunks.push(DiffHunk { rows });
    }

    Some(FileDiff {
        additions,
        removals,
        hunks,
    })
}

/// Parses a unified diff (as Copilot reports for `apply_patch`) into the transcript diff model.
/// Returns `None` when the text has no hunks.
pub(crate) fn parse_unified_diff(text: &str) -> Option<FileDiff> {
    let started_at = Instant::now();
    let (mut additions, mut removals) = (0, 0);
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let (mut old_line, mut new_line) = (0usize, 0usize);
    for line in text.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            let mut ranges = header.split_whitespace();
            let start = |range: Option<&str>, sign: char| {
                range
                    .and_then(|range| range.strip_prefix(sign))
                    .and_then(|range| range.split(',').next())
                    .and_then(|start| start.parse::<usize>().ok())
            };
            old_line = start(ranges.next(), '-')?;
            new_line = start(ranges.next(), '+')?;
            hunks.push(DiffHunk { rows: Vec::new() });
            continue;
        }
        let Some(hunk) = hunks.last_mut() else {
            continue;
        };
        let (kind, number, body) = match line.split_at_checked(1) {
            Some(("+", body)) => {
                additions += 1;
                new_line += 1;
                (DiffRowKind::Added, new_line - 1, body)
            }
            Some(("-", body)) => {
                removals += 1;
                old_line += 1;
                (DiffRowKind::Removed, old_line - 1, body)
            }
            Some((" ", body)) => {
                old_line += 1;
                new_line += 1;
                (DiffRowKind::Context, new_line - 1, body)
            }
            None => {
                old_line += 1;
                new_line += 1;
                (DiffRowKind::Context, new_line - 1, "")
            }
            _ => continue,
        };
        hunk.rows.push(DiffRow {
            kind,
            number,
            segments: vec![DiffSegment {
                text: body.to_string(),
                changed: false,
            }],
            text: body.to_string(),
        });
    }
    if hunks.is_empty() {
        return None;
    }
    // Copilot splits the file on `\n`, so a trailing newline yields one phantom empty row.
    if let Some(rows) = hunks.last_mut().map(|hunk| &mut hunk.rows) {
        if rows
            .last()
            .is_some_and(|row| row.kind == DiffRowKind::Context && row.text.is_empty())
        {
            rows.pop();
        }
    }
    for hunk in &mut hunks {
        if apply_word_highlighting(&mut hunk.rows, started_at, DIFF_TIMEOUT).is_err() {
            break;
        }
    }
    Some(FileDiff {
        additions,
        removals,
        hunks,
    })
}

fn degraded_diff(old_text: &str, new_text: &str) -> Option<FileDiff> {
    if old_text.is_empty() {
        return Some(FileDiff {
            additions: line_count(new_text),
            removals: 0,
            hunks: Vec::new(),
        });
    }
    if new_text.is_empty() {
        return Some(FileDiff {
            additions: 0,
            removals: line_count(old_text),
            hunks: Vec::new(),
        });
    }
    None
}

fn change_counts<T: similar::DiffableStr + ?Sized>(diff: &TextDiff<'_, '_, T>) -> (usize, usize) {
    diff.iter_all_changes()
        .fold((0, 0), |(additions, removals), change| match change.tag() {
            ChangeTag::Insert => (additions + 1, removals),
            ChangeTag::Delete => (additions, removals + 1),
            ChangeTag::Equal => (additions, removals),
        })
}

fn line_count(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut lines = text.split('\n').count();
    if text.ends_with('\n') {
        lines = lines.saturating_sub(1);
    }
    lines
}

fn strip_line_ending(text: &str) -> &str {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.strip_suffix('\r').unwrap_or(text)
}

fn apply_word_highlighting(
    rows: &mut [DiffRow],
    started_at: Instant,
    budget: Duration,
) -> Result<(), ()> {
    let mut index = 0;
    while index < rows.len() {
        if rows[index].kind != DiffRowKind::Removed {
            index += 1;
            continue;
        }
        let removal_start = index;
        while index < rows.len() && rows[index].kind == DiffRowKind::Removed {
            index += 1;
        }
        let addition_start = index;
        while index < rows.len() && rows[index].kind == DiffRowKind::Added {
            index += 1;
        }
        let pair_count = (addition_start - removal_start).min(index - addition_start);
        for offset in 0..pair_count {
            if started_at.elapsed() >= budget {
                return Err(());
            }
            let old_text = rows[removal_start + offset].text.clone();
            let new_text = rows[addition_start + offset].text.clone();
            let remaining = budget.saturating_sub(started_at.elapsed());
            let Some((old_segments, new_segments)) =
                inline_segments(&old_text, &new_text, remaining)?
            else {
                continue;
            };
            rows[removal_start + offset].segments = old_segments;
            rows[addition_start + offset].segments = new_segments;
        }
    }
    Ok(())
}

fn inline_segments(
    old_text: &str,
    new_text: &str,
    budget: Duration,
) -> Result<Option<InlineSegmentPair>, ()> {
    if budget.is_zero() {
        return Err(());
    }
    let started_at = Instant::now();
    let old_tokens = tokenize(old_text);
    let new_tokens = tokenize(new_text);
    let old_refs = old_tokens.iter().map(String::as_str).collect::<Vec<_>>();
    let new_refs = new_tokens.iter().map(String::as_str).collect::<Vec<_>>();
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .timeout(budget)
        .diff_slices(&old_refs, &new_refs);
    if started_at.elapsed() >= budget {
        return Err(());
    }
    let mut old_segments = Vec::new();
    let mut new_segments = Vec::new();
    let mut changed_len = 0usize;
    for change in diff.iter_all_changes() {
        let changed = change.tag() != ChangeTag::Equal;
        if changed {
            changed_len = changed_len.saturating_add(text_length(change.value_ref()));
        }
        match change.tag() {
            ChangeTag::Equal => {
                push_segment(&mut old_segments, change.value_ref(), false);
                push_segment(&mut new_segments, change.value_ref(), false);
            }
            ChangeTag::Delete => push_segment(&mut old_segments, change.value_ref(), true),
            ChangeTag::Insert => push_segment(&mut new_segments, change.value_ref(), true),
        }
    }
    let total_len = text_length(old_text).saturating_add(text_length(new_text));
    if total_len == 0
        || changed_len.saturating_mul(5) > total_len.saturating_mul(2)
        || changed_len == 0
    {
        return Ok(None);
    }
    Ok(Some((old_segments, new_segments)))
}

fn text_length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn push_segment(segments: &mut Vec<DiffSegment>, text: &str, changed: bool) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = segments.last_mut().filter(|last| last.changed == changed) {
        last.text.push_str(text);
    } else {
        segments.push(DiffSegment {
            text: text.to_string(),
            changed,
        });
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut current_kind = None;
    for character in text.chars() {
        let kind = if character.is_alphabetic() || character.is_numeric() || character == '_' {
            Some(TokenKind::Word)
        } else if character.is_whitespace() {
            Some(TokenKind::Whitespace)
        } else {
            None
        };
        if kind.is_some() && kind == current_kind {
            current.push(character);
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            current_kind = kind;
            current.push(character);
            if current_kind.is_none() {
                tokens.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    Whitespace,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        build_file_diff_with_budget, inline_segments, parse_unified_diff, tokenize, DiffRowKind,
        MAX_DIFF_INPUT_BYTES,
    };

    #[test]
    fn parses_unified_diff_hunks_with_line_numbers() {
        let diff = parse_unified_diff(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -2,3 +2,4 @@\n keep\n-old\n+new\n+more\n tail\n",
        )
        .unwrap();
        assert_eq!((diff.additions, diff.removals), (2, 1));
        let rows: Vec<_> = diff.hunks[0]
            .rows
            .iter()
            .map(|row| (row.kind, row.number, row.text.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                (DiffRowKind::Context, 2, "keep"),
                (DiffRowKind::Removed, 3, "old"),
                (DiffRowKind::Added, 3, "new"),
                (DiffRowKind::Added, 4, "more"),
                (DiffRowKind::Context, 5, "tail"),
            ]
        );
        assert!(parse_unified_diff("no hunks here").is_none());
    }

    #[test]
    fn tokenizes_unicode_word_whitespace_and_remaining_codepoints() {
        assert_eq!(tokenize("été_2 你好!"), vec!["été_2", " ", "你好", "!"]);
    }

    #[test]
    fn zero_budget_retains_summary_and_omits_hunks() {
        let diff = build_file_diff_with_budget("", "new\n", Duration::ZERO)
            .expect("empty-side summary remains exact");

        assert_eq!((diff.additions, diff.removals), (1, 0));
        assert!(diff.hunks.is_empty());
    }

    #[test]
    fn inline_threshold_uses_changed_text_length_not_token_count() {
        let result = inline_segments("keep x", "keep verylongvalue", Duration::from_secs(5))
            .expect("inline diff should complete");

        assert!(result.is_none());
    }

    #[test]
    fn deadline_shortened_inline_diff_is_rejected() {
        let old = format!("{}old", "a ".repeat(4_000));
        let new = format!("{}new", "a ".repeat(4_000));

        assert!(inline_segments(&old, &new, Duration::from_nanos(1)).is_err());
    }

    #[test]
    fn oversized_input_falls_back_when_summary_is_not_proven() {
        let old = "o".repeat(MAX_DIFF_INPUT_BYTES / 2 + 1);
        let new = "n".repeat(MAX_DIFF_INPUT_BYTES / 2 + 1);
        let diff = build_file_diff_with_budget(&old, &new, Duration::from_secs(5));

        assert!(diff.is_none());
    }

    #[test]
    fn line_rows_keep_independent_old_and_new_numbers() {
        let diff = build_file_diff_with_budget("old\n", "new\n", Duration::from_secs(5));
        let rows = &diff.expect("small diff").hunks[0].rows;

        assert_eq!(rows[0].kind, DiffRowKind::Removed);
        assert_eq!(rows[0].number, 1);
        assert_eq!(rows[1].kind, DiffRowKind::Added);
        assert_eq!(rows[1].number, 1);
    }

    #[test]
    fn changed_hunk_keeps_exactly_three_context_lines_on_each_side() {
        let old = (1..=10)
            .map(|number| format!("line {number}\n"))
            .collect::<String>();
        let new = old.replace("line 5\n", "changed 5\n");

        let diff = build_file_diff_with_budget(&old, &new, Duration::from_secs(5))
            .expect("small diff should render");
        assert_eq!(
            diff.hunks[0]
                .rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            [
                "line 2",
                "line 3",
                "line 4",
                "line 5",
                "changed 5",
                "line 6",
                "line 7",
                "line 8",
            ]
        );
    }

    #[test]
    fn replacement_rows_keep_their_respective_old_and_new_counters() {
        let diff = build_file_diff_with_budget(
            "one\nold\nthree\n",
            "one\nnew\nthree\n",
            Duration::from_secs(5),
        )
        .expect("small diff should render");
        let rows = &diff.hunks[0].rows;

        assert_eq!(
            (rows[1].kind, rows[1].number, rows[1].text.as_str()),
            (DiffRowKind::Removed, 2, "old")
        );
        assert_eq!(
            (rows[2].kind, rows[2].number, rows[2].text.as_str()),
            (DiffRowKind::Added, 2, "new")
        );
    }

    #[test]
    fn word_highlight_threshold_keeps_exactly_point_four_and_omits_above_it() {
        let at_boundary = inline_segments("abc!!", "abc??", Duration::from_secs(5))
            .expect("boundary diff should complete")
            .expect("a changed ratio of exactly 0.4 keeps word highlighting");
        assert!(at_boundary.0.iter().any(|segment| segment.changed));
        assert!(at_boundary.1.iter().any(|segment| segment.changed));

        assert!(inline_segments("abc!!!", "abc???", Duration::from_secs(5))
            .expect("above-boundary diff should complete")
            .is_none());
    }

    #[test]
    fn large_changed_file_has_no_row_count_cap() {
        let old = (0..512)
            .map(|number| format!("old {number}\n"))
            .collect::<String>();
        let new = (0..512)
            .map(|number| format!("new {number}\n"))
            .collect::<String>();

        let diff = build_file_diff_with_budget(&old, &new, Duration::from_secs(5))
            .expect("bounded input should produce a diff");
        assert_eq!((diff.removals, diff.additions), (512, 512));
        assert_eq!(
            diff.hunks.iter().map(|hunk| hunk.rows.len()).sum::<usize>(),
            1_024
        );
    }
}
