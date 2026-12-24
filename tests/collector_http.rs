//! End-to-end HTTP test for `power-monitor collect`.
//!
//! Spins up a minimal mock agent serving a canned `/json` payload, runs the
//! actual `power-monitor collect` binary pointing at it, and hits the
//! dashboard's `/snapshot` endpoint. This exercises the full poller + HTTP
//! server plumbing without touching IOReport or real hardware.

#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Canned `/json` body a mock agent returns.
const MOCK_JSON: &str = r#"{"timestamp":"2026-04-09T12:00:00Z","version":"0.1.0","hostname":"mock01","chip":"Apple M5","pcpu_cores":4,"ecpu_cores":6,"gpu_cores":10,"interval_ms":1000,"sys_power":12.3,"cpu_power":3.1,"gpu_power":1.2,"ane_power":0.0,"dram_power":0.5,"all_power":4.3,"ecpu_util":0.10,"ecpu_freq_mhz":1200,"pcpu_util":0.15,"pcpu_freq_mhz":2500,"gpu_util":0.05,"gpu_freq_mhz":700,"cpu_temp_c":45.0,"gpu_temp_c":44.0,"memory_used_bytes":8000000000,"memory_total_bytes":16000000000,"swap_used_bytes":0,"swap_total_bytes":0}"#;

/// Spawn a background mock agent that answers every `GET /json` with the
/// canned payload. Returns the port it's listening on.
fn spawn_mock_agent() -> u16 {
    spawn_http_server(MOCK_JSON)
}

/// Spawn a server on 127.0.0.1 answering every request with `body`.
fn spawn_http_server(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    port
}

/// Fetch a single HTTP/1.1 response body from the given host:port + path.
fn http_get(host: &str, port: u16, path: &str) -> Result<String, String> {
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect_timeout(
        &addr.parse().map_err(|e| format!("parse: {e}"))?,
        Duration::from_secs(2),
    )
    .map_err(|e| format!("connect: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("timeout: {e}"))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut raw = Vec::with_capacity(4096);
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read: {e}"))?;
    let text = String::from_utf8(raw).map_err(|e| format!("utf8: {e}"))?;
    let (_, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "no body".to_string())?;
    Ok(body.to_string())
}

/// Poll `/snapshot` until it contains every one of `needles` and return it, or
/// fail with the last one seen.
fn wait_for_snapshot(dashboard_port: u16, needles: &[&str]) -> String {
    let start = Instant::now();
    loop {
        let body = http_get("127.0.0.1", dashboard_port, "/snapshot").unwrap_or_else(|e| e);
        if needles.iter().all(|needle| body.contains(needle)) {
            return body;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "snapshot never contained all of {needles:?}: {body}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

struct CollectorGuard(Child);
impl Drop for CollectorGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start `power-monitor collect` on a port of its own choosing and return that
/// port once it accepts connections.
///
/// `collect_cmd` emits "Fleet dashboard: http://..." on stderr the line
/// after `TcpListener::bind` returns, so observing that line is a
/// happens-before signal that the listener is up and accepting --
/// strictly stronger than a fixed sleep or a connect-poll loop. Letting it pick
/// the port, instead of finding a free one here, leaves no gap in which
/// something else could take it.
///
/// The drain thread keeps reading until the child closes stderr (EOF on
/// child exit). If we dropped the reader once we'd seen the banner, the
/// pipe's read end would close while the child is still alive, and the
/// child's next eprintln would either get EPIPE or SIGPIPE depending on
/// the runtime's signal disposition.
fn spawn_collector(hosts: &str, extra: &[&str]) -> (CollectorGuard, u16) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_power-monitor"))
        .args(["collect", "--host", hosts, "--port", "0"])
        .args(["--interval", "200"])
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn collector");
    let stderr = child.stderr.take().expect("stderr piped");
    let guard = CollectorGuard(child);

    let (tx, rx) = mpsc::channel::<u16>();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(url) = line.strip_prefix("Fleet dashboard: http://")
                && let Some((_, port)) = url.trim_end_matches('/').rsplit_once(':')
            {
                let _ = tx.send(port.parse().expect("port in banner"));
            }
        }
    });
    let port = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("collector readiness banner not seen");
    (guard, port)
}

#[test]
fn collector_polls_mock_agent_and_serves_snapshot() {
    let agent_port = spawn_mock_agent();
    let (_guard, dashboard_port) = spawn_collector(&format!("127.0.0.1:{agent_port}"), &[]);

    // Full snapshot check: must inline the agent JSON verbatim.
    let body = wait_for_snapshot(dashboard_port, &["\"ok\":true"]);
    assert!(
        body.contains("\"chip\":\"Apple M5\""),
        "snapshot missing inlined chip field: {body}"
    );
    assert!(
        body.contains("\"sys_power\":12.3"),
        "snapshot missing inlined sys_power: {body}"
    );

    // Dashboard HTML is served on /.
    let html = http_get("127.0.0.1", dashboard_port, "/").expect("html");
    assert!(html.contains("<title>power-monitor fleet</title>"));
    assert!(html.contains("EventSource"));
}

/// One host that isn't an agent must not take the rest of the fleet down with
/// it, and a dual-stack name must reach an agent that only listens on IPv4.
#[test]
fn collector_isolates_bad_hosts_and_tries_every_address() {
    let agent_port = spawn_mock_agent();
    let impostor_port = spawn_http_server("<html>\n\"nope\"</html>");
    // `localhost` resolves to ::1 as well as 127.0.0.1.
    let (_guard, dashboard_port) = spawn_collector(
        &format!("127.0.0.1:{impostor_port},localhost:{agent_port}"),
        &[],
    );

    let body = wait_for_snapshot(
        dashboard_port,
        &["\"ok\":true", "not a power-monitor agent"],
    );
    assert!(!body.contains("<html>"), "foreign body leaked: {body}");
}

#[test]
fn collector_rejects_unauthorized_when_auth_required() {
    let agent_port = spawn_mock_agent();
    let (_guard, dashboard_port) =
        spawn_collector(&format!("127.0.0.1:{agent_port}"), &["--auth", "secret123"]);

    let addr = format!("127.0.0.1:{dashboard_port}");
    let mut stream = TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_secs(2))
        .expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .write_all(b"GET /snapshot HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.contains("401 Unauthorized"),
        "expected 401, got: {text}"
    );
    assert!(
        text.contains("WWW-Authenticate: Basic"),
        "browsers need this to ask for the token: {text}"
    );

    // What a browser sends after the prompt: base64 of ":secret123".
    for path in ["/", "/snapshot", "/stream"] {
        let mut stream =
            TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_secs(2)).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Basic OnNlY3JldDEyMw==\r\n\r\n"
        )
        .unwrap();
        let mut status = String::new();
        BufReader::new(stream).read_line(&mut status).unwrap();
        assert_eq!(status, "HTTP/1.1 200 OK\r\n", "{path}");
    }
}

/// `--tailnet --install` must install the lookup, not today's list of hosts.
/// `launchctl` and `tailscale` are stand-ins and `HOME` is a scratch directory,
/// so nothing is really installed.
#[test]
fn installing_with_tailnet_keeps_the_lookup_live() {
    use std::os::unix::fs::PermissionsExt;

    let home = std::env::temp_dir().join(format!("pm-install-test-{}", std::process::id()));
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (name, script) in [
        ("launchctl", "#!/bin/sh\nexit 0\n"),
        (
            "tailscale",
            "#!/bin/sh\necho '100.64.1.5  mac01  me@  macOS  idle'\n",
        ),
    ] {
        let path = bin.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out = Command::new(env!("CARGO_BIN_EXE_power-monitor"))
        .args(["collect", "--tailnet", "--install", "--auth", "a&b"])
        .env("HOME", &home)
        .env("PATH", &bin)
        .output()
        .unwrap();
    let plist = home.join("Library/LaunchAgents/com.power-monitor-collect.plist");
    let text = std::fs::read_to_string(&plist);
    let valid = Command::new("/usr/bin/plutil")
        .arg("-lint")
        .arg(&plist)
        .status();
    std::fs::remove_dir_all(&home).unwrap();

    assert!(out.status.success(), "{out:?}");
    let text = text.unwrap();
    assert!(text.contains("<string>--tailnet</string>"), "{text}");
    assert!(
        !text.contains("--host") && !text.contains("mac01"),
        "{text}"
    );
    assert!(valid.unwrap().success(), "plist does not parse: {text}");
}
