//! Plugins supplied by the local coding toolkit.

use std::path::{Path, PathBuf};

use elmee_core::{Plugin, PluginFuture, Registrar, Result, ToolOutcome, message::ToolCall};

use crate::tools::ToolSet;

impl elmee_core::Handler for ToolSet {
    fn definitions(&self) -> &[serde_json::Value] {
        ToolSet::definitions(self)
    }

    fn prepare<'a>(&'a mut self, calls: &'a [ToolCall]) -> PluginFuture<'a, ()> {
        Box::pin(self.prepare_batch(calls))
    }

    fn execute<'a>(&'a mut self, call: &'a ToolCall) -> PluginFuture<'a, ToolOutcome> {
        Box::pin(self.execute_outcome(call))
    }
}

impl Plugin for ToolSet {
    fn id(&self) -> &'static str {
        "tools"
    }

    fn declare(self, plugins: &mut Registrar) -> Result<()> {
        plugins.provide_handler(self)?;
        plugins.provide_middleware(crate::changed::ChangedFiles)
    }
}

/// Workspace identity and attachment discovery. It is separate from tools so
/// a non-coding agent can expose another world without inheriting file tools.
pub struct WorkspacePlugin {
    cwd: PathBuf,
    roots: Vec<PathBuf>,
}

impl WorkspacePlugin {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        Self { cwd, roots: Vec::new() }
    }

    pub fn with_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.roots = roots.into_iter().map(|root| root.canonicalize().unwrap_or(root)).collect();
        self
    }
}

impl elmee_core::Workspace for WorkspacePlugin {
    fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn attachments(&self, prompt: &str) -> Vec<elmee_core::message::Image> {
        prompt
            .split(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .filter(|word| word.contains('.'))
            .filter_map(|word| {
                let word = word.trim_start_matches('@').trim_end_matches(['.', ',', ';', ':', '!', '?']);
                self.cwd.join(word).canonicalize().ok().filter(|path| {
                    path.starts_with(&self.cwd) || self.roots.iter().any(|root| path.starts_with(root))
                })
            })
            .filter(|path| crate::tools::images::named_like_image(path))
            .filter_map(|path| crate::tools::images::load(&path).ok())
            .take(4)
            .collect()
    }
}

impl Plugin for WorkspacePlugin {
    fn id(&self) -> &'static str {
        "workspace"
    }

    fn declare(self, plugins: &mut Registrar) -> Result<()> {
        plugins.provide_service::<dyn elmee_core::Workspace>(std::rc::Rc::new(self));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_attachments_can_come_from_an_explicit_additional_root() {
        use elmee_core::Workspace;
        let root = std::env::temp_dir().join(elmee_core::unique("workspace-roots"));
        let (main, extra) = (root.join("main"), root.join("extra"));
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        let (main, extra) = (main.canonicalize().unwrap(), extra.canonicalize().unwrap());
        let image = extra.join("image.gif");
        std::fs::write(
            &image,
            elmee_core::text::unbase64("R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==").unwrap(),
        )
        .unwrap();
        let prompt = image.to_string_lossy();
        assert!(WorkspacePlugin::new(&main).attachments(&prompt).is_empty());
        assert_eq!(WorkspacePlugin::new(main).with_roots(vec![extra]).attachments(&prompt).len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }
}
