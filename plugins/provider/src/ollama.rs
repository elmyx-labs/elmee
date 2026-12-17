//! Native Ollama `/api/chat` transport with silent-truncation disabled.
//!
//! Ollama's OpenAI-compatible `/v1/chat/completions` silently drops the front
//! of the prompt (the system prompt and tool schemas) when a request exceeds
//! `num_ctx`. Calling `/api/chat` with `"truncate": false` turns that silent
//! loss into an explicit overflow error so elmee's compaction loop can react.

use std::ops::ControlFlow;

use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{AssistantTurn, Chunk, Error, OrHttp, Result};
use elmee_core::{
    message::{FunctionCall, Message, Role, ToolCall},
    provider::ReasoningEffort,
};

fn server_root(base_url: &str) -> &str {
    base_url.trim_end_matches('/').trim_end_matches("/v1")
}

/// Query Ollama's `/api/ps` for the currently loaded `context_length` of
/// `model`, falling back to explicit `num_ctx` declared in `/api/show`'s
/// `parameters`. Deliberately ignores the architectural max
/// `model_info.<arch>.context_length` (128k–1M) so elmee learns what Ollama
/// actually loaded rather than triggering VRAM OOM.
pub(crate) async fn loaded_context_window(client: &Client, base_url: &str, model: &str) -> Option<usize> {
    let root = server_root(base_url);
    if let Ok(response) = client.get(format!("{root}/api/ps")).send().await
        && response.status().is_success()
        && let Ok(text) = response.text().await
        && let Ok(body) = serde_json::from_str::<Value>(&text)
        && let Some(window) = ps_context_window(&body, model)
    {
        return Some(window);
    }
    let response =
        client.post(format!("{root}/api/show")).json(&json!({ "model": model })).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = serde_json::from_str(&response.text().await.ok()?).ok()?;
    show_parameter_num_ctx(&body)
}

fn ps_context_window(body: &Value, model: &str) -> Option<usize> {
    let models = body.get("models")?.as_array()?;
    let normalize = |name: &str| name.strip_suffix(":latest").unwrap_or(name).to_owned();
    let wanted = normalize(model);
    models.iter().find_map(|entry| {
        let name = entry.get("name").or_else(|| entry.get("model")).and_then(Value::as_str)?;
        (normalize(name) == wanted)
            .then(|| entry.get("context_length").and_then(Value::as_u64).map(|tokens| tokens as usize))
            .flatten()
    })
}

fn show_parameter_num_ctx(body: &Value) -> Option<usize> {
    let params = body.get("parameters")?.as_str()?;
    params.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        (parts.next()? == "num_ctx").then(|| parts.next()?.parse().ok()).flatten()
    })
}

pub(crate) struct Request<'a> {
    pub(crate) base_url: &'a str,
    pub(crate) api_key: Option<&'a str>,
    pub(crate) model: &'a str,
    pub(crate) messages: &'a [Message],
    pub(crate) tools: &'a [Value],
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
}

/// Run one turn against Ollama's native `/api/chat` with `truncate: false`.
/// Returns `Err(Error::Refused { status: 404, .. })` if the endpoint does not
/// implement Ollama's native API, so callers can fall back to `/v1`.
pub(crate) async fn complete(
    client: &Client,
    req: &Request<'_>,
    on_text: &mut (dyn for<'chunk> FnMut(Chunk<'chunk>) + Send),
) -> Result<AssistantTurn> {
    let url = format!("{}/api/chat", server_root(req.base_url));
    let current_turn_start = req
        .messages
        .iter()
        .rposition(|message| {
            matches!(message.role, Role::User) && message.origin == elmee_core::message::MessageOrigin::User
        })
        .unwrap_or(0);
    let wire: Vec<Value> = req
        .messages
        .iter()
        .enumerate()
        .map(|(index, message)| wire_message(message, index > current_turn_start))
        .collect();
    let mut body = json!({
        "model": req.model,
        "messages": wire,
        "stream": true,
        "truncate": false,
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(req.tools);
    }
    if let Some(effort) = req.reasoning_effort {
        body["think"] = json!(effort != ReasoningEffort::None);
    }
    let mut request = client.post(url).json(&body);
    if let Some(key) = req.api_key {
        request = request.bearer_auth(key);
    }
    let model = req.model;
    let (response, _) = crate::accepted(request.send().await.or_http()?).await?;
    let headers = response.headers().clone();
    let mut content = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();
    let mut tokens = (0_u64, 0_u64);
    let mut done_reason = None;
    let mut served_model = None;
    let mut next_call = 0_usize;

    let mut saw_ollama = false;
    crate::read_events(response, |line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return Ok(ControlFlow::Continue(()));
        }
        let chunk: ChatChunk = serde_json::from_slice(line)?;
        if let Some(error) = chunk.error {
            return Err(crate::stream_refusal(error));
        }
        if chunk.message.is_some() || chunk.done {
            saw_ollama = true;
        }
        if served_model.is_none() && chunk.model.is_some() {
            served_model = chunk.model;
        }
        if let Some(message) = chunk.message {
            if let Some(thought) = message.thinking.filter(|text| !text.is_empty()) {
                on_text(Chunk::Reasoning(&thought));
                thinking.push_str(&thought);
            }
            if let Some(text) = message.content.filter(|text| !text.is_empty()) {
                on_text(Chunk::Text(&text));
                content.push_str(&text);
            }
            for call in message.tool_calls {
                let id = call.id.unwrap_or_else(|| {
                    let id = format!("call_{next_call}");
                    next_call += 1;
                    id
                });
                let arguments = match call.function.arguments {
                    Value::String(text) => text,
                    other => serde_json::to_string(&other)?,
                };
                tool_calls.push(ToolCall {
                    id,
                    kind: "function".into(),
                    function: FunctionCall { name: call.function.name, arguments },
                });
            }
        }
        if chunk.done {
            tokens = (chunk.prompt_eval_count.unwrap_or(0), chunk.eval_count.unwrap_or(0));
            done_reason = chunk.done_reason;
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    })
    .await?;

    if !saw_ollama {
        return Err(Error::Refused {
            status: 404,
            body: "not a native ollama endpoint".into(),
            retry_after: None,
        });
    }

    crate::warn_model_substitution(model, served_model.as_deref());
    if done_reason.as_deref() == Some("length") && content.is_empty() && tool_calls.is_empty() {
        return Err(Error::Provider(
            "model exhausted its output token limit while reasoning before answering; retry or lower reasoning effort"
                .into(),
        ));
    }
    let mut metrics = None;
    crate::attach_quota(&mut metrics, &headers);
    let stored_thinking = if thinking.is_empty() {
        Vec::new()
    } else {
        vec![json!({ "type": "reasoning_content", "text": thinking })]
    };
    Ok(AssistantTurn {
        content: (!content.is_empty()).then_some(content),
        tool_calls,
        thinking: stored_thinking,
        tokens,
        metrics,
    })
}

fn wire_message(message: &Message, include_thinking: bool) -> Value {
    let mut value = json!({
        "role": message.role,
        "content": message.content.as_deref().unwrap_or_default(),
    });
    if !message.images.is_empty() {
        value["images"] = json!(message.images.iter().map(|image| &image.data).collect::<Vec<_>>());
    }
    if matches!(message.role, Role::Assistant) {
        if include_thinking
            && let Some(thought) = message
                .thinking
                .iter()
                .find(|item| item.get("type").and_then(Value::as_str) == Some("reasoning_content"))
                .and_then(|item| item.get("text").and_then(Value::as_str))
        {
            value["thinking"] = json!(thought);
        }
        if !message.tool_calls.is_empty() {
            let calls: Vec<Value> = message
                .tool_calls
                .iter()
                .map(|call| {
                    let arguments: Value = serde_json::from_str(&call.function.arguments)
                        .unwrap_or_else(|_| Value::String(call.function.arguments.clone()));
                    json!({ "function": { "name": call.function.name, "arguments": arguments } })
                })
                .collect();
            value["tool_calls"] = Value::Array(calls);
        }
    }
    value
}

#[derive(Deserialize)]
struct ChatChunk {
    model: Option<String>,
    message: Option<OllamaMessage>,
    #[serde(default)]
    done: bool,
    done_reason: Option<String>,
    prompt_eval_count: Option<u64>,
    eval_count: Option<u64>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct OllamaMessage {
    content: Option<String>,
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OllamaToolCall>,
}

#[derive(Deserialize)]
struct OllamaToolCall {
    id: Option<String>,
    function: OllamaFunction,
}

#[derive(Deserialize)]
struct OllamaFunction {
    name: String,
    arguments: Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_reads_loaded_context_from_ps_and_parameters() {
        let ps = json!({ "models": [{ "name": "qwen3:latest", "context_length": 32768 }] });
        assert_eq!(ps_context_window(&ps, "qwen3"), Some(32768));
        let show = json!({ "parameters": "temperature 0.7\nnum_ctx 16384\n" });
        assert_eq!(show_parameter_num_ctx(&show), Some(16384));
    }
}
