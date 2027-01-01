//! Where the built-in file tools read and write.
//!
//! Not a boundary. The working directory is what a relative path is resolved
//! against and what a report is shown relative to; an absolute path is used as
//! written. What the agent may touch is decided by the account elmee runs as,
//! which is the only place it was ever decided honestly — a second answer
//! inside the process refused work the operator had allowed, and disagreed
//! with the shell about the same file.
//!
//! What this does own is the part that is about correctness rather than
//! authority: a file that changes while an edit is being applied to it is
//! somebody else's work, so the edit is refused rather than applied over it.

use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

use ring::digest::{Context, SHA256};

use crate::{Error, Result};

pub(super) type Fingerprint = [u8; 32];

pub(super) struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub(super) fn new(root: PathBuf) -> Result<Self> {
        Ok(Self { root })
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// The absolute path a tool argument names.
    pub(super) fn resolve(&self, path: &str) -> Result<PathBuf> {
        let path = Path::new(path);
        let joined = if path.is_absolute() { path.to_path_buf() } else { self.root.join(path) };
        Ok(normalize(&joined))
    }

    /// Current text plus the identity that must still be current at commit.
    pub(super) fn edit_source(&self, path: &str) -> Result<(PathBuf, String, Fingerprint)> {
        let target = self.resolve(path)?;
        let bytes = fs::read(&target)?;
        let current = fingerprint(&bytes);
        let text =
            String::from_utf8(bytes).map_err(|_| Error::Tool(format!("{} is not UTF-8 text", path)))?;
        Ok((target, text, current))
    }

    /// Where a file that does not exist yet would go.
    pub(super) fn creation_target(&self, path: &str) -> Result<PathBuf> {
        let target = self.resolve(path)?;
        if target.symlink_metadata().is_ok() {
            return Err(Error::Tool(format!(
                "{path} already exists; update it instead of adding it \
                 (or delete then add it in one patch to replace it whole)"
            )));
        }
        Ok(target)
    }

    /// The identity a file must still have for a deletion to be the one asked
    /// for. Same rule as an edit: what changes meanwhile is somebody else's work.
    pub(super) fn delete_source(&self, path: &str) -> Result<(PathBuf, Fingerprint)> {
        let target = self.resolve(path)?;
        let current = self
            .current_fingerprint(&target)?
            .ok_or_else(|| Error::Tool(format!("{path} does not exist")))?;
        Ok((target, current))
    }

    pub(super) fn remove(&self, target: &Path, expected: Fingerprint) -> Result<()> {
        self.verify(target, Some(expected))?;
        fs::remove_file(target)?;
        Ok(())
    }

    pub(super) fn commit(&self, target: &Path, content: &str, expected: Option<Fingerprint>) -> Result<()> {
        self.verify(target, expected)?;
        // Crash-safe replacement is one mechanism for the whole workspace, and
        // this is now an ordinary path like every other caller's.
        elmee_plugin_atomic::write(
            target,
            content.as_bytes(),
            elmee_plugin_atomic::Options { preserve_mode: true, ..Default::default() },
        )?;
        Ok(())
    }

    pub(super) fn verify(&self, target: &Path, expected: Option<Fingerprint>) -> Result<()> {
        if self.current_fingerprint(target)? != expected {
            return Err(changed(target));
        }
        Ok(())
    }

    fn current_fingerprint(&self, target: &Path) -> Result<Option<Fingerprint>> {
        match fs::File::open(target) {
            Ok(mut file) => {
                let mut digest = Context::new(&SHA256);
                let mut chunk = [0_u8; 64 * 1024];
                loop {
                    let bytes = file.read(&mut chunk)?;
                    if bytes == 0 {
                        break;
                    }
                    digest.update(&chunk[..bytes]);
                }
                Ok(Some(digest.finish().as_ref().try_into().expect("SHA-256 length")))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

/// Fold away `.` and `..` without touching the filesystem, so a path reads
/// back the way a person wrote it. Symlinks are left to the kernel.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(super) fn fingerprint(bytes: &[u8]) -> Fingerprint {
    let mut digest = Context::new(&SHA256);
    digest.update(bytes);
    digest.finish().as_ref().try_into().expect("SHA-256 length")
}

fn changed(target: &Path) -> Error {
    Error::Tool(format!(
        "{} changed on disk while this patch was being applied — another agent, a command, or the editor wrote to it. Look at it again and redo this change against the new contents; applying yours now would drop theirs.",
        target.display()
    ))
}
