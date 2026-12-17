//! Native Ollama `/api/chat` transport with silent-truncation disabled.
//!
//! Ollama's OpenAI-compatible `/v1/chat/completions` silently drops the front
//! of the prompt (the system prompt and tool schemas) when a request exceeds
//! `num_ctx`. Calling `/api/chat` with `"truncate": false` turns that silent
//! loss into an explicit overflow error so elmee's compaction loop can react.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Mutex;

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

type ContextCache = Mutex<HashMap<(String, String), Option<usize>>>;

/// Query `/api/show` once per `(server, model)` to learn its configured context
/// length so `options.num_ctx` matches what the model supports.
pub(crate) async fn context_window(client: &Client, base_url: &str, model: &str) -> Option<usize> {
    static CACHE: std::sync::OnceLock<ContextCache> = std::sync::OnceLock::new();
    let key = (server_root(base_url).to_owned(), model.to_owned());
    if let Some(cached) = CACHE.get_or_init(Default::default).lock().unwrap().get(&key).copied() {
        return cached;
    }
    let url = format!("{}/api/show", key.0);
    let found = async {
        let response = client.post(url).json(&json!({ "model": model })).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body: Value = serde_json::from_str(&response.text().await.ok()?).ok()?;
        show_context_window(&body)
    }
    .await;
    CACHE.get_or_init(Default::default).lock().unwrap().insert(key, found);
    found
}

fn show_context_window(body: &Value) -> Option<usize> {
    body.get("model_info")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .find(|(key, _)| key.ends_with(".context_length"))
        .and_then(|(_, value)| value.as_u64())
        .map(|tokens| tokens as usize)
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
    let wire: Vec<Value> = req.messages.iter().map(wire_message).collect();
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
    if let Some(window) = context_window(client, req.base_url, req.model).await {
        body["options"] = json!({ "num_ctx": window });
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

fn wire_message(message: &Message) -> Value {
    let mut value = json!({
        "role": message.role,
        "content": message.content.as_deref().unwrap_or_default(),
    });
    if !message.images.is_empty() {
        value["images"] = json!(message.images.iter().map(|image| &image.data).collect::<Vec<_>>());
    }
    if matches!(message.role, Role::Assistant) {
        if let Some(thought) = message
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
    fn show_extracts_model_context_length() {
        let body = json!({
            "model_info": {
                "general.architecture": "qwen2",
                "qwen2.context_length": 32768
            }
        });
        assert_eq!(show_context_window(&body), Some(32768));
    }
}
