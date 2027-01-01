use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::Value;

mod edit;
pub(crate) mod images;
mod schema;
mod shell;
mod workspace;

pub mod patch;
pub mod runs;

use schema::definitions;
pub use schema::tool;
pub use shell::missing_ripgrep;
use workspace::Workspace;

use crate::{Error, Result};
use elmee_core::message::ToolCall;

const MAX_OUTPUT: usize = 50 * 1024;
/// How long a tool call is waited on. For a command this is not a deadline but
/// the point at which waiting stops being useful — the work continues as a
/// background run. Adjustable because two minutes is a guess about someone
/// else's machine.
static TOOL_TIMEOUT: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    let seconds = std::env::var("ELMEE_TOOL_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(120);
    Duration::from_secs(seconds)
});

pub struct ToolSet {
    workspace: Workspace,
    definitions: Vec<Value>,
    /// Whether a picture fits in what one tool result may add.
    pictures_fit: bool,
    /// Whether the model has asked to see an image. Nothing says which models
    /// accept images, and one that does not fails the whole request, so a
    /// picture is only shown unasked to a model that has already asked.
    viewed_image: bool,
    /// Default output byte cap for `exec`, scaled to the model's context window
    /// so `runs` preserves the `.log` file whenever output exceeds what the
    /// core will keep.
    default_run_output: u64,
    /// Results pre-executed concurrently by `Handler::prepare` for an
    /// already-authorized batch of independent `exec` calls.
    prepared: HashMap<String, elmee_core::ToolOutcome>,
    /// The runs this set started, and whether they end with it. A person at
    /// a terminal leaves a training job running on purpose; a client that
    /// closes a session — or goes away — leaves nobody to stop what the
    /// session started, and its runs went on for hours after the client had
    /// finished.
    runs: Vec<String>,
    runs_end_with_it: bool,
    /// Shared slot populated by the composition root once the host claims a mesh
    /// name, so child processes receive `ELMEE_AGENT` for `elmee notify`.
    agent_name: Arc<Mutex<Option<String>>>,
    /// Sink for live background events (`exec.wake_on`), wired to the host inbox.
    events: Option<tokio::sync::mpsc::UnboundedSender<elmee_core::BackgroundEvent>>,
}

impl Drop for ToolSet {
    fn drop(&mut self) {
        if self.runs_end_with_it {
            runs::end(self.workspace.root(), &self.runs);
        }
    }
}

impl ToolSet {
    pub fn discover(cwd: PathBuf) -> Result<Self> {
        Ok(Self {
            workspace: Workspace::new(cwd.canonicalize()?)?,
            definitions: definitions(),
            pictures_fit: true,
            viewed_image: false,
            default_run_output: runs::MAX_RUN_OUTPUT,
            prepared: HashMap::new(),
            runs: Vec::new(),
            runs_end_with_it: false,
            agent_name: Arc::default(),
            events: None,
        })
    }

    /// Hand over a sink for live run events (`exec.wake_on`).
    pub fn with_events(
        mut self,
        events: tokio::sync::mpsc::UnboundedSender<elmee_core::BackgroundEvent>,
    ) -> Self {
        self.events = Some(events);
        self
    }

    /// Shared slot where the composition root records this agent's project name
    /// once the host claims it, so `exec` passes `ELMEE_AGENT` to child commands.
    pub fn agent_name_slot(&self) -> Arc<Mutex<Option<String>>> {
        self.agent_name.clone()
    }

    /// End the commands this set started, still running or not, when it is
    /// dropped: for a frontend whose sessions belong to a client.
    pub fn end_runs_with_it(&mut self) {
        self.runs_end_with_it = true;
    }

    /// Size what a command's result may carry to the agent's compaction
    /// threshold, the way the agent sizes every result.
    pub fn fit_to(&mut self, compact_chars: usize) {
        let ceiling = elmee_core::output_ceiling(compact_chars);
        self.pictures_fit = ceiling >= elmee_core::session::IMAGE_CHARS;
        self.default_run_output = (ceiling as u64).clamp(1_024, runs::MAX_RUN_OUTPUT);
    }

    /// Overlap a batch of authorized independent `exec` calls so exploration
    /// turns pay max(latency) instead of sum(latency). Batches containing file
    /// edits stay serialized so a `check` or `exec` sees applied edits.
    pub(crate) async fn prepare_batch(&mut self, calls: &[ToolCall]) {
        self.prepared.clear();
        if calls.len() < 2 || !calls.iter().all(|call| call.function.name == "exec") {
            return;
        }
        let cwd = self.workspace.root().to_path_buf();
        let default_limit = self.default_run_output;
        let pictures_fit = self.pictures_fit;
        let viewed_image = self.viewed_image;
        let agent_name = self.agent_name.lock().ok().and_then(|name| name.clone());
        let events = self.events.clone();
        let mut tasks = tokio::task::JoinSet::new();
        for (order, call) in calls.iter().enumerate() {
            let cwd = cwd.clone();
            let id = call.id.clone();
            let args = call.function.arguments.clone();
            let agent_name = agent_name.clone();
            let events = events.clone();
            tasks.spawn(async move {
                let began = std::time::SystemTime::now();
                let mut local_runs = Vec::new();
                let outcome = match parse::<schema::ExecArgs>(&args) {
                    Ok(parsed) => {
                        match shell::exec(&cwd, &parsed, default_limit, &mut local_runs, agent_name, events)
                            .await
                        {
                            Ok(output) => {
                                let mut outcome = elmee_core::ToolOutcome::new(truncate(output), true);
                                if pictures_fit
                                    && viewed_image
                                    && let Some((path, image)) = images::drawn(&outcome.output, &cwd, began)
                                {
                                    outcome
                                        .output
                                        .push_str(&format!("\n[{path} is attached for inspection]"));
                                    outcome.images.push(image);
                                }
                                outcome
                            }
                            Err(error) => {
                                elmee_core::ToolOutcome::new(truncate(format!("Error: {error}")), false)
                            }
                        }
                    }
                    Err(error) => elmee_core::ToolOutcome::new(truncate(format!("Error: {error}")), false),
                };
                (order, id, outcome, local_runs)
            });
        }
        let mut finished = Vec::with_capacity(calls.len());
        while let Some(joined) = tasks.join_next().await {
            if let Ok(item) = joined {
                finished.push(item);
            }
        }
        finished.sort_unstable_by_key(|(order, _, _, _)| *order);
        for (_, id, outcome, local_runs) in finished {
            self.runs.extend(local_runs);
            self.prepared.insert(id, outcome);
        }
    }

    /// Offer the host's own tools to the model alongside the built-ins. They
    /// are answered through `Interactor::host_tool`, not here.
    pub fn add_host_tools(&mut self, tools: Vec<Value>) {
        self.definitions.extend(tools);
    }

    pub fn definitions(&self) -> &[Value] {
        &self.definitions
    }

    pub fn cwd(&self) -> &Path {
        self.workspace.root()
    }

    /// Text-only compatibility surface. Use `execute_outcome` for multimodal
    /// consumers so that image content is not discarded.
    pub async fn execute(&mut self, call: &ToolCall) -> (String, bool) {
        let outcome = self.execute_outcome(call).await;
        (outcome.output, outcome.ok)
    }

    /// The full tool result, including images that cannot travel as text.
    pub async fn execute_outcome(&mut self, call: &ToolCall) -> elmee_core::ToolOutcome {
        if let Some(outcome) = self.prepared.remove(&call.id) {
            return outcome;
        }
        if call.function.name == "view_image" {
            let image = parse::<schema::ImageArgs>(&call.function.arguments)
                .and_then(|args| self.workspace.resolve(&args.path))
                .and_then(|path| images::load(&path));
            return match image {
                Ok(image) => {
                    self.viewed_image = true;
                    let mut outcome = elmee_core::ToolOutcome::new("Image attached for inspection", true);
                    outcome.images.push(image);
                    outcome
                }
                Err(error) => elmee_core::ToolOutcome::new(format!("Error: {error}"), false),
            };
        }
        // How it went is reported, not inferred: a consumer that has to read
        // the output to find out is one string away from being wrong.
        let began = std::time::SystemTime::now();
        match self.try_execute(call).await {
            Ok(output) => {
                let mut outcome = elmee_core::ToolOutcome::new(truncate(output), true);
                // A screenshot command used to cost a second turn: run it,
                // then view_image the path it printed.
                if call.function.name == "exec"
                    && self.pictures_fit
                    && self.viewed_image
                    && let Some((path, image)) = images::drawn(&outcome.output, self.workspace.root(), began)
                {
                    outcome.output.push_str(&format!("\n[{path} is attached for inspection]"));
                    outcome.images.push(image);
                }
                outcome
            }
            Err(error) => elmee_core::ToolOutcome::new(truncate(format!("Error: {error}")), false),
        }
    }

    /// One line per tool, so the set an agent has is a list rather than a
    /// hundred and seventy lines to read through. What each one means lives
    /// with its family; what is left here is the registry and the dispatch.
    async fn try_execute(&mut self, call: &ToolCall) -> Result<String> {
        let arguments = &call.function.arguments;
        match call.function.name.as_str() {
            "apply_patch" => self.patch(parse(arguments)?).await,
            "edit_batch" => {
                let parsed = parse(arguments).map_err(|error| {
                    Error::Tool(format!(
                        "invalid edit_batch input ({error}); expected \
                         {{\"edits\":[{{\"path\":\"...\",\"old\":\"...\",\"new\":\"...\",\"count\":1}}],\"check\":\"...\"}}"
                    ))
                })?;
                self.edit_batch(parsed).await
            }
            "exec" => {
                let agent_name = self.agent_name.lock().ok().and_then(|name| name.clone());
                shell::exec(
                    self.workspace.root(),
                    &parse(arguments)?,
                    self.default_run_output,
                    &mut self.runs,
                    agent_name,
                    self.events.clone(),
                )
                .await
            }
            name => Err(Error::Tool(format!("unknown tool: {name}"))),
        }
    }
}

impl ToolSet {
    /// Apply a patch, then run the check it carried.
    ///
    /// An edit and the command that shows it worked were two model requests
    /// for one thought: measured, a quarter of a small fix. The patch stands
    /// whatever the check says, so a check that could not start is reported
    /// beside it, not instead of it.
    async fn patch(&mut self, args: schema::PatchArgs) -> Result<String> {
        let applied = patch::apply(&mut self.workspace, &args)?;
        self.run_check(applied, args.check).await
    }

    async fn edit_batch(&mut self, args: schema::EditBatchArgs) -> Result<String> {
        let applied = patch::apply_batch(&mut self.workspace, &args)?;
        self.run_check(applied, args.check).await
    }

    async fn run_check(&mut self, applied: String, check: Option<String>) -> Result<String> {
        let Some(command) = check.filter(|c| !c.trim().is_empty()) else { return Ok(applied) };
        let check = schema::ExecArgs { command, yield_ms: None, max_output_bytes: None, wake_on: None };
        let agent_name = self.agent_name.lock().ok().and_then(|name| name.clone());
        let output = shell::exec(
            self.workspace.root(),
            &check,
            self.default_run_output,
            &mut self.runs,
            agent_name,
            self.events.clone(),
        )
        .await
        .unwrap_or_else(|error| format!("[the check did not run: {error}]"));
        Ok(format!("{applied}\n$ {}\n{output}", check.command))
    }
}

/// Read a tool's own argument shape out of what the model sent.
fn parse<T: serde::de::DeserializeOwned>(arguments: &str) -> Result<T> {
    Ok(serde_json::from_str(arguments)?)
}

/// Cap what is about to enter model context. The same bounding `text` does,
/// at the size a tool result is allowed to be. Command output arrives already
/// bounded below this, with both its ends kept.
pub fn truncate(value: String) -> String {
    elmee_core::text::bound(value, MAX_OUTPUT, true)
}

#[cfg(test)]
mod tests;
