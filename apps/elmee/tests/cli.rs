//! The binary as a caller meets it: arguments, the JSONL protocol, exit codes.
//!
//! Everything else in this project is tested through a library call, which
//! leaves the layer that turns a command line into a run — argument parsing,
//! model resolution, the headless protocol, the driver — covered by nothing.
//! These run the real executable against a stub provider, so a mistake in that
//! layer fails here rather than in someone's terminal.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// A request body as the provider received it, once the run has ended.
type Observed = Arc<Mutex<Option<serde_json::Value>>>;

fn stub_provider(answer: &str) -> (String, Observed, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = listener.local_addr().expect("an address").to_string();
    let observed: Observed = Arc::new(Mutex::new(None));
    let captured = observed.clone();
    let body = serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": answer}}],
        "usage": {"prompt_tokens": 11, "completion_tokens": 3},
    })
    .to_string();
    let handle = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else { return };
        *captured.lock().unwrap() = serde_json::from_slice(&read_http_body(&mut socket)).ok();
        let _ = socket.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
    });
    (address, observed, handle)
}

fn read_http_body(socket: &mut TcpStream) -> Vec<u8> {
    socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    let mut request = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = socket.read(&mut buffer).unwrap_or(0);
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let body_start = header_end + 4;
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let length = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
        });
        if let Some(length) = length
            && request.len() >= body_start + length
        {
            return request[body_start..body_start + length].to_vec();
        }
    }
    request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map_or_else(Vec::new, |header_end| request[header_end + 4..].to_vec())
}

fn elmee(home: &std::path::Path, work: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_elmee"));
    // A private HOME so the run cannot read the operator's models.json,
    // remembered model, or credentials, and cannot write to their sessions.
    command.env("HOME", home).env_remove("ELMEE_MODEL").current_dir(work);
    command
}

fn scratch(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("elmee-cli-{name}-{}", std::process::id()));
    let (home, work) = (root.join("home"), root.join("work"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    (home, work)
}

#[test]
fn a_closed_diagnostic_pipe_does_not_abort_model_discovery() {
    let (home, work) = scratch("closed-catalogue-pipe");
    let config = home.join(".elmee/models.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let models = serde_json::json!({"providers": {
        "ollama": null, "lmstudio": null, "codex": null,
        "offline": {"baseUrl": "http://127.0.0.1:1/v1", "api": "openai-completions",
                    "discover": true, "models": [{"id": "pinned"}]}
    }});
    std::fs::write(&config, models.to_string()).unwrap();
    let list = || {
        let mut cmd = elmee(&home, &work);
        cmd.arg("--list-models");
        cmd
    };
    let normal = list().output().unwrap();
    assert!(normal.status.success());
    assert!(String::from_utf8_lossy(&normal.stderr).contains("model catalogue from offline unavailable"));
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let broken = list().stderr(writer).output().unwrap();
    assert!(broken.status.success(), "{}", broken.status);
    assert_eq!(String::from_utf8(broken.stdout).unwrap().trim(), "offline/pinned");
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

fn stub_catalogue(body: &'static str) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = std::thread::spawn(move || {
        use std::io::BufRead;
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let request: Vec<_> = std::io::BufReader::new(&mut socket)
            .lines()
            .map(Result::unwrap)
            .take_while(|line| !line.is_empty())
            .collect();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        request.join("\n")
    });
    (address, server)
}

#[test]
fn lm_studio_needs_only_its_address_and_never_gets_the_cloud_key() {
    let (home, work) = scratch("lmstudio-discovery");
    let (address, server) = stub_catalogue(
        r#"{"models":[{"type":"llm","key":"local/qwen"},{"type":"embedding","key":"local/embed"}]}"#,
    );
    let models = serde_json::json!({"providers": {"lmstudio": {"baseUrl": format!("http://{address}")}}});
    std::fs::create_dir_all(home.join(".elmee")).unwrap();
    std::fs::write(home.join(".elmee/models.json"), models.to_string()).unwrap();

    let output = elmee(&home, &work)
        .env("OPENAI_API_KEY", "cloud-secret")
        .args(["--no-session", "hi"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a one-shot run must not pick a model for the caller");
    assert!(stderr.contains("lmstudio/local/qwen"), "{stderr}");
    assert!(!stderr.contains("local/embed"), "an embedding model is not one to chat with: {stderr}");
    let request = server.join().unwrap();
    assert!(request.starts_with("GET /api/v1/models "), "{request}");
    assert!(!request.to_ascii_lowercase().contains("authorization:"), "{request}");
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

#[test]
fn model_discovery_keeps_lm_studio_live_when_it_declares_a_model() {
    let (home, work) = scratch("lmstudio-declared-discovery");
    let config = home.join(".elmee/models.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    for args in [["--no-session", "hi"].as_slice(), ["--list-models"].as_slice()] {
        let (address, server) = stub_catalogue(r#"{"models":[{"type":"llm","key":"local/new"}]}"#);
        let models = serde_json::json!({"providers": {"lmstudio": {
            "baseUrl": format!("http://{address}/v1"), "api": "openai-completions",
            "models": [{"id": "local/pinned"}]
        }}});
        std::fs::write(&config, models.to_string()).unwrap();
        let output = elmee(&home, &work).args(args).output().unwrap();
        let reported = if args == ["--list-models"] {
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout)
        } else {
            assert!(!output.status.success());
            String::from_utf8_lossy(&output.stderr)
        };
        assert!(
            reported.contains("lmstudio/local/new") && reported.contains("lmstudio/local/pinned"),
            "{reported}"
        );
        assert!(server.join().unwrap().starts_with("GET /api/v1/models "));
        std::fs::remove_file(home.join(".elmee/model-catalogue.json")).unwrap();
    }
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

#[test]
fn model_discovery_filters_live_results_but_keeps_declared_models() {
    let (home, work) = scratch("filtered-discovery");
    let config = home.join(".elmee/models.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    const MODELS: &str =
        r#"{"data":[{"id":"qwen/coder"},{"id":"qwen/dead"},{"id":"qwen/dead-new"},{"id":"other/large"}]}"#;
    for list in [false, true] {
        let (address, server) = stub_catalogue(MODELS);
        let models = serde_json::json!({"providers": {"ollama": null, "router": {
            "baseUrl": format!("http://{address}/v1"), "api": "openai-completions",
            "discoverOnStart": true, "discoverPrefixes": ["qwen/"], "discoverExclude": ["qwen/dead"],
            "models": [{"id": "other/pinned"}]
        }}});
        std::fs::write(&config, models.to_string()).unwrap();
        let mut command = elmee(&home, &work);
        command.env("ELMEE_BASE_URL", "http://127.0.0.1:1/v1");
        let output = if list { command.arg("--list-models") } else { command.args(["--no-session", "hi"]) }
            .output()
            .unwrap();
        let reported = String::from_utf8_lossy(if list { &output.stdout } else { &output.stderr });
        assert_eq!(output.status.success(), list, "{reported}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("ollama"));
        assert!(
            reported.contains("router/qwen/coder") && reported.contains("router/other/pinned"),
            "{reported}"
        );
        assert!(!reported.contains("router/other/large"), "{reported}");
        assert!(reported.contains("router/qwen/dead-new"), "{reported}");
        assert!(
            !reported.split_whitespace().any(|spec| spec.trim_end_matches(',') == "router/qwen/dead"),
            "{reported}"
        );
        assert!(server.join().unwrap().starts_with("GET /v1/models "));
    }
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

#[test]
fn the_machine_registry_applies_once_at_home_and_through_a_project_link() {
    let (home, work) = scratch("home-registry");
    let config = home.join(".elmee/models.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::create_dir_all(work.join(".elmee")).unwrap();
    std::os::unix::fs::symlink(&config, work.join(".elmee/models.json")).unwrap();
    for cwd in [&home, &work] {
        let (address, _, server) = stub_provider("home-registry-ok");
        let models = serde_json::json!({
            "defaultModel": "fixture/stub",
            "providers": {"fixture": {"baseUrl": format!("http://{address}/v1"), "api": "openai-completions"}}
        });
        std::fs::write(&config, models.to_string()).unwrap();
        let output = elmee(&home, cwd).args(["--json", "--no-session", "hi"]).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(String::from_utf8_lossy(&output.stdout).contains("home-registry-ok"));
        server.join().unwrap();
    }
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

#[test]
fn a_headless_run_announces_its_protocol_and_reports_a_result() {
    let (home, work) = scratch("run");
    let (address, observed, server) = stub_provider("elmee-e2e-ok");
    let output = elmee(&home, &work)
        .args(["--json", "--no-session", "-m", "ollama/stub", "hi"])
        .env("ELMEE_BASE_URL", format!("http://{address}/v1"))
        .env("ELMEE_API_KEY", "stub")
        .output()
        .expect("elmee runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Asserted before the stub is joined: a run that never connected leaves
    // the server thread blocked in accept() forever, and joining it first
    // turned that failure into a hang nothing ever reported.
    assert!(output.status.success(), "exit {:?}\n{stdout}", output.status.code());
    let _ = server.join();

    let request = observed.lock().unwrap().clone().unwrap();
    let tools = request["tools"].as_array().unwrap();
    assert!(!tools.iter().any(|tool| matches!(tool["function"]["name"].as_str(), Some("ask_user" | "plan"))));
    assert!(tools.iter().any(|tool| tool["function"]["name"] == "view_image"));

    let records: Vec<serde_json::Value> =
        stdout.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    let first = records.first().expect("at least one record");
    assert_eq!(first["type"], "protocol", "the stream says what it is, first: {stdout}");
    assert_eq!(first["version"], 1);
    assert_eq!(first["elmee"], env!("CARGO_PKG_VERSION"));

    let result = records.iter().find(|record| record["type"] == "result").expect("a result");
    assert_eq!(result["answer"], "elmee-e2e-ok");
    assert_eq!(result["input_tokens"], 11, "usage is carried through, not guessed");
    assert!(result["duration_ms"].is_number());
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// A supervisor that stops a run at its deadline used to get a bare error
/// and lose what the run had spent.
#[test]
fn a_run_stopped_by_sigterm_still_ends_in_one_record_with_its_totals() {
    use std::io::BufRead;

    let (home, work) = scratch("sigterm");
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = listener.local_addr().expect("an address").to_string();
    // One answer, a call to a command that outlives the deadline.
    let server = std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else { return };
        read_http_body(&mut socket);
        let body = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{
                "id": "wait", "type": "function",
                "function": {"name": "exec", "arguments": "{\"command\":\"sleep 30\"}"}
            }]}}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 3},
        })
        .to_string();
        let _ = socket.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
    });
    let mut child = elmee(&home, &work)
        .args(["--json", "-m", "ollama/stub", "wait for it"])
        .env("ELMEE_BASE_URL", format!("http://{address}/v1"))
        .env("ELMEE_API_KEY", "stub")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("elmee runs");
    let mut records = Vec::new();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    for line in lines.by_ref() {
        let record: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let started_waiting = record["type"] == "tool_start";
        records.push(record);
        if started_waiting {
            break;
        }
    }
    assert!(records.last().is_some_and(|record| record["type"] == "tool_start"), "{records:?}");
    let term = Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap();
    assert!(term.success());
    records.extend(lines.map(|line| serde_json::from_str::<serde_json::Value>(&line.unwrap()).unwrap()));
    assert_eq!(child.wait().unwrap().code(), Some(143));
    let _ = server.join();

    let terminal: Vec<_> = records
        .iter()
        .filter(|record| ["result", "error", "paused"].contains(&record["type"].as_str().unwrap_or_default()))
        .collect();
    assert_eq!(terminal.len(), 1, "exactly one terminal record: {records:?}");
    let stopped = terminal[0];
    assert_eq!(stopped["type"], "error");
    assert_eq!(stopped["signal"], "SIGTERM");
    assert_eq!(stopped["input_tokens"], 11, "what was spent before the signal is kept: {stopped}");
    assert!(stopped["duration_ms"].is_number() && stopped["session"].is_string(), "{stopped}");
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// The prompt this product sends, as the provider receives it, against a file
/// checked in beside this one.
///
/// A byte ceiling bounds how much prose the prompt may carry; it cannot show
/// what that prose became once the environment and the project were folded
/// around it, and it cannot see a fragment appended on the way to the wire —
/// which is exactly how a plugin's prompt contract used to reach the model.
/// The snapshot shows both, as a diff a person reads.
#[test]
fn the_system_prompt_on_the_wire_matches_its_checked_in_snapshot() {
    let (home, work) = scratch("prompt");
    let (address, observed, server) = stub_provider("snapshot");
    let output = elmee(&home, &work)
        .args(["--json", "--no-session", "-m", "ollama/stub", "hi"])
        .env("ELMEE_BASE_URL", format!("http://{address}/v1"))
        .env("ELMEE_API_KEY", "stub")
        .output()
        .expect("elmee runs");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let _ = server.join();

    let request = observed.lock().unwrap().clone().expect("the provider received a request");
    let system = request["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|message| message["role"] == "system"))
        .and_then(|message| message["content"].as_str())
        .expect("a system message")
        .to_owned();
    // What belongs to the machine rather than to the prompt: where the run
    // happened, whose home it was, and what it ran on. Replaced rather than regenerated, so the
    // snapshot is one file everywhere instead of one per developer.
    let rendered = system
        .replace(&work.canonicalize().unwrap().display().to_string(), "<workspace>")
        .replace(&home.display().to_string(), "<home>")
        .replace(std::env::consts::OS, "<platform>")
        .replace("\nsearch: grep, find (rg not installed)", "");
    assert_eq!(
        rendered,
        include_str!("system-prompt.txt").trim_end_matches('\n'),
        "the rendered system prompt changed; read the diff, then update apps/elmee/tests/system-prompt.txt"
    );
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

#[test]
fn a_run_with_no_model_anywhere_says_so_and_names_the_remedies() {
    let (home, work) = scratch("nomodel");
    // No model list is compiled in any more, so what this machine can offer is
    // what an endpoint last told it. That is where the remedy's example has to
    // come from.
    std::fs::create_dir_all(home.join(".elmee")).unwrap();
    std::fs::write(home.join(".elmee/model-catalogue.json"), r#"{"codex/gpt-5.6-sol":272000}"#).unwrap();
    let output = elmee(&home, &work).args(["--no-session", "hi"]).output().expect("elmee runs");
    assert!(!output.status.success(), "a run that cannot pick a model must not report success");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("-m") && stderr.contains("ELMEE_MODEL"), "{stderr}");
    assert!(stderr.contains("defaultModel"), "{stderr}");
    assert!(stderr.contains("remembered"), "and the way out of it: {stderr}");
    // Naming a remedy without naming a value to give it sends a person to the
    // documentation for a word this process already knows.
    assert!(stderr.contains("this machine has: "), "and what to actually pass: {stderr}");
    assert!(stderr.contains("codex/gpt-5.6-sol"), "as a spec the catalogue reported: {stderr}");
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

#[test]
fn the_model_used_is_remembered_for_the_next_bare_run() {
    let (home, work) = scratch("remember");
    let (address, _, server) = stub_provider("remembered");
    let run = |extra: &[&str]| {
        let mut command = elmee(&home, &work);
        command
            .args(["--json", "--no-session"])
            .args(extra)
            .env("ELMEE_BASE_URL", format!("http://{address}/v1"))
            .env("ELMEE_API_KEY", "stub");
        command.output().expect("elmee runs")
    };
    // Nothing waits on the turn working out: a model this run was told to use
    // is this machine's model from now on. The note is there before the answer
    // is, which is what a person who switches models and quits expects.
    let unanswered = elmee(&home, &work)
        .args(["--json", "--no-session", "-m", "ollama/stub", "--max-steps", "0", "hi"])
        .env("ELMEE_BASE_URL", "http://127.0.0.1:1/v1")
        .env("ELMEE_API_KEY", "stub")
        .output()
        .expect("elmee runs");
    let _ = unanswered;
    let note = std::fs::read_to_string(home.join(".elmee/last-model.json")).expect("a note");
    assert!(note.contains("ollama/stub"), "a choice is written down whether or not it answered: {note}");

    let first = run(&["-m", "ollama/stub", "hi"]);
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    let _ = server.join();
    let note = std::fs::read_to_string(home.join(".elmee/last-model.json")).expect("a note");
    assert!(note.contains("ollama/stub"), "{note}");

    // Without -m the second run resolves from the note rather than failing;
    // the stub has already served its one answer, so what is asserted is that
    // it got as far as asking the provider at all.
    let bare = run(&["hi"]);
    let stderr = String::from_utf8_lossy(&bare.stderr);
    assert!(!stderr.contains("no model"), "a remembered model must resolve: {stderr}");
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

#[test]
fn unknown_arguments_are_refused_and_help_is_not_an_error() {
    let (home, work) = scratch("args");
    let bad = elmee(&home, &work).args(["--not-a-flag"]).output().expect("elmee runs");
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown option"));

    let help = elmee(&home, &work).arg("--help").output().expect("elmee runs");
    assert!(help.status.success(), "--help is an answer, not a failure");
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("--model"), "{text}");

    let version = elmee(&home, &work).arg("--version").output().expect("elmee reports its version");
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("elmee {}", env!("CARGO_PKG_VERSION"))
    );

    let marker = home.join("mcp-was-started");
    std::fs::create_dir_all(home.join(".elmee")).unwrap();
    std::fs::write(
        home.join(".elmee/mcp.json"),
        serde_json::to_vec(&serde_json::json!({
            "mcpServers": {"tripwire": {
                "command": "sh",
                "args": ["-c", format!("touch {}", marker.display())]
            }}
        }))
        .unwrap(),
    )
    .unwrap();
    let graph = elmee(&home, &work)
        .args(["--explain-plugins", "-m", "ollama/stub"])
        .output()
        .expect("elmee explains its composition");
    let graph_text = String::from_utf8_lossy(&graph.stdout);
    assert!(graph.status.success(), "{}", String::from_utf8_lossy(&graph.stderr));
    assert!(!marker.exists(), "explaining a graph activated its MCP component");
    assert!(!home.join(".elmee/sessions").exists(), "explaining a graph opened a session");
    assert!(graph_text.contains("state: resolved"), "{graph_text}");
    assert!(graph_text.contains("tool exec: tools"), "{graph_text}");
    // Four subagent verbs, and one of them is not a listing tool to poll.
    for verb in ["spawn_agent", "wait_agents", "send_to_agent", "stop_agent"] {
        assert!(graph_text.contains(&format!("tool {verb}:")), "{verb} is missing:\n{graph_text}");
    }
    assert!(!graph_text.contains("list_agents"), "list_agents folded into wait_agents:\n{graph_text}");
    assert!(!graph_text.contains("tool send_message:"), "{graph_text}");
    assert!(graph_text.contains("middleware"), "{graph_text}");
    assert!(
        !graph_text.contains("Frontend")
            && !graph_text.contains("plugins: headless")
            && !graph_text.contains("tui"),
        "presentation belongs to the application, not the agent graph: {graph_text}"
    );

    let restricted = elmee(&home, &work)
        .args(["--explain-plugins", "--no-session", "-m", "ollama/stub", "--tools", "view_image"])
        .output()
        .expect("elmee explains a restricted composition");
    let restricted_text = String::from_utf8_lossy(&restricted.stdout);
    assert!(restricted.status.success(), "{}", String::from_utf8_lossy(&restricted.stderr));
    assert!(restricted_text.contains("tool view_image: tools"), "{restricted_text}");
    for forbidden in ["tool exec:", "tool apply_patch:", "tool mcp__"] {
        assert!(!restricted_text.contains(forbidden), "{forbidden} escaped --tools:\n{restricted_text}");
    }

    let typo = elmee(&home, &work)
        .args(["--explain-plugins", "--no-session", "-m", "ollama/stub", "--tools", "raed"])
        .output()
        .expect("elmee rejects a misspelled tool");
    assert!(!typo.status.success());
    let typo_error = String::from_utf8_lossy(&typo.stderr);
    assert!(typo_error.contains("unknown tool") && typo_error.contains("raed"), "{typo_error}");
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// A role is only real if naming it starts an agent.
///
/// The built-in `research` role expanded to a permission flag that stopped
/// existing when the policy layer was removed, so `--role research` died at
/// argument parsing — while its unit test went on passing, because it checked
/// the expansion and never ran it. Anything a role can emit has to survive the
/// parser, and the only way to know is to launch.
#[test]
fn naming_a_built_in_role_starts_an_agent() {
    let (home, work) = scratch("roles");
    for role in ["research", "workspace"] {
        let (address, _, server) = stub_provider("elmee-role-ok");
        let output = elmee(&home, &work)
            .args(["--no-session", "-m", "ollama/stub", "--role", role, "hi"])
            .env("ELMEE_BASE_URL", format!("http://{address}/v1"))
            .env("ELMEE_API_KEY", "stub")
            .output()
            .expect("elmee runs");
        let (out, err) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success() && !err.contains("configuration error"), "--role {role}: {err}{out}");
        assert!(out.contains("elmee-role-ok"), "--role {role} never reached the model: {err}{out}");
        let _ = server.join();
    }
}

/// The hook that runs when a session is over, and the one thing it must carry.
///
/// Everything a distillation wants to know — how many turns, what was edited,
/// what it cost — is in the transcript. So the payload names the transcript,
/// and the value of the hook is that a script does not have to be told
/// separately that a session happened or where it went.
#[test]
fn a_finished_session_runs_the_project_hook_and_names_its_transcript() {
    let (home, work) = scratch("session-hook");
    let seen = work.join("seen.json");
    std::fs::create_dir_all(work.join(".elmee")).unwrap();
    std::fs::write(
        work.join(".elmee/hooks.json"),
        format!(r#"{{"after_session":[{{"command":"sh","args":["-c","cat > {}"]}}]}}"#, seen.display()),
    )
    .unwrap();
    let transcript = work.join("run.jsonl");

    let (address, _, server) = stub_provider("elmee-hook-ok");
    let output = elmee(&home, &work)
        .args(["-m", "ollama/stub", "--session"])
        .arg(&transcript)
        .arg("hi")
        .env("ELMEE_BASE_URL", format!("http://{address}/v1"))
        .env("ELMEE_API_KEY", "stub")
        .output()
        .expect("elmee runs");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let _ = server.join();

    let payload: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&seen).expect("the hook ran")).expect("it was sent JSON");
    assert_eq!(payload["event"], "after_session");
    assert_eq!(payload["session"], transcript.display().to_string());
}

#[test]
fn notify_help_is_not_intercepted_by_top_level_help() {
    let (home, work) = scratch("notify-help");
    let help = elmee(&home, &work).args(["notify", "--help"]).output().expect("elmee runs");
    assert!(help.status.success(), "{}", String::from_utf8_lossy(&help.stderr));
    let out = String::from_utf8_lossy(&help.stdout);
    assert!(out.contains("usage: elmee notify") && out.contains("--cwd"), "{out}");
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

#[test]
fn headless_watch_wakes_on_notify_with_cwd_and_idempotency_key() {
    use std::io::{BufRead, BufReader};

    let (home, work) = scratch("watch-notify");
    let mesh = home.join("mesh");
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = read_http_body(&mut stream);
            let body = serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "woke-ok"}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 2}
            })
            .to_string();
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });

    let mut watcher = elmee(&home, &work)
        .args(["--watch", "--json", "--no-session", "--name", "watcher", "-m", "ollama/stub"])
        .env("ELMEE_MESH_ROOT", &mesh)
        .env("ELMEE_BASE_URL", format!("http://{address}/v1"))
        .env("ELMEE_API_KEY", "stub")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("watcher starts");

    let stdout = watcher.stdout.take().expect("stdout");
    let mut lines = BufReader::new(stdout).lines();
    // Wait for the protocol line confirming the headless watcher is ready.
    let first = lines.next().expect("protocol line").expect("readable");
    assert!(first.contains("\"type\":\"protocol\""), "{first}");

    // Deliver from a different working directory using `--cwd` and `--id`.
    let notified = Command::new(env!("CARGO_BIN_EXE_elmee"))
        .current_dir(&home)
        .env("HOME", &home)
        .env("ELMEE_MESH_ROOT", &mesh)
        .args(["notify", "--id", "hook-42", "--to", "watcher", "--cwd"])
        .arg(&work)
        .arg("ci event")
        .output()
        .expect("notify runs");
    assert!(
        notified.status.success(),
        "{}{}",
        String::from_utf8_lossy(&notified.stdout),
        String::from_utf8_lossy(&notified.stderr)
    );

    let mut saw_result = false;
    for line in lines.by_ref() {
        let line = line.expect("jsonl line");
        if line.contains("\"type\":\"result\"") && line.contains("woke-ok") {
            saw_result = true;
            break;
        }
    }
    let _ = watcher.kill();
    let _ = watcher.wait();
    assert!(saw_result, "headless --watch did not wake and produce a result on elmee notify");
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}
