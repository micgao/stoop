//! One App Server WebSocket: bearer auth on upgrade, JSON frames, request_id
//! correlation (SDK `AppServerClient`, client-entry.js L3167–3418).
//!
//! Single-threaded by design: `request()` reads frames until the response
//! with the matching `request_id` *and* expected `type` arrives; every other
//! frame is handed to the caller's sink so stream deltas are never lost.

use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(not(test))]
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(40);

pub struct Conn {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    prefix: String,
    counter: u64,
    /// How long one `request()` waits for its response.
    timeout: Duration,
    /// A bound shared by every request on this socket (a whole catalog fetch).
    deadline: Option<Instant>,
}

/// Errors are sanitized strings; they never carry the token.
pub type Result<T> = std::result::Result<T, String>;

impl Conn {
    pub fn connect(url: &str, token: &str, label: &str) -> Result<Conn> {
        let mut req = url.into_client_request().map_err(|e| format!("bad url: {e}"))?;
        let value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "token is not a valid header value".to_string())?;
        req.headers_mut().insert("Authorization", value);
        let host = req.uri().host().unwrap_or("127.0.0.1").to_string();
        let port = req.uri().port_u16().unwrap_or(80);
        // A server that accepts but never answers must not wedge the worker.
        let addr = (host.trim_matches(['[', ']']), port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.find(|s| s.ip().is_loopback()))
            .ok_or_else(|| format!("App Server host {host} is not loopback"))?;
        let tcp = TcpStream::connect_timeout(&addr, HANDSHAKE_TIMEOUT)
            .map_err(|e| format!("App Server unreachable at {host}:{port} ({})", e.kind()))?;
        tcp.set_nodelay(true).ok();
        tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).ok();
        tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT)).ok();
        let (ws, _resp) = tungstenite::client(req, MaybeTlsStream::Plain(tcp)).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) => {
                format!("App Server refused upgrade (HTTP {})", r.status())
            }
            other => format!("WebSocket handshake failed: {}", sanitize(&other.to_string())),
        })?;
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(POLL)).ok();
        }
        // SDK applyUniqueRequestIds: `${prefix}-${nonce}-${n}`.
        let nonce = format!("{:x}", std::process::id() as u64 ^ now_nanos());
        Ok(Conn { ws, prefix: format!("{label}-{nonce}"), counter: 0, timeout: REQUEST_TIMEOUT, deadline: None })
    }

    /// Per-request wait, instead of `REQUEST_TIMEOUT`.
    pub fn set_request_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// No request on this socket waits past `deadline`.
    pub fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    pub fn next_request_id(&mut self, kind: &str) -> String {
        self.counter += 1;
        format!("{kind}-{}-{}", self.prefix, self.counter)
    }

    pub fn send(&mut self, v: &Value) -> Result<()> {
        self.ws
            .send(Message::text(v.to_string()))
            .map_err(|e| format!("send failed: {}", sanitize(&e.to_string())))
    }

    /// Read one JSON frame, or `Ok(None)` if nothing arrived within the poll
    /// interval. Non-JSON / non-object frames are dropped.
    pub fn poll(&mut self) -> Result<Option<Value>> {
        match self.ws.read() {
            Ok(Message::Text(t)) => Ok(serde_json::from_str::<Value>(&t).ok().filter(Value::is_object)),
            Ok(Message::Binary(b)) => Ok(serde_json::from_slice::<Value>(&b).ok().filter(Value::is_object)),
            Ok(Message::Close(_)) => Err("App Server closed the connection".into()),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Ok(None)
            }
            Err(e) => Err(format!("connection lost: {}", sanitize(&e.to_string()))),
        }
    }

    /// Send `{type, request_id, ...body}` and wait for `{type: response_type,
    /// request_id}`. Other frames go to `sink`; a reply it returns (e.g. an
    /// approval response) is sent immediately, so the control handler is live
    /// before and during `runtime_start`.
    pub fn request(
        &mut self,
        kind: &str,
        body: Value,
        response_type: &str,
        sink: &mut dyn FnMut(Value) -> Option<Value>,
    ) -> Result<Value> {
        let request_id = self.next_request_id(kind);
        let mut cmd = Map::new();
        cmd.insert("type".into(), json!(kind));
        cmd.insert("request_id".into(), json!(request_id));
        if let Value::Object(extra) = body {
            for (k, v) in extra {
                cmd.insert(k, v);
            }
        }
        self.send(&Value::Object(cmd))?;
        let started = Instant::now();
        let deadline = self.deadline.map_or(started + self.timeout, |d| d.min(started + self.timeout));
        loop {
            if Instant::now() > deadline {
                return Err(format!("timed out after {} waiting for {response_type}", secs(started.elapsed())));
            }
            let Some(msg) = self.poll()? else { continue };
            let matches = msg.get("request_id").and_then(Value::as_str) == Some(request_id.as_str())
                && msg.get("type").and_then(Value::as_str) == Some(response_type);
            if matches {
                return Ok(msg);
            }
            if let Some(reply) = sink(msg) {
                self.send(&reply)?;
            }
        }
    }

    pub fn close(mut self) {
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
    }
}

/// SDK `ensureResponse`: success must be true and the payload present.
pub fn ensure<'a>(resp: &'a Value, field: &str, what: &str) -> Result<&'a Value> {
    if resp.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(error_text(resp, what));
    }
    resp.get(field).filter(|v| !v.is_null()).ok_or_else(|| format!("{what}: response had no {field}"))
}

pub fn error_text(resp: &Value, what: &str) -> String {
    match resp.get("error").and_then(Value::as_str) {
        Some(e) => format!("{what}: {}", sanitize(e)),
        None => format!("{what} failed"),
    }
}

/// Keep error text short and printable; drop anything that looks like a
/// bearer credential.
pub fn sanitize(s: &str) -> String {
    let mut out: String = s
        .split_whitespace()
        .map(|w| if w.len() > 40 && w.chars().all(|c| c.is_ascii_alphanumeric() || "-_.=".contains(c)) { "…" } else { w })
        .collect::<Vec<_>>()
        .join(" ");
    out.retain(|c| !c.is_control());
    if out.len() > 200 {
        let mut cut = 200;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push('…');
    }
    out
}

/// `10s`, `1.5s`: how long a wait lasted, for error text.
pub fn secs(d: Duration) -> String {
    let tenths = (d.as_millis() + 50) / 100;
    if tenths % 10 == 0 {
        format!("{}s", tenths / 10)
    } else {
        format!("{}.{}s", tenths / 10, tenths % 10)
    }
}

pub fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_server_times_out() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/ws", l.local_addr().unwrap());
        let t = Instant::now();
        assert!(Conn::connect(&url, "t", "x").is_err());
        assert!(t.elapsed() < HANDSHAKE_TIMEOUT * 2);
    }
}
