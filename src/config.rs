//! Launch configuration: env file, loopback destination pin, bearer-token file.
//!
//! The household env file (`~/.config/puck-chat/env`) is the one source of
//! settings. Values already in the process environment win, so a caller can
//! override any of them for one run.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const DEFAULT_URL: &str = "ws://127.0.0.1:4610";
const MAX_TOKEN_FILE_BYTES: u64 = 4096;

#[derive(Debug, Clone)]
pub struct Config {
    /// Normalized `ws://127.0.0.1:4610/ws` (SDK `normalizeBaseUrl`).
    pub ws_url: String,
    pub token_file: PathBuf,
    pub agent_id: String,
    pub porch_conversation_id: Option<String>,
    pub registry_file: PathBuf,
    pub state_file: PathBuf,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// Parse `KEY=VALUE` lines; `#` comments and blank lines skipped, optional
/// surrounding quotes and a leading `export ` tolerated.
pub fn parse_env_file(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(v);
            out.insert(k.trim().to_string(), v.to_string());
        }
    }
    out
}

pub fn is_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
}

/// Accept only ws:// to a loopback host, and normalize the path to `/ws` the
/// way the SDK does (empty or `/` path becomes `/ws`; `channel` query dropped —
/// we never add a query at all).
pub fn pin_loopback_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let rest = if let Some(r) = raw.strip_prefix("ws://") {
        r
    } else if let Some(r) = raw.strip_prefix("http://") {
        r
    } else {
        return Err("App Server URL must be ws:// (loopback only)".into());
    };
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority.split(']').next().map(|h| format!("{h}]")).unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        return Err("App Server URL must point at a loopback host".into());
    }
    let path = if path.is_empty() || path == "/" { "/ws" } else { path };
    Ok(format!("ws://{authority}{path}"))
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let env_path = std::env::var_os("PORCH_CHAT_ENV_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config/puck-chat/env"));
        let file_vars = fs::read_to_string(&env_path)
            .map(|t| parse_env_file(&t))
            .unwrap_or_default();
        let get = |k: &str| -> Option<String> {
            std::env::var(k)
                .ok()
                .or_else(|| file_vars.get(k).cloned())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };

        let ws_url = pin_loopback_url(&get("PUCK_APP_URL").unwrap_or_else(|| DEFAULT_URL.into()))?;
        let token_file = PathBuf::from(get("PUCK_TOKEN_FILE").ok_or_else(|| {
            format!("PUCK_TOKEN_FILE is not set (env or {})", env_path.display())
        })?);
        let agent_id = get("PUCK_CHAT_AGENT_ID").ok_or("PUCK_CHAT_AGENT_ID is not set")?;
        if !is_id(&agent_id) {
            return Err("PUCK_CHAT_AGENT_ID is not a valid id".into());
        }
        let porch_conversation_id = get("PUCK_PORCH_CONVERSATION_ID").filter(|s| is_id(s));
        let registry_file = get("PORCH_CHAT_REGISTRY").map(PathBuf::from).unwrap_or_else(|| {
            let own = home().join(".config/porch-chat/registry.json");
            if own.exists() {
                own
            } else {
                // Migration seed: Puck Chat's own registry (ids only).
                PathBuf::from("/srv/goodfellow/repos/puck-chat/.data/puck-chat-state.json")
            }
        });
        let state_file = get("PORCH_CHAT_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".local/state/porch-chat/state.json"));
        Ok(Config { ws_url, token_file, agent_id, porch_conversation_id, registry_file, state_file })
    }
}

/// Read the bearer token on connect: a bounded regular file holding one
/// printable-ASCII token with no spaces. Errors never include the token.
pub fn read_token(path: &Path) -> Result<String, String> {
    // Name the path, so a stale PUCK_TOKEN_FILE (an old home, say) is visible.
    let p = path.display();
    let meta = fs::metadata(path).map_err(|e| format!("token file {p} is unreadable: {e}"))?;
    if !meta.is_file() {
        return Err(format!("token file {p} is not a regular file"));
    }
    if meta.len() > MAX_TOKEN_FILE_BYTES {
        return Err(format!("token file {p} is too large"));
    }
    let mut buf = String::new();
    fs::File::open(path)
        .and_then(|f| f.take(MAX_TOKEN_FILE_BYTES).read_to_string(&mut buf))
        .map_err(|e| format!("token file {p} is unreadable: {e}"))?;
    let token = buf.trim();
    if token.is_empty() {
        return Err(format!("token file {p} is empty"));
    }
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!("token file {p} must hold one printable token without spaces"));
    }
    Ok(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_pin() {
        assert_eq!(pin_loopback_url("ws://127.0.0.1:4610").unwrap(), "ws://127.0.0.1:4610/ws");
        assert_eq!(pin_loopback_url("ws://127.0.0.1:4610/").unwrap(), "ws://127.0.0.1:4610/ws");
        assert_eq!(pin_loopback_url("ws://127.0.0.1:4610/ws?channel=x").unwrap(), "ws://127.0.0.1:4610/ws");
        assert!(pin_loopback_url("ws://10.0.0.2:4610").is_err());
        assert!(pin_loopback_url("wss://127.0.0.1:4610").is_err());
        assert!(pin_loopback_url("ws://127.0.0.1.evil:4610").is_err());
    }

    #[test]
    fn env_parse() {
        let m = parse_env_file("# c\nA=1\nexport B=\"two\"\n\nC='3'\n");
        assert_eq!(m["A"], "1");
        assert_eq!(m["B"], "two");
        assert_eq!(m["C"], "3");
    }

    #[test]
    fn token_errors_name_the_path_not_the_token() {
        let dir = std::env::temp_dir().join(format!("porch-chat-tok-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing");
        let e = read_token(&missing).unwrap_err();
        assert!(e.contains(&missing.display().to_string()), "{e}");
        let bad = dir.join("bad");
        fs::write(&bad, "sekrit with space").unwrap();
        let e = read_token(&bad).unwrap_err();
        assert!(e.contains(&bad.display().to_string()) && !e.contains("sekrit"), "{e}");
        fs::remove_dir_all(&dir).ok();
    }
}
