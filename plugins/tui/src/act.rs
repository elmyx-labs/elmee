//! Carrying out what the frontend keymap decided.
//!
//! Split from the loop that reads events because the two answer different
//! questions: the loop asks what happened, `keymap` asks what the user meant,
//! and this asks what to do about it — which is the only one of the three that
//! needs to know whether a turn is running, whether the line is empty, or what
//! is queued behind the current dialog.
//!
//! One function per mode the keymap distinguishes, because the modes are the
//! reason an intent means different things: `Esc` cancels a dialog, closes a
//! picker, abandons a search, or aborts a turn, and which of those it is was
//! already decided before anything here runs.

use std::path::PathBuf;

use crossterm::event::KeyEvent;

use super::app::{self, Action, App, Confirm, Picker, PickerKind};
use super::keymap::{Intent, Mode};
use super::worker::{Cmd, Handle};
use super::{commands, copy_to_clipboard, dialog, paste_clipboard_image};
use elmee_host::session::Restore;

pub(super) fn carry_out(
    app: &mut App,
    worker: &Handle,
    mode: Mode,
    intent: Intent,
    key: KeyEvent,
    control: bool,
) {
    match intent {
        Intent::Ignore => {}
        Intent::DialogSubmit
        | Intent::DialogCancel
        | Intent::DialogUp
        | Intent::DialogDown
        | Intent::DialogToggle => in_dialog(app, worker, intent),
        Intent::PickerUp
        | Intent::PickerDown
        | Intent::PickerPageUp
        | Intent::PickerPageDown
        | Intent::PickerHome
        | Intent::PickerEnd
        | Intent::PickerCancel
        | Intent::PickerAccept
        | Intent::PickerType(_)
        | Intent::PickerErase
        | Intent::PickerClearFilter => {
            in_picker(app, worker, intent);
        }
        Intent::Submit => submit(app, worker),
        _ => while_editing(app, worker, mode, intent, key, control),
    }
}

/// A question. Answering one lets the next in the queue take the
/// screen, so a burst of children asking at once does not lose any of them.
fn in_dialog(app: &mut App, worker: &Handle, intent: Intent) {
    let Some(dialog) = &mut app.dialog else { return };
    let answer = match intent {
        Intent::DialogSubmit => dialog.submit(),
        Intent::DialogCancel => Some(dialog.cancel()),
        // Moving and toggling change the dialog without answering it.
        Intent::DialogUp => return dialog.move_cursor(-1),
        Intent::DialogDown => return dialog.move_cursor(1),
        _ => return dialog.toggle(),
    };
    let Some(answer) = answer else { return };
    let id = dialog.id().to_owned();
    app.dialog =
        app.pending_dialogs.pop_front().map(|(origin, request)| dialog::Dialog::with_origin(request, origin));
    let _ = worker.interaction.send((id, answer));
}

/// Choosing a model, a session, a prompt to go back to or a branch. What the choice
/// means is the only thing that differs between them.
fn in_picker(app: &mut App, worker: &Handle, intent: Intent) {
    match intent {
        Intent::PickerUp => return app.picker_move(-1),
        Intent::PickerDown => return app.picker_move(1),
        Intent::PickerPageUp => {
            if let Some(picker) = &mut app.picker {
                picker.move_clamped(-8);
            }
            return;
        }
        Intent::PickerPageDown => {
            if let Some(picker) = &mut app.picker {
                picker.move_clamped(8);
            }
            return;
        }
        Intent::PickerHome => {
            if let Some(picker) = &mut app.picker {
                picker.index = 0;
            }
            return;
        }
        Intent::PickerEnd => {
            if let Some(picker) = &mut app.picker {
                picker.move_clamped(isize::MAX / 2);
            }
            return;
        }
        Intent::PickerCancel => return app.picker = None,
        Intent::PickerClearFilter => {
            if let Some(picker) = &mut app.picker {
                picker.clear_filter();
            }
            return;
        }
        Intent::PickerType(_) | Intent::PickerErase => {
            let typed = if let Intent::PickerType(character) = intent { Some(character) } else { None };
            if let Some(picker) = &mut app.picker {
                picker.narrow(typed);
            }
            return;
        }
        _ => {}
    }
    // Enter on a filter that leaves nothing chooses nothing and stays open.
    if app.picker_selected().is_none() {
        return;
    }
    if let Some((kind, value)) = app.picker_selected() {
        let command = match kind {
            PickerKind::Model => Some(Cmd::SetModel { spec: value }),
            PickerKind::Session => Some(Cmd::OpenSession(PathBuf::from(value))),
            PickerKind::Branch => value.parse().ok().map(Cmd::Checkout),
            PickerKind::Rewind => match value.parse::<u64>() {
                // Where the files were recorded there is a second question;
                // where they were not, only the conversation can go back.
                Ok(prompt) if app.recorded.contains(&prompt) => {
                    app.picker = Some(Picker::new(
                        "what goes back",
                        [
                            (Restore::Everything, "the conversation and the files"),
                            (Restore::Conversation, "the conversation — files stay as they are"),
                            (Restore::Files, "the files — the conversation stays"),
                        ]
                        .map(|(restore, label)| (format!("{prompt} {restore:?}"), label.to_owned()))
                        .to_vec(),
                        PickerKind::Restore,
                        None,
                    ));
                    return;
                }
                Ok(prompt) => Some(Cmd::Rewind { prompt, restore: Restore::Conversation }),
                Err(_) => None,
            },
            PickerKind::Restore => value.split_once(' ').and_then(|(prompt, restore)| {
                let restore = [Restore::Everything, Restore::Conversation, Restore::Files]
                    .into_iter()
                    .find(|known| format!("{known:?}") == restore)?;
                Some(Cmd::Rewind { prompt: prompt.parse().ok()?, restore })
            }),
        };
        if let Some(command) = command {
            let _ = worker.cmd.send(command);
        }
    }
    app.picker = None;
}

/// Everything that happens with the cursor on the prompt.
fn while_editing(app: &mut App, worker: &Handle, mode: Mode, intent: Intent, key: KeyEvent, control: bool) {
    match intent {
        Intent::SearchStep => app.editor.search_step(),
        Intent::SearchBack => app.editor.search_back(),
        Intent::SearchAccept => app.editor.search_accept(),
        Intent::SearchCancel => app.editor.search_cancel(),
        Intent::StopTurn if app.busy => {
            if app.confirm(Confirm::StopTurn) {
                let _ = worker.abort.send(());
            }
        }
        Intent::Quit => {
            if app.confirm(Confirm::Quit) {
                app.should_quit = true;
            }
        }
        Intent::ClearDraft => app.editor.clear(),
        Intent::OpenEditor => app.open_external_editor = true,
        Intent::PasteImage => start_paste_image(app, worker),
        Intent::QuitIfEmpty if app.editor.is_empty() => app.should_quit = true,
        Intent::Newline => app.editor.insert('\n'),
        Intent::Indent => app.editor.insert_str("  "),
        Intent::OpenToolOutput => app.open_tool_output(),
        Intent::PanelUp => scroll_panel(app, -1),
        Intent::PanelDown => scroll_panel(app, 1),
        Intent::PanelHalfUp => scroll_panel(app, -(page(app) / 2).max(1)),
        Intent::PanelHalfDown => scroll_panel(app, (page(app) / 2).max(1)),
        Intent::PanelPageUp => scroll_panel(app, -page(app)),
        Intent::PanelPageDown => scroll_panel(app, page(app)),
        Intent::PanelTop => {
            if let Some(panel) = &app.panel {
                panel.offset.set(0);
            }
        }
        Intent::PanelBottom => {
            if let Some(panel) = &app.panel {
                panel.offset.set(usize::MAX / 2);
            }
        }
        Intent::PanelPrev => app.step_tool_output(-1),
        Intent::PanelNext => app.step_tool_output(1),
        Intent::PanelSearchStart => {
            if let Some(panel) = &mut app.panel {
                panel.searching = true;
                panel.query.clear();
            }
        }
        Intent::PanelSearchType(character) => {
            if let Some(panel) = &mut app.panel {
                panel.query.push(character);
            }
        }
        Intent::PanelSearchErase => {
            if let Some(panel) = &mut app.panel {
                panel.query.pop();
            }
        }
        Intent::PanelSearchAccept => {
            if let Some(panel) = &mut app.panel {
                panel.searching = false;
                panel.jump_first_match();
            }
        }
        Intent::PanelSearchCancel => {
            if let Some(panel) = &mut app.panel {
                panel.searching = false;
                panel.query.clear();
            }
        }
        Intent::PanelMatchNext => {
            if let Some(panel) = &app.panel {
                panel.jump_match(true);
            }
        }
        Intent::PanelMatchPrev => {
            if let Some(panel) = &app.panel {
                panel.jump_match(false);
            }
        }
        Intent::PanelCopy => {
            if let Some(body) = app.panel.as_ref().map(|panel| panel.body.clone()) {
                let report = worker.report.clone();
                tokio::task::spawn_local(async move {
                    let result = tokio::task::spawn_blocking(move || copy_to_clipboard(&body, "panel"))
                        .await
                        .unwrap_or_else(|error| Err(format!("clipboard task failed: {error}")));
                    let _ = report.send(match result {
                        Ok(message) => super::worker::Out::Info(message),
                        Err(error) => super::worker::Out::Error(error),
                    });
                });
            }
        }
        Intent::PanelClose => app.panel = None,
        Intent::MenuUp => app.menu_move(-1),
        Intent::MenuDown => app.menu_move(1),
        Intent::MenuComplete => app.complete_menu(),
        Intent::HistoryUp => app.editor.up(),
        Intent::HistoryDown => app.editor.down(),
        Intent::Edit => {
            // The dialog owns the line while it is up; otherwise the prompt does.
            let editor = match (&mut app.dialog, mode) {
                (Some(dialog), Mode::Dialog { .. }) => &mut dialog.editor,
                _ => &mut app.editor,
            };
            editor.handle_key(key.code, control, key.modifiers.contains(crossterm::event::KeyModifiers::ALT));
        }
        _ => {}
    }
}

/// Enter sends the line — and a line that is only the start of a command's
/// name is the command the menu has highlighted.
///
/// Both halves were learnt the hard way. Enter once meant "take the highlighted
/// completion" whenever the menu was open, and the menu is open for as long as
/// anything matches, so a command with an argument could never be sent: Enter
/// put the argument in again and the menu reopened on it. Then Enter meant
/// "send what is typed, always", and `/mo` with `/model` highlighted answered
/// "unknown command: /mo" — as did choosing a row with the arrows. So the menu
/// takes Enter only where typing has not said anything else: while the line is
/// one unfinished command name. A command that wants an argument is completed
/// and left for the argument; one that does not is run.
fn submit(app: &mut App, worker: &Handle) {
    let command = app.highlighted_command();
    if command.is_some() || app.choosing_argument() {
        app.complete_menu();
        if command.is_some_and(|chosen| chosen.hint.is_some()) {
            return;
        }
        // Completing leaves a space for more, and there is no more to come.
        let line = app.editor.text().trim_end().to_owned();
        app.editor.replace(&line);
    }
    let text = app.editor.take();
    if let Some(warning) = app.editor.take_history_warning() {
        app.cells.push(app::Cell::Error(warning));
    }
    match commands::route(app, &text) {
        Action::Worker(cmd) => drop(worker.cmd.send(cmd)),
        Action::Steer(text) => worker.steer.steer(&text),
        Action::Shell(command) => {
            let report = worker.report.clone();
            let cwd = app.cwd.clone();
            tokio::task::spawn_local(async move {
                let (ok, output) = elmee_plugin_process::env::run_here(&cwd, &command).await;
                let _ = report.send(super::worker::Out::Shell { ok, output });
            });
        }
        Action::Expand { template, arguments } => {
            let report = worker.report.clone();
            let cwd = app.cwd.clone();
            tokio::task::spawn_local(async move {
                let prompt = elmee_plugin_command::expand(&template, &arguments, &cwd).await;
                let _ = report.send(super::worker::Out::Expanded(prompt));
            });
        }
        Action::RefreshModels => {
            let (report, cwd) = (worker.report.clone(), app.cwd.clone());
            if let Some(picker) = &mut app.picker {
                picker.pending = true;
            }
            tokio::task::spawn_local(async move {
                let _ = report.send(match elmee_host::session::fresh_models(&cwd).await {
                    Some(Ok(models)) => super::worker::Out::Models(models),
                    // Asked a moment ago: what is on screen is the answer.
                    None => super::worker::Out::Models(Vec::new()),
                    Some(Err(error)) => super::worker::Out::Error(format!("cannot list models: {error}")),
                });
            });
        }
        Action::Copy(text) => {
            let report = worker.report.clone();
            tokio::task::spawn_local(async move {
                let result = tokio::task::spawn_blocking(move || copy_to_clipboard(&text, "the last reply"))
                    .await
                    .unwrap_or_else(|error| Err(format!("clipboard task failed: {error}")));
                let _ = report.send(match result {
                    Ok(message) => super::worker::Out::Info(message),
                    Err(error) => super::worker::Out::Error(error),
                });
            });
        }
        Action::PasteImage => start_paste_image(app, worker),
        Action::Diff => {
            let (report, cwd) = (worker.report.clone(), app.cwd.clone());
            tokio::task::spawn_local(async move {
                let _ = report.send(git_diff_panel(&cwd).await);
            });
        }
        Action::New => new_session(app, worker),
        Action::ResumeList => resume_list(app),
        Action::Export(path) => export(app, &path),
        Action::Quit => app.should_quit = true,
        Action::None => {}
    }
}

fn new_session(app: &mut App, worker: &Handle) {
    // With no persistence there is no file to make; the context resets either way.
    let path = if app.persist {
        match elmee_host::session::fresh(&app.cwd) {
            Ok(path) => Some(path),
            Err(error) => {
                app.cells.push(app::Cell::Error(format!("cannot create: {error}")));
                return;
            }
        }
    } else {
        None
    };
    let _ = worker.cmd.send(Cmd::NewSession(path));
}

fn resume_list(app: &mut App) {
    // Only the recent ones are read: a summary costs a pass over the file, and
    // nobody picks the fortieth session back out of a list.
    let recent = match elmee_host::session::past(&app.cwd, 20) {
        Ok(recent) => recent,
        Err(error) => {
            app.cells.push(app::Cell::Error(format!("cannot list sessions: {error}")));
            return;
        }
    };
    let items: Vec<(String, String)> = recent
        .into_iter()
        // elmee opens a session file at startup, so a run where nothing was
        // typed leaves one behind. Listing those is listing nothing.
        .filter(|summary| summary.prompts > 0)
        .map(|summary| {
            let subject = elmee_core::text::clip(&summary.subject, 60);
            let prompts = if summary.prompts == 1 { "prompt" } else { "prompts" };
            let label = format!("{} · {} {prompts} · {subject}", summary.age, summary.prompts);
            (summary.path.display().to_string(), label)
        })
        .collect();
    if items.is_empty() {
        app.cells.push(app::Cell::Info("no past sessions for this directory".to_owned()));
        return;
    }
    app.picker = Some(Picker::new("resume a session", items, PickerKind::Session, None));
}

fn export(app: &mut App, path: &str) {
    let target = {
        let given = std::path::Path::new(path);
        if given.is_absolute() { given.to_path_buf() } else { app.cwd.join(given) }
    };
    let written = std::fs::write(&target, app.transcript_markdown());
    app.cells.push(match written {
        Ok(()) => app::Cell::Info(format!("transcript written to {}", target.display())),
        Err(error) => app::Cell::Error(format!("export failed: {error}")),
    });
}

fn scroll_panel(app: &App, delta: isize) {
    if let Some(panel) = &app.panel {
        panel.scroll(delta);
    }
}

/// How far a page key moves: what the panel last drew, so the step is the
/// screenful the user is actually looking at.
fn start_paste_image(app: &App, worker: &Handle) {
    let (report, cwd) = (worker.report.clone(), app.cwd.clone());
    tokio::task::spawn_local(async move {
        let result = tokio::task::spawn_blocking(move || paste_clipboard_image(&cwd))
            .await
            .unwrap_or_else(|error| Err(format!("clipboard image task failed: {error}")));
        let _ = report.send(match result {
            Ok(Some(relative)) => super::worker::Out::PastedImage(relative),
            Ok(None) => super::worker::Out::Info("no PNG image in clipboard".into()),
            Err(error) => super::worker::Out::Error(error),
        });
    });
}

fn git_diff_panel(cwd: &std::path::Path) -> impl std::future::Future<Output = super::worker::Out> {
    let cwd = cwd.to_path_buf();
    async move {
        let script = "git status -sb && echo && git diff --no-color HEAD";
        let spawned = tokio::process::Command::new("/bin/sh")
            .args(["-c", script])
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let child = match spawned {
            Ok(child) => child,
            Err(error) => return super::worker::Out::Error(format!("cannot run git diff: {error}")),
        };
        let output =
            match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output()).await {
                Ok(Ok(output)) => output,
                Ok(Err(error)) => return super::worker::Out::Error(format!("git diff failed: {error}")),
                Err(_) => return super::worker::Out::Error("git diff timed out after 5s".into()),
            };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return super::worker::Out::Error(if detail.is_empty() {
                "not a git repository (or no commits yet)".into()
            } else {
                format!("git diff failed: {detail}")
            });
        }
        let body = String::from_utf8_lossy(&output.stdout).trim_end().to_owned();
        if body.lines().count() <= 1 {
            super::worker::Out::Info("working tree clean".into())
        } else {
            super::worker::Out::DiffPanel { title: "git diff".into(), body }
        }
    }
}

fn page(app: &App) -> isize {
    app.panel.as_ref().map_or(1, |panel| panel.page.get() as isize)
}
