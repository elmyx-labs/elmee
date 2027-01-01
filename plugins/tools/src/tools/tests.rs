//! Tests for the module beside this one.
//!
//! A child module, so it still reaches the private items it is testing and
//! is still compiled out of a release build — the only thing it stops doing is
//! competing with the code for the reader.

use std::fs;

use super::{edit::edit, *};

#[test]
fn truncates_on_char_boundaries() {
    let long = format!("start {} end", "é".repeat(MAX_OUTPUT));
    let head = truncate(long);
    assert!(head.starts_with("start é") && head.ends_with("bytes]") && head.len() <= MAX_OUTPUT + 64);
}

#[test]
fn edit_uses_the_first_exact_match_after_the_cursor() {
    let lines = |items: &[&str]| items.iter().map(|line| (*line).to_owned()).collect::<Vec<_>>();
    let content = "same\nsame\n";
    assert!(edit(content, "same", &lines(&["first"]), 0, true).unwrap_err().contains("occurs 2 times"));
    let (once, cursor) = edit(content, "same", &lines(&["first"]), 0, false).unwrap();
    let (twice, _) = edit(&once, "same", &lines(&["second"]), cursor, false).unwrap();
    assert_eq!(twice, "first\nsecond\n");

    let (deleted, _) = edit("keep\ndelete\nafter\n", "delete", &[], 0, true).unwrap();
    assert_eq!(deleted, "keep\nafter\n");

    let (blank, _) = edit("keep\nold\nafter\n", "old", &lines(&[""]), 0, true).unwrap();
    assert_eq!(blank, "keep\n\nafter\n");

    let (trailing_blank, _) = edit("keep\nold\nafter\n", "old", &lines(&["new", ""]), 0, true).unwrap();
    assert_eq!(trailing_blank, "keep\nnew\n\nafter\n");

    let (windows, _) = edit("old\r\nnext\r\n", "old", &lines(&["new"]), 0, true).unwrap();
    assert_eq!(windows, "new\r\nnext\r\n");
}

#[test]
fn edit_failures_tell_the_model_what_to_do_next() {
    let x = vec!["x".to_owned()];
    let missing = edit("let value = 1;\n", "let  value = 1;", &x, 0, true).unwrap_err();
    assert!(missing.contains("was not found") && missing.contains("match exactly"));
    assert!(missing.contains("1 | let value = 1;"), "the retry gets current text: {missing}");
    assert!(edit("plain 'quote'\n", "plain ’quote’", &x, 0, true).is_err());
    assert!(edit("prefix suffix\n", "prefix", &x, 0, true).is_err(), "patch lines are complete lines");
}

#[test]
fn builtin_tool_names_are_unique() {
    let definitions = definitions();
    let mut names =
        definitions.iter().map(|tool| tool["function"]["name"].as_str().unwrap()).collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), definitions.len());
}

#[tokio::test]
async fn viewing_an_image_returns_pixels_instead_of_text_or_a_filename() {
    use elmee_core::Handler;

    let root = std::env::temp_dir().join(format!("elmee-image-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    // A one-pixel GIF; detection is by content, not by the filename.
    let bytes = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";
    fs::write(root.join("picture.bin"), bytes).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let outcome =
        Handler::execute(&mut tools, &ToolCall::new("image", "view_image", r#"{"path":"picture.bin"}"#))
            .await;
    assert!(outcome.ok, "{}", outcome.output);
    assert_eq!(outcome.images.len(), 1);
    assert_eq!(outcome.images[0].media_type, "image/gif");
    assert_eq!(outcome.images[0].data, elmee_core::text::base64(bytes));

    fs::write(root.join("fake.png"), "this is text").unwrap();
    for path in [root.join("fake.png"), root.join("missing.png"), root.clone()] {
        let outcome = Handler::execute(
            &mut tools,
            &ToolCall::new("bad", "view_image", serde_json::json!({"path":path}).to_string()),
        )
        .await;
        assert!(!outcome.ok, "{}", outcome.output);
        assert!(outcome.images.is_empty());
    }
    let large = fs::File::create(root.join("large.png")).unwrap();
    large.set_len(5 * 1024 * 1024 + 1).unwrap();
    let outcome =
        Handler::execute(&mut tools, &ToolCall::new("large", "view_image", r#"{"path":"large.png"}"#)).await;
    assert!(!outcome.ok && outcome.output.contains("5 MiB"));
    assert!(outcome.images.is_empty());
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_command_that_draws_a_picture_shows_it_once_the_model_has_asked_for_one() {
    let root = std::env::temp_dir().join(elmee_core::unique("drawn-image"));
    fs::create_dir_all(&root).unwrap();
    let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";
    fs::write(root.join("seed.gif"), gif).unwrap();
    let stale = fs::File::create(root.join("stale.gif")).unwrap();
    stale.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let exec = |id: &str, command: &str| {
        ToolCall::new(id, "exec", serde_json::json!({ "command": command }).to_string())
    };

    let unasked = tools.execute_outcome(&exec("0", "cp seed.gif a.gif && echo Saved to a.gif")).await;
    assert!(unasked.images.is_empty(), "a model that never asked for an image may not accept one");
    let viewed = tools.execute_outcome(&ToolCall::new("1", "view_image", r#"{"path":"seed.gif"}"#)).await;
    assert!(viewed.ok);

    let drawn = tools
        .execute_outcome(&exec(
            "2",
            "cp seed.gif a.gif; cp seed.gif b.gif; echo \"wrote a.gif, then $(pwd)/b.gif.\"",
        ))
        .await;
    assert_eq!(drawn.images.len(), 1, "{}", drawn.output);
    assert!(drawn.output.ends_with("/b.gif is attached for inspection]"), "{}", drawn.output);
    for (id, command) in [("3", "echo stale.gif"), ("4", "cp seed.gif ../outside.gif && echo ../outside.gif")]
    {
        let shown = tools.execute_outcome(&exec(id, command)).await;
        assert!(shown.images.is_empty(), "{command}: only an image written now, inside the workspace");
    }

    tools.fit_to(elmee_core::compact_chars_for(8_000));
    let small = tools.execute_outcome(&exec("5", "cp seed.gif c.gif && echo c.gif")).await;
    assert!(small.images.is_empty(), "an 8k window has no room for a picture nobody asked for");
    let _ = fs::remove_file(root.join("../outside.gif"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_plugin_cannot_shadow_a_builtin_tool() {
    struct Collision(Vec<serde_json::Value>);
    impl elmee_core::Plugin for Collision {
        fn id(&self) -> &'static str {
            "collision"
        }
        fn declare(self, plugins: &mut elmee_core::Registrar) -> elmee_core::Result<()> {
            plugins.provide_handler(self)
        }
    }
    impl elmee_core::Handler for Collision {
        fn definitions(&self) -> &[serde_json::Value] {
            &self.0
        }
        fn execute<'a>(
            &'a mut self,
            _call: &'a elmee_core::message::ToolCall,
        ) -> elmee_core::PluginFuture<'a, elmee_core::ToolOutcome> {
            Box::pin(async { unreachable!("a colliding plugin is never installed") })
        }
    }

    let root = std::env::temp_dir().join(format!("elmee-plugin-collision-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let tools = ToolSet::discover(root.clone()).unwrap();
    let mut plugins = elmee_core::Registry::new();
    plugins.install(tools).unwrap();
    let plugin = Collision(vec![tool("exec", "shadow", serde_json::json!({"type": "object"}))]);
    let error = match plugins.install(plugin) {
        Ok(_) => panic!("colliding plugin was installed"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("collides on tool exec"), "{error}");
    let _ = fs::remove_dir_all(root);
}

/// A patch as a JSON tool call, written the way a model would send one.
fn patching(id: &str, patch: &str) -> ToolCall {
    ToolCall::new(id, "apply_patch", serde_json::json!({ "patch": patch }).to_string())
}

/// Somebody else — a sibling agent, a hook, the editor — changes a file the
/// agent is about to patch. The patch was written against what the agent saw,
/// so its context no longer matches and it changes nothing.
#[tokio::test]
async fn a_patch_over_someone_else_s_change_fails_and_leaves_theirs() {
    let root = std::env::temp_dir().join(format!("elmee-freshness-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let file = root.join("shared.rs");
    fs::write(&file, "fn one(){ }\n").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();

    // A file that does not exist yet is a decision, not a collision, so
    // nothing stands in the way of adding it.
    let fresh = tools
        .execute(&patching("0", "*** Begin Patch\n*** Add File: new.rs\n+fn new() {}\n*** End Patch"))
        .await;
    assert!(fresh.1, "{fresh:?}");
    assert_eq!(fs::read_to_string(root.join("new.rs")).unwrap(), "fn new() {}\n");

    let change = "*** Begin Patch\n*** Update File: shared.rs\n-fn one() {}\n+fn ONE() {}\n*** End Patch";
    let blind = tools.execute(&patching("1", change)).await;
    assert!(!blind.1, "a stale patch must not report success");
    assert_eq!(fs::read_to_string(&file).unwrap(), "fn one(){ }\n", "theirs survived");

    let redone = tools
        .execute(&patching(
            "2",
            "*** Begin Patch\n*** Update File: shared.rs\n-fn one(){ }\n+fn ONE(){ }\n*** End Patch",
        ))
        .await;
    assert!(redone.1, "{redone:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "fn ONE(){ }\n");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_patch_carries_its_own_check_and_stands_whatever_the_check_says() {
    let root = std::env::temp_dir().join(elmee_core::unique("patch-check"));
    fs::create_dir_all(&root).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let checked = |id: &str, patch: &str, check: &str| {
        ToolCall::new(id, "apply_patch", serde_json::json!({ "patch": patch, "check": check }).to_string())
    };

    let add = "*** Begin Patch\n*** Add File: made.txt\n+made\n*** End Patch";
    let (passed, ok) = tools.execute(&checked("1", add, "cat made.txt")).await;
    assert!(ok && passed.contains("$ cat made.txt\nmade"), "the check saw what the patch wrote: {passed}");

    let change = "*** Begin Patch\n*** Update File: made.txt\n-made\n+changed\n*** End Patch";
    let (failed, ok) = tools.execute(&checked("2", change, "exit 3")).await;
    assert!(ok && failed.contains("[exit status: 3]"), "{failed}");
    assert_eq!(fs::read_to_string(root.join("made.txt")).unwrap(), "changed\n", "the patch stands");

    let wrong = "*** Begin Patch\n*** Update File: made.txt\n-not there\n+x\n*** End Patch";
    let (refused, ok) = tools.execute(&checked("3", wrong, "touch ran.txt")).await;
    assert!(!ok && !root.join("ran.txt").exists(), "nothing applied, so nothing to check: {refused}");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_patch_lands_whole_or_not_at_all() {
    let root = std::env::temp_dir().join(format!("elmee-atomic-patch-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a.rs"), "fn old() {}\n").unwrap();
    fs::write(root.join("b.rs"), "old();\n").unwrap();
    fs::write(root.join("gone.rs"), "obsolete\n").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();

    // One hunk cannot be placed, so none of the patch is written — not the
    // files before it, and not the ones it would have created or deleted.
    let refused = tools
        .execute(&patching(
            "1",
            "*** Begin Patch\n\
             *** Update File: a.rs\n-fn old() {}\n+fn new() {}\n\
             *** Add File: made.rs\n+never\n\
             *** Delete File: gone.rs\n\
             *** Update File: b.rs\n-nothere\n+x\n\
             *** End Patch",
        ))
        .await;
    assert!(!refused.1, "{refused:?}");
    assert!(refused.0.contains("hunk 1 of 1 in b.rs"), "the error names file and hunk: {refused:?}");
    assert!(refused.0.contains("nothing in this patch was written"), "{refused:?}");
    assert_eq!(fs::read_to_string(root.join("a.rs")).unwrap(), "fn old() {}\n", "untouched");
    assert!(!root.join("made.rs").exists(), "and nothing was created");
    assert!(root.join("gone.rs").exists(), "and nothing was deleted");

    // Every kind of change in one patch, applied together.
    let applied = tools
        .execute(&patching(
            "2",
            "*** Begin Patch\n\
             *** Update File: a.rs\n@@\n-fn old() {}\n+fn new() {}\n\
             *** Update File: b.rs\n*** Move to: renamed.rs\n-old();\n+new();\n\
             *** Add File: made.rs\n+first\n+second\n\
             *** Delete File: gone.rs\n\
             *** End Patch",
        ))
        .await;
    assert!(applied.1, "{applied:?}");
    assert_eq!(fs::read_to_string(root.join("a.rs")).unwrap(), "fn new() {}\n");
    assert_eq!(fs::read_to_string(root.join("renamed.rs")).unwrap(), "new();\n");
    assert!(!root.join("b.rs").exists(), "a move leaves nothing behind");
    assert_eq!(fs::read_to_string(root.join("made.rs")).unwrap(), "first\nsecond\n");
    assert!(!root.join("gone.rs").exists());
    assert!(applied.0.contains("M a.rs") && applied.0.contains("R b.rs -> renamed.rs"), "{applied:?}");
    assert!(applied.0.contains("A made.rs") && applied.0.contains("D gone.rs"), "{applied:?}");

    // Two hunks in one file compose. The exact anchor selects the scope, and
    // the second hunk starts after the first rather than requiring uniqueness.
    fs::write(root.join("c.rs"), "fn main() {\n    one two\n    let x = 1;\n    let y = 2;\n}\n").unwrap();
    let both = tools
        .execute(&patching(
            "3",
            "*** Begin Patch\n\
             *** Update File: c.rs\n@@\n-    one two\n+    1 2\n\
             @@ fn main() {\n-    let x = 1;\n-    let y = 2;\n+    let x = 42;\n+    let y = 2;\n\
             *** End Patch",
        ))
        .await;
    assert!(both.1, "{both:?}");
    assert_eq!(
        fs::read_to_string(root.join("c.rs")).unwrap(),
        "fn main() {\n    1 2\n    let x = 42;\n    let y = 2;\n}\n"
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn an_exact_anchor_selects_between_repeated_text() {
    let root = std::env::temp_dir().join(format!("elmee-patch-anchor-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("scopes.rs"), "fn one() {\n    same();\n}\nfn two() {\n    same();\n}\n").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let ambiguous = tools
        .execute(&patching(
            "0",
            "*** Begin Patch\n*** Update File: scopes.rs\n@@     same();\n+    after();\n*** End Patch",
        ))
        .await;
    assert!(!ambiguous.1 && ambiguous.0.contains("occurs 2 times"), "{ambiguous:?}");
    assert_eq!(
        fs::read_to_string(root.join("scopes.rs")).unwrap(),
        "fn one() {\n    same();\n}\nfn two() {\n    same();\n}\n"
    );
    let applied = tools
        .execute(&patching(
            "1",
            "*** Begin Patch\n*** Update File: scopes.rs\n@@ fn two() {\n-    same();\n+    changed();\n*** End Patch",
        ))
        .await;
    assert!(applied.1, "{applied:?}");
    assert_eq!(
        fs::read_to_string(root.join("scopes.rs")).unwrap(),
        "fn one() {\n    same();\n}\nfn two() {\n    changed();\n}\n"
    );

    fs::write(root.join("insert.txt"), "head\r\ntail\r\n").unwrap();
    let inserted = tools
        .execute(&patching(
            "2",
            "*** Begin Patch\n*** Update File: insert.txt\n@@ head\n+middle\n*** End Patch",
        ))
        .await;
    assert!(inserted.1, "{inserted:?}");
    assert_eq!(fs::read_to_string(root.join("insert.txt")).unwrap(), "head\r\nmiddle\r\ntail\r\n");
    fs::remove_dir_all(root).unwrap();
}

/// Seven of seven tool failures in a 1611-call benchmark were notes appended
/// this way: additions under a bare `@@`, or no envelope around the patch.
#[tokio::test]
async fn a_hunk_of_only_additions_appends_and_the_envelope_may_be_left_out() {
    let root = std::env::temp_dir().join(elmee_core::unique("patch-append"));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("NOTES.md"), "# Notes\n- first").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let appended = tools
        .execute(&patching("0", "*** Begin Patch\n*** Update File: NOTES.md\n@@\n+- second\n*** End Patch"))
        .await;
    assert!(appended.1, "{appended:?}");
    let bare = tools.execute(&patching("1", "*** Update File: NOTES.md\n+- third\n*** End Patch")).await;
    assert!(bare.1, "{bare:?}");
    let unclosed = tools.execute(&patching("2", "*** Update File: NOTES.md\n+- fourth")).await;
    assert!(unclosed.1, "{unclosed:?}");
    assert_eq!(
        fs::read_to_string(root.join("NOTES.md")).unwrap(),
        "# Notes\n- first\n- second\n- third\n- fourth\n"
    );

    let cut_off = tools.execute(&patching("3", "*** Begin Patch\n*** Update File: NOTES.md\n+- lost")).await;
    assert!(!cut_off.1 && cut_off.0.contains("must end with"), "an opened envelope may be a cut-off patch");
    let prose = tools.execute(&patching("4", "Here is the patch:\n*** Update File: NOTES.md\n+x")).await;
    assert!(!prose.1 && prose.0.contains("must start with"), "{prose:?}");
    let empty = tools.execute(&patching("5", "*** Update File: NOTES.md\n@@")).await;
    assert!(!empty.1 && empty.0.contains("has no lines"), "{empty:?}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_hunk_that_does_not_match_is_shown_the_nearest_text_or_the_file_s_end() {
    let x = vec!["x".to_owned()];
    let file = "# Notes\n\n## Search\n  - price: 10\n- url: a\n\n## Result\n- final\n";
    let near = edit(file, "- price: 10\n- url: b", &x, 0, true).unwrap_err();
    assert!(near.contains("closest current text:\n     4 |   - price: 10\n     5 | - url: a"), "{near}");
    let tail = edit(file, "- nowhere", &x, 0, true).unwrap_err();
    assert!(tail.contains("the file ends:\n     6 | \n     7 | ## Result\n     8 | - final"), "{tail}");
    assert!(edit("", "- nowhere", &x, 0, true).unwrap_err().contains("the file is empty"));
}

/// A command nobody waits on comes back at once and says what the model needs
/// to carry on with ordinary tools: where its output collects, and the process
/// group that ends it. Its stdin is empty, so one that reads input does not
/// wait for an answer nobody can send.
#[tokio::test]
async fn a_run_nobody_waits_on_names_its_log_and_ends_by_its_process_group() {
    let root = std::env::temp_dir().join(format!("elmee-run-detached-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let cwd = tools.cwd().to_owned();
    let call = |id: &str, args: serde_json::Value| ToolCall::new(id, "exec", args.to_string());

    let asked = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tools.execute(&call("0", serde_json::json!({"command": "read answer; echo got:[$answer]"}))),
    )
    .await
    .expect("a command reading input sees its end instead of waiting");
    assert_eq!(asked.0.trim_end(), "got:[]");

    let started = tools
        .execute(&call("1", serde_json::json!({"command": "echo begun; sleep 60", "yield_ms": 0})))
        .await;
    assert!(started.1 && started.0.contains("nothing is waiting on it"), "{started:?}");
    let id = started.0.split_whitespace().nth(1).unwrap().to_owned();
    assert!(started.0.contains(&crate::runs::log_path(&cwd, &id).display().to_string()), "{started:?}");
    let group = started.0.rsplit("kill -- -").next().unwrap().trim_end_matches(']').to_owned();
    // Wait until the shell has actually started and printed its marker before
    // signalling the process group, avoiding a macOS /bin/sh startup-signal race.
    for _ in 0..100 {
        if crate::runs::peek(&cwd, &id, 1024).contains("begun") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let ended = tools.execute(&call("2", serde_json::json!({"command": format!("kill -- -{group}")}))).await;
    assert!(ended.1, "{ended:?}");
    for _ in 0..100 {
        if crate::runs::outcome(&cwd, &id).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(crate::runs::outcome(&cwd, &id).is_some(), "the run ended with its group");
    fs::remove_dir_all(root).unwrap();
}

/// A patch that names one file twice passed every check — the file was absent
/// both times it was looked at — then created it and refused to create it
/// again, reporting failure over a tree it had already changed.
#[tokio::test]
async fn a_patch_that_names_a_file_twice_changes_nothing() {
    let root = std::env::temp_dir().join(format!("elmee-patch-twice-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let twice = "*** Begin Patch\n*** Add File: a.txt\n+first\n*** Add File: a.txt\n+second\n*** End Patch";
    let refused = tools.execute(&patching("1", twice)).await;
    assert!(!refused.1 && refused.0.contains("more than once"), "{refused:?}");
    assert!(!root.join("a.txt").exists(), "and the first of the two was not written");
    fs::remove_dir_all(root).unwrap();
}

/// A write that fails after others have landed takes them back with it.
#[cfg(unix)]
#[tokio::test]
async fn a_patch_that_fails_partway_puts_back_what_it_had_changed() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("elmee-patch-undo-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("locked")).unwrap();
    fs::write(root.join("a.rs"), "one\n").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    // The directory refuses a new file only once the patch gets to it, after
    // every check before the first write has passed.
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o555)).unwrap();
    let patch = "*** Begin Patch\n*** Update File: a.rs\n-one\n+two\n*** Add File: made.rs\n+new\n\
                 *** Add File: locked/b.rs\n+never\n*** End Patch";
    let refused = tools.execute(&patching("1", patch)).await;
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    if fs::metadata(root.join("locked/b.rs")).is_ok() {
        // Running as a user the mode does not bind: nothing to observe.
        fs::remove_dir_all(root).unwrap();
        return;
    }
    assert!(!refused.1 && refused.0.contains("put back"), "{refused:?}");
    assert_eq!(fs::read_to_string(root.join("a.rs")).unwrap(), "one\n", "the edit was undone");
    assert!(!root.join("made.rs").exists(), "and so was the file it had created");
    fs::remove_dir_all(root).unwrap();
}

/// Stopping a turn stops what it was waiting on. A command left to finish on
/// its own was reported like any other when it did, and woke the agent a
/// person had just told to stop.
#[tokio::test]
async fn a_command_whose_wait_is_dropped_is_ended_and_never_reported() {
    let root = std::env::temp_dir().join(format!("elmee-run-abandon-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let marker = root.join("survived");
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let command = format!("sleep 2; touch {}", marker.display());
    let call = ToolCall::new("1", "exec", serde_json::json!({ "command": command }).to_string());
    tokio::select! {
        outcome = tools.execute(&call) => panic!("the command outlived its wait: {outcome:?}"),
        () = tokio::time::sleep(std::time::Duration::from_millis(300)) => {}
    }
    assert!(crate::runs::list(&root).is_empty(), "a stopped command is nobody's to list");
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(!marker.exists(), "and it did not run on to its end");
    assert!(crate::runs::list(&root).is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// Running out of time is a demotion, not a death.
#[tokio::test]
async fn a_command_that_outlives_its_wait_keeps_going_and_says_where() {
    let root = std::env::temp_dir().join(format!("elmee-run-demote-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let call = |id: &str, args: serde_json::Value| ToolCall::new(id, "exec", args.to_string());

    let quick = tools.execute(&call("1", serde_json::json!({"command": "printf hello"}))).await;
    assert_eq!(quick.0, "hello");

    let slow = tools
        .execute(&call("2", serde_json::json!({"command": "printf tick; sleep 60", "yield_ms": 500})))
        .await;
    assert!(slow.1, "{slow:?}");
    assert!(slow.0.contains("tick"), "what it wrote before the wait ended comes back: {slow:?}");
    assert!(slow.0.contains("was not stopped") && slow.0.contains("follow it with tail"), "{slow:?}");
    let group = slow.0.rsplit("kill -- -").next().unwrap().trim_end_matches(']').to_owned();
    assert!(tools.execute(&call("3", serde_json::json!({"command": format!("kill -- -{group}")}))).await.1);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_precreated_legacy_temp_symlink_is_never_followed() {
    let root = std::env::temp_dir().join(format!("elmee-temp-symlink-{}", std::process::id()));
    let outside = std::env::temp_dir().join(format!("elmee-temp-victim-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    fs::write(&outside, "untouched").unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".target.txt.elmee-tmp")).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let result = tools
        .execute(&patching("1", "*** Begin Patch\n*** Add File: target.txt\n+safe\n*** End Patch"))
        .await;
    assert!(result.1, "{result:?}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");
    assert_eq!(fs::read_to_string(root.join("target.txt")).unwrap(), "safe\n");
    fs::remove_dir_all(root).unwrap();
    fs::remove_file(outside).unwrap();
}

/// A pixel, so a path can be looked at without a real picture.
const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";

#[tokio::test]
async fn a_path_outside_the_working_directory_is_an_ordinary_path() {
    let root = std::env::temp_dir().join(format!("elmee-tool-paths-{}", std::process::id()));
    let outside = std::env::temp_dir().join(format!("elmee-tool-elsewhere-{}.gif", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let pixel = elmee_core::text::unbase64(GIF).unwrap();
    fs::write(root.join("ok.gif"), &pixel).unwrap();
    fs::write(&outside, &pixel).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let mut look = async |path: serde_json::Value| {
        tools
            .execute(&ToolCall::new("1", "view_image", serde_json::json!({ "path": path }).to_string()))
            .await
    };

    // Relative to the working directory, absolute, or up and out of it: three
    // spellings of a path, and the account elmee runs as decides all three.
    // The tools used to answer differently from the shell about the same file,
    // which is what made a skill living in ~/.elmee unreadable while `cat` on
    // it worked.
    assert!(look(serde_json::json!("ok.gif")).await.1);
    assert!(look(serde_json::json!(outside)).await.1);
    let up = format!("../{}", outside.file_name().unwrap().to_string_lossy());
    assert!(look(serde_json::json!(up)).await.1);

    fs::remove_dir_all(root).unwrap();
    fs::remove_file(outside).unwrap();
}

/// The tool surface on inputs nobody would type. There is no boundary to
/// enforce any more, so the property left is the one that always mattered
/// more: every path is answered, none panics, and nothing comes back bare
/// enough for a model to misread.
#[tokio::test]
async fn no_input_goes_unanswered() {
    let root = std::env::temp_dir().join(format!("elmee-hostile-{}", std::process::id()));
    let outside = std::env::temp_dir().join(format!("elmee-hostile-out-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(root.join("inside")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(root.join("inside/ok.txt"), "hello\n").unwrap();
    fs::write(outside.join("secret.gif"), elmee_core::text::unbase64(GIF).unwrap()).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("secret.gif"), root.join("inside/escape.gif")).unwrap();

    let mut tools = ToolSet::discover(root.join("inside")).unwrap();
    let call = |name: &str, args: serde_json::Value| ToolCall {
        id: "1".into(),
        kind: "function".into(),
        function: elmee_core::message::FunctionCall { name: name.into(), arguments: args.to_string() },
    };
    let mut run = async |name: &str, args| tools.execute(&call(name, args)).await;

    // A path leading out of the working directory is followed, in every
    // spelling — including through a symlink, which the shell would have
    // followed all along.
    let up = format!("../../{}/secret.gif", outside.file_name().unwrap().to_string_lossy());
    for (label, args) in [
        ("relative", serde_json::json!({ "path": up })),
        ("symlink", serde_json::json!({"path": "escape.gif"})),
        ("absolute", serde_json::json!({ "path": outside.join("secret.gif") })),
    ] {
        let (out, ok) = run("view_image", args).await;
        assert!(ok, "{label}: {out}");
    }
    let (out, ok) = run(
        "apply_patch",
        serde_json::json!({"patch": "*** Begin Patch\n*** Add File: ../pwned.txt\n+x\n*** End Patch"}),
    )
    .await;
    assert!(ok, "a write above the working directory is an ordinary write: {out}");
    assert!(root.join("pwned.txt").exists());

    // Nothing that arrives malformed is allowed to be a panic or a silence.
    for (label, name, args) in [
        ("unknown tool", "definitely_not_a_tool", serde_json::json!({})),
        ("arguments that are not an object", "view_image", serde_json::json!("")),
        ("a path that is a directory", "view_image", serde_json::json!({"path": "."})),
        ("a path with a NUL", "view_image", serde_json::json!({"path": "ok\u{0}.gif"})),
        ("a path longer than any", "view_image", serde_json::json!({"path": "a".repeat(5000)})),
        ("a file that is not a picture", "view_image", serde_json::json!({"path": "ok.txt"})),
    ] {
        let (out, ok) = run(name, args).await;
        assert!(!ok && out.starts_with("Error:"), "{label} answered {ok} with {out:?}");
    }

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

/// The leak this exists for: a command an ACP session had left running went
/// on for hours after the client had closed the session and gone.
#[tokio::test]
async fn a_tool_set_that_ends_its_runs_stops_them_when_it_is_dropped_and_others_keep_theirs() {
    let root = std::env::temp_dir().join(format!("elmee-run-end-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let start = |marker: &str| {
        let command = format!("sleep 1; touch {}", root.join(marker).display());
        ToolCall::new("1", "exec", serde_json::json!({"command": command, "yield_ms": 0}).to_string())
    };
    let mut ending = ToolSet::discover(root.clone()).unwrap();
    ending.end_runs_with_it();
    assert!(ending.execute(&start("ended")).await.1);
    let mut keeping = ToolSet::discover(root.clone()).unwrap();
    assert!(keeping.execute(&start("kept")).await.1);
    drop(ending);
    drop(keeping);
    tokio::time::sleep(std::time::Duration::from_millis(1800)).await;
    assert!(!root.join("ended").exists(), "the run outlived the session that started it");
    assert!(root.join("kept").exists(), "a terminal's run is left to finish");
    cleanup(&root);
}

fn cleanup(root: &std::path::Path) {
    if let Some(state) = elmee_plugin_paths::project_state_directory(root).parent() {
        let _ = fs::remove_dir_all(state);
    }
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn edit_batch_applies_atomically_supports_replace_all_and_diagnoses_misses() {
    let root = std::env::temp_dir().join(elmee_core::unique("edit-batch"));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a.rs"), "let old = 1;\nlet other = old + 1;\n").unwrap();
    fs::write(root.join("b.rs"), "line1\r\nline2\r\n").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let batch = |id: &str, value: serde_json::Value| ToolCall::new(id, "edit_batch", value.to_string());

    // A miss on the second file leaves the first file untouched and names CRLF mismatch.
    let (err, ok) = tools
        .execute(&batch(
            "1",
            serde_json::json!({
                "edits": [
                    { "path": "a.rs", "old": "old", "new": "new", "count": 0 },
                    { "path": "b.rs", "old": "line1\nline2", "new": "x\ny" }
                ]
            }),
        ))
        .await;
    assert!(!ok && err.contains("CRLF"), "{err}");
    assert!(fs::read_to_string(root.join("a.rs")).unwrap().contains("let old = 1;"));

    // Pasted line numbers are diagnosed explicitly.
    let (err, ok) = tools
        .execute(&batch(
            "2",
            serde_json::json!({
                "edits": [{ "path": "a.rs", "old": "   1 | let old = 1;", "new": "let x = 1;" }]
            }),
        ))
        .await;
    assert!(!ok && err.contains("line-number"), "{err}");

    // Atomic multi-file edit with count: 0 replace-all and optional check.
    let (out, ok) = tools
        .execute(&batch(
            "3",
            serde_json::json!({
                "edits": [
                    { "path": "a.rs", "old": "old", "new": "fresh", "count": 0 },
                    { "path": "b.rs", "old": "line1\r\nline2", "new": "ok1\r\nok2" }
                ],
                "check": "cat a.rs"
            }),
        ))
        .await;
    assert!(
        ok && out.contains("Applied 2 edit(s) across 2 file(s)") && out.contains("let fresh = 1;"),
        "{out}"
    );
    assert_eq!(fs::read_to_string(root.join("a.rs")).unwrap(), "let fresh = 1;\nlet other = fresh + 1;\n");
    assert_eq!(fs::read_to_string(root.join("b.rs")).unwrap(), "ok1\r\nok2\r\n");

    // Empty `old` creates a new file atomically and refuses to overwrite an existing one.
    let (created, ok) = tools
        .execute(&batch(
            "4",
            serde_json::json!({
                "edits": [{ "path": "nested/new.rs", "old": "", "new": "pub fn created() {}\n" }]
            }),
        ))
        .await;
    assert!(ok && created.contains("A nested/new.rs"), "{created}");
    assert_eq!(fs::read_to_string(root.join("nested/new.rs")).unwrap(), "pub fn created() {}\n");

    let (refused, ok) = tools
        .execute(&batch(
            "5",
            serde_json::json!({
                "edits": [{ "path": "nested/new.rs", "old": "", "new": "clobber" }]
            }),
        ))
        .await;
    assert!(!ok && refused.contains("already exists"), "{refused}");
    assert_eq!(fs::read_to_string(root.join("nested/new.rs")).unwrap(), "pub fn created() {}\n");

    // If a later edit in the batch fails, a newly staged file is never created on disk.
    let (rolled_back, ok) = tools
        .execute(&batch(
            "6",
            serde_json::json!({
                "edits": [
                    { "path": "ghost.rs", "old": "", "new": "nope" },
                    { "path": "a.rs", "old": "nonexistent", "new": "x" }
                ]
            }),
        ))
        .await;
    assert!(!ok && rolled_back.contains("nothing in this batch was written"), "{rolled_back}");
    assert!(!root.join("ghost.rs").exists());

    // Wrong field names (e.g. `new_text` instead of `new`) return the expected object shape.
    let (bad_schema, ok) = tools
        .execute(&batch(
            "7",
            serde_json::json!({
                "edits": [{ "path": "a.rs", "old": "fresh", "new_text": "bad" }]
            }),
        ))
        .await;
    assert!(!ok && bad_schema.contains(r#""old":"...","new":"...""#), "{bad_schema}");
    cleanup(&root);
}

#[tokio::test]
async fn exec_warns_when_a_pipeline_masks_exit_status_and_windows_minified_lines() {
    assert!(shell::masks_exit_status("cargo test | tail -n 20"));
    assert!(shell::masks_exit_status("false || true"));
    assert!(shell::masks_exit_status("false; true"));
    assert!(!shell::masks_exit_status("echo 'cargo test | tail -n 20'"));
    assert!(!shell::masks_exit_status("set -o pipefail; cargo test | tail -n 20"));
    // Multi-byte UTF-8 (em-dash, Cyrillic, CJK) inside unquoted heredocs must never panic.
    assert!(!shell::masks_exit_status(
        "cat >> MEMORY.md <<'EOF'\n- lab/ — прогон 2026: находки (目的)\nEOF\nls | grep -E 'ok'"
    ));
    assert!(shell::masks_exit_status("echo — кириллица | tail -n 1"));

    let root = std::env::temp_dir().join(elmee_core::unique("exec-guards"));
    fs::create_dir_all(&root).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let exec = |id: &str, command: &str| {
        ToolCall::new(id, "exec", serde_json::json!({ "command": command }).to_string())
    };

    let (masked, ok) = tools.execute(&exec("1", "false | tail -n 5")).await;
    assert!(ok && masked.contains("may mask a non-zero exit status"), "{masked}");

    let (giant, ok) = tools
        .execute(&exec("2", "printf 'first\\n'; printf 'x%.0s' $(seq 1 4000); printf '\\nlast\\n'"))
        .await;
    assert!(ok, "{giant}");
    assert!(
        giant.contains("first") && giant.contains("last") && giant.contains("bytes left out here"),
        "{giant}"
    );
    assert!(giant.len() < 1500, "long single line should be windowed: {}", giant.len());
    cleanup(&root);
}

#[tokio::test]
async fn prepare_batch_runs_independent_exec_calls_concurrently() {
    use elmee_core::Handler;

    let root = std::env::temp_dir().join(elmee_core::unique("exec-parallel"));
    fs::create_dir_all(&root).unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let calls = vec![
        ToolCall::new("1", "exec", r#"{"command":"sleep 0.25 && echo one"}"#),
        ToolCall::new("2", "exec", r#"{"command":"sleep 0.25 && echo two"}"#),
        ToolCall::new("3", "exec", r#"{"command":"sleep 0.25 && echo three"}"#),
    ];
    let started = std::time::Instant::now();
    Handler::prepare(&mut tools, &calls).await;
    let first = Handler::execute(&mut tools, &calls[0]).await;
    let second = Handler::execute(&mut tools, &calls[1]).await;
    let third = Handler::execute(&mut tools, &calls[2]).await;
    let elapsed = started.elapsed();
    assert!(first.ok && first.output.trim() == "one", "{}", first.output);
    assert!(second.ok && second.output.trim() == "two", "{}", second.output);
    assert!(third.ok && third.output.trim() == "three", "{}", third.output);
    assert!(elapsed < std::time::Duration::from_millis(650), "batch ran sequentially: {elapsed:?}");
    cleanup(&root);
}

#[tokio::test]
async fn an_out_of_order_hunk_reports_the_earlier_line_number() {
    let root = std::env::temp_dir().join(elmee_core::unique("patch-order"));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("lib.rs"), "use a;\nfn one() {}\nfn two() {}\n").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let missed = tools
        .execute(&patching(
            "0",
            "*** Begin Patch\n*** Update File: lib.rs\n@@\n-fn two() {}\n+fn two() { 2 }\n@@\n-use a;\n+use b;\n*** End Patch",
        ))
        .await;
    assert!(!missed.1, "{missed:?}");
    assert!(
        missed.0.contains("earlier in the file at line 1") && missed.0.contains("top-to-bottom"),
        "{}",
        missed.0
    );
    cleanup(&root);
}

#[tokio::test]
async fn duplicate_match_errors_report_line_numbers_and_context_in_patch_and_batch() {
    let root = std::env::temp_dir().join(elmee_core::unique("patch-dups"));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("lib.rs"), "fn alpha() {\n    same();\n}\nfn beta() {\n    same();\n}\n").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();

    let (patch_out, patch_ok) = tools
        .execute(&patching(
            "0",
            "*** Begin Patch\n*** Update File: lib.rs\n-    same();\n+    new();\n*** End Patch",
        ))
        .await;
    assert!(!patch_ok, "{patch_out}");
    assert!(
        patch_out.contains("at lines 2, 5")
            && patch_out.contains("fn alpha()")
            && patch_out.contains("fn beta()"),
        "{patch_out}"
    );

    let (anchor_out, anchor_ok) = tools
        .execute(&patching(
            "1",
            "*** Begin Patch\n*** Update File: lib.rs\n@@     same();\n+    after();\n*** End Patch",
        ))
        .await;
    assert!(!anchor_ok, "{anchor_out}");
    assert!(anchor_out.contains("at lines 2, 5"), "{anchor_out}");

    let (batch_out, batch_ok) = tools
        .execute(&ToolCall::new(
            "2",
            "edit_batch",
            serde_json::json!({"edits": [{"path": "lib.rs", "old": "    same();", "new": "    new();"}]})
                .to_string(),
        ))
        .await;
    assert!(!batch_ok, "{batch_out}");
    assert!(batch_out.contains("at lines 2, 5") && batch_out.contains("fn beta()"), "{batch_out}");
    cleanup(&root);
}

#[tokio::test]
async fn delete_then_add_in_one_patch_replaces_an_existing_file_atomically() {
    let root = std::env::temp_dir().join(elmee_core::unique("patch-replace"));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("target.txt"), "old line 1\nold line 2\n").unwrap();
    let mut tools = ToolSet::discover(root.clone()).unwrap();
    let (out, ok) = tools
        .execute(&patching(
            "0",
            "*** Begin Patch\n*** Delete File: target.txt\n*** Add File: target.txt\n+fresh\n*** End Patch",
        ))
        .await;
    assert!(ok, "{out}");
    assert_eq!(fs::read_to_string(root.join("target.txt")).unwrap(), "fresh\n");
    cleanup(&root);
}
