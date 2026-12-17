//! What the host offers the model, and how to use it.
//!
//! Declared apart from the runtime that answers these calls, for the same
//! reason the core keeps tool schemas away from tool implementations: a
//! description is a contract with the model and changes for reasons of
//! prompting, while what carries it out changes for reasons of behaviour.

/// What `spawn_agent` says about itself — the judgement of delegating as well
/// as the mechanics, because a description is paid for only when its tool is
/// offered, which is exactly what the system prompt cannot be.
///
/// Computed rather than a literal because the roles a machine declares are its
/// own, and naming them here is what lets an agent ask for one without being
/// told about models anywhere else. Built once at startup and unchanged for the
/// session, so it rides inside the cached prefix like every other schema.
fn spawn_description(roster: Option<&str>) -> String {
    let base = "Start an independent background agent (another elmee or a declared ACP agent). \
                Returns at once with an id; its report arrives later as a message. Each agent runs \
                in a separate process with a cold cache, so delegate only when work can genuinely \
                run in parallel or outlive this session — not for a few quick calls. Do not repeat \
                delegated work yourself. Give each agent its objective, constraints, paths, and \
                expected report. Fan out readers freely; keep writers on disjoint paths because \
                all agents share this working directory";
    match roster {
        None => base.to_owned(),
        Some(roster) => format!("{base}. {roster}"),
    }
}

/// The tools this runtime answers through `host_tool`. They are declared here,
/// next to their implementation, because the core never executes them.
pub fn host_tools(roster: Option<&str>) -> Vec<serde_json::Value> {
    let tool = |name, description, schema: &str| {
        elmee_plugin_tools::tools::tool(
            name,
            description,
            serde_json::from_str(schema).expect("valid schema"),
        )
    };
    vec![
        tool(
            "spawn_agent",
            &spawn_description(roster),
            r#"{"type":"object","properties":{"name":{"type":"string","description":"Short unique name"},"task":{"type":"string","description":"Self-contained task with paths, constraints, and expected report"},"mode":{"type":"string","enum":["research","workspace"],"default":"research","description":"Work kind: selects the model alias for that word and defaults role to research for research mode"},"model":{"type":"string","description":"Declared alias or provider/model spec; omit to inherit this session's model"},"role":{"type":"string","description":"Role from .elmee/roles or built-in (research, workspace); sets instructions and narrows tools/skills"},"cwd":{"type":"string","description":"Optional working directory for the agent (e.g. a git worktree or subpackage); defaults to this session's working directory"},"agent":{"type":"string","description":"Omit to run elmee itself; set only to invoke an external ACP agent declared in .elmee/agents.json (model, role and send_to_agent do not apply)"},"schema":{"type":"string","description":"Optional JSON Schema the agent's final report must end with"}},"required":["name","task"]}"#,
        ),
        tool(
            "send_to_agent",
            "Send a message or course correction to a named elmee agent in this project. Use it to \
             open an exchange with someone who has not just asked you: answering a peer needs \
             nothing from you, since whatever you conclude is returned to whoever asked",
            r#"{"type":"object","properties":{"to":{"type":"string"},"message":{"type":"string"}},"required":["to","message"]}"#,
        ),
        tool(
            "stop_agent",
            "Stop a background agent spawned by this session",
            r#"{"type":"object","properties":{"id":{"type":"string","description":"Task id or agent name"}},"required":["id"]}"#,
        ),
        tool(
            "wait_agents",
            "Ask about background agents, or wait for one. With no ids and timeout_ms 0 it answers at \
             once with every elmee agent in this project — that is the whole status query, and there is \
             deliberately no second tool to call in a loop. Each entry carries a task when this session \
             started it, which is also what says you may wait on, steer, or stop it; one without is \
             someone else's. With ids it blocks without polling until all or any of them reach a \
             terminal state. Do not poll a running agent: you are told when it ends, so carry on \
             with what the delegation does not cover, and wait only when you cannot proceed \
             without the result",
            r#"{"type":"object","properties":{"ids":{"type":"array","items":{"type":"string"},"description":"Task ids or agent names; omit for the status of every agent"},"mode":{"type":"string","enum":["all","any"],"default":"all"},"timeout_ms":{"type":"integer","minimum":0,"maximum":300000,"default":60000}},"required":[]}"#,
        ),
    ]
}
