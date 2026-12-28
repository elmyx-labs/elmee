#![forbid(unsafe_code)]

//! Headless frontend: one prompt, then exit.
//!
//! `--json` emits every `AgentEvent` as a JSONL record terminated by `result`
//! or `error`; without it only the answer text is printed. This is a log, not
//! a protocol: nothing is read back. A caller that wants to steer an agent
//! while it works, or a parent driving a delegated child, speaks ACP instead.

use std::io::Write;

use elmee_core::{Agent, AgentEvent, Error, Result};
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};

use elmee_host::{Driver, RuntimeEvent};

/// The final record of a completed run: everything an orchestrator needs to
/// decide what happened without re-reading the event stream.
fn result_record(agent: &Agent, answer: &str, started: std::time::Instant) -> Value {
    let mut record = totals(agent, started);
    record["type"] = "result".into();
    record["answer"] = answer.into();
    record
}

/// What a run has spent and shown so far, whether it finished or was stopped.
fn totals(agent: &Agent, started: std::time::Instant) -> Value {
    let (input, output) = agent.tokens();
    serde_json::json!({
        "session": agent.session_path().map(|path| path.display().to_string()),
        "context_chars": agent.context_chars(),
        "input_tokens": input,
        "output_tokens": output,
        "duration_ms": started.elapsed().as_millis(),
    })
}

fn failure_record(error: &Error) -> Value {
    if error.is_provider_quota() {
        serde_json::json!({
            "type": "paused",
            "reason": "provider_quota",
            "resumable": true,
            "message": error.to_string(),
        })
    } else {
        serde_json::json!({"type": "error", "message": error.to_string()})
    }
}

pub async fn run(
    driver: &mut Driver,
    prompt: Option<String>,
    json: bool,
    watch: bool,
    mut runtime_rx: tokio::sync::mpsc::UnboundedReceiver<RuntimeEvent>,
) -> Result<i32> {
    let started = std::time::Instant::now();
    if json {
        announce_protocol();
    }
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut on_event: Box<dyn FnMut(AgentEvent) + Send> = if json {
        Box::new(|event| emit(&serde_json::to_value(&event).expect("serializable event")))
    } else {
        Box::new(|event| {
            if let AgentEvent::Text { text } = event {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
        })
    };

    let responder = driver.runtime.responder();
    if let Some(prompt) = prompt
        && let Some(code) = run_one(
            driver,
            Some(prompt),
            json,
            watch,
            started,
            &mut on_event,
            &mut runtime_rx,
            &responder,
            &mut sigint,
            &mut sigterm,
        )
        .await
    {
        return Ok(code);
    }
    if !watch {
        return Ok(0);
    }
    loop {
        while driver.has_work() {
            if let Some(code) = run_one(
                driver,
                None,
                json,
                true,
                started,
                &mut on_event,
                &mut runtime_rx,
                &responder,
                &mut sigint,
                &mut sigterm,
            )
            .await
            {
                return Ok(code);
            }
        }
        tokio::select! {
            event = runtime_rx.recv() => match event {
                None => return Ok(0),
                Some(RuntimeEvent::Wake) => {}
                Some(other) => handle_runtime(other, json, &responder),
            },
            (code, name) = wait_signal(&mut sigint, &mut sigterm) => {
                emit_signal(&driver.agent, started, json, name);
                return Ok(code);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_one(
    driver: &mut Driver,
    prompt: Option<String>,
    json: bool,
    watch: bool,
    started: std::time::Instant,
    on_event: &mut Box<dyn FnMut(AgentEvent) + Send>,
    runtime_rx: &mut tokio::sync::mpsc::UnboundedReceiver<RuntimeEvent>,
    responder: &elmee_host::Responder,
    sigint: &mut tokio::signal::unix::Signal,
    sigterm: &mut tokio::signal::unix::Signal,
) -> Option<i32> {
    enum Outcome {
        Turn(Result<String>),
        Signal(i32, &'static str),
    }
    let outcome = {
        let turn = driver.turn(prompt, on_event);
        tokio::pin!(turn);
        loop {
            tokio::select! {
                result = &mut turn => break Outcome::Turn(result),
                Some(event) = runtime_rx.recv() => handle_runtime(event, json, responder),
                // 130 and 143 are the shell's own codes for SIGINT and SIGTERM; a
                // supervisor reads them to tell "cancelled" from "crashed".
                (code, name) = wait_signal(sigint, sigterm) => break Outcome::Signal(code, name),
            }
        }
    };
    match outcome {
        Outcome::Turn(Ok(answer)) => {
            if json {
                emit(&result_record(&driver.agent, &answer, started));
            } else {
                println!();
            }
            (!watch).then_some(0)
        }
        Outcome::Turn(Err(error)) => {
            if json {
                emit(&failure_record(&error));
            } else {
                eprintln!("elmee: {error}");
            }
            if error.is_provider_quota() {
                Some(75)
            } else if watch {
                None
            } else {
                Some(1)
            }
        }
        Outcome::Signal(code, name) => {
            emit_signal(&driver.agent, started, json, name);
            Some(code)
        }
    }
}

fn handle_runtime(event: RuntimeEvent, json: bool, responder: &elmee_host::Responder) {
    match event {
        RuntimeEvent::Interaction { request, .. } => {
            let id = match &request {
                elmee_core::InteractionRequest::Questions { id, .. } => id,
            };
            if json {
                emit(&serde_json::json!({
                    "type": "interaction_cancelled",
                    "id": id,
                    "reason": "headless mode cannot answer interactive requests"
                }));
            }
            responder.respond(id, elmee_core::InteractionResponse::Cancel);
        }
        RuntimeEvent::Snapshot { agents, name } if json => emit(&serde_json::json!({
            "type":"runtime", "name":name, "agents":agents
        })),
        RuntimeEvent::Snapshot { .. } | RuntimeEvent::Wake | RuntimeEvent::Child { .. } => {}
    }
}

async fn wait_signal(
    sigint: &mut tokio::signal::unix::Signal,
    sigterm: &mut tokio::signal::unix::Signal,
) -> (i32, &'static str) {
    tokio::select! {
        _ = sigint.recv() => (130, "SIGINT"),
        _ = sigterm.recv() => (143, "SIGTERM"),
    }
}

fn emit_signal(agent: &Agent, started: std::time::Instant, json: bool, name: &str) {
    if json {
        // A supervisor that stops a run at its deadline still has to
        // account for what the run spent before it was stopped.
        let mut record = totals(agent, started);
        record["type"] = "error".into();
        record["message"] = format!("aborted by {name}").into();
        record["signal"] = name.into();
        emit(&record);
    } else {
        eprintln!("aborted");
    }
}

/// The shape of the JSONL stream, so a consumer can tell what it is reading.
///
/// Announced as a record rather than assumed, and first, because every reader
/// in this codebase already ignores a `type` it does not know — which is what
/// makes adding one safe, and what makes not having had one a gap rather than
/// a break.
pub const PROTOCOL_VERSION: u32 = 1;

fn announce_protocol() {
    emit(&serde_json::json!({
        "type": "protocol",
        "version": PROTOCOL_VERSION,
        "elmee": env!("CARGO_PKG_VERSION"),
    }));
}

fn emit(value: &Value) {
    println!("{value}");
    let _ = std::io::stdout().flush();
}
