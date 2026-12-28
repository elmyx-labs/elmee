//! Async MCP tasks (`io.modelcontextprotocol/tasks`, SEP-2663) and push
//! delivery into the host's background event inbox.
//!
//! When a slow `tools/call` returns a task handle instead of blocking until
//! timeout, this module tracks it off the agent turn: server-initiated
//! `notifications/tasks/status` pushes resolve it immediately, and a bounded
//! background `tasks/get` poller covers servers that do not push.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use elmee_core::BackgroundEvent;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::{render_result, server::RpcClient};

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_TASK_TTL: Duration = Duration::from_secs(15 * 60);

/// A task handle returned by `tools/call` when the server chooses deferred
/// execution. Supports both MCP `2026-07-28` (SEP-2663) and `2025-11-25` shapes.
#[derive(Debug, Clone)]
pub(crate) struct CreatedTask {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) poll_interval: Duration,
    pub(crate) ttl: Duration,
}

/// Extract a deferred task descriptor from a `tools/call` result, if present.
pub(crate) fn parse_created(result: &Value) -> Option<CreatedTask> {
    // MCP 2026-07-28 (SEP-2663): { "resultType": "task", "taskId": "...", ... }
    if result.get("resultType").and_then(Value::as_str) == Some("task") {
        return parse_fields(result);
    }
    // MCP 2025-11-25: { "task": { "taskId": "...", ... } }
    if let Some(task) = result.get("task").filter(|value| value.is_object()) {
        return parse_fields(task);
    }
    None
}

fn parse_fields(object: &Value) -> Option<CreatedTask> {
    let id = object.get("taskId").and_then(Value::as_str)?.trim();
    if id.is_empty() {
        return None;
    }
    let status = object.get("status").and_then(Value::as_str).unwrap_or("working").to_owned();
    let poll_ms = object
        .get("pollIntervalMs")
        .or_else(|| object.get("pollInterval"))
        .and_then(Value::as_u64)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_POLL_INTERVAL);
    let ttl = object
        .get("ttlMs")
        .or_else(|| object.get("ttl"))
        .and_then(Value::as_u64)
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TASK_TTL);
    Some(CreatedTask {
        id: id.to_owned(),
        status,
        poll_interval: poll_ms.clamp(MIN_POLL_INTERVAL, MAX_POLL_INTERVAL),
        ttl,
    })
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "input_required")
}

struct ActiveTask {
    pushed: Option<oneshot::Sender<Value>>,
    watcher: tokio::task::JoinHandle<()>,
}

/// Tracks in-flight async tasks for one MCP server connection.
pub(crate) struct Tracker {
    active: Mutex<HashMap<String, ActiveTask>>,
    events: Option<mpsc::UnboundedSender<BackgroundEvent>>,
}

impl Tracker {
    pub(crate) fn new(events: Option<mpsc::UnboundedSender<BackgroundEvent>>) -> Self {
        Self { active: Mutex::new(HashMap::new()), events }
    }

    /// Route a server-initiated JSON-RPC notification to any matching active task.
    pub(crate) fn on_notification(&self, message: &Value) {
        if message.get("method").and_then(Value::as_str) != Some("notifications/tasks/status") {
            return;
        }
        let Some(params) = message.get("params") else { return };
        let Some(task_id) = params.get("taskId").and_then(Value::as_str) else { return };
        let status = params.get("status").and_then(Value::as_str).unwrap_or_default();
        if !is_terminal(status) {
            return;
        }
        let pushed = self
            .active
            .lock()
            .ok()
            .and_then(|mut map| map.get_mut(task_id).and_then(|entry| entry.pushed.take()));
        if let Some(tx) = pushed {
            let _ = tx.send(params.clone());
        }
    }

    /// Begin watching `created` in the background until push or `tasks/get`
    /// reports a terminal status, then forward the fenced result into `events`.
    pub(crate) fn watch(
        self: &Arc<Self>,
        rpc: RpcClient,
        server_name: String,
        tool_name: String,
        created: CreatedTask,
    ) {
        let (push_tx, mut push_rx) = oneshot::channel::<Value>();
        let tracker = self.clone();
        let task_id = created.id.clone();
        let deadline = Instant::now() + created.ttl;
        let poll_interval = created.poll_interval;
        let watcher = tokio::spawn(async move {
            let terminal = if is_terminal(&created.status) {
                json!({ "taskId": task_id, "status": created.status })
            } else {
                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        break json!({
                            "taskId": task_id,
                            "status": "failed",
                            "statusMessage": "MCP task exceeded its TTL before completing",
                        });
                    }
                    let wait = poll_interval.min(deadline.saturating_duration_since(now));
                    tokio::select! {
                        Ok(pushed) = &mut push_rx => break pushed,
                        () = tokio::time::sleep(wait) => {
                            match rpc.request("tasks/get", json!({ "taskId": task_id })).await {
                                Ok(reply) => {
                                    let status = reply.get("status").and_then(Value::as_str).unwrap_or("working");
                                    if is_terminal(status) {
                                        break reply;
                                    }
                                }
                                Err(error) => {
                                    break json!({
                                        "taskId": task_id,
                                        "status": "failed",
                                        "statusMessage": error.to_string(),
                                    });
                                }
                            }
                        }
                    }
                }
            };
            let status = terminal.get("status").and_then(Value::as_str).unwrap_or("failed").to_owned();
            let body = resolve_outcome(&rpc, &task_id, &status, &terminal).await;
            tracker.emit(&server_name, &tool_name, &task_id, &status, &body);
            if let Ok(mut map) = tracker.active.lock() {
                map.remove(&task_id);
            }
        });
        if let Ok(mut map) = self.active.lock()
            && let Some(previous) = map.insert(created.id, ActiveTask { pushed: Some(push_tx), watcher })
        {
            previous.watcher.abort();
        }
    }

    fn emit(&self, server: &str, tool: &str, task_id: &str, status: &str, output: &str) {
        let Some(events) = &self.events else { return };
        let body = elmee_core::text::fenced("mcp_output", " trusted=\"no\"", output);
        let prompt = elmee_core::text::fenced(
            "mcp_task",
            &format!(" id=\"{task_id}\" server=\"{server}\" tool=\"{tool}\" status=\"{status}\""),
            &body,
        );
        let _ = events.send(BackgroundEvent { id: format!("mcp-task-{task_id}"), prompt });
    }

    /// Abort all background watchers and fire best-effort `tasks/cancel` for
    /// still-active tasks when the server connection closes.
    pub(crate) fn cancel_all(&self, rpc: Option<RpcClient>) {
        let drained: Vec<(String, ActiveTask)> = match self.active.lock() {
            Ok(mut map) => map.drain().collect(),
            Err(_) => Vec::new(),
        };
        let mut ids = Vec::with_capacity(drained.len());
        for (id, task) in drained {
            task.watcher.abort();
            ids.push(id);
        }
        if let Some(rpc) = rpc
            && !ids.is_empty()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            tokio::spawn(async move {
                for id in ids {
                    let _ = rpc.request("tasks/cancel", json!({ "taskId": id })).await;
                }
            });
        }
    }
}

async fn resolve_outcome(rpc: &RpcClient, task_id: &str, status: &str, terminal: &Value) -> String {
    if let Some(result) = terminal.get("result") {
        return render_result(result).unwrap_or_else(|error| format!("Error: {error}"));
    }
    if let Some(error) = terminal.get("error") {
        return format!("Error: {error}");
    }
    if terminal.get("content").is_some() || terminal.get("structuredContent").is_some() {
        return render_result(terminal).unwrap_or_else(|error| format!("Error: {error}"));
    }
    // 2025-11-25 task servers return final tool output from `tasks/result`;
    // 2026-07-28 servers embed `result` in `tasks/get` or `notifications/tasks/status`.
    if status == "completed"
        && let Ok(fetched) = rpc.request("tasks/result", json!({ "taskId": task_id })).await
    {
        let rendered = render_result(&fetched).unwrap_or_else(|error| format!("Error: {error}"));
        if !rendered.is_empty() {
            return rendered;
        }
    }
    terminal
        .get("statusMessage")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("MCP task {task_id} ended with status {status}"))
}
