//! What the model is offered, and how its arguments are read.
//!
//! Kept apart from the carrying out. A description is a contract with the
//! model and changes for reasons of prompting; an implementation changes for
//! reasons of behaviour. Nothing here executes anything.

use serde::Deserialize;
use serde_json::{Value, json};

pub(super) fn definitions() -> Vec<Value> {
    // A description is the one place a rule about a tool travels with the tool
    // that it is about, so the mechanics live here rather than in a system
    // prompt that is paid for whether or not the tool is ever offered. It is
    // still paid for on every request, so each says its fact once.
    const SPECS: &[(&str, &str, &str)] = &[
        (
            "view_image",
            "Attach a local PNG, JPEG, GIF or WebP image, at most 5 MiB, so an image-capable model \
             can see it; a command's output is only text. Resize a larger image or render a PDF \
             page with system tools first",
            r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
        ),
        (
            "apply_patch",
            "Create, change, rename and delete files as one atomic patch. Prefer edit_batch for \
             targeted edits and creating new files; use apply_patch for moving or deleting files. \
             Batch related multi-file edits into one patch or parallel calls instead of editing \
             one file per turn. \
             Hunks apply from top to bottom. Context and removed lines match exactly; use \
             `@@` followed by a unique exact complete line from the file (never unified-diff line \
             numbers like `@@ -10,5 +10,6 @@`) to start a hunk after that line. A first hunk that \
             occurs more than once needs an anchor; later hunks use the first match after the \
             preceding one. A hunk of only + lines and no @@ appends to the file. The patch is \
             one string:\n\
             *** Begin Patch\n\
             *** Add File: path/to/new.rs\n\
             +every line of the new file, each prefixed with +\n\
             *** Update File: path/to/existing.rs\n\
             *** Move to: path/to/renamed.rs\n\
             @@ optional unique exact complete line before this hunk\n\
             \x20unchanged context line\n\
             -line to remove\n\
             +line to add\n\
             *** Delete File: path/to/gone.rs\n\
             *** End Patch",
            r#"{"type":"object","properties":{"patch":{"type":"string"},"check":{"type":"string","description":"Optional shell command to run once the patch applies (omit on intermediate edits; run once after related edits are complete)"}},"required":["patch"]}"#,
        ),
        (
            "edit_batch",
            "Apply exact old->new text replacements across one or more files in a single atomic \
             call, or create a new file by setting old to \"\" (refuses if the file already \
             exists). Prefer this over apply_patch for targeted edits, renames inside files and \
             creating new files. The whole batch applies or nothing does. Default count is 1 (must \
             match uniquely); set count: 0 to replace every occurrence in that file.",
            r#"{"type":"object","properties":{"edits":{"type":"array","minItems":1,"items":{"type":"object","properties":{"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"},"count":{"type":"integer","minimum":0,"description":"Expected matches to replace (default 1; 0 replaces all)"}},"required":["path","old","new"]}},"check":{"type":"string","description":"Optional shell command to run once the batch applies (omit on intermediate edits)"}},"required":["edits"]}"#,
        ),
        (
            "exec",
            "Run a shell command in the working directory.\n\
             Explore with shell tools (rg, rg --files, ls, cat, jq, pipelines; fall back silently \
             if a binary is absent, e.g. grep for rg). Batch independent read/search calls in \
             parallel. Output is bounded and truncation is marked — read the named log rather than \
             guessing, and omit decorative separators like echo ====.\n\
             Edit files with edit_batch or apply_patch, not cat >, heredocs, sed -i or throwaway \
             scripts (bulk formatters/codemods and >> log appends are fine). Undo your own edits by \
             patching back — never git reset --hard or git checkout --. Prefer explicit checked \
             paths over globs or $()/backticks, and never target recursive/destructive commands at \
             home, root or workspace directories.\n\
             Long commands keep running in the background after the wait and notify you on finish \
             (never sleep to wait). Use wake_on for a daemon/watcher to wake on a log line without \
             polling, or `elmee notify --to \"$ELMEE_AGENT\"` from a script. Stdin is empty: pass \
             answers via flags or pipes.",
            r#"{"type":"object","properties":{"command":{"type":"string"},"yield_ms":{"type":"integer","minimum":0,"description":"How long to wait before returning. 0 returns as soon as the run starts: use it for work longer than a couple of minutes (a build, a test suite, a training job) or a server. Omitted waits the default"},"max_output_bytes":{"type":"integer","minimum":1,"description":"Cap on the output this call returns, at most 48 KiB. Longer output keeps its beginning and its end and names the log holding the rest"},"wake_on":{"type":"string","description":"Optional case-insensitive substring (or '|'-separated patterns) to watch in live output; returns early if matched during yield_ms or wakes you once in the background without polling"}},"required":["command"]}"#,
        ),
    ];
    SPECS
        .iter()
        .map(|(name, description, schema)| {
            tool(name, description, serde_json::from_str(schema).expect("valid built-in tool schema"))
        })
        .collect()
}

/// Build a model-facing tool definition. Hosts use this to declare the tools
/// they answer through `Interactor::host_tool`, which the core never executes
/// itself.
pub fn tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({"type":"function", "function": {
        "name": name, "description": description, "parameters": parameters
    }})
}

macro_rules! args {
    ($($name:ident { $($field:ident: $kind:ty),* $(,)? })*) => {$ (
        #[derive(Deserialize)]
        pub(super) struct $name { $( pub(super) $field: $kind, )* }
    )*};
}

args! {
    ImageArgs { path: String }
    PatchArgs { patch: String, check: Option<String> }
    EditItem { path: String, old: String, new: String, count: Option<usize> }
    EditBatchArgs { edits: Vec<EditItem>, check: Option<String> }
    ExecArgs {
        command: String,
        yield_ms: Option<u64>,
        max_output_bytes: Option<u64>,
        wake_on: Option<String>,
    }
}
