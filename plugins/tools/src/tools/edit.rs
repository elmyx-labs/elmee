//! Exact text replacement for `apply_patch` and `edit_batch`.
//!
//! Position is expressed by the edit itself: an optional `@@` line and the
//! hunks before this one for `apply_patch`, or an exact substring match for
//! `edit_batch`. There are deliberately no fuzzy rewrites — when an edit
//! misses, diagnostics say *why* (CRLF, pasted line numbers, or nearby lines)
//! so the retry lands on the first try.

/// Replace the first exact occurrence at or after `from` and return the byte
/// immediately after the replacement. That byte is where the next hunk starts
/// looking, so repeated source text is unambiguous without extra context.
pub(super) fn edit(
    content: &str,
    old: &str,
    new: &[String],
    from: usize,
    require_unique: bool,
) -> Result<(String, usize), String> {
    let source = line_spans(content);
    let expected: Vec<&str> = old.split('\n').collect();
    let matches = source
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            if line.start < from || index + expected.len() > source.len() {
                return None;
            }
            source[index..index + expected.len()]
                .iter()
                .zip(&expected)
                .all(|(line, expected)| &content[line.start..line.body_end] == *expected)
                .then_some(index)
        })
        .collect::<Vec<_>>();
    let Some(&index) = matches.first() else {
        // When a later hunk targets lines above the preceding hunk, searching
        // only at `from..` hides the exact match and prints a misleading tail.
        if from > 0
            && let Some(earlier) = source.iter().enumerate().find_map(|(index, line)| {
                (line.start < from
                    && index + expected.len() <= source.len()
                    && source[index..index + expected.len()]
                        .iter()
                        .zip(&expected)
                        .all(|(line, expected)| &content[line.start..line.body_end] == *expected))
                .then_some(index + 1)
            })
        {
            return Err(format!(
                "expected text was not found after the preceding hunk; exact match exists earlier in the \
                 file at line {earlier} — order hunks top-to-bottom"
            ));
        }
        return Err(format!(
            "expected text was not found after the preceding hunk; it must match exactly{}",
            diagnose_miss(content, &source, from, old, &expected)
        ));
    };
    if require_unique && matches.len() > 1 {
        return Err(format!(
            "expected text occurs {} times {}; add an @@ exact line before the intended occurrence",
            matches.len(),
            describe_occurrences(content, &source, &matches)
        ));
    }

    let matched = &source[index..index + expected.len()];
    let start = matched[0].start;
    let end = matched.last().expect("expected is non-empty").end;
    let ending = &content[matched[0].body_end..matched[0].end];
    let ending = if ending.is_empty() { "\n" } else { ending };
    let mut replacement = new.join(ending);
    if !new.is_empty() && matched.last().is_some_and(|line| line.end > line.body_end) {
        replacement.push_str(ending);
    }

    let mut result = String::with_capacity(content.len() - (end - start) + replacement.len());
    result.push_str(&content[..start]);
    result.push_str(&replacement);
    result.push_str(&content[end..]);
    Ok((result, start + replacement.len()))
}

/// Replace exact substring occurrences in `content`. `count == 0` replaces
/// every match; otherwise the file must contain exactly `count` matches so a
/// partial match never quietly edits the wrong occurrence.
pub(super) fn replace_exact(content: &str, old: &str, new: &str, count: usize) -> Result<String, String> {
    if old.is_empty() {
        return Err("old text must not be empty".into());
    }
    let hits: Vec<usize> = content.match_indices(old).map(|(byte, _)| byte).collect();
    let found = hits.len();
    if found == 0 {
        let source = line_spans(content);
        let expected: Vec<&str> = old.split('\n').collect();
        return Err(format!(
            "old text was not found; it must match exactly{}",
            diagnose_miss(content, &source, 0, old, &expected)
        ));
    }
    if count == 1 && found > 1 {
        let source = line_spans(content);
        let line_indices: Vec<usize> = hits
            .iter()
            .map(|&byte| source.partition_point(|l| l.end <= byte).min(source.len().saturating_sub(1)))
            .collect();
        return Err(format!(
            "old text occurs {found} times {}; include more surrounding context or set count: 0 to replace all",
            describe_occurrences(content, &source, &line_indices)
        ));
    }
    if count > 1 && found != count {
        return Err(format!("old text occurs {found} times, expected {count}"));
    }
    Ok(content.replace(old, new))
}

/// Find one exact complete line and return the byte after its line ending.
/// The error carries the 1-based line numbers of all matches (empty when absent).
pub(super) fn after_line(content: &str, line: &str, from: usize) -> Result<usize, Vec<usize>> {
    let matches: Vec<(usize, usize)> = line_spans(content)
        .into_iter()
        .enumerate()
        .filter(|(_, candidate)| {
            candidate.start >= from && &content[candidate.start..candidate.body_end] == line
        })
        .map(|(index, candidate)| (index + 1, candidate.end))
        .collect();
    match matches.as_slice() {
        [(_, after)] => Ok(*after),
        _ => Err(matches.into_iter().map(|(line_no, _)| line_no).collect()),
    }
}

/// Format matching 1-based line numbers (and a 1-line preceding context cue when
/// there are at most 4 matches) so the model can disambiguate without re-reading.
fn describe_occurrences(content: &str, lines: &[Line], indices: &[usize]) -> String {
    const MAX_SHOWN: usize = 8;
    let nums: Vec<String> = indices.iter().take(MAX_SHOWN).map(|&i| (i + 1).to_string()).collect();
    let suffix = if indices.len() > MAX_SHOWN { ", ..." } else { "" };
    let base = format!("at lines {}{suffix}", nums.join(", "));
    if indices.len() > 4 {
        return base;
    }
    let cues: Vec<String> = indices
        .iter()
        .filter_map(|&idx| {
            let cue_idx = (0..idx)
                .rev()
                .find(|&p| !content[lines[p].start..lines[p].body_end].trim().is_empty())
                .unwrap_or(idx);
            let text = content[lines[cue_idx].start..lines[cue_idx].body_end].trim();
            (!text.is_empty()).then(|| format!("L{} (after `{}`)", idx + 1, elmee_core::text::clip(text, 60)))
        })
        .collect();
    if cues.is_empty() { base } else { format!("{base}: {}", cues.join("; ")) }
}

#[derive(Clone, Copy)]
struct Line {
    start: usize,
    body_end: usize,
    end: usize,
}

fn line_spans(content: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (newline, _) in content.match_indices('\n') {
        let body_end = newline - usize::from(newline > start && content.as_bytes()[newline - 1] == b'\r');
        lines.push(Line { start, body_end, end: newline + 1 });
        start = newline + 1;
    }
    if start < content.len() {
        lines.push(Line { start, body_end: content.len(), end: content.len() });
    }
    lines
}

/// Tiered miss diagnostics so a failed edit tells the model *why* it missed
/// instead of forcing a blind retry:
/// 0. Line-ending mismatch (CRLF vs LF).
/// 1. Accidentally pasted line-number prefixes (`  42 | ` or `42\t`).
/// 2. Nearest trimmed-line window in the file (or tail when nothing matches).
fn diagnose_miss(content: &str, lines: &[Line], from: usize, old: &str, expected: &[&str]) -> String {
    let mut hints = Vec::new();
    let old_crlf = old.contains("\r\n");
    let content_crlf = content.contains("\r\n");
    if old_crlf != content_crlf && content.replace("\r\n", "\n").contains(&old.replace("\r\n", "\n")) {
        hints.push(if content_crlf {
            "line-ending mismatch: the file uses CRLF (\\r\\n) while old used LF (\\n)"
        } else {
            "line-ending mismatch: the file uses LF (\\n) while old used CRLF (\\r\\n)"
        });
    }
    if let Some(stripped) = strip_line_numbers(expected) {
        let stripped_refs: Vec<&str> = stripped.iter().map(String::as_str).collect();
        if lines.iter().any(|line| {
            let body = &content[line.start..line.body_end];
            !body.trim().is_empty() && stripped_refs.iter().any(|wanted| wanted.trim() == body.trim())
        }) {
            hints.push(
                "old text appears to include pasted line-number prefixes (strip leading 'N | ' or 'N\\t')",
            );
        }
    }
    let note = if hints.is_empty() { String::new() } else { format!(" ({})", hints.join("; ")) };
    format!("{note}{}", window(content, lines, from, expected))
}

/// Strip leading `123 | ` or `123\t` prefixes if at least one non-empty line
/// carries one, returning `None` when none does.
fn strip_line_numbers(expected: &[&str]) -> Option<Vec<String>> {
    let mut saw_prefix = false;
    let mut out = Vec::with_capacity(expected.len());
    for line in expected {
        let trimmed = line.trim_start();
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            let rest = &trimmed[digits..];
            if let Some(body) = rest
                .strip_prefix('\t')
                .or_else(|| rest.strip_prefix(" | "))
                .or_else(|| rest.strip_prefix("| "))
            {
                saw_prefix = true;
                out.push(body.to_owned());
                continue;
            }
        }
        out.push((*line).to_owned());
    }
    saw_prefix.then_some(out)
}

/// What the file holds where the hunk was expected, so the retry can anchor:
/// the first line after the search position that matches one of the
/// expected lines once indentation is ignored — or, when none does, the
/// file's last lines. Lines at the search position say nothing for a first
/// hunk, which searches from the top, and the end is where an addition can
/// always be anchored.
fn window(content: &str, lines: &[Line], from: usize, expected: &[&str]) -> String {
    const MAX_LINES: usize = 8;
    if lines.is_empty() {
        return "; the file is empty".into();
    }
    let text = |line: &Line| &content[line.start..line.body_end];
    let near = lines.iter().position(|line| {
        line.start >= from
            && !text(line).trim().is_empty()
            && expected.iter().any(|wanted| wanted.trim() == text(line).trim())
    });
    let shown = expected.len().clamp(3, MAX_LINES);
    let (first, place) = match near {
        Some(index) => (index, "the closest current text"),
        None => (lines.len().saturating_sub(shown), "no line matches; the file ends"),
    };
    let body = lines[first..]
        .iter()
        .take(shown)
        .enumerate()
        .map(|(offset, line)| format!("{:>6} | {}", first + offset + 1, text(line)))
        .collect::<Vec<_>>()
        .join("\n");
    format!("; {place}:\n{body}")
}
