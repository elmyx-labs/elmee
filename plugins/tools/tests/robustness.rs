//! End-to-end checks against the public API; unit behavior lives in-module.

use elmee_core::message::ToolCall;
use elmee_plugin_tools::tools::ToolSet;

#[tokio::test]
async fn command_output_is_bounded_and_keeps_its_last_words() {
    let root = std::env::temp_dir().join(format!("elmee-verify-bound-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    // A command's last words are where the reason is, so its tail is kept.
    let flood = r#"{"command":"head -c 300000 /dev/zero | tr '\\0' 'x'; echo the-end; exit 3"}"#;
    let (out, _) = tools.execute(&ToolCall::new("1", "exec", flood)).await;
    assert!(out.len() <= 51 * 1024 + 200, "unbounded command output: {}", out.len());
    assert!(out.contains("the-end") && out.contains("[exit status: 3]"), "the tail is what is kept");
    if let Some(state) = elmee_plugin_paths::project_state_directory(&root).parent() {
        let _ = std::fs::remove_dir_all(state);
    }
    std::fs::remove_dir_all(root).unwrap();
}
