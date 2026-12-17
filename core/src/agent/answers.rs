//! The calls the agent answers itself.
//!
//! Most tools are the tool set's: they touch the project and need nothing but
//! their arguments. This one needs something only the loop has — the person at
//! the other end — so it is intercepted before the tool set sees it. That is
//! the whole rule for what belongs here.

use super::{Agent, AgentEvent, Message, Session};
use crate::{
    Result,
    interaction::{InteractionRequest, InteractionResponse, Interactor},
    message::ToolCall,
};

const ASK_USER: &str = "ask_user";
const COMPACT_CONTEXT: &str = "compact_context";

/// Model-facing declarations for operations implemented by the loop itself.
/// Keeping schema and execution together makes their kernel ownership honest.
pub(super) fn definitions(interactive: bool, compactable: bool) -> Vec<serde_json::Value> {
    let mut tools = Vec::new();
    if interactive {
        tools.push(serde_json::json!({
            "type": "function",
            "function": {
                "name": ASK_USER,
                "description": "Ask the user one to four focused questions; use only when the answer materially changes the work",
                "parameters": {
                    "type": "object",
                    "properties": {"questions": {"type": "array", "minItems": 1, "maxItems": 4, "items": {
                        "type": "object",
                        "properties": {
                            "question": {"type": "string"},
                            "header": {"type": "string"},
                            "options": {"type": "array", "minItems": 2, "maxItems": 4, "items": {
                                "type": "object",
                                "properties": {
                                    "label": {"type": "string"},
                                    "description": {"type": "string"}
                                },
                                "required": ["label", "description"]
                            }},
                            "multiSelect": {"type": "boolean"}
                        },
                        "required": ["question", "header", "options"]
                    }}},
                    "required": ["questions"]
                }
            }
        }));
    }
    if compactable {
        tools.push(serde_json::json!({
            "type": "function",
            "function": {
                "name": COMPACT_CONTEXT,
                "description": "Replace older conversation history with your own concise handoff summary before the context window fills, avoiding a separate summarization call. Call it at a clean milestone once [context: ...] appears rather than waiting for emergency compaction. User prompts and changed files are carried automatically.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "summary": {
                            "type": "string",
                            "description": "Concise operational handoff: completed work on disk, decisions, exact file paths, errors, and next steps."
                        },
                        "keep_last": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 24,
                            "description": "Optional number of most recent conversation entries to keep verbatim after the summary."
                        }
                    },
                    "required": ["summary"]
                }
            }
        }));
    }
    tools
}

impl Agent {
    pub(super) fn answers(&self, call: &ToolCall) -> bool {
        matches!(call.function.name.as_str(), ASK_USER | COMPACT_CONTEXT)
            && self.plugins.has_tool(&call.function.name)
    }

    /// `Some` when this is one of the calls the loop answers itself.
    pub(super) async fn answer<I: Interactor, F: FnMut(AgentEvent)>(
        &mut self,
        call: &ToolCall,
        interactor: &mut I,
        on_event: &mut F,
    ) -> Option<String> {
        if !self.answers(call) {
            return None;
        }
        Some(match call.function.name.as_str() {
            ASK_USER => ask_user(call, interactor).await,
            COMPACT_CONTEXT => self.compact_from_tool(call, on_event).await,
            _ => return None,
        })
    }

    async fn compact_from_tool<F: FnMut(AgentEvent)>(&mut self, call: &ToolCall, on_event: &mut F) -> String {
        #[derive(serde::Deserialize)]
        struct Input {
            summary: String,
            keep_last: Option<usize>,
        }
        let input = match serde_json::from_str::<Input>(&call.function.arguments) {
            Ok(input) if !input.summary.trim().is_empty() => input,
            Ok(_) => return "Error: compact_context requires a non-empty summary".into(),
            Err(error) => return format!("Error: invalid compact_context input: {error}"),
        };
        match self.compact_authored(input.summary, input.keep_last).await {
            Ok((report, compacted)) => {
                if let Some((notes, summary)) = compacted {
                    on_event(AgentEvent::Compacted { notes, summary });
                }
                report
            }
            Err(error) => format!("Error: compaction failed: {error}"),
        }
    }
}

pub(super) async fn ask_user<I: Interactor>(call: &crate::message::ToolCall, interactor: &mut I) -> String {
    #[derive(serde::Deserialize)]
    struct Input {
        questions: Vec<crate::interaction::Question>,
    }
    let input = match serde_json::from_str::<Input>(&call.function.arguments) {
        Ok(input)
            if (1..=4).contains(&input.questions.len())
                && input.questions.iter().all(|question| (2..=4).contains(&question.options.len())) =>
        {
            input
        }
        Ok(_) => return "Error: ask_user requires 1-4 questions with 2-4 options each".into(),
        Err(error) => return format!("Error: invalid ask_user input: {error}"),
    };
    match interactor
        .request(InteractionRequest::Questions { id: call.id.clone(), questions: input.questions.clone() })
        .await
    {
        InteractionResponse::Answers(answers) if answers.len() == input.questions.len() => {
            let answers = input
                .questions
                .iter()
                .zip(answers)
                .map(|(question, answer)| (question.question.clone(), serde_json::json!(answer)))
                .collect::<serde_json::Map<_, _>>();
            serde_json::json!({"answers": answers}).to_string()
        }
        _ => "User cancelled the question".into(),
    }
}

/// Tools answered by the frontend and by the interaction layer report failure
/// in prose, by convention; the built-in set reports it properly, so this is
/// the only place a result has to be read to know how it went.
pub(super) fn reported_failure(output: &str) -> bool {
    output.starts_with("Error:")
}

pub(super) fn emit_tool<F: FnMut(AgentEvent)>(
    call: &crate::message::ToolCall,
    output: String,
    on_event: &mut F,
    session: &mut Session,
) -> Result<()> {
    let started = std::time::Instant::now();
    let (id, name) = (call.id.clone(), call.function.name.clone());
    let arguments = call.function.arguments.clone();
    on_event(AgentEvent::ToolStart { id: id.clone(), name: name.clone(), arguments });
    on_event(AgentEvent::ToolEnd {
        id: id.clone(),
        name,
        ok: !reported_failure(&output),
        duration_ms: started.elapsed().as_millis(),
        output: output.clone(),
    });
    session.push(Message::tool(id, output)).map(|_| ())
}
