//! Commands that outlive the turn that started them.
//!
//! A build, a test suite, a training job: work measured in hours rather than
//! in the two minutes a tool call is allowed. Until now such a command was
//! simply killed when it ran long, which is the worst of the options — the
//! work is lost *and* nothing says so.
//!
//! The alternative usually reached for is `nohup … &`, and it is worse than it
//! looks: the process has no name to refer to, no place its output collects,
//! and no state anyone can read, so the agent forgets it exists until it
//! happens to knock. The three things a long process needs are exactly those,
//! and the two shipping implementations of this both provide them — one as a
//! manager of interactive terminals, the other as background tasks with an id
//! and a log file.
//!
//! Here they cost almost nothing, because each is something the project
//! already has. The name is a file under the project's state directory; the
//! output is an ordinary file, so `tail` is all that is needed to follow it and
//! `kill` on its process group all that is needed to end it; and the state is
//! *derived* — a run is finished exactly when its exit file exists — which is
//! the same trick presence and the board already use.
//!
//! Every command starts this way, whether or not it is expected to be slow.
//! That is what makes running out of time a demotion rather than a death: the
//! log is already collecting and the run is already registered, so waiting no
//! longer is all "moving it to the background" has to mean.

use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use elmee_core::BackgroundEvent;

use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::{mpsc, oneshot},
};

use crate::{Error, Result};

/// Two commands started in the same second from the same process would
/// otherwise share an id, and the second would overwrite the first's log.
static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A run may live for days. Its log is useful, but not entitled to the disk.
const MAX_RUN_LOG: u64 = 2 * 1024 * 1024;
/// Below the bound on any tool result, with room for the markers, so the cut
/// a long output gets is this one — the one that names the log.
pub const MAX_RUN_OUTPUT: u64 = 48 * 1024;
/// Logs kept after their run because what was handed over had to be cut.
/// Enough to go back to the last few; beyond that the disk is not theirs.
const KEPT_LOGS: usize = 8;
const MAX_ACTIVE_RUNS: usize = 16;
const LOG_TRUNCATED: &[u8] = b"[older run output truncated]\n";
#[derive(Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub command: String,
    pub started: u64,
    #[serde(default)]
    pub pid: Option<u32>,
}

/// Runtime context a command inherits when started from a tool set.
#[derive(Clone, Default)]
pub struct RunContext {
    pub agent_name: Option<String>,
    pub wake_on: Option<String>,
    pub events: Option<mpsc::UnboundedSender<BackgroundEvent>>,
}

pub struct StartedRun {
    pub run: Run,
    finished: oneshot::Receiver<std::result::Result<i32, String>>,
    matched: Option<oneshot::Receiver<String>>,
    backgrounded: Arc<AtomicBool>,
}

/// Outcome of foreground-waiting on a started run.
pub enum WaitOutcome {
    Done(Result<i32>),
    Matched(String),
    TimedOut,
}

impl StartedRun {
    pub async fn wait(&mut self) -> Result<i32> {
        (&mut self.finished)
            .await
            .map_err(|_| Error::Tool("run supervisor stopped before the command finished".into()))?
            .map_err(Error::Tool)
    }

    /// Wait up to `limit` for either command completion or a live `wake_on` match.
    pub async fn wait_for(&mut self, limit: Duration) -> WaitOutcome {
        let finished = &mut self.finished;
        let matched = &mut self.matched;
        let has_match = matched.is_some();
        tokio::select! {
            done = finished => WaitOutcome::Done(
                done.map_err(|_| Error::Tool("run supervisor stopped before the command finished".into()))
                    .and_then(|res| res.map_err(Error::Tool))
            ),
            Ok(line) = async {
                match matched.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            }, if has_match => WaitOutcome::Matched(line),
            () = tokio::time::sleep(limit) => WaitOutcome::TimedOut,
        }
    }

    /// Hand this run over to background monitoring. Returns a line if `wake_on`
    /// matched in the narrow window right before switching to background mode.
    pub fn mark_backgrounded(&mut self) -> Option<String> {
        self.backgrounded.store(true, Ordering::Release);
        self.matched.as_mut().and_then(|rx| rx.try_recv().ok())
    }
}

pub fn directory(cwd: &Path) -> PathBuf {
    elmee_plugin_paths::project_state_directory(cwd).join("runs")
}

/// Where a run's output collects, for the agent to follow with `tail`.
pub fn log_path(cwd: &Path, id: &str) -> PathBuf {
    log_path_in(&directory(cwd), id)
}

fn log_path_in(base: &Path, id: &str) -> PathBuf {
    base.join(format!("{id}.log"))
}

fn exit_path_in(base: &Path, id: &str) -> PathBuf {
    base.join(format!("{id}.exit"))
}

fn record_path_in(base: &Path, id: &str) -> PathBuf {
    base.join(format!("{id}.json"))
}

/// The exit status, once there is one. `None` means still running.
pub fn outcome(cwd: &Path, id: &str) -> Option<i32> {
    outcome_in(&directory(cwd), id)
}

fn outcome_in(base: &Path, id: &str) -> Option<i32> {
    fs::read_to_string(exit_path_in(base, id)).ok().and_then(|code| code.trim().parse().ok())
}

pub fn list(cwd: &Path) -> Vec<Run> {
    let abandoned = abandoned();
    list_in(&directory(cwd)).into_iter().filter(|run| !abandoned.contains(&run.id)).collect()
}

/// Last `max_lines` non-empty lines from the newest active run matching `command`,
/// read directly from its growing `.log` file so interactive frontends can show
/// live progress without altering the core tool contract.
pub fn active_tail(cwd: &Path, command: &str, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let Some(run) = list(cwd).into_iter().rev().find(|run| run.command == command) else {
        return Vec::new();
    };
    let Ok(mut file) = fs::File::open(log_path(cwd, &run.id)) else {
        return Vec::new();
    };
    let len = file.metadata().map_or(0, |meta| meta.len());
    let start = len.saturating_sub(4096);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let slice =
        if start > 0 { text.split_once('\n').map_or(text.as_ref(), |(_, rest)| rest) } else { text.as_ref() };
    let mut tail: Vec<String> = slice
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(max_lines)
        .map(str::to_owned)
        .collect();
    tail.reverse();
    tail
}

/// Runs ended because whoever was waiting on them stopped waiting. They are
/// nobody's any more: not listed, and not reported when they exit.
static ABANDONED: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);

fn abandoned() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    ABANDONED.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// End a run that a stopped turn was waiting on, and say nothing about it.
///
/// Stopping an agent has to stop what it was doing. A command left running
/// would finish on its own later, be reported like any other, and wake the
/// agent that a person had just told to stop.
pub fn abandon(cwd: &Path, id: &str) {
    let _ = stop(cwd, id, false);
    abandoned().insert(id.to_owned());
    let (cwd, id) = (cwd.to_owned(), id.to_owned());
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::spawn(async move {
            for _ in 0..40 {
                if outcome(&cwd, &id).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // Asked first, and told if it would not listen.
            if outcome(&cwd, &id).is_none() {
                let _ = stop(&cwd, &id, true);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            forget(&cwd, &id);
            abandoned().remove(&id);
        });
    } else {
        std::thread::spawn(move || {
            for _ in 0..40 {
                if outcome(&cwd, &id).is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if outcome(&cwd, &id).is_none() {
                let _ = stop(&cwd, &id, true);
                std::thread::sleep(Duration::from_millis(200));
            }
            forget(&cwd, &id);
            abandoned().remove(&id);
        });
    }
}

/// End every one of `ids` still running: asked now, made to after a grace
/// period. It runs from destructors, so the second step is off the runtime.
pub fn end(cwd: &Path, ids: &[String]) {
    let live: Vec<String> = ids.iter().filter(|id| outcome(cwd, id).is_none()).cloned().collect();
    for id in &live {
        let _ = stop(cwd, id, false);
    }
    let cwd = cwd.to_owned();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        for id in live.iter().filter(|id| outcome(&cwd, id).is_none()) {
            let _ = stop(&cwd, id, true);
        }
    });
}

/// Completed runs in `cwd` whose exit sentinel exists: checks `.exit` files
/// first so periodic host polling parses zero JSON records while runs are idle
/// or still executing.
pub fn finished(cwd: &Path) -> Vec<(Run, i32)> {
    finished_in(&directory(cwd))
}

fn finished_in(base: &Path) -> Vec<(Run, i32)> {
    let Ok(entries) = fs::read_dir(base) else { return Vec::new() };
    let mut done = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == "exit") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else { continue };
        let Some(code) = outcome_in(base, id) else { continue };
        let Ok(data) = fs::read(record_path_in(base, id)) else { continue };
        let Ok(run) = serde_json::from_slice::<Run>(&data) else { continue };
        done.push((run, code));
    }
    done.sort_by_key(|(run, _)| run.started);
    done
}

fn list_in(base: &Path) -> Vec<Run> {
    let Ok(entries) = fs::read_dir(base) else { return Vec::new() };
    let mut runs: Vec<Run> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "json"))
        .filter_map(|entry| fs::read(entry.path()).ok())
        .filter_map(|data| serde_json::from_slice(&data).ok())
        .collect();
    runs.sort_by_key(|run| run.started);
    runs
}

/// Start `command` detached, collecting its output into the run's log.
///
/// The child gets its own process group. Without that it would sit in the
/// terminal's foreground group and Ctrl+C — which a person presses to stop the
/// *agent* — would also kill a training job started hours earlier.
pub async fn start(cwd: &Path, command: &str) -> Result<StartedRun> {
    start_with(cwd, command, RunContext::default()).await
}

/// Start `command` detached with optional agent identity and live `wake_on` watch.
pub async fn start_with(cwd: &Path, command: &str, ctx: RunContext) -> Result<StartedRun> {
    start_in(cwd, &directory(cwd), command, true, ctx).await
}

async fn start_in(
    cwd: &Path,
    base: &Path,
    command: &str,
    grouped: bool,
    ctx: RunContext,
) -> Result<StartedRun> {
    let slot = claim_slot_in(base)?;
    let started =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    fs::create_dir_all(base)?;
    let id = format!(
        "{started}-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let log = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(log_path_in(base, &id))?;
    let mut process = Command::new(elmee_plugin_process::shell());
    elmee_plugin_process::env::apply(process.as_std_mut());
    process
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env("ELMEE_RUN_ID", &id)
        .env("ELMEE_CWD", cwd)
        // Nothing, so a command that stops to ask something sees end-of-input
        // at once instead of waiting for an answer nobody can send.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(agent) = &ctx.agent_name {
        process.env("ELMEE_AGENT", agent);
    }
    if grouped {
        process.process_group(0);
    }
    let mut child = process.spawn().map_err(|error| Error::Tool(format!("cannot start command: {error}")))?;
    let stdout = child.stdout.take().ok_or_else(|| Error::Tool("run has no stdout".into()))?;
    let stderr = child.stderr.take().ok_or_else(|| Error::Tool("run has no stderr".into()))?;
    let run = Run { id: id.clone(), command: command.to_owned(), started, pid: child.id() };
    let record = record_path_in(base, &id);
    fs::write(&record, serde_json::to_vec(&run).unwrap_or_default())?;
    let exit = exit_path_in(base, &id);
    let (finished_tx, finished) = oneshot::channel();
    let backgrounded = Arc::new(AtomicBool::new(false));
    let (watcher, matched) = match ctx.wake_on.as_deref().map(parse_patterns).filter(|p| !p.is_empty()) {
        Some(patterns) => {
            let (tx, rx) = oneshot::channel();
            (
                Some(Watcher {
                    run_id: id.clone(),
                    command: command.to_owned(),
                    pattern_spec: ctx.wake_on.unwrap_or_default(),
                    patterns,
                    backgrounded: backgrounded.clone(),
                    early: Some(tx),
                    events: ctx.events,
                    carry: String::new(),
                    fired: false,
                }),
                Some(rx),
            )
        }
        None => (None, None),
    };
    tokio::spawn(async move {
        let _slot = slot;
        let (tx, rx) = mpsc::channel(16);
        let stdout = drain(stdout, tx.clone());
        let stderr = drain(stderr, tx);
        let spool = spool(log, rx, watcher);
        let (status, stdout, stderr, spool) = tokio::join!(child.wait(), stdout, stderr, spool);
        let result = status.map_err(|error| format!("cannot wait for command: {error}")).and_then(|status| {
            let code = status.code().unwrap_or(128);
            // Completion is durable even if collecting its diagnostics failed;
            // otherwise one bad log write leaves a finished run "running" forever.
            let recorded = record_exit(&exit, code);
            (|| {
                stdout.map_err(|error| format!("cannot read command stdout: {error}"))?;
                stderr.map_err(|error| format!("cannot read command stderr: {error}"))?;
                spool.map_err(|error| format!("cannot write command log: {error}"))?;
                recorded.map_err(|error| format!("cannot record command exit: {error}"))?;
                Ok(code)
            })()
        });
        let _ = finished_tx.send(result);
    });
    Ok(StartedRun { run, finished, matched, backgrounded })
}

/// What a run still going has written so far, bounded the way its final
/// output will be.
pub fn peek(cwd: &Path, id: &str, limit: u64) -> String {
    read_span(&log_path(cwd, id), limit).map_or_else(|_| String::new(), |(text, _)| text)
}

/// A single minified JSON/JS/base64 line can otherwise wipe out neighboring
/// matches under the output ceiling; window individual giant lines first.
const MAX_LINE_BYTES: usize = 2_000;
const LINE_WINDOW_BYTES: usize = 600;

fn window_long_lines(text: String) -> String {
    if !text.lines().any(|line| line.len() > MAX_LINE_BYTES) {
        return text;
    }
    let trailing_newline = text.ends_with('\n');
    let mut out = text
        .lines()
        .map(|line| {
            if line.len() > MAX_LINE_BYTES {
                elmee_core::text::middle(line, LINE_WINDOW_BYTES)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if trailing_newline {
        out.push('\n');
    }
    out
}

/// The log in about `limit` bytes, and whether it was cut. Over the limit it
/// keeps both ends: a command says what it is doing first and how it went last
/// — a page its address, a build its failure — so neither end alone is the
/// useful one. The log is named last, where a later cut that keeps the ends
/// still keeps it, so the rest can be searched there.
fn read_span(path: &Path, limit: u64) -> std::io::Result<(String, bool)> {
    let mut file = fs::File::open(path)?;
    let length = file.metadata()?.len();
    let mut read = |start: u64, bytes: u64| -> std::io::Result<String> {
        file.seek(SeekFrom::Start(start))?;
        let mut buffer = Vec::new();
        (&mut file).take(bytes).read_to_end(&mut buffer)?;
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    };
    if length <= limit {
        return Ok((window_long_lines(read(0, limit)?), false));
    }
    let half = limit / 2;
    let text = format!(
        "{}\n[… {} bytes left out here …]\n{}\n[the run's log, to search or read for the rest: {}]",
        window_long_lines(read(0, half)?),
        length - 2 * half,
        window_long_lines(read(length - half, half)?),
        path.display()
    );
    Ok((text, true))
}

fn claim_slot_in(base: &Path) -> Result<fs::File> {
    let slots = base.join("slots");
    fs::create_dir_all(&slots)?;
    for number in 0..MAX_ACTIVE_RUNS {
        let slot = fs::OpenOptions::new().create(true).append(true).open(slots.join(number.to_string()))?;
        match slot.try_lock() {
            Ok(()) => return Ok(slot),
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let active: Vec<String> = list_in(base)
        .into_iter()
        .filter(|run| !base.join(format!("{}.status", run.id)).exists())
        .take(MAX_ACTIVE_RUNS)
        .map(|run| format!("{} ({})", run.id, elmee_core::text::clip(&run.command, 60)))
        .collect();
    let detail = if active.is_empty() { String::new() } else { format!(": {}", active.join(", ")) };
    Err(Error::Tool(format!(
        "this project already has {MAX_ACTIVE_RUNS} active runs; stop one before starting another{detail}"
    )))
}

/// Stop the whole process group recorded for a live run.
fn stop(cwd: &Path, id: &str, force: bool) -> Result<()> {
    let run = list_in(&directory(cwd))
        .into_iter()
        .find(|run| run.id == id)
        .ok_or_else(|| Error::Tool(format!("unknown run {id}")))?;
    if outcome(cwd, id).is_some() {
        return Err(Error::Tool(format!("run {id} has already finished")));
    }
    let raw =
        run.pid.ok_or_else(|| Error::Tool(format!("run {id} predates process control and has no pid")))?;
    #[cfg(unix)]
    {
        let pid = rustix::process::Pid::from_raw(raw as i32)
            .ok_or_else(|| Error::Tool(format!("run {id} has an invalid pid")))?;
        let signal = if force { rustix::process::Signal::KILL } else { rustix::process::Signal::TERM };
        rustix::process::kill_process_group(pid, signal)
            .map_err(|error| Error::Tool(format!("cannot stop run {id}: {error}")))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (raw, force);
        Err(Error::Tool("stopping a run is supported on macOS and Linux".into()))
    }
}

/// Atomic, so a reader never sees half a status, and not synced: a sync is
/// eight milliseconds on every command, for a file that is handed over and
/// removed a moment later. Power lost in between leaves a run that reads as
/// still going, which is what it was when the machine stopped.
fn record_exit(path: &Path, code: i32) -> std::io::Result<()> {
    let options = elmee_plugin_atomic::Options { durable: false, ..Default::default() };
    elmee_plugin_atomic::write(path, code.to_string().as_bytes(), options)
}

async fn drain(mut stream: impl AsyncRead + Unpin, sender: mpsc::Sender<Vec<u8>>) -> std::io::Result<()> {
    let mut buffer = vec![0_u8; 8192];
    loop {
        let bytes = stream.read(&mut buffer).await?;
        if bytes == 0 {
            return Ok(());
        }
        if sender.send(buffer[..bytes].to_vec()).await.is_err() {
            return Ok(());
        }
    }
}

/// Live line matcher for `exec.wake_on`: inspects chunks as they spool and
/// wakes the agent at most once on the first matching line.
struct Watcher {
    run_id: String,
    command: String,
    pattern_spec: String,
    patterns: Vec<String>,
    backgrounded: Arc<AtomicBool>,
    early: Option<oneshot::Sender<String>>,
    events: Option<mpsc::UnboundedSender<BackgroundEvent>>,
    carry: String,
    fired: bool,
}

fn parse_patterns(spec: &str) -> Vec<String> {
    spec.split('|').map(str::trim).filter(|part| !part.is_empty()).map(str::to_ascii_lowercase).collect()
}

impl Watcher {
    fn feed(&mut self, chunk: &[u8]) {
        if self.fired {
            return;
        }
        self.carry.push_str(&String::from_utf8_lossy(chunk));
        while let Some(at) = self.carry.find('\n') {
            let line = self.carry[..at].trim_end_matches('\r').to_owned();
            self.carry.drain(..=at);
            if self.matches(&line) {
                self.fire(line);
                return;
            }
        }
        // Check an unterminated line too (e.g. a server prompt without trailing newline),
        // and bound the carry buffer so a huge single line cannot grow unbounded.
        if self.matches(&self.carry) {
            let line = std::mem::take(&mut self.carry);
            self.fire(line);
        } else if self.carry.len() > 4096 {
            let trimmed = elmee_core::text::tail(&self.carry, 2048).to_owned();
            self.carry = trimmed;
        }
    }

    fn matches(&self, line: &str) -> bool {
        let lower = line.to_ascii_lowercase();
        self.patterns.iter().any(|needle| lower.contains(needle))
    }

    fn fire(&mut self, line: String) {
        self.fired = true;
        let clipped = elmee_core::text::clip(&line, 1024);
        if !self.backgrounded.load(Ordering::Acquire)
            && let Some(early) = self.early.take()
            && early.send(clipped.clone()).is_ok()
        {
            return;
        }
        if let Some(events) = &self.events {
            let body = format!(
                "{}\n{}",
                self.command,
                elmee_core::text::fenced("output", " trusted=\"no\"", &clipped)
            );
            let _ = events.send(BackgroundEvent {
                id: format!("run-match-{}", self.run_id),
                prompt: elmee_core::text::fenced(
                    "run_match",
                    &format!(" id=\"{}\" pattern=\"{}\"", self.run_id, self.pattern_spec.replace('"', "'")),
                    &body,
                ),
            });
        }
    }
}

/// A rotating tail on disk: output remains visible while the process runs,
/// but repeated output can never grow the state directory without limit.
///
/// Uses synchronous `std::fs::File` writes directly into the OS page cache so
/// every chunk is immediately visible to `peek()`, `tail`, and `take_output()`
/// without `tokio::fs::File`'s deferred write race or extra blocking-pool hops.
async fn spool(
    mut log: fs::File,
    mut receiver: mpsc::Receiver<Vec<u8>>,
    mut watcher: Option<Watcher>,
) -> std::io::Result<()> {
    let mut length = 0_u64;
    while let Some(chunk) = receiver.recv().await {
        if let Some(watch) = watcher.as_mut() {
            watch.feed(&chunk);
        }
        if length + chunk.len() as u64 > MAX_RUN_LOG {
            let keep = MAX_RUN_LOG / 2;
            let start = length.saturating_sub(keep);
            log.seek(SeekFrom::Start(start))?;
            let mut tail = Vec::with_capacity(keep as usize);
            (&mut log).take(keep).read_to_end(&mut tail)?;
            log.seek(SeekFrom::Start(0))?;
            log.set_len(0)?;
            log.write_all(LOG_TRUNCATED)?;
            log.write_all(&tail)?;
            length = LOG_TRUNCATED.len() as u64 + tail.len() as u64;
        }
        log.write_all(&chunk)?;
        length += chunk.len() as u64;
    }
    Ok(())
}

/// Everything a finished foreground run left behind — its output, and how it
/// ended — handed over once, after which the run is forgotten. A log whose
/// output had to be cut is kept, since the output names it as the place for the
/// rest.
pub fn take_output(cwd: &Path, id: &str, limit: u64) -> String {
    take_output_in(&directory(cwd), id, limit, false)
}

/// Same as [`take_output`], but retains the `.log` file under `KEPT_LOGS`
/// rotation because a backgrounded run already handed its log path to the model
/// (`follow it with tail`); deleting it on completion raced the model's `tail`.
pub fn take_background_output(cwd: &Path, id: &str, limit: u64) -> String {
    take_output_in(&directory(cwd), id, limit, true)
}

fn take_output_in(base: &Path, id: &str, limit: u64, keep_log: bool) -> String {
    let (log, cut) = read_span(&log_path_in(base, id), limit).unwrap_or_default();
    let output = match outcome_in(base, id) {
        Some(0) | None => log,
        Some(code) => format!("{log}\n[exit status: {code}]"),
    };
    let retain = keep_log || cut;
    let remove_log = (!retain).then(|| log_path_in(base, id));
    for path in [exit_path_in(base, id), record_path_in(base, id)].into_iter().chain(remove_log) {
        let _ = fs::remove_file(path);
    }
    if retain {
        prune_kept_logs(base);
    }
    output
}

/// Drop kept logs beyond the newest few. A kept log is one with no record
/// beside it; ids start with the second they were made, so name order is age.
fn prune_kept_logs(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else { return };
    let mut kept: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .filter(|path| !path.with_extension("json").exists())
        .collect();
    kept.sort();
    for path in kept.iter().rev().skip(KEPT_LOGS) {
        let _ = fs::remove_file(path);
    }
}

fn forget(cwd: &Path, id: &str) {
    forget_in(&directory(cwd), id);
}

fn forget_in(base: &Path, id: &str) {
    for path in [log_path_in(base, id), exit_path_in(base, id), record_path_in(base, id)] {
        let _ = fs::remove_file(path);
    }
}

/// One line per run, for a person watching.
pub fn summary(cwd: &Path) -> String {
    summary_in(&directory(cwd))
}

fn summary_in(base: &Path) -> String {
    let runs = list_in(base);
    if runs.is_empty() {
        return "nothing running".into();
    }
    runs.iter()
        .map(|run| {
            let state = match outcome_in(base, &run.id) {
                None => "running".to_owned(),
                Some(0) => "done".to_owned(),
                Some(code) => format!("failed {code}"),
            };
            format!("{} [{state}] {}", run.id, run.command.lines().next().unwrap_or_default())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_run_records_how_it_ended_even_when_the_command_exits_itself() {
        let cwd = std::env::temp_dir().join(format!("elmee-runs-{}", std::process::id()));
        let base = cwd.join("runs");
        let _ = fs::remove_dir_all(&cwd);
        fs::create_dir_all(&cwd).unwrap();
        // The supervisor is what this test owns; process-group behaviour has its
        // own tests and must not make this one red.
        let mut first = start_in(&cwd, &base, "true", false, RunContext::default()).await.unwrap();
        let mut started =
            start_in(&cwd, &base, "printf hello; exit 3", false, RunContext::default()).await.unwrap();
        let run = started.run.clone();
        assert_ne!(first.run.id, run.id, "two runs in the same second are still two runs");
        assert_eq!(first.wait().await.unwrap(), 0);
        assert_eq!(started.wait().await.unwrap(), 3);
        assert_eq!(outcome_in(&base, &run.id), Some(3));
        assert!(summary_in(&base).contains("failed 3"));
        let output = take_output_in(&base, &run.id, MAX_RUN_OUTPUT, false);
        assert!(output.contains("hello"), "{output}");
        assert!(output.contains("exit status: 3"), "{output}");
        take_output_in(&base, &first.run.id, MAX_RUN_OUTPUT, false);
        assert_eq!(summary_in(&base), "nothing running");
        assert!(!log_path_in(&base, &run.id).exists(), "output handed over whole leaves nothing behind");
        let _ = fs::remove_dir_all(cwd);
    }

    #[tokio::test]
    async fn output_over_the_limit_keeps_both_ends_and_names_the_log_it_keeps() {
        let cwd = std::env::temp_dir().join(elmee_core::unique("run-ends"));
        let base = cwd.join("runs");
        fs::create_dir_all(&base).unwrap();
        let mut started = start_in(
            &cwd,
            &base,
            "echo https://shop.example/item; seq 1 5000; echo FAILED",
            false,
            RunContext::default(),
        )
        .await
        .unwrap();
        started.wait().await.unwrap();
        let output = take_output_in(&base, &started.run.id, 1_000, false);
        let log = log_path_in(&base, &started.run.id);
        assert!(output.starts_with("https://shop.example/item\n1\n2\n"), "{output}");
        assert!(output.contains("bytes left out here"), "{output}");
        assert!(output.contains("5000\nFAILED\n"), "{output}");
        assert!(output.ends_with(&format!("{}]", log.display())), "{output}");
        assert!(output.len() < 1_000 + 300, "{}", output.len());
        assert!(log.exists() && list_in(&base).is_empty(), "the log stays, the run does not");

        for second in 0..KEPT_LOGS + 2 {
            fs::write(base.join(format!("{second:010}-1-1.log")), "old").unwrap();
        }
        prune_kept_logs(&base);
        let logs = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "log"))
            .count();
        assert_eq!(logs, KEPT_LOGS);
        assert!(log.exists(), "the newest kept log is the last to go");
        fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn a_live_run_log_rotates_before_it_can_grow_without_limit() {
        let path = std::env::temp_dir().join(format!("elmee-run-spool-{}", std::process::id()));
        let file =
            fs::OpenOptions::new().create(true).truncate(true).read(true).write(true).open(&path).unwrap();
        let (sender, receiver) = mpsc::channel(16);
        let writer = tokio::spawn(spool(file, receiver, None));
        for index in 0..300 {
            sender.send(vec![b'a' + (index % 26) as u8; 8192]).await.unwrap();
        }
        drop(sender);
        writer.await.unwrap().unwrap();

        let bytes = fs::read(&path).unwrap();
        assert!(bytes.len() <= MAX_RUN_LOG as usize);
        assert!(bytes.starts_with(LOG_TRUNCATED));
        assert!(bytes.ends_with(&vec![b'a' + (299 % 26) as u8; 8192]));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn active_run_slots_are_a_cross_process_ceiling() {
        let base = std::env::temp_dir().join(format!("elmee-run-slots-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let held: Vec<_> = (0..MAX_ACTIVE_RUNS).map(|_| claim_slot_in(&base).unwrap()).collect();
        fs::write(
            base.join("run-1.json"),
            r#"{"id":"run-1","command":"cargo test --workspace","started":1,"pid":99999}"#,
        )
        .unwrap();
        let err = claim_slot_in(&base).unwrap_err().to_string();
        assert!(err.contains("active runs") && err.contains("run-1") && err.contains("cargo test"), "{err}");
        drop(held);
        assert!(claim_slot_in(&base).is_ok(), "a completed run returns its slot");
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn wake_on_emits_a_single_background_event_and_passes_agent_env() {
        let cwd = std::env::temp_dir().join(elmee_core::unique("run-wake"));
        let base = cwd.join("runs");
        fs::create_dir_all(&base).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut started = start_in(
            &cwd,
            &base,
            "printf 'agent=%s run=%s\\n' \"$ELMEE_AGENT\" \"$ELMEE_RUN_ID\"; sleep 0.08; echo 'Server READY on :3000'; echo 'READY again'",
            false,
            RunContext {
                agent_name: Some("worker-1".into()),
                wake_on: Some("error|ready on".into()),
                events: Some(tx),
            },
        )
        .await
        .unwrap();
        assert_eq!(started.mark_backgrounded(), None);
        let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("wake event arrived")
            .expect("channel open");
        assert!(event.prompt.contains("<run_match"), "{}", event.prompt);
        assert!(event.prompt.contains("Server READY on :3000"), "{}", event.prompt);
        assert_eq!(started.wait().await.unwrap(), 0);
        assert!(rx.try_recv().is_err(), "wake_on fires at most once per run");
        let output = take_output_in(&base, &started.run.id, MAX_RUN_OUTPUT, false);
        assert!(output.contains("agent=worker-1"), "{output}");
        assert!(output.contains(&format!("run={}", started.run.id)), "{output}");
        let _ = fs::remove_dir_all(cwd);
    }

    #[test]
    fn corrupt_run_slot_is_an_io_error_not_a_busy_slot() {
        let base = std::env::temp_dir().join(elmee_core::unique("run-slot-error"));
        fs::create_dir_all(base.join("slots/0")).unwrap();
        assert!(matches!(claim_slot_in(&base), Err(Error::Io(_))));
        assert!(!base.join("slots/1").exists(), "storage failure must not silently claim another slot");
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn a_background_run_keeps_its_log_after_completion_so_tail_still_works() {
        let cwd = std::env::temp_dir().join(elmee_core::unique("run-bg-log"));
        let base = cwd.join("runs");
        fs::create_dir_all(&base).unwrap();
        let mut started = start_in(&cwd, &base, "echo ready", false, RunContext::default()).await.unwrap();
        started.wait().await.unwrap();
        let output = take_output_in(&base, &started.run.id, MAX_RUN_OUTPUT, true);
        assert!(output.contains("ready"), "{output}");
        let log = log_path_in(&base, &started.run.id);
        assert!(log.exists(), "backgrounded run log must stay readable after completion");
        assert!(list_in(&base).is_empty(), "the completed run record itself is removed");
        fs::remove_dir_all(cwd).unwrap();
    }
}
