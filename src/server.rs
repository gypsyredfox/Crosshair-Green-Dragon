//! Loopback-only HTTP service: the stream page for OBS/Streamlabs and the CS2 Game State Integration receiver.
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GameEvent {
    Kill,
    Death,
    RoundEnd,
}

#[derive(Default)]
pub struct Shared {
    pub png: Mutex<Vec<u8>>,
    pub version: AtomicU64,
    pub visible: AtomicBool,
    pub stream_on: AtomicBool,
    pub cs2_on: AtomicBool,
    pub cs2_token: Mutex<String>,
    pub cs2_last: Mutex<Cs2State>,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct Cs2State {
    pub kills: Option<i64>,
    pub deaths: Option<i64>,
    pub phase: String,
}

/// Compares consecutive GSI payloads. The first payload only sets the baseline.
pub fn cs2_diff(prev: &Cs2State, body: &serde_json::Value) -> (Cs2State, Vec<GameEvent>) {
    let stats = &body["player"]["match_stats"];
    let next = Cs2State {
        kills: stats["kills"].as_i64().or(prev.kills),
        deaths: stats["deaths"].as_i64().or(prev.deaths),
        phase: body["round"]["phase"].as_str().unwrap_or(&prev.phase).to_string(),
    };
    let mut ev = vec![];
    if let (Some(a), Some(b)) = (prev.kills, next.kills) {
        if b > a {
            ev.push(GameEvent::Kill);
        }
    }
    if let (Some(a), Some(b)) = (prev.deaths, next.deaths) {
        if b > a {
            ev.push(GameEvent::Death);
        }
    }
    if prev.phase != next.phase && next.phase == "over" {
        ev.push(GameEvent::RoundEnd);
    }
    (next, ev)
}

pub const STREAM_PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>Crosshair Green Dragon</title>
<style>html,body{margin:0;height:100%;background:transparent;overflow:hidden}
img{position:fixed;left:50%;top:50%;transform:translate(-50%,-50%);image-rendering:pixelated}</style>
<img id="c" alt=""><script>
const c=document.getElementById('c');let v=-1;
async function t(){try{const r=await(await fetch('/state',{cache:'no-store'})).json();
c.style.display=r.visible?'block':'none';if(r.version!==v){v=r.version;c.src='/crosshair.png?v='+v}}catch(e){}}
setInterval(t,500);t();</script>"#;

fn respond(s: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) {
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len());
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(body);
    let _ = s.shutdown(Shutdown::Write);
}

const MAX_REQUEST: usize = 256 * 1024;

fn read_request(s: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let (head_end, length) = loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_REQUEST {
            return None;
        }
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]);
            let len = head
                .lines()
                .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok()))
                .unwrap_or(0);
            break (i + 4, len);
        }
    };
    if head_end + length > MAX_REQUEST {
        return None;
    }
    while buf.len() < head_end + length {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf[..head_end]);
    let mut first = head.lines().next()?.split_whitespace();
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let end = (head_end + length).min(buf.len());
    Some((method, path, buf[head_end..end].to_vec()))
}

fn handle(mut s: TcpStream, shared: &Shared, notify: &(dyn Fn(GameEvent) + Send + Sync)) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    let Some((method, path, body)) = read_request(&mut s) else { return };
    let route = path.split('?').next().unwrap_or("");
    match (method.as_str(), route) {
        ("POST", "/cs2") if shared.cs2_on.load(Ordering::Relaxed) => {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
                let token = shared.cs2_token.lock().map(|t| t.clone()).unwrap_or_default();
                if v["auth"]["token"].as_str() == Some(token.as_str()) {
                    if let Ok(mut last) = shared.cs2_last.lock() {
                        let (next, events) = cs2_diff(&last, &v);
                        *last = next;
                        drop(last);
                        for e in events {
                            notify(e);
                        }
                    }
                }
            }
            respond(&mut s, "200 OK", "text/plain", b"ok");
        }
        ("GET", "/") if shared.stream_on.load(Ordering::Relaxed) => respond(&mut s, "200 OK", "text/html; charset=utf-8", STREAM_PAGE.as_bytes()),
        ("GET", "/state") if shared.stream_on.load(Ordering::Relaxed) => {
            let body = format!(r#"{{"version":{},"visible":{}}}"#, shared.version.load(Ordering::Relaxed), shared.visible.load(Ordering::Relaxed));
            respond(&mut s, "200 OK", "application/json", body.as_bytes());
        }
        ("GET", "/crosshair.png") if shared.stream_on.load(Ordering::Relaxed) => {
            let png = shared.png.lock().map(|p| p.clone()).unwrap_or_default();
            respond(&mut s, "200 OK", "image/png", &png);
        }
        _ => respond(&mut s, "404 Not Found", "text/plain", b"not found"),
    }
}

pub struct Server {
    pub port: u16,
    stop: Arc<AtomicBool>,
}

impl Server {
    /// Binds 127.0.0.1 only, so nothing outside this computer can reach it.
    pub fn start(port: u16, shared: Arc<Shared>, notify: Arc<dyn Fn(GameEvent) + Send + Sync>) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(s) = conn {
                    let (shared, notify) = (shared.clone(), notify.clone());
                    std::thread::spawn(move || handle(s, &shared, &*notify));
                }
            }
        });
        Ok(Self { port, stop })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), Duration::from_millis(200));
    }
}

pub fn cs2_cfg_text(port: u16, token: &str) -> String {
    format!(
        "\"Crosshair Green Dragon\"\n{{\n  \"uri\" \"http://127.0.0.1:{port}/cs2\"\n  \"timeout\" \"2.0\"\n  \"buffer\" \"0.1\"\n  \"throttle\" \"0.2\"\n  \"heartbeat\" \"30.0\"\n  \"auth\" {{ \"token\" \"{token}\" }}\n  \"data\"\n  {{\n    \"provider\" \"1\"\n    \"round\" \"1\"\n    \"player_match_stats\" \"1\"\n  }}\n}}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn http(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn first_payload_is_only_a_baseline() {
        let (s, ev) = cs2_diff(&Cs2State::default(), &json!({"player":{"match_stats":{"kills":5,"deaths":2}},"round":{"phase":"live"}}));
        assert!(ev.is_empty());
        assert_eq!(s.kills, Some(5));
    }

    #[test]
    fn increases_and_round_end_fire_events() {
        let prev = Cs2State { kills: Some(5), deaths: Some(2), phase: "live".into() };
        let (_, ev) = cs2_diff(&prev, &json!({"player":{"match_stats":{"kills":6,"deaths":3}},"round":{"phase":"over"}}));
        assert_eq!(ev, vec![GameEvent::Kill, GameEvent::Death, GameEvent::RoundEnd]);
    }

    #[test]
    fn server_routes_token_and_toggles() {
        let shared = Arc::new(Shared::default());
        *shared.png.lock().unwrap() = vec![1, 2, 3];
        *shared.cs2_token.lock().unwrap() = "tok".into();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let h2 = hits.clone();
        let server = Server::start(47999, shared.clone(), Arc::new(move |e| h2.lock().unwrap().push(e))).unwrap();

        assert!(http(47999, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"), "off until enabled");
        shared.stream_on.store(true, Ordering::Relaxed);
        assert!(http(47999, "GET / HTTP/1.1\r\n\r\n").contains("Crosshair Green Dragon"));
        assert!(http(47999, "GET /crosshair.png HTTP/1.1\r\n\r\n").contains("image/png"));

        shared.cs2_on.store(true, Ordering::Relaxed);
        let post = |body: String| http(47999, &format!("POST /cs2 HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()));
        post(json!({"auth":{"token":"tok"},"player":{"match_stats":{"kills":1}}}).to_string());
        post(json!({"auth":{"token":"errado"},"player":{"match_stats":{"kills":9}}}).to_string());
        assert!(hits.lock().unwrap().is_empty(), "wrong token must be ignored");
        post(json!({"auth":{"token":"tok"},"player":{"match_stats":{"kills":2}}}).to_string());
        assert_eq!(*hits.lock().unwrap(), vec![GameEvent::Kill]);
        drop(server);
    }
}
