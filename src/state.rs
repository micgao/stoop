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
    /// A first-send creation that was requested but not yet registered.
    /// Written before `conversation_create` and cleared once the outcome is
    /// known, so an uncertain create is resolved before another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_create: Option<PendingCreate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingCreate {
    pub title: String,
    pub started_at_ms: i64,
}

pub fn now_ms() -> i64 {
    (crate::transport::now_nanos() / 1_000_000) as i64
}

/// Parse the server's `YYYY-MM-DDTHH:MM:SS(.fff)Z` timestamps to Unix ms.
pub fn parse_iso_utc_ms(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z').or_else(|| s.strip_suffix("+00:00"))?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>());
    let (y, m, dd) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let mut t = hms.split(':').map(|p| p.parse::<i64>());
    let (hh, mm, ss) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
    let ms: i64 = format!("{:0<3}", &frac[..frac.len().min(3)]).parse().ok()?;
    // Days from civil (Howard Hinnant).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + dd - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 24 + hh) * 60 + mm) * 60_000 + ss * 1000 + ms)
}

impl LocalState {
    pub fn load(path: &Path) -> LocalState {
        let Ok(text) = fs::read_to_string(path) else { return LocalState::default() };
        match serde_json::from_str::<LocalState>(&text) {
            Ok(mut s) => {
                s.last_conversation_id = s.last_conversation_id.filter(|i| is_id(i));
                s.created_conversation_ids.retain(|i| is_id(i));
                s
            }
            Err(_) => {
                // It lists the threads this client created and the next save
                // would replace it: set it aside instead of losing it.
                let _ = fs::rename(path, path.with_extension(format!("corrupt-{}", now_ms())));
                LocalState::default()
            }
        }
    }

    /// Atomic (and serialized across instances): write a sibling temp file, then rename over.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        // Another porch-chat may have registered threads since we loaded:
        // created ids only ever accumulate, so keep the union.
        let lock_dir = crate::lease::lock_dir(path);
        fs::create_dir_all(&lock_dir)?;
        let lock = fs::File::create(lock_dir.join("state.lock"))?;
        lock.lock()?;
        let mut merged = self.clone();
        for id in LocalState::load(path).created_conversation_ids {
            if !merged.created_conversation_ids.contains(&id) {
                merged.created_conversation_ids.push(id);
            }
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(&merged)?))?;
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

    #[test]
    fn two_instances_do_not_lose_each_others_threads() {
        let dir = std::env::temp_dir().join(format!("porch-chat-merge-{}", std::process::id()));
        let p = dir.join("state.json");
        let mut a = LocalState::load(&p);
        let mut b = LocalState::load(&p);
        a.created_conversation_ids.push("conv-a".into());
        a.save(&p).unwrap();
        b.last_conversation_id = Some("pin".into());
        b.save(&p).unwrap();
        assert_eq!(LocalState::load(&p).created_conversation_ids, vec!["conv-a".to_string()]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_state_is_set_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("porch-chat-corrupt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("state.json");
        fs::write(&p, "{\"created_conversation_ids\":[\"conv-a\"").unwrap();
        LocalState::load(&p).save(&p).unwrap();
        let kept = fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains("corrupt-"));
        assert!(kept);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn iso_parse() {
        assert_eq!(parse_iso_utc_ms("1970-01-01T00:00:00Z"), Some(0));
        // The pin's created_at as the server reports it.
        assert_eq!(parse_iso_utc_ms("2026-11-22T18:18:46.240Z"), Some(1795371526240));
        assert_eq!(parse_iso_utc_ms("2026-11-22T18:18:46Z"), Some(1795371526000));
        assert_eq!(parse_iso_utc_ms("not a date"), None);
    }

    #[test]
    fn pending_create_roundtrip() {
        let dir = std::env::temp_dir().join(format!("porch-chat-pc-{}", std::process::id()));
        let p = dir.join("state.json");
        let s = LocalState { pending_create: Some(PendingCreate { title: "hi".into(), started_at_ms: 5 }), ..Default::default() };
        s.save(&p).unwrap();
        assert_eq!(LocalState::load(&p).pending_create, s.pending_create);
        let _ = fs::remove_dir_all(dir);
    }
}
