//! One live doorway per conversation across stoop-chat instances: a local
//! advisory lock (`flock` via std `File::try_lock`) per conversation id.
//!
//! The worker takes the lease before a send (or an approval recovery) and
//! holds it through the turn and its final cleanup; dropping the `Lease`
//! releases it, and the kernel releases it if the process dies. This only
//! coordinates stoop-chat copies on this host. The web chat, Letta Code and
//! headless jobs are not covered (DESIGN.md: they are put in history-only
//! mode before ownership transfers).

use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use crate::config::is_id;

#[derive(Debug)]
pub struct Lease {
    _file: File,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LeaseError {
    /// Another stoop-chat holds this conversation's send.
    Held,
    Io(String),
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LeaseError::Held => write!(f, "another stoop-chat holds this conversation's send"),
            LeaseError::Io(e) => write!(f, "send lock unavailable: {e}"),
        }
    }
}

pub fn lock_dir(state_file: &Path) -> PathBuf {
    state_file.parent().map(|p| p.join("locks")).unwrap_or_else(|| PathBuf::from("locks"))
}

pub fn acquire(dir: &Path, conversation_id: &str) -> Result<Lease, LeaseError> {
    if !is_id(conversation_id) {
        return Err(LeaseError::Io("invalid conversation id".into()));
    }
    fs::create_dir_all(dir).map_err(|e| LeaseError::Io(e.kind().to_string()))?;
    let path = dir.join(format!("{conversation_id}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| LeaseError::Io(e.kind().to_string()))?;
    match file.try_lock() {
        Ok(()) => Ok(Lease { _file: file }),
        Err(TryLockError::WouldBlock) => Err(LeaseError::Held),
        Err(TryLockError::Error(e)) => Err(LeaseError::Io(e.kind().to_string())),
    }
}

/// Release a one-off lease and remove its file. Anyone who opened the file
/// before the unlink can still lock it, so they must re-check what it guards.
pub fn discard(dir: &Path, id: &str, lease: Lease) {
    let _ = fs::remove_file(dir.join(format!("{id}.lock")));
    drop(lease);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_holder_is_refused_until_release() {
        let dir = std::env::temp_dir().join(format!("stoop-chat-lease-{}", std::process::id()));
        let a = acquire(&dir, "local-conv-1").unwrap();
        // flock is per open file description: a second open conflicts even
        // within one process, exactly like a second stoop-chat instance.
        assert_eq!(acquire(&dir, "local-conv-1").unwrap_err(), LeaseError::Held);
        // Other conversations are independent.
        let other = acquire(&dir, "local-conv-2").unwrap();
        drop(a);
        let b = acquire(&dir, "local-conv-1").unwrap();
        drop((b, other));
        assert!(acquire(&dir, "../escape").is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
