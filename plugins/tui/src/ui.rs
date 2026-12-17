//! Assembling the terminal live area: its sections and cursor.
//!
//! Everything here is a decision about arrangement. What each section contains
//! belongs to `bottom`, `status` and `cells`; how rows become ANSI belongs to
//! `render`.

use super::text::{Line, Span};
use super::text::{Modifier, Style};

use super::app::{App, Cell};
use super::keymap;
use super::render::sanitized;
use super::theme::t;
use super::{bottom, cells, status};

pub(super) use cells::{flushable, gap, hanging, rendered_cell};

/// The rows below the finalized transcript, and the cursor's place in them.
pub fn live_view(app: &App, width: usize, max_rows: usize) -> (Vec<Line>, (u16, u16)) {
    if max_rows == 0 {
        return (Vec::new(), (0, 0));
    }
    let width = width.max(1);
    if let Some(dialog) = &app.dialog {
        return bottom::dialog_view(dialog, width, max_rows);
    }
    let modal = app.picker.is_some() || app.panel.is_some();
    if !modal && app.editor.search_state().is_some() {
        return search_view(app, width, max_rows);
    }
    if modal && max_rows == 1 {
        return (preview(app, width, 1), (0, 0));
    }

    // Keep the caret, status and at least one row of interactive content.
    // Rules, task status and spacing may disappear in short terminals.
    let status_rows = usize::from(max_rows > 1 + usize::from(modal));
    let mut room = max_rows - status_rows;
    let modal_reserve = if modal { room.saturating_sub(1).min(3) } else { 0 };
    let rules = room >= 3 + modal_reserve && (!modal || max_rows >= 8);
    room -= 2 * usize::from(rules);
    let menu = if modal { Vec::new() } else { menu_lines(app, room.saturating_sub(1)) };
    room -= menu.len();
    let (interior, (input_row, column)) =
        bottom::input_rows(&app.editor, width, (room - modal_reserve).min(6), |index, text| {
            highlight(app, text, index == 0)
        });
    room -= interior.len();
    let mut footer = if status_rows == 0 { Vec::new() } else { status::footer(app, width) };
    let extra_status = footer.len().saturating_sub(status_rows);
    let drop = extra_status.saturating_sub(room.saturating_sub(modal_reserve));
    footer.drain(..drop);
    room -= footer.len() - status_rows;
    let gap = !modal && menu.is_empty() && room > 0;
    let mut rows = preview(app, width, room - usize::from(gap));
    if gap {
        rows.push(Line::default());
    }
    rows.extend(menu);
    let cursor_row = rows.len() + input_row + usize::from(rules);
    rows.extend(if rules { bottom::edged(interior, width, app.busy) } else { interior });
    rows.extend(footer);
    (rows, (cursor_row as u16, column as u16))
}

fn search_view(app: &App, width: usize, max_rows: usize) -> (Vec<Line>, (u16, u16)) {
    use unicode_width::UnicodeWidthChar;

    let rules = max_rows >= 5;
    let hint = max_rows >= 3;
    let window = (max_rows - 1 - 2 * usize::from(rules) - usize::from(hint)).min(5);
    let (query, matches, selected) = app.editor.search_matches(window).expect("search is open");
    let mut rows: Vec<_> = matches
        .iter()
        .enumerate()
        .map(|(index, entry)| search_row(entry, query, index == selected, width))
        .collect();
    let prefix = if width >= 3 { "⌕ " } else { "" };
    let display = query.replace('\n', "⏎");
    let display = sanitized(&display);
    let mut column = prefix.chars().count();
    let mut start = display.len();
    for (index, ch) in display.char_indices().rev() {
        let next = column + ch.width().unwrap_or(0);
        if next >= width {
            break;
        }
        column = next;
        start = index;
    }
    let mut spans = vec![
        Span::styled(prefix, Style::default().fg(t().accent).add_modifier(Modifier::BOLD)),
        Span::styled(display[start..].to_owned(), Style::default().fg(t().warning)),
    ];
    if matches.is_empty() && window > 0 && column + 10 <= width {
        spans.push(Span::styled("  no match", Style::default().fg(t().muted)));
    }
    let cursor_row = rows.len() + usize::from(rules);
    let input = Line::from(spans);
    rows.extend(if rules { bottom::edged(vec![input], width, app.busy) } else { vec![input] });
    if hint {
        rows.push(Line::from(Span::styled(
            format!(" {} ", keymap::hints(keymap::mode(app))),
            Style::default().fg(t().muted),
        )));
    }
    (rows, (cursor_row as u16, column as u16))
}

/// What the line says, coloured by what it means rather than by what it looks
/// like.
///
/// A leading `/` that names a command that exists reads as a command; one that
/// does not is wrong now rather than after Enter, which is the whole reason to
/// colour it. `!` is its own thing because it is: the person's own terminal,
/// and nothing the model will see. A mention is only a mention once the path
/// behind it is real — the same rule Codex uses, which is to say something when
/// it has acquired a meaning and not merely a shape.
fn highlight(app: &App, line: &str, first: bool) -> Line {
    let plain = |text: &str| Span::raw(text.to_owned());
    if first && let Some(rest) = line.strip_prefix('!') {
        return Line::from(vec![
            Span::styled("!".to_owned(), Style::default().fg(t().warning).add_modifier(Modifier::BOLD)),
            Span::styled(rest.to_owned(), Style::default().fg(t().warning)),
        ]);
    }
    if first && line.starts_with('/') {
        let end = line.find(char::is_whitespace).unwrap_or(line.len());
        let (name, rest) = line.split_at(end);
        let known = app.commands.iter().any(|command| command.name == name[1..]);
        let style =
            Style::default().fg(if known { t().accent } else { t().error }).add_modifier(Modifier::BOLD);
        return Line::from(vec![Span::styled(name.to_owned(), style), plain(rest)]);
    }
    // Mentions anywhere: what the agent will actually be handed a path for.
    let mut spans = Vec::new();
    let mut rest = line;
    while let Some(at) = rest.find('@') {
        let end = rest[at..].find(char::is_whitespace).map_or(rest.len(), |offset| at + offset);
        let path = &rest[at + 1..end];
        spans.push(plain(&rest[..at]));
        let real = !path.is_empty() && app.known_file(path);
        spans.push(if real {
            Span::styled(rest[at..end].to_owned(), Style::default().fg(t().accent))
        } else {
            plain(&rest[at..end])
        });
        rest = &rest[end..];
    }
    spans.push(plain(rest));
    Line::from(spans)
}

/// Completion menu for the "/command" or "@file" being typed; the window
/// slides so the selection stays visible.
fn menu_lines(app: &App, budget: usize) -> Vec<Line> {
    let matches = app.menu_items();
    if matches.is_empty() || budget == 0 {
        return Vec::new();
    }
    let selected = app.menu_index % matches.len();
    // Which key takes a row, said where the rows are. Enter used to take one,
    // and a person who had learnt that had learnt something that now runs the
    // line instead — so the menu has to say what it answers to.
    let hint = if app.highlighted_command().is_some() {
        "Enter runs the highlighted command · Tab completes · ↑↓ choose"
    } else if app.choosing_argument() {
        "Enter chooses · ↑↓ move"
    } else {
        keymap::hints(keymap::mode(app))
    };
    let mut rows = Vec::new();
    if budget > 1 {
        rows.push(Line::from(Span::styled(format!(" {hint}"), Style::default().fg(t().muted))));
    }
    let window = (budget - rows.len()).min(8);
    let first = selected.saturating_sub(window / 2).min(matches.len().saturating_sub(window));
    rows.extend(matches.iter().enumerate().skip(first).take(window).map(|(index, item)| {
        let (marker, style) = if index == selected {
            ("▸", Style::default().fg(t().accent).add_modifier(Modifier::BOLD))
        } else {
            (" ", Style::default().fg(t().muted))
        };
        // Highlight the exact matched span so a row says why it is in the list,
        // whether it matched at the start of a /command or inside a @file path.
        let start = item.matched_start.min(item.value.len());
        let end = item.matched_end.clamp(start, item.value.len());
        let padding = 13usize.saturating_sub(item.value.chars().count() + 1);
        let match_style = if index == selected {
            style.add_modifier(Modifier::UNDERLINED)
        } else {
            Style::default().fg(t().accent).add_modifier(Modifier::BOLD)
        };
        let mut spans = vec![Span::styled(marker.to_owned(), style)];
        if start > 0 {
            spans.push(Span::styled(item.value[..start].to_owned(), style));
        }
        if end > start {
            spans.push(Span::styled(item.value[start..end].to_owned(), match_style));
        }
        spans.push(Span::styled(format!("{}{:padding$}", &item.value[end..], "", padding = padding), style));
        if !item.description.is_empty() {
            spans.push(Span::styled(format!(" {}", item.description), Style::default().fg(t().muted)));
        }
        Line::from(spans)
    }));
    rows
}

/// What sits above the box: the model picker, a report, or the tail
/// of the exchange in progress. Built back to front so a long streaming reply
/// renders only its visible end — the whole text is rendered once, when the
/// cell is finalized.
fn preview(app: &App, width: usize, budget: usize) -> Vec<Line> {
    if budget == 0 {
        return Vec::new();
    }
    if let Some(picker) = &app.picker {
        return cells::picker_lines(picker, budget);
    }
    if let Some(panel) = &app.panel {
        return super::pager::lines(panel, width, budget);
    }
    let mut collected: Vec<Line> = Vec::new();
    let first = app.flushed.min(app.cells.len());
    'cells: for (index, cell) in app.cells.iter().enumerate().skip(first).rev() {
        let (lines, continued) = match cell {
            Cell::Assistant { text, flushed, .. } => {
                (cells::streaming_tail(text, *flushed, budget + 4), *flushed > 0)
            }
            Cell::Tool { id, output: None, .. } => (
                cells::cell_lines_with_tail(
                    cell,
                    app.spinner,
                    &app.cwd,
                    width,
                    app.live_tails.get(id).map(Vec::as_slice),
                ),
                false,
            ),
            _ => (cells::cell_lines(cell, app.spinner, &app.cwd, width), false),
        };
        let mut rows_for_cell: Vec<Line> = Vec::new();
        // A reply already partly printed above carries on without a break.
        if !continued && !lines.is_empty() && cells::gap(index.checked_sub(1).map(|at| &app.cells[at]), cell)
        {
            rows_for_cell.push(Line::default());
        }
        for line in lines {
            rows_for_cell.extend(cells::hanging(line, width));
        }
        for row in rows_for_cell.into_iter().rev() {
            collected.push(row);
            if collected.len() >= budget {
                break 'cells;
            }
        }
    }
    collected.into_iter().rev().collect()
}

/// One candidate, with the part that matched pointed at.
fn search_row(entry: &str, query: &str, selected: bool, width: usize) -> Line {
    let (marker, rest) = if selected {
        ("▸ ", Style::default().fg(t().accent))
    } else {
        ("  ", Style::default().fg(t().muted))
    };
    let flat = entry.replace('\n', " ⏎ ");
    let at = super::app::find_case_insensitive(&flat, query);
    let mut spans = vec![Span::styled(marker.to_owned(), rest)];
    match at {
        Some((start, end)) => {
            spans.push(Span::styled(flat[..start].to_owned(), rest));
            spans.push(Span::styled(
                flat[start..end].to_owned(),
                Style::default().fg(t().warning).add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(flat[end..].to_owned(), rest));
        }
        None => spans.push(Span::styled(flat, rest)),
    }
    let mut line = Line::from(spans);
    while line.width() > width {
        line.spans.last_mut().map(|span| span.content.to_mut().pop());
        if line.spans.last().is_some_and(|span| span.content.is_empty()) {
            line.spans.pop();
        }
        if line.spans.is_empty() {
            break;
        }
    }
    line
}

#[cfg(test)]
mod tests {

    use super::cells::tool_body;
    use super::*;

    #[test]
    fn a_short_window_keeps_the_active_row_visible_in_each_mode() {
        use super::super::app::{Panel, Picker, PickerKind};
        use elmee_core::interaction::{OptionItem, Question};

        let mut app =
            App::new("m".into(), "s".into(), super::super::commands::builtin(), std::env::temp_dir(), false);
        let check_height = |app: &App| {
            for height in 1..=9 {
                let (rows, (row, column)) = live_view(app, 20, height);
                assert!(rows.len() <= height, "{} > {height}", rows.len());
                assert!((row as usize) < rows.len());
                assert!(column < 20);
            }
        };

        let draft = (0..12).map(|i| format!("draft row {i}")).collect::<Vec<_>>().join("\n");
        app.editor.replace(&draft);
        for _ in 0..11 {
            app.editor.up();
        }
        check_height(&app);
        let (rows, (row, _)) = live_view(&app, 20, 5);
        assert!(rows[row as usize].text().contains("draft row 0"));

        app.editor.replace("/");
        app.menu_move(6);
        check_height(&app);
        let (rows, _) = live_view(&app, 20, 3);
        assert!(rows.iter().any(|row| row.text().starts_with('▸')));

        app.editor.search_step();
        app.editor.paste_search("a long string that doesn't fit in the window");
        check_height(&app);
        let (rows, (row, _)) = live_view(&app, 20, 3);
        assert!(rows[row as usize].text().ends_with("in the window"));
        app.editor.search_cancel();

        app.picker =
            Some(Picker::new("models", vec![("m".into(), "model m".into())], PickerKind::Model, None));
        check_height(&app);
        assert!(live_view(&app, 20, 1).0[0].text().contains("model m"));
        app.picker = None;

        app.panel = Some(Panel::new("help", "report text"));
        check_height(&app);
        assert!(live_view(&app, 20, 1).0[0].text().contains("report text"));
        app.panel = None;

        app.dialog = Some(super::super::dialog::Dialog::new(elmee_core::InteractionRequest::Questions {
            id: "question".into(),
            questions: vec![Question {
                header: "Pick one".into(),
                question: "A long question that wraps in narrow terminals".into(),
                options: (0..12)
                    .map(|i| OptionItem {
                        label: format!("option {i}"),
                        description: "a long description that wraps too".into(),
                    })
                    .collect(),
                multi_select: false,
            }],
        }));
        app.dialog.as_mut().unwrap().cursor = 11;
        check_height(&app);
        let (rows, (row, _)) = live_view(&app, 20, 3);
        assert!(rows[row as usize].text().contains("option 11"));
        let dialog = app.dialog.as_mut().unwrap();
        dialog.typing = true;
        dialog.editor.replace(&draft);
        check_height(&app);
        let (rows, (row, _)) = live_view(&app, 20, 3);
        assert!(rows[row as usize].text().contains("draft row 11"));
    }

    #[test]
    fn a_successful_patch_shows_itself_instead_of_the_status_line() {
        let arguments =
            serde_json::json!({"patch": "*** Begin Patch\n*** Update File: a.rs\n-let x = 1;\n+let x = 2;\n*** End Patch"})
                .to_string();
        let body = tool_body("apply_patch", &arguments, "Applied patch to 1 file(s):\nM a.rs", true);
        assert!(body.contains("-let x = 1;\n+let x = 2;"), "{body:?}");
        // A failed patch keeps the error, which is what the user must read.
        let body = tool_body("apply_patch", &arguments, "Error: no match", false);
        assert_eq!(body, "Error: no match");
    }

    #[test]
    fn background_panel_stays_within_terminal_width() {
        let mut app = App::new("m".into(), "s".into(), Vec::new(), std::env::temp_dir(), false);
        app.agents.push(elmee_host::Participant {
            name: "very-long-background-agent-name".into(),
            status: "running".into(),
            model: String::new(),
            task: Some(elmee_host::TaskView {
                id: "1".into(),
                name: "very-long-background-agent-name".into(),
                status: "running".into(),
                detail: "inspecting a very long and detailed operation in the repository".into(),
                started_at: 0,
                finished_at: None,
                model: String::new(),
                input_tokens: 0,
                output_tokens: 0,
                session: None,
            }),
        });
        let (rows, _) = live_view(&app, 28, 20);
        assert!(rows.iter().all(|row| row.width() <= 28));

        // A name cut to exactly the column width used to leave no gap, and the
        // detail began against it: `architecture-audparent process ended`.
        let text = |line: &Line| line.spans.iter().map(|span| span.content.to_string()).collect::<String>();
        let task = rows.iter().map(text).find(|row| row.contains('…')).expect("the task row");
        assert!(task.contains("… · "), "a cut name must not run into the detail: {task:?}");
    }
}
