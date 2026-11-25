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
    /// First-send creations requested but not yet registered, one per owner.
    /// Written before `conversation_create` and cleared once the outcome is
    /// known, so an uncertain create is resolved before another one. The
    /// owner holds the `lease_name` lock; an unlocked intent was abandoned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_creates: Vec<PendingCreate>,
    /// The single unowned intent of earlier builds; migrated on load.
    #[serde(default, skip_serializing)]
    pending_create: Option<PendingCreate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingCreate {
    #[serde(default)]
    pub id: String,
    pub title: String,
    pub started_at_ms: i64,
}

impl PendingCreate {
    pub fn new(title: String) -> PendingCreate {
        PendingCreate { id: crate::app::new_otid(), title, started_at_ms: now_ms() }
    }

    pub fn lease_name(&self) -> String {
        format!("create-{}", self.id)
    }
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
    /// Read-only: an unreadable file reads as empty and stays where it is.
    pub fn load(path: &Path) -> LocalState {
        fs::read(path).ok().and_then(|t| Self::parse(&t)).unwrap_or_default()
    }

    fn parse(text: &[u8]) -> Option<LocalState> {
        let mut s: LocalState = serde_json::from_slice(text).ok()?;
        s.last_conversation_id = s.last_conversation_id.filter(|i| is_id(i));
        s.created_conversation_ids.retain(|i| is_id(i));
        if let Some(mut old) = s.pending_create.take() {
            old.id = format!("legacy-{}", old.started_at_ms);
            s.pending_creates.push(old);
        }
        s.pending_creates.retain(|p| is_id(&p.lease_name()));
        Some(s)
    }

    /// The writer's read, under the state lock. A corrupt file lists the
    /// threads this client created, so it is set aside before being replaced;
    /// a file that cannot be read is an error, never overwritten.
    fn load_locked(path: &Path) -> std::io::Result<LocalState> {
        let text = match fs::read(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LocalState::default()),
            Err(e) => return Err(e),
        };
        if let Some(s) = Self::parse(&text) {
            return Ok(s);
        }
        fs::rename(path, path.with_extension(format!("corrupt-{}", now_ms())))?;
        Ok(LocalState::default())
    }

    /// Record a creation before it is requested.
    pub fn add_intent(path: &Path, intent: &PendingCreate) -> std::io::Result<()> {
        Self::update(path, |disk| disk.pending_creates.push(intent.clone()))
    }

    /// Forget one settled creation; other instances' intents stay.
    pub fn clear_intent(path: &Path, intent_id: &str) -> std::io::Result<()> {
        Self::update(path, |disk| disk.pending_creates.retain(|p| p.id != intent_id))
    }

    /// Register a created thread and settle its intent in one write.
    pub fn register(&mut self, path: &Path, id: &str, intent_id: Option<&str>) -> std::io::Result<()> {
        Self::update(path, |disk| {
            disk.add_created(&self.created_conversation_ids);
            disk.add_created(&[id.to_owned()]);
            disk.pending_creates.retain(|p| Some(p.id.as_str()) != intent_id);
        })?;
        self.add_created(&[id.to_owned()]);
        Ok(())
    }

    pub fn remember_open(&mut self, path: &Path, id: &str) -> std::io::Result<()> {
        Self::update(path, |disk| {
            disk.add_created(&self.created_conversation_ids);
            disk.last_conversation_id = Some(id.to_owned());
        })?;
        self.last_conversation_id = Some(id.to_owned());
        Ok(())
    }

    /// Created ids only ever accumulate.
    pub fn add_created(&mut self, ids: &[String]) {
        for id in ids {
            if !self.created_conversation_ids.contains(id) {
                self.created_conversation_ids.push(id.clone());
            }
        }
    }

    /// Serialize read-modify-write operations and atomically replace the file.
    fn update(path: &Path, change: impl FnOnce(&mut Self)) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let lock_dir = crate::lease::lock_dir(path);
        fs::create_dir_all(&lock_dir)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_dir.join(".local-state-lock"))?;
        lock.lock()?;
        let mut disk = Self::load_locked(path)?;
        change(&mut disk);
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(&disk)?))?;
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
        LocalState::default().remember_open(&p, "local-conv-1").unwrap();
        assert_eq!(LocalState::load(&p).last_conversation_id.as_deref(), Some("local-conv-1"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn two_instances_do_not_lose_each_others_threads() {
        let dir = std::env::temp_dir().join(format!("porch-chat-merge-{}", std::process::id()));
        let p = dir.join("state.json");
        let mut a = LocalState::load(&p);
        let mut b = LocalState::load(&p);
        a.register(&p, "conv-a", None).unwrap();
        b.remember_open(&p, "pin").unwrap();
        assert_eq!(LocalState::load(&p).created_conversation_ids, vec!["conv-a".to_string()]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_state_is_set_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("porch-chat-corrupt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("state.json");
        fs::write(&p, "{\"created_conversation_ids\":[\"conv-a\"").unwrap();
        assert!(LocalState::load(&p).created_conversation_ids.is_empty());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "a read must not move the file");
        LocalState::default().remember_open(&p, "pin").unwrap();
        let kept = fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains("corrupt-"));
        assert!(kept);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_registry_save_cannot_move_the_resume_target() {
        let dir = std::env::temp_dir().join(format!("porch-chat-target-{}", std::process::id()));
        let path = dir.join("state.json");
        let mut active = LocalState::default();
        active.remember_open(&path, "conv-a").unwrap();
        let mut stale = LocalState::load(&path);
        active.remember_open(&path, "conv-b").unwrap();
        stale.register(&path, "conv-c", None).unwrap();
        assert_eq!(LocalState::load(&path).last_conversation_id.as_deref(), Some("conv-b"));
        active.remember_open(&path, "conv-d").unwrap();
        let disk = LocalState::load(&path);
        assert_eq!(disk.last_conversation_id.as_deref(), Some("conv-d"));
        assert_eq!(disk.created_conversation_ids, ["conv-c"]);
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
    fn intents_are_scoped_to_their_owner() {
        let dir = std::env::temp_dir().join(format!("porch-chat-pc-{}", std::process::id()));
        let p = dir.join("state.json");
        let (a, b) = (PendingCreate::new("same".into()), PendingCreate::new("same".into()));
        LocalState::add_intent(&p, &a).unwrap();
        LocalState::add_intent(&p, &b).unwrap();
        LocalState::default().remember_open(&p, "pin").unwrap();
        LocalState::clear_intent(&p, &a.id).unwrap();
        assert_eq!(LocalState::load(&p).pending_creates, vec![b.clone()]);
        LocalState::default().register(&p, "conv-b", Some(&b.id)).unwrap();
        let disk = LocalState::load(&p);
        assert!(disk.pending_creates.is_empty());
        assert_eq!(disk.created_conversation_ids, ["conv-b"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn earlier_builds_intent_is_migrated() {
        let s = LocalState::parse(br#"{"last_conversation_id":null,"pending_create":{"title":"hi","started_at_ms":5}}"#).unwrap();
        assert_eq!(s.pending_creates, vec![PendingCreate { id: "legacy-5".into(), title: "hi".into(), started_at_ms: 5 }]);
        assert!(!serde_json::to_string(&s).unwrap().contains("pending_create\""));
    }

    #[test]
    fn unreadable_state_is_an_error_not_an_overwrite() {
        let dir = std::env::temp_dir().join(format!("porch-chat-unread-{}", std::process::id()));
        let p = dir.join("state.json");
        fs::create_dir_all(&p).unwrap(); // reading a directory fails
        assert!(LocalState::default().remember_open(&p, "pin").is_err());
        assert!(p.is_dir());
        let _ = fs::remove_dir_all(dir);
    }
}
