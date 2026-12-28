//! The shell: one tool, because a command that outlives its wait is still an
//! ordinary process with a log. Following it is `tail` on that log and ending
//! it is `kill` on its process group, both of which the model already knows.

use std::{path::Path, time::Duration};

use super::{TOOL_TIMEOUT, schema::ExecArgs};
use crate::{Result, runs};

/// Start a command and wait for as long as waiting is still useful.
///
/// Running out of time is a demotion here, not a death. The log is already
/// collecting and the run is already registered, so there is nothing to do but
/// stop waiting and say how to carry on — and the agent hears about the ending
/// through its inbox, like anything else that finishes while it is busy.
pub(super) async fn exec(
    cwd: &Path,
    args: &ExecArgs,
    default_limit: u64,
    ids: &mut Vec<String>,
    agent_name: Option<String>,
    events: Option<tokio::sync::mpsc::UnboundedSender<elmee_core::BackgroundEvent>>,
) -> Result<String> {
    let limit = args.max_output_bytes.unwrap_or(default_limit).min(runs::MAX_RUN_OUTPUT);
    let yield_for = args.yield_ms.map_or(*TOOL_TIMEOUT, Duration::from_millis);
    let mut started = runs::start_with(
        cwd,
        &args.command,
        runs::RunContext { agent_name, wake_on: args.wake_on.clone(), events },
    )
    .await?;
    let id = started.run.id.clone();
    ids.retain(|id| runs::outcome(cwd, id).is_none());
    ids.push(id.clone());
    // The same words whether the run was never waited on or outlived its wait:
    // where its output collects and how to end it, which is all a model needs to
    // carry on with the commands it already knows.
    let group = started.run.pid.map_or_else(String::new, |pid| format!("; end it with kill -- -{pid}"));
    let carry_on = format!(
        "you are told when it ends. Its output collects in {}: follow it with tail{group}",
        runs::log_path(cwd, &id).display()
    );
    if yield_for.is_zero() {
        if let Some(line) = started.mark_backgrounded() {
            return Ok(format!(
                "{}\n[run {id} matched wake_on ({line}) and is still going; {carry_on}]",
                runs::peek(cwd, &id, limit)
            ));
        }
        return Ok(format!("[run {id} started and nothing is waiting on it; {carry_on}]"));
    }
    // A wait that is dropped is a turn someone stopped: the command goes with
    // it. A wait that runs out is different — that run carries on by design.
    let mut waiting = Abandon { cwd, id: &id, armed: true };
    let outcome = started.wait_for(yield_for).await;
    waiting.armed = false;
    match outcome {
        runs::WaitOutcome::Done(Ok(_)) => {
            let mut output = runs::take_output(cwd, &id, limit);
            if elmee_core::text::exit_status(&output).is_none() && masks_exit_status(&args.command) {
                output.push_str(
                    "\n[note: pipeline or fallback (| tail/head/..., || true, ; true) may mask a non-zero exit status]",
                );
            }
            Ok(output)
        }
        runs::WaitOutcome::Done(Err(error)) => {
            runs::abandon(cwd, &id);
            Err(error)
        }
        runs::WaitOutcome::Matched(line) => Ok(format!(
            "{}\n[run {id} matched wake_on ({line}) and is still going; {carry_on}]",
            runs::peek(cwd, &id, limit),
        )),
        runs::WaitOutcome::TimedOut => {
            if let Some(line) = started.mark_backgrounded() {
                return Ok(format!(
                    "{}\n[run {id} matched wake_on ({line}) and is still going; {carry_on}]",
                    runs::peek(cwd, &id, limit),
                ));
            }
            Ok(format!(
                "{}\n[run {id} is still going after {}ms and was not stopped; {carry_on}]",
                runs::peek(cwd, &id, limit),
                yield_for.as_millis()
            ))
        }
    }
}

/// Detect shell patterns that turn an upstream failure into exit 0 (`cargo test | tail`,
/// `cmd || true`, `cmd; true`) so the model does not mistake masked output for a green run.
pub(super) fn masks_exit_status(command: &str) -> bool {
    let unquoted = strip_quotes_and_comments(command);
    let has_pipefail = unquoted.contains("pipefail");
    let mut rest = unquoted.as_str();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("||") {
            let word = next_word(after);
            if matches!(word, "true" | ":") {
                return true;
            }
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix(';') {
            let word = next_word(after);
            if matches!(word, "true" | ":") {
                return true;
            }
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix('|') {
            if !has_pipefail {
                let word = next_word(after);
                if matches!(
                    word,
                    "tail" | "head" | "tee" | "cat" | "wc" | "sed" | "awk" | "cut" | "tr" | "sort"
                ) {
                    return true;
                }
            }
            rest = after;
            continue;
        }
        let Some(ch) = rest.chars().next() else { break };
        rest = &rest[ch.len_utf8()..];
    }
    false
}

fn next_word(text: &str) -> &str {
    text.trim_start()
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | ')' | '('))
        .next()
        .unwrap_or_default()
}

fn strip_quotes_and_comments(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut chars = command.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                }
            }
            Some('"') => {
                if ch == '\\' {
                    let _ = chars.next();
                } else if ch == '"' {
                    quote = None;
                }
            }
            None => match ch {
                '\\' => {
                    let _ = chars.next();
                }
                '\'' | '"' => quote = Some(ch),
                '#' if out.is_empty() || out.ends_with(|prev: char| prev.is_whitespace() || prev == ';') => {
                    for skip in chars.by_ref() {
                        if skip == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                }
                _ => out.push(ch),
            },
            _ => {}
        }
    }
    out
}

struct Abandon<'a> {
    cwd: &'a Path,
    id: &'a str,
    armed: bool,
}

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        if self.armed {
            runs::abandon(self.cwd, self.id);
        }
    }
}

/// What a frontend should say before the first prompt, rather than letting the
/// agent discover it mid-task.
///
/// Searching is the shell's now, and ripgrep is what searching means: it reads
/// `.gitignore`, it is fast enough to be used casually, and it is what the
/// person at the keyboard has. Looked up on `PATH` rather than run — asking a
/// tool for its version is the obvious probe and the wrong one, because a
/// wrapper on `PATH` can answer for a program that is not there.
pub fn missing_ripgrep() -> Option<&'static str> {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let present = *FOUND.get_or_init(|| {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|directory| directory.join("rg").is_file()))
    });
    (!present).then_some(
        "ripgrep (rg) is not installed, so searching falls back to grep and find — install it \
         (brew install ripgrep, apt install ripgrep, cargo install ripgrep) for a faster search \
         that honours .gitignore.",
    )
}
