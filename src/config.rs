//! Launch configuration: env file, loopback destination pin, bearer-token file.
//!
//! Settings come from an env file: a profile in `~/.config/porch/`
//! (`<name>.env`, selected by `--profile`, `PORCH_PROFILE`, or
//! `DEFAULT_PROFILE` in `~/.config/porch/config`), or the legacy
//! `~/.config/puck-chat/env` when no profile is selected. Values already
//! in the process environment win, so a caller can override any of them
//! for one run; `--token-file`, `--env-file` and `--agent-id` beat both.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use clap::{Args, Parser};

pub const DEFAULT_URL: &str = "ws://127.0.0.1:4610";
const MAX_TOKEN_FILE_BYTES: u64 = 4096;

#[derive(Debug, Clone)]
pub struct Config {
    /// The selected profile (`--profile`, `PORCH_PROFILE`, or
    /// `DEFAULT_PROFILE` in `~/.config/porch/config`), if any.
    pub profile: Option<String>,
    /// Normalized `ws://127.0.0.1:4610/ws` (SDK `normalizeBaseUrl`).
    pub ws_url: String,
    pub token_file: PathBuf,
    pub agent_id: String,
    pub porch_conversation_id: Option<String>,
    pub registry_file: PathBuf,
    pub state_file: PathBuf,
    /// `PORCH_CHAT_PERMISSION_MODE`, unvalidated (see approval::normalize_mode).
    pub permission_mode: Option<String>,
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

/// Key bindings, shown after the flag list in `--help`.
const KEYS_HELP: &str = "Keys: Tab threads/composer · Enter send/open · Shift-Enter (or Ctrl-J) newline · \
PgUp/PgDn scroll · Ctrl-R reconnect · Ctrl-C quit";

/// The porch-chat command line. With no mode flag it opens the terminal UI.
#[derive(Debug, Parser)]
#[command(
    name = "porch-chat",
    about = "Puck's household terminal client for the loopback App Server.",
    after_help = KEYS_HELP,
    args_override_self = true
)]
pub struct Cli {
    /// Read-only wire check; prints shapes, never content, then exits.
    #[arg(long)]
    pub probe: bool,
    /// List the bound agent's threads, then exit.
    #[arg(long)]
    pub list: bool,
    /// List the profiles in ~/.config/porch (name and agent id), then exit.
    #[arg(long)]
    pub list_profiles: bool,
    /// Cross-instance lease check for one conversation: exit 0 if free, 3 if held.
    #[arg(long, value_name = "ID", num_args = 0..=1, default_missing_value = "")]
    pub lease_probe: Option<String>,
    /// One live turn in a throwaway thread, headless.
    #[arg(long)]
    pub spike_turn: bool,
    /// Message for --spike-turn.
    #[arg(long, value_name = "TEXT", num_args = 0..=1)]
    pub message: Option<String>,
    #[command(flatten)]
    pub overrides: Overrides,
}

/// Per-run overrides of what the env file (or process env) says.
#[derive(Debug, Clone, Default, PartialEq, Args)]
pub struct Overrides {
    /// Bearer-token file; beats PUCK_TOKEN_FILE.
    #[arg(long, value_name = "PATH", value_parser = parse_token_file)]
    pub token_file: Option<PathBuf>,
    /// Env file to read; beats PORCH_CHAT_ENV_FILE, the selected
    /// profile's file, and the legacy ~/.config/puck-chat/env.
    #[arg(long, value_name = "PATH")]
    pub env_file: Option<String>,
    /// Agent to bind; beats PUCK_CHAT_AGENT_ID, so one env file can serve several residents.
    #[arg(long, value_name = "ID")]
    pub agent_id: Option<String>,
    /// Profile to load from ~/.config/porch/<name>.env; beats PORCH_PROFILE
    /// and DEFAULT_PROFILE in ~/.config/porch/config. `none` selects no
    /// profile (the legacy env file), overriding the default.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
}

/// `--token-file` must name a path: an empty value (or a flag swallowed via
/// `--token-file=--x`) is an error, as with the hand-rolled parser it replaces.
fn parse_token_file(v: &str) -> Result<PathBuf, String> {
    let v = v.trim();
    if v.is_empty() || v.starts_with("--") {
        return Err("--token-file needs a path".into());
    }
    Ok(PathBuf::from(v))
}

/// Trimmed, non-empty: the `get()` rule, so an empty source falls through.
fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// A profile name names a file, so it must be a single safe component:
/// an id, but never `.` or `..`.
pub fn is_profile_name(s: &str) -> bool {
    is_id(s) && s != "." && s != ".." && !s.starts_with('.')
}

/// The profiles directory: `~/.config/porch`.
pub fn porch_dir(home: &Path) -> PathBuf {
    home.join(".config/porch")
}

/// A profile's env file: `~/.config/porch/<name>.env`, in the same
/// KEY=VALUE format as the legacy env file.
pub fn profile_env_path(home: &Path, profile: &str) -> PathBuf {
    porch_dir(home).join(format!("{profile}.env"))
}

/// `DEFAULT_PROFILE` from `~/.config/porch/config` (env-file format), if
/// that file exists and names a valid profile.
pub fn default_profile(home: &Path) -> Option<String> {
    let text = fs::read_to_string(porch_dir(home).join("config")).ok()?;
    parse_env_file(&text).get("DEFAULT_PROFILE").cloned().filter(|s| is_profile_name(s))
}

/// Where a selected profile came from; an explicit env file overrides
/// a merely-defaulted profile, but never an explicitly chosen one.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ProfileSource {
    Flag,
    Env,
    Default,
}

/// Profile selection: `--profile`, then `PORCH_PROFILE`, then the
/// configured default. The value `none` (flag or env) selects no
/// profile and stops the fall-through to the default. An invalid name
/// from any source — including an invalid `DEFAULT_PROFILE` — is an
/// error, not a silent fall-through.
fn resolve_profile(cli: Option<String>, env_value: Option<String>, home: &Path) -> Result<(Option<String>, Option<ProfileSource>), String> {
    for (value, source) in [(cli, ProfileSource::Flag), (env_value, ProfileSource::Env)] {
        if let Some(n) = non_empty(value) {
            if n == "none" {
                return Ok((None, None));
            }
            if !is_profile_name(&n) {
                return Err(format!("invalid profile name: {n:?}"));
            }
            return Ok((Some(n), Some(source)));
        }
    }
    // Strict, unlike the listing helper: a present-but-invalid
    // DEFAULT_PROFILE is a config error worth naming.
    let text = fs::read_to_string(porch_dir(home).join("config")).unwrap_or_default();
    match parse_env_file(&text).get("DEFAULT_PROFILE").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        None => Ok((None, None)),
        Some(n) if n == "none" => Ok((None, None)),
        Some(n) if is_profile_name(&n) => Ok((Some(n), Some(ProfileSource::Default))),
        Some(n) => Err(format!("invalid DEFAULT_PROFILE in {}: {n:?}", porch_dir(home).join("config").display())),
    }
}

/// A profile counts only when its file is the one actually read: an
/// explicit env file (`--env-file` / `PORCH_CHAT_ENV_FILE`) replaces a
/// defaulted profile entirely — its state, registry and lease paths
/// must not follow a profile whose settings were never loaded. An
/// explicitly chosen profile (flag or `PORCH_PROFILE`) is kept: the
/// caller asked for that resident's state with a custom env file.
fn effective_profile(profile: Option<String>, source: Option<ProfileSource>, explicit_env_file: bool) -> Option<String> {
    if explicit_env_file && source == Some(ProfileSource::Default) {
        None
    } else {
        profile
    }
}

/// The profiles on disk: (name, agent id if its env file sets one),
/// sorted by name.
pub fn list_profiles(home: &Path) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(porch_dir(home)) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".env").filter(|s| is_profile_name(s)) {
                let agent = fs::read_to_string(e.path())
                    .ok()
                    .and_then(|t| parse_env_file(&t).get("PUCK_CHAT_AGENT_ID").cloned());
                out.push((stem.to_string(), agent));
            }
        }
    }
    out.sort();
    out
}

/// Env file path: `--env-file`, then `PORCH_CHAT_ENV_FILE`, then the
/// selected profile's file, then the legacy default.
fn resolve_env_path(cli: Option<String>, env_value: Option<String>, home: &Path, profile: Option<&str>) -> PathBuf {
    non_empty(cli)
        .or_else(|| non_empty(env_value))
        .map(PathBuf::from)
        .or_else(|| profile.map(|p| profile_env_path(home, p)))
        .unwrap_or_else(|| home.join(".config/puck-chat/env"))
}

/// Agent id: `--agent-id`, then `PUCK_CHAT_AGENT_ID` (process env, then env file).
fn resolve_agent_id(cli: Option<String>, env_value: Option<String>) -> Result<String, String> {
    let id = non_empty(cli)
        .or(env_value)
        .ok_or("PUCK_CHAT_AGENT_ID is not set (--agent-id, env, or env file)")?;
    if !is_id(&id) {
        return Err("PUCK_CHAT_AGENT_ID is not a valid id".into());
    }
    Ok(id)
}

/// The CLI flag wins over `PUCK_TOKEN_FILE` (process env, then env file), so
/// a caller can always override whatever path is written down elsewhere.
fn resolve_token_file(
    cli: Option<PathBuf>,
    env_value: Option<String>,
    env_path: &Path,
) -> Result<PathBuf, String> {
    cli.or_else(|| env_value.map(PathBuf::from)).ok_or_else(|| {
        format!("PUCK_TOKEN_FILE is not set (--token-file, env, or {})", env_path.display())
    })
}

impl Config {
    /// CLI overrides beat the process env, which beats the env file.
    pub fn load(ov: &Overrides) -> Result<Config, String> {
        let home = home();
        let env_file_var = std::env::var_os("PORCH_CHAT_ENV_FILE").map(|v| v.to_string_lossy().into_owned());
        let explicit_env_file = non_empty(ov.env_file.clone()).is_some() || non_empty(env_file_var.clone()).is_some();
        let (profile, source) = resolve_profile(
            ov.profile.clone(),
            std::env::var_os("PORCH_PROFILE").map(|v| v.to_string_lossy().into_owned()),
            &home,
        )?;
        let profile = effective_profile(profile, source, explicit_env_file);
        let env_path = resolve_env_path(ov.env_file.clone(), env_file_var, &home, profile.as_deref());
        // A named profile that does not exist is a typo, not a fallback:
        // say so, and name what does exist. Only when the profile's own
        // file is the env file — an explicit env file is the caller's
        // responsibility, as it was before profiles.
        if profile.is_some() && !explicit_env_file && !env_path.exists() {
            let have: Vec<String> = list_profiles(&home).into_iter().map(|(n, _)| n).collect();
            return Err(format!(
                "profile file {} not found (profiles in {}: {})",
                env_path.display(),
                porch_dir(&home).display(),
                if have.is_empty() { "none".into() } else { have.join(", ") }
            ));
        }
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
        let token_file = resolve_token_file(ov.token_file.clone(), get("PUCK_TOKEN_FILE"), &env_path)?;
        let agent_id = resolve_agent_id(ov.agent_id.clone(), get("PUCK_CHAT_AGENT_ID"))?;
        let porch_conversation_id = get("PUCK_PORCH_CONVERSATION_ID").filter(|s| is_id(s));
        // With a profile, state and registry are per-profile unless the
        // profile file (or process env) says otherwise, so two residents
        // never share a resume target. Without one, the legacy paths stand.
        let registry_file = get("PORCH_CHAT_REGISTRY").map(PathBuf::from).unwrap_or_else(|| match &profile {
            Some(p) => home.join(format!(".config/porch-chat/{p}/registry.json")),
            None => {
                let own = home.join(".config/porch-chat/registry.json");
                if own.exists() {
                    own
                } else {
                    // Migration seed: Puck Chat's own registry (ids only).
                    PathBuf::from("/srv/goodfellow/repos/puck-chat/.data/puck-chat-state.json")
                }
            }
        });
        let state_file = get("PORCH_CHAT_STATE").map(PathBuf::from).unwrap_or_else(|| match &profile {
            Some(p) => home.join(format!(".local/state/porch-chat/{p}/state.json")),
            None => home.join(".local/state/porch-chat/state.json"),
        });
        Ok(Config { profile, ws_url, token_file, agent_id, porch_conversation_id, registry_file, state_file, permission_mode: get("PORCH_CHAT_PERMISSION_MODE") })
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

    fn cli(v: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("porch-chat").chain(v.iter().copied()))
    }

    #[test]
    fn token_file_flag_parse() {
        assert_eq!(cli(&["--probe"]).unwrap().overrides.token_file, None);
        assert_eq!(
            cli(&["--token-file", "/persist/puck/t", "--probe"]).unwrap().overrides.token_file,
            Some(PathBuf::from("/persist/puck/t"))
        );
        assert_eq!(
            cli(&["--list", "--token-file=/a/b"]).unwrap().overrides.token_file,
            Some(PathBuf::from("/a/b"))
        );
        assert!(cli(&["--token-file"]).is_err());
        assert!(cli(&["--token-file="]).is_err());
        assert!(cli(&["--token-file", "--probe"]).is_err());
        assert!(cli(&["--token-file=--probe"]).is_err());
        // Last one wins, as before.
        assert_eq!(
            cli(&["--token-file=/a", "--token-file=/b"]).unwrap().overrides.token_file,
            Some(PathBuf::from("/b"))
        );
    }

    #[test]
    fn mode_flags_parse() {
        let c = cli(&[]).unwrap();
        assert!(!c.probe && !c.list && !c.spike_turn && c.lease_probe.is_none());
        assert_eq!(c.overrides, Overrides::default());
        let c = cli(&["--probe", "--list"]).unwrap();
        assert!(c.probe && c.list);
        assert_eq!(cli(&["--lease-probe", "conv-1"]).unwrap().lease_probe.as_deref(), Some("conv-1"));
        assert_eq!(cli(&["--lease-probe"]).unwrap().lease_probe.as_deref(), Some(""));
        let c = cli(&["--spike-turn", "--message", "hi there"]).unwrap();
        assert!(c.spike_turn);
        assert_eq!(c.message.as_deref(), Some("hi there"));
        assert!(cli(&["--bogus"]).is_err());
    }

    #[test]
    fn override_flags_parse() {
        let c = cli(&["--env-file", "/shared/env", "--agent-id=agent-7", "--probe"]).unwrap();
        assert_eq!(c.overrides.env_file.as_deref(), Some("/shared/env"));
        assert_eq!(c.overrides.agent_id.as_deref(), Some("agent-7"));
        assert!(c.probe);
        assert!(cli(&["--env-file"]).is_err());
        assert!(cli(&["--agent-id"]).is_err());
    }

    #[test]
    fn env_file_precedence() {
        let home = Path::new("/h");
        let flag = Some("/flag/env".to_string());
        let env = Some("/proc/env".to_string());
        assert_eq!(resolve_env_path(flag.clone(), env.clone(), home, None), PathBuf::from("/flag/env"));
        assert_eq!(resolve_env_path(None, env.clone(), home, None), PathBuf::from("/proc/env"));
        assert_eq!(resolve_env_path(None, None, home, None), PathBuf::from("/h/.config/puck-chat/env"));
        // Empty values fall through to the next source.
        assert_eq!(resolve_env_path(Some(" ".into()), env.clone(), home, None), PathBuf::from("/proc/env"));
        assert_eq!(
            resolve_env_path(Some(String::new()), Some(String::new()), home, None),
            PathBuf::from("/h/.config/puck-chat/env")
        );
        // A profile beats only the legacy default, never an explicit path.
        assert_eq!(
            resolve_env_path(None, None, home, Some("slork")),
            PathBuf::from("/h/.config/porch/slork.env")
        );
        assert_eq!(resolve_env_path(None, env.clone(), home, Some("slork")), PathBuf::from("/proc/env"));
    }

    #[test]
    fn profile_names_and_selection() {
        assert!(is_profile_name("puck"));
        assert!(is_profile_name("slork-2"));
        assert!(!is_profile_name(""));
        assert!(!is_profile_name("."));
        assert!(!is_profile_name(".."));
        assert!(!is_profile_name("../puck"));
        assert!(!is_profile_name("a/b"));
        assert!(!is_profile_name(".hidden"));
        let home = Path::new("/h");
        // No config on disk at /h, so only flag and env select a profile.
        assert_eq!(resolve_profile(None, None, home).unwrap(), (None, None));
        assert_eq!(resolve_profile(Some("puck".into()), None, home).unwrap(), (Some("puck".into()), Some(ProfileSource::Flag)));
        assert_eq!(resolve_profile(None, Some("slork".into()), home).unwrap(), (Some("slork".into()), Some(ProfileSource::Env)));
        assert_eq!(resolve_profile(Some("puck".into()), Some("slork".into()), home).unwrap(), (Some("puck".into()), Some(ProfileSource::Flag)));
        assert!(resolve_profile(Some("../x".into()), None, home).is_err());
        // "none" opts out, and stops the fall-through to a default.
        assert_eq!(resolve_profile(Some("none".into()), None, home).unwrap(), (None, None));
        // An explicit env file clears a defaulted profile, never a chosen one.
        assert_eq!(effective_profile(Some("puck".into()), Some(ProfileSource::Default), true), None);
        assert_eq!(effective_profile(Some("puck".into()), Some(ProfileSource::Flag), true), Some("puck".into()));
        assert_eq!(effective_profile(Some("puck".into()), Some(ProfileSource::Env), true), Some("puck".into()));
        assert_eq!(effective_profile(Some("puck".into()), Some(ProfileSource::Default), false), Some("puck".into()));
        // The flag parses, and --list-profiles is a mode flag.
        let c = cli(&["--profile", "slork", "--list-profiles"]).unwrap();
        assert_eq!(c.overrides.profile.as_deref(), Some("slork"));
        assert!(c.list_profiles);
        assert!(cli(&["--profile"]).is_err());
    }

    #[test]
    fn profiles_on_disk() {
        let dir = std::env::temp_dir().join(format!("porch-chat-profiles-{}", std::process::id()));
        let home = dir.join("home");
        let pdir = porch_dir(&home);
        fs::create_dir_all(&pdir).unwrap();
        fs::write(pdir.join("puck.env"), "PUCK_CHAT_AGENT_ID=agent-p\n").unwrap();
        fs::write(pdir.join("slork.env"), "# no agent yet\n").unwrap();
        fs::write(pdir.join("config"), "DEFAULT_PROFILE=slork\n").unwrap();
        fs::write(pdir.join("notes.txt"), "PUCK_CHAT_AGENT_ID=agent-x\n").unwrap();
        assert_eq!(default_profile(&home), Some("slork".into()));
        assert_eq!(resolve_profile(None, None, &home).unwrap(), (Some("slork".into()), Some(ProfileSource::Default)));
        // An explicit "none" beats the configured default.
        assert_eq!(resolve_profile(None, Some("none".into()), &home).unwrap(), (None, None));
        // A present-but-invalid DEFAULT_PROFILE is an error, not a fallback.
        fs::write(pdir.join("config"), "DEFAULT_PROFILE=../nope\n").unwrap();
        assert!(resolve_profile(None, None, &home).unwrap_err().contains("DEFAULT_PROFILE"));
        assert_eq!(
            list_profiles(&home),
            vec![("puck".to_string(), Some("agent-p".to_string())), ("slork".to_string(), None)]
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn agent_id_precedence() {
        let env = Some("agent-env".to_string());
        assert_eq!(resolve_agent_id(Some("agent-flag".into()), env.clone()).unwrap(), "agent-flag");
        assert_eq!(resolve_agent_id(None, env.clone()).unwrap(), "agent-env");
        assert_eq!(resolve_agent_id(Some("".into()), env.clone()).unwrap(), "agent-env");
        assert!(resolve_agent_id(None, None).unwrap_err().contains("--agent-id"));
        // The flag is validated like the env value.
        assert!(resolve_agent_id(Some("bad id!".into()), env).is_err());
    }

    #[test]
    fn token_file_flag_beats_env() {
        let envf = Path::new("/x/env");
        let cli = Some(PathBuf::from("/persist/puck/.config/letta-app-server/token"));
        let stale = Some("/home/puck/.config/letta-app-server/token".to_string());
        assert_eq!(resolve_token_file(cli.clone(), stale.clone(), envf).unwrap(), cli.unwrap());
        assert_eq!(
            resolve_token_file(None, stale.clone(), envf).unwrap(),
            PathBuf::from(stale.unwrap())
        );
        let e = resolve_token_file(None, None, envf).unwrap_err();
        assert!(e.contains("--token-file") && e.contains("/x/env"), "{e}");
    }
}
