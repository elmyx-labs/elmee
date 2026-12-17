#![forbid(unsafe_code)]

//! The interactive terminal frontend, rendered pi-style as a flowing document in
//! the main screen (see `render`): no alternate screen, no reserved rows —
//! the input hugs the transcript and finished lines become ordinary terminal
//! history. A dedicated OS thread feeds crossterm events into the async
//! loop; the agent runs in a local task behind channels (`worker`).

mod act;
mod app;
mod bottom;
mod cells;
mod commands;
mod dialog;
mod herdr;
mod highlight;
mod input;
mod keymap;
mod markdown;
mod pager;
mod render;
mod status;
mod text;
mod theme;
mod ui;
mod worker;

use std::io::Write;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use elmee_core::Result;
use text::Line;
use tokio::sync::mpsc;

use app::{App, Confirm};
use render::LiveArea;
use worker::{Cmd, Handle, Out};

use elmee_host::{Driver, RuntimeEvent};

/// Choose the model before assembling an agent, whose prompt and context
/// budget already depend on the choice.
pub fn choose_startup_model(cwd: &std::path::Path, models: Vec<String>) -> Result<Option<String>> {
    use app::{Picker, PickerKind};
    use keymap::{Intent, Mode};

    theme::init(cwd);
    let items = app::model_items(cwd, models);
    let mut picker = Picker::new("choose a model", items, PickerKind::Model, None);
    let _terminal_modes = TerminalModes::enter()?;
    let mut area = LiveArea::default();
    let mut out = std::io::stdout().lock();
    let result = (|| -> Result<Option<String>> {
        loop {
            let (width, rows) = terminal_size();
            let lines = cells::picker_lines(&picker, rows.saturating_sub(1).max(1));
            area.frame(&mut out, &[], &lines, (0, 0), width)?;
            match crossterm::event::read()? {
                Event::Resize(..) => area.invalidate(),
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    match keymap::resolve(Mode::Picker, key) {
                        Intent::PickerUp => picker.move_by(-1),
                        Intent::PickerDown => picker.move_by(1),
                        Intent::PickerPageUp => picker.move_clamped(-8),
                        Intent::PickerPageDown => picker.move_clamped(8),
                        Intent::PickerHome => picker.index = 0,
                        Intent::PickerEnd => picker.move_clamped(isize::MAX / 2),
                        Intent::PickerClearFilter => picker.clear_filter(),
                        Intent::PickerType(character) => picker.narrow(Some(character)),
                        Intent::PickerErase => picker.narrow(None),
                        Intent::PickerCancel => return Ok(None),
                        Intent::PickerAccept => {
                            if let Some(model) = picker.selected() {
                                return Ok(Some(model));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    })();
    let _ = area.frame(&mut out, &[], &[Line::default()], (0, 0), terminal_size().0);
    let _ = area.finish(&mut out);
    result
}
/// What the interface shows about the session it was handed, decided by the
/// application that composed it.
pub struct Options {
    pub model: String,
    pub cwd: std::path::PathBuf,
    /// Whether the conversation is being written to a file.
    pub persistent_session: bool,
}

pub async fn run(
    driver: Driver,
    options: &Options,
    runtime_events: mpsc::UnboundedReceiver<RuntimeEvent>,
) -> Result<i32> {
    theme::init(&options.cwd);
    let session =
        driver.agent.session_path().map_or_else(|| "ephemeral".to_owned(), |path| path.display().to_string());
    let mut app = App::new(
        options.model.clone(),
        session,
        commands::load(&options.cwd),
        options.cwd.clone(),
        options.persistent_session,
    );
    app.reasoning_effort =
        driver.reasoning_effort().map_or_else(|| "auto".to_owned(), |effort| effort.as_str().to_owned());
    // A conversation being continued is shown, not merely loaded.
    app.cells.extend(app::transcript(driver.agent.messages()));
    if let Out::Status { context_chars, compact_chars, window } = worker::status(&driver) {
        (app.context_chars, app.compact_chars, app.window) = (context_chars, compact_chars, window);
    }
    let worker = worker::spawn(driver, runtime_events);

    let mut terminal_modes = TerminalModes::enter()?;
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = std::io::stdout().write_all(b"\x1b[?2004l\x1b[<1u\x1b[?25h\r\n");
        hook(info);
    }));

    let mut area = LiveArea::default();
    let result = event_loop(&mut area, &mut app, worker, &mut terminal_modes).await;

    // Print whatever was still streaming so nothing is lost on exit.
    app.cells.iter_mut().for_each(|cell| {
        if let app::Cell::Assistant { done, .. } | app::Cell::Reasoning { done, .. } = cell {
            *done = true;
        }
    });
    let mut out = std::io::stdout();
    let statics = take_finalized(&mut app, true, terminal_size().0);
    let _ = area.frame(&mut out, &statics, &[Line::default()], (0, 0), terminal_size().0);
    let _ = area.finish(&mut out);
    Attention::from_env().title(&mut out, "done", None);
    result.map(|()| 0)
}

/// Terminal modes are a scoped resource: an early error or unwind must not
/// leave bracketed paste or modified-key reporting enabled in the parent shell.
struct TerminalModes {
    paste: bool,
    keyboard: bool,
}

impl TerminalModes {
    fn enter() -> std::io::Result<Self> {
        let mut modes = Self { paste: false, keyboard: false };
        modes.enable()?;
        Ok(modes)
    }

    fn enable(&mut self) -> std::io::Result<()> {
        enable_raw_mode()?;
        let mut out = std::io::stdout();
        execute!(out, EnableBracketedPaste)?;
        self.paste = true;
        execute!(
            out,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        )?;
        self.keyboard = true;
        Ok(())
    }

    fn leave(&mut self) {
        let mut out = std::io::stdout();
        if self.keyboard {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
            self.keyboard = false;
        }
        if self.paste {
            let _ = execute!(out, DisableBracketedPaste);
            self.paste = false;
        }
        let _ = disable_raw_mode();
    }
}

impl Drop for TerminalModes {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Collect the lines of newly finished cells; they are printed once and then
/// live only in the terminal's own history.
fn take_finalized(app: &mut App, force: bool, width: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    while app.flushed < app.cells.len() {
        // A reply is the one cell that becomes history while it is still being
        // written: its finished lines go up as they arrive, so a long answer
        // can be read from the top instead of scrolling past in the live area
        // until the model stops.
        // A streaming cell that is no longer the last one is finished by
        // construction: nothing can append to it. Believing `done` alone was
        // the bug — the model interleaves reasoning between two answers, the
        // first answer was never marked, and the flush pointer stopped there
        // for the rest of the session. Everything behind it stayed out of the
        // scrollback and lived only in the height-bounded live area, which is
        // what "the output goes fragmentary and things get lost" was.
        let last = app.flushed + 1 == app.cells.len();
        let gap = ui::gap(app.flushed.checked_sub(1).map(|at| &app.cells[at]), &app.cells[app.flushed]);
        if let app::Cell::Assistant { text, done, flushed } = &mut app.cells[app.flushed] {
            let whole = *done || force || !last;
            let (ready, reached) = ui::flushable(text, *flushed, whole);
            if gap && *flushed == 0 && !ready.is_empty() {
                lines.push(Line::default());
            }
            // Wrapped here, not by the terminal: a row the terminal wraps is
            // two rows where the live area's arithmetic counted one, and
            // every frame after it landed a line off, leaving the tail of a
            // long line standing where the next one should have been.
            lines.extend(ready.into_iter().flat_map(|line| ui::hanging(line, width)));
            *flushed = reached;
            if !whole {
                break;
            }
        } else {
            let cell = &app.cells[app.flushed];
            if !force && !cell.finalized() {
                break;
            }
            if gap {
                lines.push(Line::default());
            }
            lines.extend(ui::rendered_cell(cell, width, &app.cwd));
        }
        app.flushed += 1;
    }
    lines
}

fn terminal_size() -> (usize, usize) {
    crossterm::terminal::size()
        .map_or((80, 24), |(columns, rows)| (columns.max(1) as usize, rows.max(1) as usize))
}

/// Coordinates pausing the blocking stdin event reader while an interactive
/// external editor (`$VISUAL`/`$EDITOR`) owns the terminal.
struct InputGate {
    state: std::sync::Mutex<(bool, bool)>,
    changed: std::sync::Condvar,
}

impl InputGate {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: std::sync::Mutex::new((false, false)),
            changed: std::sync::Condvar::new(),
        })
    }

    fn pause(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = true;
        self.changed.notify_all();
        while !guard.1 {
            guard = self.changed.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn resume(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = false;
        self.changed.notify_all();
    }

    fn wait_if_paused(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.0 {
            return;
        }
        guard.1 = true;
        self.changed.notify_all();
        while guard.0 {
            guard = self.changed.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.1 = false;
        self.changed.notify_all();
    }
}

async fn event_loop(
    area: &mut LiveArea,
    app: &mut App,
    mut worker: Handle,
    terminal_modes: &mut TerminalModes,
) -> Result<()> {
    let mut herdr = herdr::Herdr::new();
    let (term_tx, mut term_rx) = mpsc::unbounded_channel();
    let input_gate = InputGate::new();
    let reader_gate = input_gate.clone();
    std::thread::spawn(move || {
        loop {
            reader_gate.wait_if_paused();
            match crossterm::event::poll(Duration::from_millis(40)) {
                Ok(true) => match crossterm::event::read() {
                    Ok(event) => {
                        if term_tx.send(event).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut out = std::io::stdout().lock();
    herdr.sync(app, &mut out);
    let attention = Attention::from_env();
    let mut was_busy = false;
    let mut turn_started = Instant::now();
    attention.title(&mut out, "ready", subject(app).as_deref());
    // Coalesce redraws: bursts of stream deltas mark the UI dirty, and frames
    // go out at most once per interval instead of once per event batch.
    const FRAME_INTERVAL: Duration = Duration::from_millis(16);
    let mut dirty = true;
    let mut last_frame = Instant::now() - FRAME_INTERVAL;
    let (mut width, mut rows) = terminal_size();

    loop {
        if std::mem::take(&mut app.open_external_editor) {
            let _ = area.frame(&mut out, &[], &[Line::default()], (0, 0), width);
            let _ = area.finish(&mut out);
            drop(out);
            input_gate.pause();
            terminal_modes.leave();
            let edited = edit_in_external_editor(app.editor.text());
            let _ = terminal_modes.enable();
            while term_rx.try_recv().is_ok() {}
            input_gate.resume();
            out = std::io::stdout().lock();
            (width, rows) = terminal_size();
            area.reset();
            match edited {
                Ok(Some(text)) => app.editor.replace(&text),
                Ok(None) => {}
                Err(error) => app.cells.push(app::Cell::Error(error)),
            }
            dirty = true;
        }
        if std::mem::take(&mut app.clear_screen) {
            // An overlay drawn over a screen that no longer exists is the one
            // thing a clear must not leave behind.
            app.panel = None;
            app.confirmation = None;
            // A cell that is done but has not reached the scrollback yet would
            // otherwise print straight back onto the screen just cleared. Only
            // finished ones are dropped: a reply still being written keeps every
            // line it has, because those are what the live area is showing.
            while app.flushed < app.cells.len() && app.cells[app.flushed].finalized() {
                app.flushed += 1;
            }
            // Scrolled away rather than erased. `\x1b[3J` drops the scrollback,
            // and someone running an unbounded history wants to scroll back
            // through it — deleting what they kept on purpose is not ours to do.
            // A screenful of newlines pushes the conversation up into that
            // history and leaves a blank screen, which is the part we own.
            let _ = write!(out, "\x1b[r\x1b[0m{}\x1b[H", "\n".repeat(rows));
            let _ = out.flush();
            // Both the drawn rows and the cursor are gone, and the sequence
            // above homed it — so the live area must forget where it parked.
            area.reset();
            app.cells.append(&mut app.after_clear);
            dirty = true;
        }
        if dirty && last_frame.elapsed() >= FRAME_INTERVAL {
            let statics = take_finalized(app, false, width);
            let (live, cursor) = ui::live_view(app, width, rows.saturating_sub(1).max(1));
            area.frame(&mut out, &statics, &live, cursor, width)?;
            dirty = false;
            last_frame = Instant::now();
        }
        let confirmation_deadline = app.confirmation.map(|(_, deadline)| deadline);
        tokio::select! {
            event = term_rx.recv() => {
                let Some(event) = event else { break };
                for event in std::iter::once(event).chain(std::iter::from_fn(|| term_rx.try_recv().ok())) {
                    if let Event::Resize(new_width, new_rows) = event {
                        (width, rows) = (new_width.max(1) as usize, new_rows.max(1) as usize);
                        area.invalidate();
                    } else {
                        handle_terminal_event(app, &worker, event);
                        herdr.sync(app, &mut out);
                    }
                }
                dirty = true;
            }
            message = worker.out.recv() => {
                let Some(message) = message else { break };
                dispatch(app, &worker, message);
                while let Ok(message) = worker.out.try_recv() {
                    dispatch(app, &worker, message);
                }
                herdr.sync(app, &mut out);
                if app.busy != was_busy {
                    was_busy = app.busy;
                    if app.busy {
                        turn_started = Instant::now();
                        attention.title(&mut out, THINKING, subject(app).as_deref());
                    } else {
                        attention.title(&mut out, "ready", subject(app).as_deref());
                        attention.ring(&mut out, turn_started.elapsed());
                    }
                }
                dirty = true;
            }
            _ = tick.tick(), if app.busy || app.has_running_tasks() => {
                app.spinner = app.spinner.wrapping_add(1);
                if app.busy && app.spinner.is_multiple_of(2) {
                    app.refresh_live_tails();
                }
                dirty = true;
            }
            _ = async {
                if let Some(deadline) = confirmation_deadline {
                    tokio::time::sleep_until(deadline.into()).await;
                }
            }, if confirmation_deadline.is_some() => {
                app.confirmation = None;
                dirty = true;
            }
            // Dirty but throttled: wake exactly when the frame window opens.
            _ = tokio::time::sleep(FRAME_INTERVAL.saturating_sub(last_frame.elapsed())), if dirty => {}
        }
        if app.should_quit {
            break;
        }
    }
    Ok(())
}

const THINKING: &str = "thinking…";

/// What the session is about: the first thing asked of it, on one line.
fn subject(app: &App) -> Option<String> {
    app.cells
        .iter()
        .find_map(|cell| match cell {
            app::Cell::User(text) => {
                Some(elmee_core::text::clip(text.replace(char::is_control, " ").trim(), 60))
            }
            _ => None,
        })
        .filter(|subject| !subject.is_empty())
}

/// What the terminal is told beyond the frame: its title, and a bell when a
/// long turn ends, for the person who went to do something else meanwhile.
/// Both are what a terminal does with them — a tab title, a dock bounce, a
/// desktop notification — and nothing where it does nothing.
struct Attention {
    title: bool,
    /// A turn shorter than this ends without a sound; `None` never rings.
    ring_after: Option<Duration>,
}

impl Attention {
    fn from_env() -> Self {
        let off =
            |name: &str| std::env::var(name).is_ok_and(|value| matches!(value.trim(), "0" | "false" | "off"));
        let seconds = std::env::var("ELMEE_TUI_NOTIFY_SECS")
            .ok()
            .and_then(|value| value.trim().parse::<f64>().ok())
            .unwrap_or(15.0);
        Self {
            title: !off("ELMEE_TUI_TITLE"),
            ring_after: (seconds > 0.0).then(|| Duration::from_secs_f64(seconds)),
        }
    }

    /// A session that has been asked something is named by it, as the session
    /// picker names it, behind a mark for what the agent is doing: whatever
    /// lists terminals by their titles (a tab bar, a multiplexer's sidebar)
    /// tells two sessions apart by that and not by "elmee — ready" twice.
    fn title(&self, out: &mut impl Write, state: &str, subject: Option<&str>) {
        if self.title {
            let _ = match subject {
                Some(subject) => {
                    write!(out, "\x1b]2;{} {subject}\x07", if state == THINKING { "✻" } else { "●" })
                }
                None => write!(out, "\x1b]2;elmee — {state}\x07"),
            };
        }
    }

    /// The bell, and the two notification sequences terminals answer to:
    /// OSC 9 (iTerm2, ConEmu, Ghostty) and OSC 777 (WezTerm, foot, rxvt).
    fn ring(&self, out: &mut impl Write, took: Duration) {
        if self.ring_after.is_some_and(|after| took >= after) {
            let _ = write!(
                out,
                "\x07\x1b]9;elmee: finished after {}\x07\x1b]777;notify;elmee;finished after {}\x07",
                elmee_core::text::how_long_for(took.as_secs()),
                elmee_core::text::how_long_for(took.as_secs())
            );
            let _ = out.flush();
        }
    }
}

/// Open the current draft in `$VISUAL`, `$EDITOR`, or `vi` using a private temp
/// file so multi-line prompts can be composed in the user's own editor.
fn edit_in_external_editor(initial: &str) -> std::result::Result<Option<String>, String> {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|value| !value.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_owned());
    let path = std::env::temp_dir().join(format!("{}.md", elmee_core::unique("elmee-draft")));
    elmee_plugin_atomic::write(
        &path,
        initial.as_bytes(),
        elmee_plugin_atomic::Options { mode: Some(0o600), ..Default::default() },
    )
    .map_err(|error| format!("cannot create draft file: {error}"))?;

    let status = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("{editor} \"$1\""), "elmee-editor", &path.to_string_lossy()])
        .status();
    let result = match status {
        Ok(status) if status.success() => std::fs::read_to_string(&path)
            .map(|text| Some(text.trim_end_matches('\n').to_owned()))
            .map_err(|error| format!("cannot read edited draft: {error}")),
        Ok(status) => Err(format!("editor `{editor}` exited with {status}")),
        Err(error) => Err(format!("cannot launch editor `{editor}`: {error}")),
    };
    let _ = std::fs::remove_file(&path);
    result
}

/// Read a PNG image from the platform clipboard and store it content-addressed
/// under `<cwd>/.elmee/media/` so `WorkspacePlugin::attachments` attaches it to
/// the prompt automatically.
fn paste_clipboard_image(cwd: &std::path::Path) -> std::result::Result<Option<String>, String> {
    let Some(bytes) = read_clipboard_png()? else {
        return Ok(None);
    };
    save_pasted_png(cwd, &bytes).map(Some)
}

const MAX_CLIPBOARD_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn save_pasted_png(cwd: &std::path::Path, bytes: &[u8]) -> std::result::Result<String, String> {
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Err("clipboard image is not a valid PNG".to_owned());
    }
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(format!(
            "clipboard image is {:.1} MiB; maximum is 5 MiB",
            bytes.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let relative = format!(".elmee/media/{:016x}.png", elmee_core::stable_hash(bytes.iter().copied()));
    let path = cwd.join(&relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    elmee_plugin_atomic::write(&path, bytes, elmee_plugin_atomic::Options::default())
        .map_err(|error| format!("cannot save clipboard image: {error}"))?;
    Ok(relative)
}

fn read_clipboard_png() -> std::result::Result<Option<Vec<u8>>, String> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(output) =
            std::process::Command::new("pngpaste").arg("-").stdin(std::process::Stdio::null()).output()
            && output.status.success()
            && output.stdout.starts_with(PNG_SIGNATURE)
        {
            return Ok(Some(output.stdout));
        }
        let temp = std::env::temp_dir().join(format!("{}.png", elmee_core::unique("elmee-clip")));
        let script = "on run argv\n\
            set p to POSIX file (item 1 of argv)\n\
            set d to the clipboard as «class PNGf»\n\
            set f to open for access p with write permission\n\
            set eof of f to 0\n\
            write d to f\n\
            close access f\n\
        end run";
        let status = std::process::Command::new("osascript")
            .args(["-e", script, &temp.to_string_lossy()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let bytes = match status {
            Ok(status) if status.success() => std::fs::read(&temp).ok(),
            Ok(_) => None,
            Err(error) => {
                let _ = std::fs::remove_file(&temp);
                return Err(format!("cannot read clipboard image: {error}"));
            }
        };
        let _ = std::fs::remove_file(&temp);
        Ok(bytes.filter(|data| !data.is_empty()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut any_tool = false;
        for tool in [
            &["wl-paste", "--no-newline", "--type", "image/png"][..],
            &["xclip", "-selection", "clipboard", "-t", "image/png", "-o"],
        ] {
            match std::process::Command::new(tool[0])
                .args(&tool[1..])
                .stdin(std::process::Stdio::null())
                .output()
            {
                Ok(output) if output.status.success() && !output.stdout.is_empty() => {
                    return Ok(Some(output.stdout));
                }
                Ok(_) => any_tool = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("cannot run {}: {error}", tool[0])),
            }
        }
        if !any_tool {
            return Err("no clipboard image tool found (wl-paste or xclip)".to_owned());
        }
        Ok(None)
    }
}

/// Pipe text into the platform clipboard tool (pbcopy / xclip / wl-copy).
fn copy_to_clipboard(text: &str, what: &str) -> std::result::Result<String, String> {
    let mut started = false;
    let mut failures = Vec::new();
    for tool in [&["pbcopy"][..], &["xclip", "-selection", "clipboard"], &["wl-copy"]] {
        let spawned = std::process::Command::new(tool[0])
            .args(&tool[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                failures.push(format!("{} could not start: {error}", tool[0]));
                continue;
            }
        };
        started = true;
        let Some(mut stdin) = child.stdin.take() else {
            failures.push(format!("{} did not accept clipboard input", tool[0]));
            let _ = child.kill();
            let _ = child.wait();
            continue;
        };
        if let Err(error) = Write::write_all(&mut stdin, text.as_bytes()) {
            failures.push(format!("could not send clipboard data to {}: {error}", tool[0]));
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            continue;
        }
        drop(stdin);
        match child.wait() {
            Ok(status) if status.success() => {
                return Ok(format!("copied {what} to the clipboard"));
            }
            Ok(status) => failures.push(format!("{} exited with {status}", tool[0])),
            Err(error) => failures.push(format!("could not wait for {}: {error}", tool[0])),
        }
    }
    Err(clipboard_failure_message(started, &failures))
}

fn clipboard_failure_message(started: bool, failures: &[String]) -> String {
    if !started && failures.is_empty() {
        return "no clipboard tool found (pbcopy/xclip/wl-copy)".to_owned();
    }
    let detail = failures.join("; ");
    if started {
        format!("could not copy to clipboard: {detail}")
    } else {
        format!("could not start a clipboard tool: {detail}")
    }
}

fn dispatch(app: &mut App, worker: &Handle, out: Out) {
    // An expanded command prompt is sent the way a typed one would have been
    // at the moment it is ready: to the worker when idle, as steering when a
    // turn is already running.
    if let Out::Expanded(prompt) = out {
        if app.busy {
            app.cells.push(app::Cell::Info("steering — the agent sees this at its next step".to_owned()));
            worker.steer.steer(&prompt);
        } else {
            let _ = worker.cmd.send(Cmd::Prompt(prompt));
        }
        return;
    }
    if let Some(queued) = app.apply(out) {
        let _ = worker.cmd.send(Cmd::Prompt(queued));
    }
}

fn handle_terminal_event(app: &mut App, worker: &Handle, event: Event) {
    let text_before = app.editor.text().to_owned();
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let control = key.modifiers.contains(KeyModifiers::CONTROL);
            let mode = keymap::mode(app);
            let intent = keymap::resolve(mode, key);
            let confirmation = match intent {
                keymap::Intent::StopTurn => Some(Confirm::StopTurn),
                keymap::Intent::Quit => Some(Confirm::Quit),
                _ => None,
            };
            if app.confirmation.map(|(action, _)| action) != confirmation {
                app.confirmation = None;
            }
            // Holding a key is not a second press on terminals that report repeats.
            // Ignore repeats of dismiss keys in modals too, so they cannot fall through.
            if key.kind != KeyEventKind::Repeat
                || !(key.code == KeyCode::Esc || control && key.code == KeyCode::Char('c'))
            {
                act::carry_out(app, worker, mode, intent, key, control);
            }
        }
        Event::Paste(text) => paste(app, &text),
        _ => {}
    }

    if app.editor.text() != text_before {
        app.menu_index = 0; // editing restarts the selection
        if app.editor.text().contains('@') && app.wants_files() {
            // One listing per session, started on the first mention and
            // bounded in time so an ignored-free mega-directory never leaves
            // a runaway `rg` behind.
            let (report, cwd) = (worker.report.clone(), app.cwd.clone());
            tokio::task::spawn_local(async move {
                let outcome = match tokio::process::Command::new("rg")
                    .args(["--files", "--color", "never"])
                    .current_dir(&cwd)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                {
                    Ok(child) => match tokio::time::timeout(
                        Duration::from_secs(3),
                        child.wait_with_output(),
                    )
                    .await
                    {
                        Ok(listing) => files_outcome(listing),
                        Err(_) => Out::Info(
                            "file completion skipped: directory listing timed out after 3s — type paths directly"
                                .into(),
                        ),
                    },
                    Err(error) => files_outcome(Err(error)),
                };
                let _ = report.send(outcome);
            });
        }
    }
}

fn paste(app: &mut App, text: &str) {
    app.confirmation = None;
    match keymap::mode(app) {
        keymap::Mode::Dialog { typing: true } => {
            if let Some(dialog) = &mut app.dialog {
                dialog.editor.insert_str(text);
            }
        }
        keymap::Mode::Picker => {
            if let Some(picker) = &mut app.picker {
                picker.filter.push_str(text);
                picker.index = 0;
            }
        }
        keymap::Mode::Editing { searching: true, .. } => app.editor.paste_search(text),
        keymap::Mode::Editing { .. } => app.editor.insert_str(text),
        keymap::Mode::Panel { searching: true } => {
            if let Some(panel) = &mut app.panel {
                panel.query.push_str(text);
            }
        }
        keymap::Mode::Panel { searching: false } | keymap::Mode::Dialog { typing: false } => {}
    }
}
fn files_outcome(listing: std::io::Result<std::process::Output>) -> Out {
    let listing = match listing {
        Ok(listing) => listing,
        Err(error) => return Out::Error(format!("file completion failed: could not run rg: {error}")),
    };
    if !listing.status.success() && listing.status.code() != Some(1) {
        let detail = String::from_utf8_lossy(&listing.stderr);
        let detail = detail.trim();
        let reason = if detail.is_empty() {
            format!("rg exited with {}", listing.status)
        } else {
            format!("rg exited with {}: {detail}", listing.status)
        };
        return Out::Error(format!("file completion failed: {reason}"));
    }
    let text = String::from_utf8_lossy(&listing.stdout);
    Out::Files(text.lines().take(20_000).map(str::to_owned).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(state: &str, subject: Option<&str>) -> String {
        let mut out = Vec::new();
        Attention { title: true, ring_after: None }.title(&mut out, state, subject);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_session_with_a_subject_is_titled_by_it_behind_a_mark_for_its_state() {
        assert_eq!(title("ready", Some("fix the tokenizer")), "\x1b]2;● fix the tokenizer\x07");
        assert_eq!(title(THINKING, Some("fix the tokenizer")), "\x1b]2;✻ fix the tokenizer\x07");
    }

    #[test]
    fn a_session_nobody_has_asked_anything_is_titled_by_its_state() {
        assert_eq!(title("ready", None), "\x1b]2;elmee — ready\x07");
    }

    #[test]
    fn the_subject_is_the_first_prompt_on_one_line() {
        let mut app = App::new("m".into(), "s".into(), Vec::new(), std::path::PathBuf::from("."), false);
        assert_eq!(subject(&app), None);
        app.cells.push(app::Cell::User("fix the\ntokenizer".into()));
        app.cells.push(app::Cell::User("and the parser".into()));
        assert_eq!(subject(&app).as_deref(), Some("fix the tokenizer"));
    }

    #[test]
    fn paste_goes_to_the_focused_field_and_cancels_confirmation() {
        use app::{Panel, Picker, PickerKind};
        use elmee_core::interaction::{OptionItem, Question};

        let mut app = App::new("m".into(), "s".into(), Vec::new(), std::env::temp_dir(), false);
        app.editor.replace("draft");
        assert!(!app.confirm(Confirm::Quit));
        paste(&mut app, " text");
        assert_eq!(app.editor.text(), "draft text");
        assert!(app.confirmation.is_none());

        app.editor.search_step();
        paste(&mut app, "needle");
        assert_eq!(app.editor.search_state().unwrap().0, "needle");
        app.editor.search_cancel();

        app.panel = Some(Panel::new("help", "instructions"));
        paste(&mut app, "ignored");
        app.panel = None;

        app.picker = Some(Picker::new("models", Vec::new(), PickerKind::Model, None));
        paste(&mut app, "model name");
        assert_eq!(app.picker.take().unwrap().filter, "model name");

        app.apply(Out::Interaction {
            origin: None,
            request: elmee_core::InteractionRequest::Questions {
                id: "question".into(),
                questions: vec![Question {
                    header: "One thing".into(),
                    question: "Which?".into(),
                    options: vec![OptionItem { label: "This".into(), description: String::new() }],
                    multi_select: false,
                }],
            },
        });
        paste(&mut app, "ignored");
        assert!(app.dialog.as_ref().unwrap().editor.is_empty());
        app.dialog.as_mut().unwrap().typing = true;
        paste(&mut app, "my answer");
        assert_eq!(app.dialog.as_ref().unwrap().editor.text(), "my answer");
        assert_eq!(app.editor.text(), "draft text");
    }

    #[test]
    fn clipboard_errors_say_whether_no_tool_exists_or_copying_failed() {
        assert_eq!(clipboard_failure_message(false, &[]), "no clipboard tool found (pbcopy/xclip/wl-copy)");
        assert_eq!(
            clipboard_failure_message(true, &["pbcopy exited with exit code: 1".into()]),
            "could not copy to clipboard: pbcopy exited with exit code: 1"
        );
    }

    #[test]
    fn pasted_png_is_validated_content_addressed_and_inserted_into_editor() {
        let root = std::env::temp_dir().join(elmee_core::unique("elmee-tui-clip"));
        std::fs::create_dir_all(&root).unwrap();

        assert!(save_pasted_png(&root, b"not a png").is_err());
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(b"payload");
        let rel = save_pasted_png(&root, &png).unwrap();
        assert!(rel.starts_with(".elmee/media/") && rel.ends_with(".png"), "{rel}");
        assert_eq!(std::fs::read(root.join(&rel)).unwrap(), png);

        let mut app = App::new("m".into(), "s".into(), Vec::new(), root.clone(), false);
        app.editor.insert_str("inspect");
        app.apply(Out::PastedImage(rel.clone()));
        assert_eq!(app.editor.text(), format!("inspect @{rel} "));
        assert!(app.known_file(&rel));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn file_completion_errors_are_reported_but_no_matches_are_not_errors() {
        let failed = std::process::Command::new("/bin/sh")
            .args(["-c", "printf 'permission denied' >&2; exit 2"])
            .output()
            .unwrap();
        assert!(
            matches!(files_outcome(Ok(failed)), Out::Error(error) if error.contains("permission denied"))
        );

        let empty = std::process::Command::new("/bin/sh").args(["-c", "exit 1"]).output().unwrap();
        assert!(matches!(files_outcome(Ok(empty)), Out::Files(files) if files.is_empty()));
    }
}
