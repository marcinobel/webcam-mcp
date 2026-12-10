//! End-to-end MCP stdio proof (plan §9/§10): spawns the real binary, speaks
//! JSON-RPC over stdin/stdout, and exercises the tools on the attached cameras.
//!
//!   cargo test --test mcp_stdio -- --ignored --nocapture --test-threads=1
//!
//! The tests share the physical cameras, so they must run serially. They are
//! `#[ignore]` like the other hardware tests so a plain `cargo test` stays fast
//! and CI-safe.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const S600_A: &str = "emeet-smartcam-s600";
const S600_B: &str = "emeet-smartcam-s600-2";
const BUILTIN: &str = "macbook-pro-camera";

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    next_id: u64,
}

impl McpClient {
    fn spawn(tag: &str) -> Self {
        let bin = env!("CARGO_BIN_EXE_webcam-mcp");
        let config =
            std::env::temp_dir().join(format!("webcam-mcp-stdio-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&config);
        let mut child = Command::new(bin)
            .arg("--config-dir")
            .arg(&config)
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn webcam-mcp serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                // stdout is the MCP channel. Anything that is not JSON-RPC is
                // a bug (a stray print/log); surface it in `request` instead
                // of silently dropping it (plan §4.2).
                match serde_json::from_str::<Value>(&line) {
                    Ok(v) => {
                        let _ = tx.send(v);
                    }
                    Err(_) => {
                        let _ = tx.send(Value::String(line));
                    }
                }
            }
        });
        Self {
            child,
            stdin,
            rx,
            next_id: 1,
        }
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").expect("write to server");
        self.stdin.flush().expect("flush");
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = self
                .rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no response to {method} (id {id})"));
            if let Value::String(line) = &msg {
                panic!("non-JSON line on server stdout: {line}");
            }
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    panic!("{method} failed: {err}");
                }
                return msg.get("result").cloned().unwrap_or(Value::Null);
            }
        }
    }

    fn init(&mut self) {
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "webcam-mcp-test", "version": "0"}
            }),
        );
        assert!(
            result.get("serverInfo").is_some(),
            "initialize response lacks serverInfo: {result}"
        );
        self.notify("notifications/initialized", json!({}));
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let result = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        assert_ne!(
            result.get("isError"),
            Some(&Value::Bool(true)),
            "{tool} returned an error: {result}"
        );
        result
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn structured(result: &Value) -> &Value {
    result
        .get("structuredContent")
        .unwrap_or_else(|| panic!("missing structuredContent: {result}"))
}

#[test]
#[ignore]
fn mcp_stdio_handshake_lists_tools_and_captures() {
    let mut client = McpClient::spawn("handshake");
    client.init();

    let tools = client.request("tools/list", json!({}));
    let list = tools["tools"].as_array().expect("tools array");
    assert_eq!(list.len(), 15, "expected fifteen tools: {list:?}");
    for expected in [
        "list_cameras",
        "open_camera",
        "capture_photo",
        "capture_many",
        "capture_sequence",
        "capture_video",
        "extract_video_frames",
        "video_info",
        "wait_for_change",
        "get_camera_settings",
        "set_camera_settings",
        "set_camera_label",
        "list_captures",
        "delete_capture",
        "close_camera",
    ] {
        let tool = list
            .iter()
            .find(|t| t["name"] == expected)
            .unwrap_or_else(|| panic!("missing tool {expected}"));
        assert!(
            tool.get("outputSchema").is_some(),
            "{expected} lacks outputSchema"
        );
    }

    let result = client.call(
        "capture_photo",
        json!({
            "camera": S600_A,
            "settle_ms": 500,
            "save": false,
            "max_inline_width": 640
        }),
    );
    let sc = structured(&result);
    assert_eq!(sc["camera"], S600_A);
    assert_eq!(sc["warm"], false, "fresh server session must be cold");
    // Cold path: settle_ms + the documented 1 s post-lock delay.
    assert!(
        sc["settle_ms_used"].as_u64().unwrap() >= 1500,
        "cold capture with exposure lock must include the 1 s lock delay"
    );
    assert!(sc["actual_width"].as_u64().unwrap() > 0);
    assert!(!sc["fourcc"].as_str().unwrap().is_empty());
    let content = result["content"].as_array().expect("content array");
    assert_eq!(content[0]["type"], "image", "first block must be the image");
    assert_eq!(content[0]["mimeType"], "image/jpeg");
    assert!(!content[0]["data"].as_str().unwrap().is_empty());
    println!(
        "handshake+capture OK: {} {}x{}@{} settle={}ms",
        sc["camera"], sc["actual_width"], sc["actual_height"], sc["fps"], sc["settle_ms_used"]
    );
}

#[test]
#[ignore]
fn server_stdout_is_json_only() {
    let mut client = McpClient::spawn("stdout");
    client.init();
    let _ = client.call("list_cameras", json!({}));
    let _ = client.call("open_camera", json!({"camera": S600_A, "settle_ms": 100}));
    // `request` panics on any non-JSON stdout line, so reaching this point is
    // the assertion (plan §4.2).
    println!("stdout stayed JSON-RPC only across initialize/list/open");
}

#[test]
#[ignore]
fn warm_switching_three_cameras_and_settings_roundtrip() {
    let mut client = McpClient::spawn("warm");
    client.init();

    for camera in [S600_A, S600_B, BUILTIN] {
        let r = client.call("open_camera", json!({"camera": camera, "settle_ms": 300}));
        let sc = structured(&r);
        assert_eq!(sc["warm"], false, "{camera} pre-warm should open cold");
    }

    let mut images = Vec::new();
    for camera in [S600_A, S600_B, BUILTIN] {
        let r = client.call(
            "capture_photo",
            json!({"camera": camera, "save": false, "max_inline_width": 320, "settle_ms": 300, "lock_exposure": false}),
        );
        let sc = structured(&r);
        assert_eq!(sc["camera"], camera, "capture returned the wrong camera");
        assert_eq!(sc["warm"], true, "{camera} session should be reused");
        let settle = sc["settle_ms_used"].as_u64().unwrap();
        assert!(settle < 500, "{camera} warm settle was {settle}ms");
        images.push(r["content"][0]["data"].as_str().unwrap().to_string());
        println!(
            "warm capture OK: {} {}x{}@{} settle={}ms",
            sc["camera"], sc["actual_width"], sc["actual_height"], sc["fps"], settle
        );
    }
    assert_ne!(
        images[0], images[1],
        "S600 A and B produced identical images"
    );
    assert_ne!(
        images[1], images[2],
        "S600 B and built-in produced identical images"
    );
    assert_ne!(
        images[0], images[2],
        "S600 A and built-in produced identical images"
    );

    // Settings round-trip on an S600, plus one honest rejection.
    let before = client.call("get_camera_settings", json!({"camera": S600_A}));
    let focus_before = structured(&before)["controls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "focus_auto")
        .expect("focus_auto exposed")["current"]
        .clone();
    let target = json!(!focus_before.as_bool().expect("focus_auto is boolean"));

    let set = client.call(
        "set_camera_settings",
        json!({"camera": S600_A, "controls": {"focus_auto": target}}),
    );
    let sc = structured(&set);
    assert_eq!(sc["applied"][0]["id"], "focus_auto", "set result: {sc}");
    assert_eq!(sc["applied"][0]["new"], target);

    let rejected = client.call(
        "set_camera_settings",
        json!({"camera": S600_A, "controls": {"iso": 200}}),
    );
    let sc = structured(&rejected);
    assert_eq!(sc["rejected"][0]["id"], "iso", "reject result: {sc}");
    assert_eq!(sc["rejected"][0]["code"], "not_exposed_by_backend");

    // Restore and confirm the read path reflects it.
    client.call(
        "set_camera_settings",
        json!({"camera": S600_A, "controls": {"focus_auto": focus_before}}),
    );
    let after = client.call("get_camera_settings", json!({"camera": S600_A}));
    let focus_after = structured(&after)["controls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "focus_auto")
        .expect("focus_auto exposed")["current"]
        .clone();
    assert_eq!(focus_after, focus_before, "focus_auto did not round-trip");
    println!("settings round-trip OK: focus_auto {focus_before} -> {target} -> {focus_before}; iso rejected");
}

/// Record an MP4, read it back, extract frames, list and delete it, then prove
/// the camera is usable again for a still.
#[test]
#[ignore]
fn video_capture_extract_list_delete_roundtrip() {
    let mut client = McpClient::spawn("video");
    client.init();

    let captured = client.call(
        "capture_video",
        json!({
            "camera": S600_A,
            "duration_ms": 1000,
            "format": {"width": 640, "height": 480},
            "settle_ms": 500,
            "lock_exposure": false,
            "include_frames": true,
            "frame_count": 3,
            "max_inline_width": 320
        }),
    );
    let sc = structured(&captured);
    assert_eq!(sc["camera"], S600_A);
    assert_eq!(sc["requested_duration_ms"], 1000);
    assert!(
        sc["duration_ms"].as_u64().unwrap() >= 800,
        "clip shorter than requested: {sc}"
    );
    assert_eq!(sc["width"], 640);
    assert_eq!(sc["height"], 480);
    assert_eq!(sc["frames"].as_array().unwrap().len(), 3);

    let content = captured["content"].as_array().expect("content array");
    assert_eq!(
        content.iter().filter(|b| b["type"] == "image").count(),
        3,
        "keyframes must be inline images"
    );
    let link = content
        .iter()
        .find(|b| b["type"] == "resource_link")
        .expect("video-capable clients need a resource link");
    assert!(
        link["uri"].as_str().unwrap().starts_with("file://"),
        "resource link must be a file URI: {link}"
    );

    let name = sc["file_path"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();

    let info = client.call("video_info", json!({"name": name}));
    let info = structured(&info);
    assert!(info["duration_ms"].as_u64().unwrap() >= 800, "{info}");
    assert_eq!(info["width"], 640);

    let frames = client.call(
        "extract_video_frames",
        json!({"name": name, "times_ms": [100, 400, 800], "max_inline_width": 320}),
    );
    let frames = structured(&frames);
    assert_eq!(frames["frames"].as_array().unwrap().len(), 3);

    let listed = client.call("list_captures", json!({}));
    let listed = structured(&listed);
    let video = listed["captures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("{name} missing from {listed}"));
    assert_eq!(video["kind"], "video");

    let deleted = client.call("delete_capture", json!({"name": name}));
    assert_eq!(structured(&deleted)["deleted"], true);

    // Recording frees the warm handle; the next still must reopen cleanly.
    let photo = client.call(
        "capture_photo",
        json!({"camera": S600_A, "save": false, "max_inline_width": 320, "settle_ms": 300, "lock_exposure": false}),
    );
    assert_eq!(structured(&photo)["camera"], S600_A);
    client.call("close_camera", json!({"camera": S600_A}));
    println!("video roundtrip OK: {name}");
}

/// A repeated format request must stay warm even though the device promotes
/// the frame rate / reports a canonical FourCC, and `open_camera` with a new
/// format must report the rebuild as cold (and settle it).
#[test]
#[ignore]
fn repeated_format_request_stays_warm() {
    let mut client = McpClient::spawn("format");
    client.init();
    let format = json!({"width": 1280, "height": 720});

    let first = client.call(
        "capture_photo",
        json!({"camera": S600_A, "format": format, "settle_ms": 500, "save": false, "max_inline_width": 64, "lock_exposure": false}),
    );
    let sc = structured(&first);
    assert_eq!(sc["warm"], false, "first format request must be cold");
    assert_eq!(sc["actual_width"], 1280);

    let second = client.call(
        "capture_photo",
        json!({"camera": S600_A, "format": format, "settle_ms": 500, "save": false, "max_inline_width": 64, "lock_exposure": false}),
    );
    let sc = structured(&second);
    assert_eq!(sc["warm"], true, "repeated format request must stay warm");
    assert!(sc["settle_ms_used"].as_u64().unwrap() < 500);

    // Pre-warm without a format, then change it: the rebuild is cold.
    client.call("open_camera", json!({"camera": S600_B, "settle_ms": 300}));
    let changed = client.call(
        "open_camera",
        json!({"camera": S600_B, "format": format, "settle_ms": 300}),
    );
    let sc = structured(&changed);
    assert_eq!(sc["warm"], false, "a format rebuild is not warm");
    assert!(sc["settle_ms_used"].as_u64().unwrap() >= 300);

    let same = client.call(
        "open_camera",
        json!({"camera": S600_B, "format": format, "settle_ms": 300}),
    );
    let sc = structured(&same);
    assert_eq!(sc["warm"], true, "same format request must not rebuild");
    assert_eq!(sc["settle_ms_used"], 0);
    println!("format warm/cold transitions OK");
}

/// Regression guard for the unbounded warm-session frame queue: an idle warm
/// camera must not grow memory at the frame rate (was ~130 MB/s for 1080p).
#[test]
#[ignore]
fn warm_session_idle_memory_is_bounded() {
    let mut client = McpClient::spawn("rss");
    client.init();
    let opened = client.call("open_camera", json!({"camera": S600_A, "settle_ms": 300}));
    assert_eq!(structured(&opened)["warm"], false);

    let pid = client.child.id();
    let rss_mb = || -> u64 {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .unwrap_or(0)
            / 1024
    };
    let before = rss_mb();
    std::thread::sleep(Duration::from_secs(6));
    let after = rss_mb();
    println!("idle warm session RSS: {before} MB -> {after} MB");
    assert!(
        after < before + 400,
        "idle warm session grew {before} -> {after} MB (unbounded queue?)"
    );
}

/// Regression guard for capture-session teardown: AVFoundation finishes the
/// teardown on the main run loop, which the server must pump. Without the
/// pump, every closed session (and its CMIO graph) stays alive.
#[test]
#[ignore]
fn closed_sessions_do_not_accumulate() {
    let mut client = McpClient::spawn("teardown-rss");
    client.init();
    let pid = client.child.id();
    let rss_mb = || -> u64 {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .unwrap_or(0)
            / 1024
    };

    for _ in 0..5 {
        client.call("open_camera", json!({"camera": S600_A, "settle_ms": 0}));
        client.call("close_camera", json!({"camera": S600_A}));
        std::thread::sleep(Duration::from_millis(150));
    }
    let before = rss_mb();
    for i in 0..100 {
        client.call("open_camera", json!({"camera": S600_A, "settle_ms": 0}));
        client.call("close_camera", json!({"camera": S600_A}));
        if i % 20 == 0 {
            println!("cycle {}: {} MB", i, rss_mb());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    std::thread::sleep(Duration::from_millis(500));
    let after = rss_mb();
    println!("100 open/close cycles: RSS {before} MB -> {after} MB");
    assert!(
        after < before + 30,
        "RSS grew {before} -> {after} MB over 100 open/close cycles"
    );
}
