//! Small local files: the thread registry (ids only) and the last opened
//! conversation. No transcript is ever stored.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::is_id;

/// Puck Chat's registry format (`app/api/_lib/registry.ts`), read as the
/// migration seed: `{porchId?, webConversationIds[]}`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryFile {
    porch_id: Option<String>,
    #[serde(default)]
    web_conversation_ids: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub pin: Option<String>,
    pub threads: Vec<String>,
}

impl Registry {
    /// Pin precedence: `PUCK_PORCH_CONVERSATION_ID`, then the seed's `porchId`.
    pub fn load(path: &Path, env_pin: Option<String>) -> Registry {
        let file: RegistryFile = fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let pin = env_pin.or(file.porch_id).filter(|s| is_id(s));
        let threads = file.web_conversation_ids.into_iter().filter(|s| is_id(s)).collect();
        Registry { pin, threads }
    }

    pub fn members(&self) -> Vec<String> {
        let mut out: Vec<String> = self.pin.iter().cloned().collect();
        for t in &self.threads {
            if !out.contains(t) {
                out.push(t.clone());
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalState {
    pub last_conversation_id: Option<String>,
    /// Threads this client created (spike threads); registry members.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_conversation_ids: Vec<String>,
}

impl LocalState {
    pub fn load(path: &Path) -> LocalState {
        fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<LocalState>(&t).ok())
            .map(|mut s| {
                s.last_conversation_id = s.last_conversation_id.filter(|i| is_id(i));
                s
            })
            .unwrap_or_default()
    }

    /// Atomic: write a sibling temp file, then rename over.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(self)?))?;
        fs::rename(&tmp, path)
    }
}

/// Which thread to open first: the remembered one if it is still a member of
/// the live catalog (unarchived, right agent), else the pin.
pub fn choose_initial(remembered: Option<&str>, catalog: &[String], pin: Option<&str>) -> Option<String> {
    remembered
        .filter(|r| catalog.iter().any(|c| c == r))
        .or(pin.filter(|p| catalog.iter().any(|c| c == p)))
        .or(pin)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_choice() {
        let cat = vec!["a".to_string(), "pin".to_string()];
        assert_eq!(choose_initial(Some("a"), &cat, Some("pin")).as_deref(), Some("a"));
        assert_eq!(choose_initial(Some("gone"), &cat, Some("pin")).as_deref(), Some("pin"));
        assert_eq!(choose_initial(None, &cat, Some("pin")).as_deref(), Some("pin"));
    }

    #[test]
    fn state_roundtrip() {
        let dir = std::env::temp_dir().join(format!("porch-chat-test-{}", std::process::id()));
        let p = dir.join("state.json");
        LocalState { last_conversation_id: Some("local-conv-1".into()), ..Default::default() }.save(&p).unwrap();
        assert_eq!(LocalState::load(&p).last_conversation_id.as_deref(), Some("local-conv-1"));
        let _ = fs::remove_dir_all(dir);
    }
}
