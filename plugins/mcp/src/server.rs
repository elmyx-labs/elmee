//! One connected server: its transport, the handshake, full-duplex requests,
//! push notifications, and the bounded reading of what it sends back.

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::{Mutex as AsyncMutex, oneshot};

use super::*;
use crate::tasks::{CreatedTask, Tracker};

/// A server's own diagnostics, kept to a bound and read only when something
/// goes wrong. Draining continuously matters even when nobody is looking: a
/// server whose stderr pipe fills up stops.
#[derive(Clone, Default)]
pub(super) struct Diagnostics(Arc<Mutex<String>>);

impl Diagnostics {
    /// The drain runs as its own task, but its handle goes back to the server
    /// that owns the pipe: a lifetime with no owner is an orphan, even one
    /// that would have ended on its own.
    fn drain(
        &self,
        stream: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let kept = self.0.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut kept = kept.lock().expect("diagnostics lock");
                kept.push_str(&line);
                kept.push('\n');
                if kept.len() > MAX_DIAGNOSTICS {
                    let trimmed = elmee_core::text::tail(&kept, MAX_DIAGNOSTICS).to_owned();
                    *kept = trimmed;
                }
            }
        })
    }

    pub(super) fn tail(&self) -> String {
        self.0.lock().map(|kept| kept.trim_end().to_owned()).unwrap_or_default()
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

/// Shared, Send-capable JSON-RPC client for `stdio` and Streamable HTTP
/// servers so both foreground tool calls and background task watchers share one
/// connection without blocking each other.
#[derive(Clone)]
pub(crate) struct RpcClient {
    inner: RpcTransport,
    next_id: Arc<AtomicU64>,
    timeout: Duration,
    version: Arc<Mutex<String>>,
}

#[derive(Clone)]
enum RpcTransport {
    Stdio {
        stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
        pending: PendingMap,
    },
    Http {
        client: reqwest::Client,
        url: String,
        headers: Vec<(String, String)>,
        session: Arc<Mutex<Option<String>>>,
    },
}

impl RpcClient {
    fn set_version(&self, version: &str) {
        if let Ok(mut current) = self.version.lock() {
            *current = version.to_owned();
        }
    }

    fn current_version(&self) -> String {
        self.version.lock().map(|value| value.clone()).unwrap_or_default()
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        match &self.inner {
            RpcTransport::Http { .. } => {
                let reply = self.post(&message, true).await?;
                answer_of(reply, method)
            }
            RpcTransport::Stdio { stdin, pending } => {
                let (tx, rx) = oneshot::channel();
                pending.lock().expect("pending lock").insert(id, tx);
                if let Err(error) = write_stdio(stdin, &message).await {
                    pending.lock().expect("pending lock").remove(&id);
                    return Err(error);
                }
                match tokio::time::timeout(self.timeout, rx).await {
                    Ok(Ok(Ok(reply))) => answer_of(reply, method),
                    Ok(Ok(Err(error))) => Err(error),
                    Ok(Err(_)) => Err(Error::Provider("MCP server closed stdout".into())),
                    Err(_) => {
                        pending.lock().expect("pending lock").remove(&id);
                        Err(self.late())
                    }
                }
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        match &self.inner {
            RpcTransport::Http { .. } => self.post(&message, false).await.map(|_| ()),
            RpcTransport::Stdio { stdin, .. } => write_stdio(stdin, &message).await,
        }
    }

    /// Open a best-effort `subscriptions/listen` push stream over HTTP SSE (MCP
    /// `2026-07-28`), forwarding server-initiated notifications into `tracker`.
    fn spawn_http_listener(&self, tracker: Arc<Tracker>) -> Option<tokio::task::JoinHandle<()>> {
        let RpcTransport::Http { client, url, headers, session } = &self.inner else {
            return None;
        };
        let (client, url, headers, session) = (client.clone(), url.clone(), headers.clone(), session.clone());
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let version = self.current_version();
        Some(tokio::spawn(async move {
            let message = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "subscriptions/listen",
                "params": { "notifications": ["notifications/tasks/status"] },
            });
            let mut request = client
                .post(&url)
                .header("Content-Type", "application/json")
                .header("Accept", "text/event-stream, application/json")
                .header("MCP-Protocol-Version", &version)
                .header("Mcp-Method", "subscriptions/listen");
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            if let Some(session_id) = session.lock().ok().and_then(|s| s.clone()) {
                request = request.header("Mcp-Session-Id", session_id);
            }
            let Ok(response) = request.json(&message).send().await else { return };
            if !response.status().is_success() {
                return;
            }
            let streaming = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("text/event-stream"));
            if !streaming {
                return;
            }
            let _ = stream_notifications(response, &tracker).await;
        }))
    }

    /// One Streamable HTTP exchange: post the message, and take the reply from
    /// whichever of the two shapes the server chose to answer in.
    async fn post(&self, message: &Value, expect_reply: bool) -> Result<Value> {
        let RpcTransport::Http { client, url, headers, session } = &self.inner else {
            return Err(Error::Provider("not an HTTP transport".into()));
        };
        let version = self.current_version();
        let mut request = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", &version);
        if version == STATELESS_VERSION
            && let Some(method) = message.get("method").and_then(Value::as_str)
        {
            request = request.header("Mcp-Method", method);
            if method == "tools/call"
                && let Some(tool) = message.pointer("/params/name").and_then(Value::as_str)
            {
                request = request.header("Mcp-Name", tool);
            }
        }
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(session_id) = session.lock().ok().and_then(|s| s.clone()) {
            request = request.header("Mcp-Session-Id", session_id);
        }
        let response = tokio::time::timeout(self.timeout, request.json(message).send())
            .await
            .map_err(|_| self.late())?
            .or_http()?;
        // Handed out on initialize and required on everything after it for
        // stateful revisions; harmlessly absent on stateless 2026-07-28 servers.
        if let Some(issued) = response.headers().get("mcp-session-id").and_then(|value| value.to_str().ok())
            && let Ok(mut slot) = session.lock()
        {
            *slot = Some(issued.to_owned());
        }
        if !response.status().is_success() {
            let status = response.status();
            let body = read_body(response, MAX_MCP_FRAME).await.unwrap_or_default();
            return Err(Error::Provider(format!(
                "MCP server answered {status}: {}",
                elmee_core::text::clip(&String::from_utf8_lossy(&body), 512)
            )));
        }
        if !expect_reply {
            return Ok(Value::Null);
        }
        let streaming = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        if streaming {
            tokio::time::timeout(self.timeout, read_events(response, &id)).await.map_err(|_| self.late())?
        } else {
            Ok(serde_json::from_slice(&read_body(response, MAX_MCP_FRAME).await?)?)
        }
    }

    fn late(&self) -> Error {
        Error::Provider(format!("MCP server did not respond within {} seconds", self.timeout.as_secs()))
    }
}

async fn write_stdio(stdin: &Arc<AsyncMutex<Option<ChildStdin>>>, value: &Value) -> Result<()> {
    let mut encoded = serde_json::to_vec(value)?;
    encoded.push(b'\n');
    let mut guard = stdin.lock().await;
    let Some(stdin) = guard.as_mut() else {
        return Err(Error::Provider("MCP server stdin is closed".into()));
    };
    stdin.write_all(&encoded).await?;
    stdin.flush().await?;
    Ok(())
}

pub(super) enum Transport {
    /// A child process speaking JSON-RPC over its own pipes, read continuously
    /// by `reader` so server-initiated notifications arrive even when idle.
    Stdio {
        child: Option<Child>,
        rpc: RpcClient,
        reader: tokio::task::JoinHandle<()>,
        listener: Option<tokio::task::JoinHandle<()>>,
    },
    /// Streamable HTTP: one POST per message, answered either with a JSON body
    /// or with an event stream, plus an optional `subscriptions/listen` stream.
    Http { rpc: RpcClient, listener: Option<tokio::task::JoinHandle<()>> },
    /// The application that embeds the agent, asked directly. Each request
    /// says who is asking, since nothing was said once at the start.
    Channel(Channel),
}

pub(super) struct McpServer {
    pub(super) name: String,
    transport: Transport,
    timeout: Duration,
    pub(super) diagnostics: Diagnostics,
    /// The stderr drain, owned so it ends when the server does.
    drain: Option<tokio::task::JoinHandle<()>>,
    /// Whether `tools/list` was cut off at the pagination bound.
    pub(super) truncated: bool,
    /// The version both ends settled on.
    version: String,
    /// Whether the server advertised async task support (`io.modelcontextprotocol/tasks`).
    pub(super) supports_tasks: bool,
    /// Active async tasks for this server.
    tasks: Arc<Tracker>,
    /// How long a hung-up server gets to exit before it is killed.
    exit_grace: Duration,
}

impl Drop for McpServer {
    fn drop(&mut self) {
        self.tasks.cancel_all(self.rpc().cloned());
        if let Some(drain) = &self.drain {
            drain.abort();
        }
        // Hang up first and give the server a moment to leave on its own, so
        // that what it started — a browser — leaves with it. Wait on a
        // detached thread rather than blocking the current-thread ACP runtime.
        match &mut self.transport {
            Transport::Stdio { child, rpc, reader, listener } => {
                reader.abort();
                if let Some(listener) = listener.take() {
                    listener.abort();
                }
                if let RpcTransport::Stdio { stdin, .. } = &rpc.inner
                    && let Ok(mut guard) = stdin.try_lock()
                {
                    drop(guard.take());
                }
                if let Some(mut child) = child.take()
                    && child.try_wait().ok().flatten().is_none()
                {
                    let grace = self.exit_grace;
                    std::thread::spawn(move || {
                        let deadline = std::time::Instant::now() + grace;
                        while child.try_wait().ok().flatten().is_none()
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(grace / 25);
                        }
                        // Dropping `child` with `kill_on_drop(true)` kills any server still alive.
                        drop(child);
                    });
                }
            }
            Transport::Http { listener, .. } => {
                if let Some(listener) = listener.take() {
                    listener.abort();
                }
            }
            Transport::Channel(_) => {}
        }
    }
}

impl McpServer {
    pub(super) async fn start(
        cwd: &Path,
        name: &str,
        config: ServerConfig,
        events: Option<tokio::sync::mpsc::UnboundedSender<elmee_core::BackgroundEvent>>,
    ) -> Result<Self> {
        let timeout = config.timeout_ms.map_or(MCP_RESPONSE_TIMEOUT, Duration::from_millis);
        let diagnostics = Diagnostics::default();
        let tracker = Arc::new(Tracker::new(events));
        let (transport, drain) = match (&config.command, &config.url) {
            (Some(_), Some(_)) => {
                return Err(Error::Config("an MCP server has a command and a url; it takes one".into()));
            }
            (None, None) => return Err(Error::Config("an MCP server needs a command or a url".into())),
            (Some(command), None) => spawn(cwd, command, &config, timeout, &diagnostics, tracker.clone())?,
            (None, Some(url)) => (http_transport(url, &config, timeout)?, None),
        };
        let mut server = Self {
            name: name.to_owned(),
            transport,
            timeout,
            diagnostics,
            drain,
            truncated: false,
            version: MCP_PROTOCOL_VERSIONS[0].to_owned(),
            supports_tasks: false,
            tasks: tracker,
            exit_grace: Duration::from_millis(
                std::env::var("ELMEE_MCP_EXIT_GRACE_MS")
                    .ok()
                    .and_then(|ms| ms.trim().parse().ok())
                    .unwrap_or(500),
            ),
        };
        let initialized = match server
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSIONS[0],
                    // Declared rather than empty: a server asks what the client
                    // can do before it asks the client to do it, and one that is
                    // told nothing assumes nothing.
                    "capabilities": {
                        "roots": {"listChanged": false},
                        "extensions": {
                            "io.modelcontextprotocol/tasks": {
                                "list": {},
                                "cancel": {},
                                "requests": { "tools": { "call": {} } }
                            }
                        }
                    },
                    "clientInfo": {"name": "elmee", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await
        {
            Ok(initialized) => initialized,
            // The one moment a server's own diagnostics are worth most: it has
            // just died, and "closed stdout" alone reads as elmee's fault.
            Err(error) => return Err(server.explain(error).await),
        };
        let version = initialized.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
        if !MCP_PROTOCOL_VERSIONS.contains(&version) {
            return Err(Error::Provider(format!("unsupported MCP protocol version: {version}")));
        }
        server.version = version.to_owned();
        if let Some(rpc) = server.rpc() {
            rpc.set_version(version);
        }
        let capabilities = &initialized["capabilities"];
        server.supports_tasks = capabilities.pointer("/extensions/io.modelcontextprotocol~1tasks").is_some()
            || capabilities.get("tasks").is_some();
        let supports_subscriptions =
            version == STATELESS_VERSION || capabilities.get("subscriptions").is_some();
        server.notify("notifications/initialized", json!({})).await?;
        // Opt into push notifications for task updates when the server speaks
        // the subscription stream; if it declines, background `tasks/get` still works.
        if server.supports_tasks && supports_subscriptions {
            let tracker = server.tasks.clone();
            match &mut server.transport {
                Transport::Stdio { rpc, listener, .. } => {
                    let rpc = rpc.clone();
                    *listener = Some(tokio::spawn(async move {
                        let _ = rpc
                            .request(
                                "subscriptions/listen",
                                json!({ "notifications": ["notifications/tasks/status"] }),
                            )
                            .await;
                    }));
                }
                Transport::Http { rpc, listener } => {
                    *listener = rpc.spawn_http_listener(tracker);
                }
                Transport::Channel(_) => {}
            }
        }
        Ok(server)
    }

    /// A server on the other end of a channel: no process to start and no
    /// handshake to hold, which is what the stateless revision is for.
    pub(super) fn over(
        _cwd: &Path,
        name: &str,
        channel: Channel,
        events: Option<tokio::sync::mpsc::UnboundedSender<elmee_core::BackgroundEvent>>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            transport: Transport::Channel(channel),
            timeout: MCP_RESPONSE_TIMEOUT,
            diagnostics: Diagnostics::default(),
            drain: None,
            truncated: false,
            version: STATELESS_VERSION.to_owned(),
            supports_tasks: false,
            tasks: Arc::new(Tracker::new(events)),
            exit_grace: Duration::ZERO,
        }
    }

    fn rpc(&self) -> Option<&RpcClient> {
        match &self.transport {
            Transport::Stdio { rpc, .. } | Transport::Http { rpc, .. } => Some(rpc),
            Transport::Channel(_) => None,
        }
    }

    pub(super) fn track_task(&self, exposed_tool: &str, created: CreatedTask) {
        let Some(rpc) = self.rpc().cloned() else { return };
        self.tasks.watch(rpc, self.name.clone(), exposed_tool.to_owned(), created);
    }

    pub(super) fn kind(&self) -> &'static str {
        match self.transport {
            Transport::Stdio { .. } => "stdio",
            Transport::Http { .. } => "http",
            Transport::Channel(_) => "client",
        }
    }

    /// What went wrong, with what the server said about it.
    pub(super) async fn explain(&self, error: Error) -> Error {
        // A server that has just died may still have a line in flight: the
        // drain is a task, and reading its buffer the instant the pipe broke
        // loses the account of what happened. Waited for rather than slept on,
        // because a fixed pause is a race that passes on a quiet machine — the
        // first version of this caught a Python traceback once and missed the
        // same one the next run, when the package had been cached.
        let mut diagnostics = self.diagnostics.tail();
        for _ in 0..SETTLE_ATTEMPTS {
            if !diagnostics.is_empty() {
                break;
            }
            tokio::time::sleep(SETTLE_INTERVAL).await;
            diagnostics = self.diagnostics.tail();
        }
        if diagnostics.is_empty() {
            // Returned unchanged rather than rebuilt: wrapping an error in its
            // own kind again is how "provider error: provider error:" happens.
            return error;
        }
        // Rebuilt from the same kind, so the reader gets one "provider error:"
        // rather than one for every hand the message passed through.
        let cause = match error {
            Error::Provider(message) => message,
            other => other.to_string(),
        };
        Error::Provider(format!(
            "{cause}\n[{} said]\n{}",
            self.name,
            elmee_core::text::clip(&diagnostics, 2048)
        ))
    }

    pub(super) async fn list_tools(&mut self) -> Result<Vec<McpTool>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for pages in 1.. {
            let params = cursor.as_ref().map_or_else(|| json!({}), |value| json!({"cursor": value}));
            let result = self.request("tools/list", params).await?;
            let page: ToolPage = serde_json::from_value(result)?;
            tools.extend(page.tools);
            if page.next_cursor.is_some() && page.next_cursor == cursor {
                return Err(Error::Provider("MCP tools/list repeated a pagination cursor".into()));
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
            // A server that never stops paginating gets what it sent so far,
            // and the report says the list was cut, so nothing vanishes silently.
            if pages == MAX_TOOL_PAGES {
                self.truncated = true;
                break;
            }
        }
        Ok(tools)
    }

    pub(super) async fn request(&mut self, method: &str, mut params: Value) -> Result<Value> {
        if let Transport::Channel(channel) = &self.transport {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": self.version,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {"name": "elmee", "version": env!("CARGO_PKG_VERSION")},
            });
            let asked = channel(method.to_owned(), params);
            return tokio::time::timeout(self.timeout, asked).await.map_err(|_| {
                Error::Provider(format!(
                    "MCP server did not respond within {} seconds",
                    self.timeout.as_secs()
                ))
            })?;
        }
        self.rpc().expect("non-channel server has rpc client").request(method, params).await
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        match self.rpc() {
            Some(rpc) => rpc.notify(method, params).await,
            None => Ok(()),
        }
    }
}

/// What elmee says when a server asks it for something.
///
/// Only one question has an answer: where the work is. A filesystem server
/// that knows the project root confines itself to it, which is the same
/// boundary everything else here respects. The rest are refused explicitly,
/// because a server left waiting is a turn that never ends.
fn answer(root: &Path, method: &str, id: Value) -> Value {
    if method == "roots/list" {
        return json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"roots": [{
                "uri": format!("file://{}", root.display()),
                "name": root.file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
            }]}
        });
    }
    json!({
        "jsonrpc": "2.0", "id": id,
        "error": {"code": -32601, "message": format!("{method} is not supported by elmee")}
    })
}

/// A JSON-RPC reply, as either the result it carries or the error it reports.
fn answer_of(message: Value, method: &str) -> Result<Value> {
    if let Some(error) = message.get("error") {
        return Err(Error::Provider(format!("MCP {method}: {error}")));
    }
    message.get("result").cloned().ok_or_else(|| Error::Provider(format!("MCP {method} returned no result")))
}

fn spawn(
    cwd: &Path,
    command: &str,
    config: &ServerConfig,
    timeout: Duration,
    diagnostics: &Diagnostics,
    tracker: Arc<Tracker>,
) -> Result<(Transport, Option<tokio::task::JoinHandle<()>>)> {
    let program: OsString =
        if command.contains('/') { cwd.join(command).into_os_string() } else { command.into() };
    let mut command = Command::new(program);
    elmee_plugin_process::env::apply(command.as_std_mut());
    // Strip credential-shaped variables inherited from the terminal (or overlay)
    // before applying the server's declared `env`, so a server only receives the
    // secrets its configuration explicitly hands it.
    for (name, _) in std::env::vars() {
        if looks_like_credential(&name) {
            command.env_remove(&name);
        }
    }
    for (name, _) in elmee_plugin_process::env::overlay() {
        if looks_like_credential(&name) {
            command.env_remove(&name);
        }
    }
    command.envs(config.env.iter().map(|(name, value)| (name.clone(), expand(value))));
    let mut child = command
        .args(&config.args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = Arc::new(AsyncMutex::new(Some(
        child.stdin.take().ok_or_else(|| Error::Provider("MCP server has no stdin".into()))?,
    )));
    let stdout = child.stdout.take().ok_or_else(|| Error::Provider("MCP server has no stdout".into()))?;
    let drain = child.stderr.take().map(|stderr| diagnostics.drain(stderr));
    let pending: PendingMap = Arc::default();
    let reader = {
        let stdin = stdin.clone();
        let pending = pending.clone();
        let root = cwd.to_owned();
        tokio::spawn(async move {
            let mut stdout = BufReader::new(stdout);
            loop {
                match read_frame(&mut stdout, MAX_MCP_FRAME).await {
                    Ok(line) => {
                        let Ok(message) = serde_json::from_slice::<Value>(&line) else { continue };
                        if let Some(server_method) = message.get("method").and_then(Value::as_str) {
                            if let Some(request_id) = message.get("id").cloned() {
                                let reply = answer(&root, server_method, request_id);
                                let _ = write_stdio(&stdin, &reply).await;
                            } else {
                                tracker.on_notification(&message);
                            }
                            continue;
                        }
                        if let Some(id) = message.get("id").and_then(Value::as_u64) {
                            let waiter = pending.lock().expect("pending lock").remove(&id);
                            if let Some(waiter) = waiter {
                                let _ = waiter.send(Ok(message));
                            }
                        }
                    }
                    Err(error) => {
                        let reason = error.to_string();
                        let waiters: Vec<_> =
                            pending.lock().expect("pending lock").drain().map(|(_, tx)| tx).collect();
                        for waiter in waiters {
                            let _ = waiter.send(Err(Error::Provider(reason.clone())));
                        }
                        break;
                    }
                }
            }
        })
    };
    let rpc = RpcClient {
        inner: RpcTransport::Stdio { stdin, pending },
        next_id: Arc::new(AtomicU64::new(1)),
        timeout,
        version: Arc::new(Mutex::new(MCP_PROTOCOL_VERSIONS[0].to_owned())),
    };
    Ok((Transport::Stdio { child: Some(child), rpc, reader, listener: None }, drain))
}

#[cfg(test)]
pub(super) fn http(url: &str, config: &ServerConfig) -> Result<Transport> {
    http_transport(url, config, MCP_RESPONSE_TIMEOUT)
}

fn http_transport(url: &str, config: &ServerConfig, timeout: Duration) -> Result<Transport> {
    // A declaration is the user's own writing rather than the model's, so this
    // is hygiene and not a contour check: plaintext to a remote host would put
    // the tokens below on the wire in the clear.
    let parsed =
        reqwest::Url::parse(url).map_err(|error| Error::Config(format!("invalid MCP url {url}: {error}")))?;
    let local = parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "::1" | "[::1]"));
    if parsed.scheme() != "https" && !local {
        return Err(Error::Config(format!("MCP url must be https, or http on the loopback: {url}")));
    }
    let rpc = RpcClient {
        inner: RpcTransport::Http {
            client: reqwest::Client::builder().build().or_http()?,
            url: url.to_owned(),
            headers: config.headers.iter().map(|(name, value)| (name.clone(), expand(value))).collect(),
            session: Arc::default(),
        },
        next_id: Arc::new(AtomicU64::new(1)),
        timeout,
        version: Arc::new(Mutex::new(MCP_PROTOCOL_VERSIONS[0].to_owned())),
    };
    Ok(Transport::Http { rpc, listener: None })
}

fn looks_like_credential(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "AUTH", "COOKIE", "PRIVATE"]
        .iter()
        .any(|needle| upper.contains(needle))
}

/// `${VAR}` from the environment elmee itself was given.
///
/// This is what makes the credential strip usable rather than merely
/// safe: a server that needs `GITHUB_TOKEN` names it and is handed that one,
/// instead of inheriting every secret the terminal was carrying.
pub(super) fn expand(value: &str) -> String {
    let mut expanded = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find("${") {
        expanded.push_str(&rest[..at]);
        let Some(end) = rest[at..].find('}') else { break };
        let name = &rest[at + 2..at + end];
        expanded.push_str(&elmee_plugin_process::env::get(name).unwrap_or_default());
        rest = &rest[at + end + 1..];
    }
    expanded.push_str(rest);
    expanded
}

/// Read an HTTP body while enforcing the bound during, not after, I/O: a
/// remote server must not make the agent allocate without limit any more than
/// a local one may.
async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let too_big = || Error::Provider(format!("MCP server sent a response larger than {limit} bytes"));
    if response.content_length().is_some_and(|length| length > limit as u64) {
        return Err(too_big());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.or_http()? {
        if body.len() + chunk.len() > limit {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Take the reply to `id` out of an event stream, ignoring what is not it.
/// Frames are split on raw bytes before UTF-8 decoding so a multibyte
/// character split across HTTP chunks is never corrupted, and the earliest
/// `\n\n` or `\r\n\r\n` boundary wins so CRLF events never merge.
async fn read_events(mut response: reqwest::Response, id: &Value) -> Result<Value> {
    let mut buffer = Vec::new();
    loop {
        let Some(chunk) = response.chunk().await.or_http()? else {
            return Err(Error::Provider("MCP event stream ended before it answered".into()));
        };
        if buffer.len() + chunk.len() > MAX_MCP_FRAME {
            return Err(Error::Provider(format!("MCP event stream sent more than {MAX_MCP_FRAME} bytes")));
        }
        buffer.extend_from_slice(&chunk);
        while let Some((end, delimiter)) = next_sse_boundary(&buffer) {
            let event = String::from_utf8_lossy(&buffer[..end]).into_owned();
            buffer.drain(..end + delimiter);
            let data: String = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                continue;
            }
            let Ok(message) = serde_json::from_str::<Value>(&data) else { continue };
            if message.get("id") == Some(id) {
                return Ok(message);
            }
        }
    }
}

/// Drain an HTTP SSE `subscriptions/listen` stream, routing server-initiated
/// notifications into `tracker` until the stream closes.
async fn stream_notifications(mut response: reqwest::Response, tracker: &Tracker) -> Result<()> {
    let mut buffer = Vec::new();
    while let Some(chunk) = response.chunk().await.or_http()? {
        if buffer.len() + chunk.len() > MAX_MCP_FRAME {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk);
        while let Some((end, delimiter)) = next_sse_boundary(&buffer) {
            let event = String::from_utf8_lossy(&buffer[..end]).into_owned();
            buffer.drain(..end + delimiter);
            let data: String = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                continue;
            }
            if let Ok(message) = serde_json::from_str::<Value>(&data) {
                tracker.on_notification(&message);
            }
        }
    }
    Ok(())
}

fn next_sse_boundary(bytes: &[u8]) -> Option<(usize, usize)> {
    let lf = bytes.windows(2).position(|window| window == b"\n\n").map(|at| (at, 2));
    let crlf = bytes.windows(4).position(|window| window == b"\r\n\r\n").map(|at| (at, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// Read one JSONL frame while enforcing the bound during, not after, I/O.
pub(super) async fn read_frame(reader: &mut (impl AsyncBufRead + Unpin), limit: usize) -> Result<Vec<u8>> {
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if frame.is_empty() {
                Err(Error::Provider("MCP server closed stdout".into()))
            } else {
                Err(Error::Provider("MCP server closed stdout in the middle of a JSONL frame".into()))
            };
        }
        let bytes = available.iter().position(|byte| *byte == b'\n').map_or(available.len(), |at| at + 1);
        if frame.len() + bytes > limit {
            let ended = available.get(bytes.saturating_sub(1)) == Some(&b'\n');
            reader.consume(bytes);
            if !ended {
                discard_frame(reader).await?;
            }
            return Err(Error::Provider(format!("MCP server sent a JSONL frame larger than {limit} bytes")));
        }
        frame.extend_from_slice(&available[..bytes]);
        reader.consume(bytes);
        if frame.last() == Some(&b'\n') {
            return Ok(frame);
        }
    }
}

async fn discard_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<()> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(Error::Provider("MCP server closed stdout in the middle of a JSONL frame".into()));
        }
        let bytes = available.iter().position(|byte| *byte == b'\n').map_or(available.len(), |at| at + 1);
        let ended = available.get(bytes.saturating_sub(1)) == Some(&b'\n');
        reader.consume(bytes);
        if ended {
            return Ok(());
        }
    }
}
