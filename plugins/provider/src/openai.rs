use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Mutex;

use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Error, Result};
use elmee_core::message::{FunctionCall, Message, Role, ToolCall};

use super::{AssistantTurn, Chunk, Provider};
use crate::OrHttp;
use elmee_core::provider::{ReasoningEffort, RequestMetrics};

pub struct OpenAiCompatible {
    client: Client,
    base_url: String,
    api_key: Option<String>,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    context: Option<std::rc::Rc<crate::SessionContext>>,
    ollama: bool,
}

impl OpenAiCompatible {
    pub fn new(base_url: String, api_key: Option<String>, model: String) -> Self {
        Self {
            client: super::http_client(),
            base_url,
            api_key,
            model,
            reasoning_effort: None,
            context: None,
            ollama: false,
        }
    }

    pub fn with_context(mut self, context: std::rc::Rc<crate::SessionContext>) -> Self {
        self.context = Some(context);
        self
    }

    pub(crate) fn with_ollama(mut self, ollama: bool) -> Self {
        self.ollama = ollama;
        self
    }

    fn compat_key(&self) -> (String, String) {
        (self.base_url.clone(), self.model.clone())
    }
}

/// Wire compatibility flags learned per `(base_url, model)` only after a
/// degraded retry actually succeeds — unsettled failures never teach.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct WireCompat {
    drop_prompt_cache_key: bool,
    drop_reasoning_effort: bool,
    drop_stream_options: bool,
    drop_chat_template_kwargs: bool,
    alternating_turns: bool,
    no_ollama_native: bool,
}

fn wire_compat(key: &(String, String)) -> WireCompat {
    static TABLE: std::sync::OnceLock<Mutex<HashMap<(String, String), WireCompat>>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(Default::default).lock().unwrap().get(key).copied().unwrap_or_default()
}

fn remember_wire_compat(key: (String, String), compat: WireCompat) {
    static TABLE: std::sync::OnceLock<Mutex<HashMap<(String, String), WireCompat>>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(Default::default).lock().unwrap().insert(key, compat);
}

fn is_loopback(url: &str) -> bool {
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or_default();
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.split(']').next())
        .unwrap_or_else(|| host.split(':').next().unwrap_or(host));
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

#[elmee_core::async_trait(?Send)]
impl Provider for OpenAiCompatible {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[serde_json::Value],
        on_text: &mut (dyn for<'chunk> FnMut(Chunk<'chunk>) + Send),
    ) -> Result<AssistantTurn> {
        let key = self.compat_key();
        let mut compat = wire_compat(&key);
        let initial = compat;

        // Native Ollama `/api/chat` enforces `truncate: false` so an oversized
        // prompt triggers compaction instead of silently cutting off the front.
        if self.ollama && !compat.no_ollama_native {
            let req = crate::ollama::Request {
                base_url: &self.base_url,
                api_key: self.api_key.as_deref(),
                model: &self.model,
                messages,
                tools,
                reasoning_effort: self.reasoning_effort,
            };
            match crate::ollama::complete(&self.client, &req, on_text).await {
                Err(Error::Refused { status: 404, .. }) => {
                    compat.no_ollama_native = true;
                    remember_wire_compat(key.clone(), compat);
                }
                result => return result,
            }
        }

        // Up to 5 wire-compatibility repairs on 400 (role alternation or
        // unsupported optional fields), learned only once a request succeeds.
        let current_turn_start = messages
            .iter()
            .rposition(|message| {
                matches!(message.role, Role::User)
                    && message.origin == elmee_core::message::MessageOrigin::User
            })
            .unwrap_or(0);
        for _ in 0..6 {
            let mut wire: Vec<Value> = messages
                .iter()
                .enumerate()
                .map(|(index, message)| wire_message(message, index > current_turn_start))
                .collect();
            if compat.alternating_turns {
                wire = alternating_turns(wire);
            }
            if self.model.starts_with("anthropic/") || self.model.starts_with("claude-") {
                apply_anthropic_cache_breakpoints(&mut wire);
            }
            let mut body = json!({
                "model": self.model,
                "messages": wire,
                "stream": true,
            });
            if !tools.is_empty() {
                body["tools"] = json!(tools);
                body["tool_choice"] = json!("auto");
            }
            if !compat.drop_stream_options {
                body["stream_options"] = json!({"include_usage": true});
            }
            if !compat.drop_prompt_cache_key
                && let Some(context) = &self.context
                && !is_loopback(&self.base_url)
            {
                body["prompt_cache_key"] = json!(context.key());
            }
            if let Some(effort) = self.reasoning_effort {
                if !compat.drop_reasoning_effort {
                    body["reasoning_effort"] = json!(effort.as_str());
                }
                if effort == ReasoningEffort::None
                    && !compat.drop_chat_template_kwargs
                    && is_loopback(&self.base_url)
                {
                    body["chat_template_kwargs"] = json!({"enable_thinking": false});
                }
            }
            let mut request = self.client.post(format!("{}/chat/completions", self.base_url)).json(&body);
            if let Some(key) = &self.api_key {
                request = request.bearer_auth(key);
            }

            let response = match super::accepted(request.send().await.or_http()?).await {
                Ok(accepted) => accepted,
                Err(Error::Refused { status: status @ (400 | 422), body, retry_after }) => {
                    if degrade_wire(&body, &mut compat) {
                        continue;
                    }
                    return Err(Error::Refused { status, body, retry_after });
                }
                Err(error) => return Err(error),
            };
            if compat != initial {
                remember_wire_compat(key, compat);
            }
            let (response, is_stream) = response;
            let headers = response.headers().clone();
            let mut turn = if is_stream {
                read_stream(response, &self.model, on_text).await?
            } else {
                let body = response.text().await.or_http()?;
                let response: ApiResponse<ChatChoice> = serde_json::from_str(&body)?;
                crate::warn_model_substitution(&self.model, response.model.as_deref());
                let choice = response
                    .choices
                    .into_iter()
                    .next()
                    .ok_or_else(|| Error::Provider("provider returned no choices".into()))?;
                let mut message = choice.message.into_turn();
                if choice.finish_reason.as_deref() == Some("length") {
                    drop_truncated_calls(&mut message.tool_calls);
                    if message.content.as_deref().unwrap_or_default().is_empty()
                        && message.tool_calls.is_empty()
                    {
                        return Err(Error::Provider(
                            "model exhausted its output token limit while reasoning before answering; \
                             retry or lower reasoning effort"
                                .into(),
                        ));
                    }
                }
                if let Some(content) = message.content.as_deref() {
                    on_text(Chunk::Text(content));
                }
                (message.tokens, message.metrics) = reported(response.usage);
                message
            };
            crate::attach_quota(&mut turn.metrics, &headers);
            return Ok(turn);
        }
        Err(Error::Provider("provider rejected request after wire compatibility retries".into()))
    }

    fn set_model(&mut self, model: String) {
        self.model = model;
    }

    fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.reasoning_effort = effort;
    }

    fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort
    }

    async fn list_models(&self) -> Result<Vec<crate::Model>> {
        let mut request = self.client.get(format!("{}/models", self.base_url));
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let (response, _) = super::accepted(request.send().await.or_http()?).await?;
        let body: serde_json::Value = serde_json::from_str(&response.text().await.or_http()?)?;
        Ok(super::model_ids(&body))
    }
}

/// The neutral `Message` projected to OpenAI Chat Completions, preserving
/// `reasoning_content` on assistant turns within the active user turn so
/// DeepSeek / Qwen / GLM models keep multi-step tool CoT without accumulating
/// stale reasoning across older user turns.
fn wire_message(message: &Message, include_thinking: bool) -> Value {
    let mut value = json!({"role": message.role});
    if message.images.is_empty() {
        if let Some(content) = &message.content {
            value["content"] = json!(content);
        }
    } else {
        let mut parts = vec![json!({"type": "text", "text": message.content.clone().unwrap_or_default()})];
        parts.extend(
            message
                .images
                .iter()
                .map(|image| json!({"type": "image_url", "image_url": {"url": image.data_url()}})),
        );
        value["content"] = json!(parts);
    }
    if include_thinking
        && matches!(message.role, Role::Assistant)
        && let Some(thought) = message
            .thinking
            .iter()
            .find(|item| item.get("type").and_then(Value::as_str) == Some("reasoning_content"))
            .and_then(|item| item.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
    {
        value["reasoning_content"] = json!(thought);
    }
    if !message.tool_calls.is_empty() {
        value["tool_calls"] = json!(message.tool_calls);
    }
    if let Some(id) = &message.tool_call_id {
        value["tool_call_id"] = json!(id);
    }
    value
}

/// Place ephemeral prompt-cache breakpoints on system and rolling latest
/// user/tool messages for Anthropic models routed through OpenRouter.
fn apply_anthropic_cache_breakpoints(wire: &mut [Value]) {
    let mark = |message: &mut Value| {
        if let Some(text) = message.get("content").and_then(Value::as_str).map(str::to_owned)
            && !text.is_empty()
        {
            message["content"] = json!([{
                "type": "text",
                "text": text,
                "cache_control": { "type": "ephemeral" }
            }]);
        } else if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut)
            && let Some(last) = parts.last_mut()
            && let Some(object) = last.as_object_mut()
        {
            object.insert("cache_control".into(), json!({ "type": "ephemeral" }));
        }
    };
    if let Some(system) = wire.iter_mut().find(|message| message["role"] == "system") {
        mark(system);
    }
    if let Some(rolling) = wire.iter_mut().rev().find(|message| {
        matches!(message["role"].as_str(), Some("user" | "tool"))
            && message.get("content").is_some_and(|c| !c.is_null() && c.as_str() != Some(""))
    }) {
        mark(rolling);
    }
}

/// Satisfy strict local GGUF/Mistral chat templates that reject consecutive
/// `system` or `user` turns, a `user` turn immediately after a `tool` result,
/// or an `assistant` turn immediately after `system`.
fn alternating_turns(wire: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(wire.len());
    for message in wire {
        let role = message["role"].as_str().unwrap_or_default();
        if let Some(prev) = out.last_mut() {
            match (prev["role"].as_str(), role) {
                (Some("system"), "system") | (Some("user"), "user") => {
                    if let (Some(a), Some(b)) = (
                        prev.get("content").and_then(Value::as_str),
                        message.get("content").and_then(Value::as_str),
                    ) {
                        prev["content"] = json!(format!("{a}\n\n---\n\n{b}"));
                        continue;
                    }
                    if role == "user" {
                        out.push(json!({ "role": "assistant", "content": " " }));
                    }
                }
                (Some("tool"), "user") => {
                    out.push(json!({ "role": "assistant", "content": " " }));
                }
                (Some("system"), "assistant") => {
                    out.push(json!({ "role": "user", "content": "Continue." }));
                }
                _ => {}
            }
        }
        out.push(message);
    }
    out
}

fn degrade_wire(detail: &str, compat: &mut WireCompat) -> bool {
    let lower = detail.to_ascii_lowercase();
    if !compat.drop_prompt_cache_key && lower.contains("prompt_cache_key") {
        compat.drop_prompt_cache_key = true;
        return true;
    }
    if !compat.drop_reasoning_effort && lower.contains("reasoning_effort") {
        compat.drop_reasoning_effort = true;
        return true;
    }
    if !compat.drop_stream_options && lower.contains("stream_options") {
        compat.drop_stream_options = true;
        return true;
    }
    if !compat.drop_chat_template_kwargs && lower.contains("chat_template_kwargs") {
        compat.drop_chat_template_kwargs = true;
        return true;
    }
    if !compat.alternating_turns
        && ["alternate", "user/assistant", "roles must", "consecutive user", "conversation roles"]
            .iter()
            .any(|needle| lower.contains(needle))
    {
        compat.alternating_turns = true;
        return true;
    }
    false
}

/// A call whose arguments the token cap cut mid-JSON is a call nobody meant to
/// make; the text of the turn survives.
fn drop_truncated_calls(calls: &mut Vec<ToolCall>) {
    calls.retain(|call| serde_json::from_str::<serde_json::Value>(&call.function.arguments).is_ok());
}

async fn read_stream<F>(
    response: reqwest::Response,
    requested_model: &str,
    on_text: &mut F,
) -> Result<AssistantTurn>
where
    F: FnMut(Chunk<'_>) + Send + ?Sized,
{
    let mut content = String::new();
    let mut thinking = String::new();
    let mut calls: Vec<ToolCallBuilder> = Vec::new();
    let mut usage = None;
    let mut finish = None;
    let mut served_model = None;
    let stream_result = super::read_events(response, |line| {
        process_sse_line(
            line,
            &mut content,
            &mut thinking,
            &mut calls,
            &mut usage,
            &mut finish,
            &mut served_model,
            on_text,
        )
    })
    .await;
    // Some local OpenAI-compatible servers close the SSE response cleanly right
    // after emitting `finish_reason` without sending a trailing `data: [DONE]`.
    if let Err(error) = stream_result
        && finish.is_none()
    {
        return Err(error);
    }

    crate::warn_model_substitution(requested_model, served_model.as_deref());
    let mut tool_calls: Vec<ToolCall> = calls
        .into_iter()
        .enumerate()
        .filter(|(_, call)| !call.name.is_empty())
        .map(|(index, call)| ToolCall {
            id: call.id.unwrap_or_else(|| format!("call_{index}")),
            kind: call.kind.unwrap_or_else(|| "function".into()),
            function: FunctionCall { name: call.name, arguments: call.arguments },
        })
        .collect();
    if finish.as_deref() == Some("length") {
        drop_truncated_calls(&mut tool_calls);
        if content.is_empty() && tool_calls.is_empty() {
            return Err(Error::Provider(
                "model exhausted its output token limit while reasoning before answering; \
                 retry or lower reasoning effort"
                    .into(),
            ));
        }
    }
    let (tokens, metrics) = reported(usage);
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

#[allow(clippy::too_many_arguments)]
fn process_sse_line<F>(
    line: &[u8],
    content: &mut String,
    thinking: &mut String,
    calls: &mut Vec<ToolCallBuilder>,
    usage: &mut Option<Usage>,
    finish: &mut Option<String>,
    served_model: &mut Option<String>,
    on_text: &mut F,
) -> Result<ControlFlow<()>>
where
    F: FnMut(Chunk<'_>) + ?Sized,
{
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(data) = line.strip_prefix(b"data:") else {
        return Ok(ControlFlow::Continue(()));
    };
    let data = data.strip_prefix(b" ").unwrap_or(data);
    // `[DONE]` is this API's last word; whatever the connection does after it
    // is not part of the answer.
    if data == b"[DONE]" {
        return Ok(ControlFlow::Break(()));
    }
    if data.is_empty() {
        return Ok(ControlFlow::Continue(()));
    }
    let value: serde_json::Value = serde_json::from_slice(data)?;
    if let Some(error) = value.get("error") {
        let detail =
            error.get("message").and_then(serde_json::Value::as_str).unwrap_or("provider stream error");
        return Err(crate::stream_refusal(detail.to_owned()));
    }
    let event: ApiResponse<StreamChoice> = serde_json::from_value(value)?;
    if served_model.is_none() && event.model.is_some() {
        *served_model = event.model;
    }
    if event.usage.is_some() {
        *usage = event.usage;
    }
    for choice in event.choices {
        if let Some(reason) = choice.finish_reason {
            *finish = Some(reason);
        }
        if let Some(thought) = choice.delta.reasoning_content.or(choice.delta.reasoning) {
            on_text(Chunk::Reasoning(&thought));
            thinking.push_str(&thought);
        }
        if let Some(text) = choice.delta.content {
            on_text(Chunk::Text(&text));
            content.push_str(&text);
        }
        for fragment in choice.delta.tool_calls {
            while calls.len() <= fragment.index {
                calls.push(ToolCallBuilder::default());
            }
            let call = &mut calls[fragment.index];
            if let Some(id) = fragment.id {
                call.id = Some(id);
            }
            if let Some(kind) = fragment.kind {
                call.kind = Some(kind);
            }
            if let Some(function) = fragment.function {
                if let Some(name) = function.name {
                    call.name.push_str(&name);
                }
                if let Some(arguments) = function.arguments {
                    match arguments {
                        serde_json::Value::String(value) => call.arguments.push_str(&value),
                        value => call.arguments.push_str(&serde_json::to_string(&value)?),
                    }
                }
            }
        }
    }
    Ok(ControlFlow::Continue(()))
}

#[derive(Default)]
struct ToolCallBuilder {
    id: Option<String>,
    kind: Option<String>,
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct ApiResponse<T> {
    model: Option<String>,
    #[serde(default = "Vec::new")]
    choices: Vec<T>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    cached_tokens: Option<u64>,
}

fn reported(usage: Option<Usage>) -> ((u64, u64), Option<RequestMetrics>) {
    let Some(usage) = usage else { return ((0, 0), None) };
    let cached = usage.prompt_tokens_details.and_then(|details| details.cached_tokens);
    ((usage.prompt_tokens, usage.completion_tokens), super::cache_hits(cached))
}

#[derive(Deserialize)]
struct StreamChoice {
    delta: StreamDelta,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct StreamDelta {
    content: Option<String>,
    /// What the model was working out before it answered.
    ///
    /// Not part of the OpenAI schema, and read anyway because every
    /// OpenAI-compatible endpoint that has thinking models put it here:
    /// `reasoning_content` in DeepSeek, vLLM, SGLang, Ollama and most
    /// gateways, `reasoning` in a few others. Without it a local reasoning
    /// model is a run of tool calls with nothing saying why — which is
    /// exactly what it looked like.
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCallFragment>,
}

#[derive(Deserialize)]
struct ToolCallFragment {
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<FunctionFragment>,
}

#[derive(Deserialize)]
struct FunctionFragment {
    name: Option<String>,
    arguments: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChatMessage {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
}

impl ChatMessage {
    fn into_turn(self) -> AssistantTurn {
        let thought = self.reasoning_content.or(self.reasoning).filter(|text| !text.is_empty());
        AssistantTurn {
            content: self.content,
            tool_calls: self.tool_calls,
            thinking: thought
                .map(|text| vec![json!({ "type": "reasoning_content", "text": text })])
                .unwrap_or_default(),
            tokens: (0, 0),
            metrics: None,
        }
    }
}

#[cfg(test)]
mod tests {
    /// Thinking models on an OpenAI-compatible endpoint put their working in a
    /// field OpenAI never specified, and every one of them picked a different
    /// one of two names. Reading neither made a local reasoning model a run of
    /// tool calls with nothing saying why.
    #[test]
    fn reasoning_is_read_under_either_name_the_ecosystem_uses() {
        for field in ["reasoning_content", "reasoning"] {
            let delta: StreamDelta =
                serde_json::from_str(&format!(r#"{{"{field}": "weighing two options"}}"#)).unwrap();
            let thought = delta.reasoning_content.or(delta.reasoning);
            assert_eq!(thought.as_deref(), Some("weighing two options"), "{field}");
        }
        // And a delta with neither is still an ordinary delta.
        let plain: StreamDelta = serde_json::from_str(r#"{"content": "hello"}"#).unwrap();
        assert!(plain.reasoning_content.is_none() && plain.reasoning.is_none());
    }

    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    use super::*;

    #[tokio::test]
    async fn calls_openai_compatible_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 8192];
            let size = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.starts_with("POST /v1/chat/completions"));
            assert!(request.contains(r#""reasoning_effort":"high""#), "{request}");

            let body = r#"{"choices":[{"message":{"content":"hello","tool_calls":[]}}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let mut provider = OpenAiCompatible::new(format!("http://{address}/v1"), None, "test-model".into());
        provider.set_reasoning_effort(Some(ReasoningEffort::High));
        let mut streamed = String::new();
        let turn = provider
            .complete(&[Message::user("hi")], &[], &mut |chunk| {
                if let Chunk::Text(text) = chunk {
                    streamed.push_str(text)
                }
            })
            .await
            .unwrap();
        assert_eq!(turn.content.as_deref(), Some("hello"));
        assert_eq!(streamed, "hello");
        server.join().unwrap();
    }

    /// The neutral `Message` used to be serialized verbatim, so another
    /// vendor's thinking blocks and internal bookkeeping rode along on a wire
    /// that never defined them.
    #[test]
    fn wire_messages_carry_no_foreign_thinking_or_internal_metadata() {
        let mut message = Message::assistant_text("hi");
        message.thinking = vec![json!({"type":"thinking","thinking":"hm","signature":"sig"})];
        message.origin = elmee_core::message::MessageOrigin::Background;
        message.event_id = Some("e1".into());
        message.tool_calls = vec![ToolCall::new("c1", "read", "{}")];
        let value = wire_message(&message, true);
        assert_eq!(value["role"], "assistant");
        assert_eq!(value["content"], "hi");
        assert_eq!(value["tool_calls"][0]["type"], "function");
        for foreign in ["thinking", "origin", "event_id", "images"] {
            assert!(value.get(foreign).is_none(), "{foreign} is not chat-completions wire: {value}");
        }
    }

    /// `finish_reason: "length"` means the token cap spoke last: a call whose
    /// arguments it cut mid-JSON is dropped, the text and any call that closed
    /// its JSON are kept, and the turn is not an error.
    #[tokio::test]
    async fn a_call_cut_by_the_length_cap_is_dropped_and_the_text_kept() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 8192];
            let _ = stream.read(&mut request);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"so far\",\"tool_calls\":[",
                "{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"ls\",\"arguments\":\"{}\"}},",
                "{\"index\":1,\"id\":\"c2\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });

        let provider = OpenAiCompatible::new(format!("http://{address}/v1"), None, "test-model".into());
        let turn = provider.complete(&[Message::user("hi")], &[], &mut |_| {}).await.unwrap();
        assert_eq!(turn.content.as_deref(), Some("so far"), "text truncation is not an error");
        let names: Vec<&str> = turn.tool_calls.iter().map(|call| call.function.name.as_str()).collect();
        assert_eq!(names, ["ls"], "the cut call goes, the complete one stays");
        server.join().unwrap();
    }

    /// A 401 used to be parsed as a catalogue with no models in it.
    #[tokio::test]
    async fn an_unauthorized_catalogue_is_an_error_not_an_empty_list() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 8192];
            let _ = stream.read(&mut request);
            let body = r#"{"error":{"message":"bad key"}}"#;
            write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let provider = OpenAiCompatible::new(format!("http://{address}/v1"), None, "m".into());
        let error = provider.list_models().await.unwrap_err();
        assert!(
            matches!(error, Error::Refused { status: 401, ref body, .. } if body.contains("bad key")),
            "{error}"
        );
        server.join().unwrap();
    }

    #[test]
    fn assembles_streamed_text_and_tool_calls() {
        let mut content = String::new();
        let mut thinking = String::new();
        let mut calls = Vec::new();
        let mut streamed = String::new();
        let mut usage = None;
        let mut finish = None;
        let mut served = None;
        let _ = process_sse_line(
            br#"data: {"choices":[{"delta":{"reasoning_content":"step 1","content":"Hi ","tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"re","arguments":"{\"pa"}}]}}]}"#,
            &mut content,
            &mut thinking,
            &mut calls,
            &mut usage,
            &mut finish,
            &mut served,
            &mut |chunk| if let Chunk::Text(text) = chunk { streamed.push_str(text) },
        )
        .unwrap();
        let _ = process_sse_line(
            br#"data: {"choices":[{"delta":{"content":"there","tool_calls":[{"index":0,"function":{"name":"ad","arguments":"th\":\"x\"}"}}]}}],"usage":{"prompt_tokens":7,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":5}}}"#,
            &mut content,
            &mut thinking,
            &mut calls,
            &mut usage,
            &mut finish,
            &mut served,
            &mut |chunk| if let Chunk::Text(text) = chunk { streamed.push_str(text) },
        )
        .unwrap();
        let (tokens, metrics) = reported(usage);
        assert_eq!(tokens, (7, 3));
        assert_eq!(metrics.and_then(|metrics| metrics.cached_input_tokens), Some(5));
        assert!(
            reported(serde_json::from_str(r#"{"prompt_tokens":7}"#).ok()).1.is_none(),
            "silence is not zero"
        );

        assert_eq!(content, "Hi there");
        assert_eq!(thinking, "step 1");
        assert_eq!(streamed, content);
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].arguments, r#"{"path":"x"}"#);
    }

    #[test]
    fn reasoning_content_is_echoed_back_on_assistant_turns() {
        let mut msg = Message::assistant_text("answer");
        msg.thinking = vec![json!({ "type": "reasoning_content", "text": "chain of thought" })];
        let wire = wire_message(&msg, true);
        assert_eq!(wire["reasoning_content"], "chain of thought");
        assert!(wire_message(&msg, false).get("reasoning_content").is_none());
    }

    #[test]
    fn alternating_turns_merges_consecutive_users_and_bridges_tool_to_user() {
        let wire = alternating_turns(vec![
            json!({ "role": "user", "content": "one" }),
            json!({ "role": "user", "content": "two" }),
            json!({ "role": "tool", "content": "ok", "tool_call_id": "1" }),
            json!({ "role": "user", "content": "next" }),
        ]);
        assert_eq!(wire[0]["content"], "one\n\n---\n\ntwo");
        assert_eq!(wire[1]["role"], "tool");
        assert_eq!(wire[2]["role"], "assistant");
        assert_eq!(wire[2]["content"], " ");
        assert_eq!(wire[3]["role"], "user");
    }

    #[test]
    fn anthropic_models_receive_system_and_rolling_cache_breakpoints() {
        let mut wire = vec![
            json!({ "role": "system", "content": "sys" }),
            json!({ "role": "user", "content": "first" }),
            json!({ "role": "assistant", "content": "ok" }),
            json!({ "role": "user", "content": "second" }),
        ];
        apply_anthropic_cache_breakpoints(&mut wire);
        assert_eq!(wire[0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(wire[3]["content"][0]["cache_control"]["type"], "ephemeral");
        assert!(wire[1]["content"].is_string());
    }
}
