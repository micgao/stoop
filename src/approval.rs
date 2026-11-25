//! Tool-approval policy and replay cache (SDK `resolveAppServerToolApproval`,
//! `parseToolApprovalRequest`, `registerAppServerControlRequestHandler`,
//! client-entry.js L10176–10340).
//!
//! Household policy (DESIGN.md, Automatic tool approval): sessions start
//! `unrestricted` and delivered approvals are allowed automatically.
//! `PORCH_CHAT_PERMISSION_MODE` opts in to something stricter; then delivered
//! approvals are denied. Tools that need runtime user input are always denied
//! (there is no interactive `canUseTool` callback here).
//! A frame that names neither a `runtime` nor top-level agent+conversation is
//! not answered: no scope is ever synthesized.

use std::collections::{HashMap, VecDeque};

use serde_json::{json, Value};

const MAX_CACHED: usize = 256;
/// SDK `RUNTIME_USER_INPUT_TOOLS`.
const RUNTIME_USER_INPUT_TOOLS: [&str; 2] = ["AskUserQuestion", "ExitPlanMode"];

/// SDK `normalizePermissionMode`. `None` = unrecognized (no mode is sent).
pub fn normalize_mode(mode: Option<&str>) -> Option<&'static str> {
    match mode {
        None | Some("default") => Some("standard"),
        Some("bypassPermissions") | Some("fullAccess") | Some("unrestricted") => Some("unrestricted"),
        Some("standard") => Some("standard"),
        Some("acceptEdits") => Some("acceptEdits"),
        Some("strict") => Some("strict"),
        Some(_) => None,
    }
}

/// SDK `runtimeScopeFromMessage`, without the fallback runtime.
fn scope(m: &Value) -> Option<(String, String)> {
    let rt = m.get("runtime").filter(|r| r.is_object());
    let src = rt.unwrap_or(m);
    let a = src.get("agent_id").and_then(Value::as_str)?;
    let c = src.get("conversation_id").and_then(Value::as_str)?;
    Some((a.to_string(), c.to_string()))
}

/// The session mode for a `PORCH_CHAT_PERMISSION_MODE` value. Unset is the
/// household default; a value we do not recognize was meant to restrict, so it
/// is an error rather than silently unrestricted.
pub fn session_mode(configured: Option<&str>) -> Result<&'static str, String> {
    match configured {
        None => Ok("unrestricted"),
        Some(m) => normalize_mode(Some(m)).ok_or_else(|| {
            "PORCH_CHAT_PERMISSION_MODE must be unrestricted, acceptEdits, standard or strict".to_string()
        }),
    }
}

pub fn decide(mode: Option<&str>, tool_name: &str) -> Value {
    let unrestricted = normalize_mode(mode) == Some("unrestricted");
    if unrestricted && !RUNTIME_USER_INPUT_TOOLS.contains(&tool_name) {
        json!({"behavior": "allow", "updated_input": null, "selected_permission_suggestion_ids": []})
    } else if RUNTIME_USER_INPUT_TOOLS.contains(&tool_name) {
        json!({"behavior": "deny", "message": "No canUseTool callback registered"})
    } else {
        json!({"behavior": "deny", "message": "porch-chat: tool approval requires permission mode unrestricted"})
    }
}

#[derive(Default)]
pub struct Approvals {
    map: HashMap<String, Value>,
    order: VecDeque<String>,
}

pub struct Handled {
    pub response: Value,
    pub tool: String,
    pub allowed: bool,
    pub replay: bool,
}

impl Approvals {
    /// Answer a `control_request`/`can_use_tool` for the live scope. Returns
    /// `None` when the frame is not ours to answer.
    pub fn handle(&mut self, m: &Value, live: (&str, &str), mode: Option<&str>) -> Option<Handled> {
        if m.get("type").and_then(Value::as_str) != Some("control_request") {
            return None;
        }
        let request_id = m.get("request_id").and_then(Value::as_str)?;
        let req = m.get("request").filter(|r| r.is_object())?;
        if req.get("subtype").and_then(Value::as_str) != Some("can_use_tool") {
            return None;
        }
        let (agent, conv) = scope(m)?;
        if agent != live.0 || conv != live.1 {
            return None;
        }
        let tool = req.get("tool_name").and_then(Value::as_str).unwrap_or("unknown").to_string();
        let key = serde_json::to_string(&[&agent, &conv, request_id]).unwrap_or_default();
        if let Some(cached) = self.map.get(&key) {
            let allowed = cached.pointer("/payload/decision/behavior").and_then(Value::as_str) == Some("allow");
            return Some(Handled { response: cached.clone(), tool, allowed, replay: true });
        }
        let decision = decide(mode, &tool);
        let allowed = decision["behavior"] == "allow";
        let response = json!({
            "type": "input",
            "runtime": {"agent_id": agent, "conversation_id": conv},
            "payload": {"kind": "approval_response", "request_id": request_id, "decision": decision},
        });
        while self.order.len() >= MAX_CACHED {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, response.clone());
        Some(Handled { response, tool, allowed, replay: false })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(id: &str, tool: &str, runtime: Option<Value>) -> Value {
        let mut m = json!({"type": "control_request", "request_id": id, "request": {"subtype": "can_use_tool", "tool_name": tool}});
        if let Some(r) = runtime {
            m["runtime"] = r;
        }
        m
    }
    const LIVE: (&str, &str) = ("agent-1", "conv-1");
    fn rt() -> Option<Value> {
        Some(json!({"agent_id": "agent-1", "conversation_id": "conv-1"}))
    }

    #[test]
    fn allow_only_when_unrestricted() {
        let mut a = Approvals::default();
        assert!(!a.handle(&req("r1", "Bash", rt()), LIVE, None).unwrap().allowed);
        assert!(!a.handle(&req("r2", "Bash", rt()), LIVE, Some("standard")).unwrap().allowed);
        assert!(a.handle(&req("r3", "Bash", rt()), LIVE, Some("unrestricted")).unwrap().allowed);
        assert!(a.handle(&req("r4", "Bash", rt()), LIVE, Some("bypassPermissions")).unwrap().allowed);
        assert!(!a.handle(&req("r5", "AskUserQuestion", rt()), LIVE, Some("unrestricted")).unwrap().allowed);
        let deny = a.handle(&req("r6", "Bash", rt()), LIVE, Some("nonsense")).unwrap();
        assert_eq!(deny.response.pointer("/payload/decision/behavior").unwrap(), "deny");
    }

    #[test]
    fn auto_approval_is_the_default_and_the_env_mode_only_tightens() {
        assert_eq!(session_mode(None), Ok("unrestricted"));
        for m in ["standard", "default", "strict", "acceptEdits"] {
            let mode = session_mode(Some(m)).unwrap();
            assert_eq!(decide(Some(mode), "Bash")["behavior"], "deny", "{m}");
        }
        assert_eq!(decide(Some(session_mode(None).unwrap()), "Bash")["behavior"], "allow");
        assert_eq!(decide(Some(session_mode(None).unwrap()), "AskUserQuestion")["behavior"], "deny");
        assert!(session_mode(Some("stict")).is_err(), "a typo must not mean unrestricted");
    }

    #[test]
    fn unscoped_or_foreign_frames_are_not_answered() {
        let mut a = Approvals::default();
        assert!(a.handle(&req("r1", "Bash", None), LIVE, Some("unrestricted")).is_none());
        let foreign = Some(json!({"agent_id": "agent-1", "conversation_id": "conv-2"}));
        assert!(a.handle(&req("r2", "Bash", foreign), LIVE, Some("unrestricted")).is_none());
        // Top-level scope (no runtime object) is accepted, as in the SDK.
        let mut top = req("r3", "Bash", None);
        top["agent_id"] = json!("agent-1");
        top["conversation_id"] = json!("conv-1");
        assert!(a.handle(&top, LIVE, Some("unrestricted")).is_some());
    }

    #[test]
    fn replay_same_decision_and_evict_oldest_only() {
        let mut a = Approvals::default();
        let first = a.handle(&req("r0", "Bash", rt()), LIVE, Some("unrestricted")).unwrap();
        // Same request delivered again after the mode changed: same decision.
        let again = a.handle(&req("r0", "Bash", rt()), LIVE, None).unwrap();
        assert!(again.replay && again.allowed);
        assert_eq!(first.response, again.response);
        for i in 1..=MAX_CACHED {
            a.handle(&req(&format!("r{i}"), "Bash", rt()), LIVE, None);
        }
        assert_eq!(a.map.len(), MAX_CACHED);
        assert!(!a.map.keys().any(|k| k.contains("\"r0\"")), "oldest evicted");
        assert!(a.map.keys().any(|k| k.contains(&format!("\"r{MAX_CACHED}\""))), "newest kept");
    }
}
