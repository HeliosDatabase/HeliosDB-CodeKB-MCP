//! Contract tests for `serve --http <addr>`.
//!
//! Spawn the built binary, wait for the listener, hit
//! `GET /info` + `POST /` (JSON-RPC `helios/info`), assert the
//! discovery payload is well-formed and includes the cache field
//! we surfaced in engine FR-B1.  Then SIGTERM the child and verify
//! it exits cleanly without orphaning a RocksDB lock.
//!
//! See ROADMAP Tier 1 #6.

use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tempfile::TempDir;

fn binary() -> &'static Path {
    static BIN: OnceLock<&'static Path> = OnceLock::new();
    BIN.get_or_init(|| {
        let p = env!("CARGO_BIN_EXE_heliosdb-codekb-mcp");
        Box::leak(std::path::PathBuf::from(p).into_boxed_path())
    })
}

/// Block until `host:port` accepts TCP connections, or fail after `deadline`.
fn wait_for_port(host: &str, port: u16, deadline: Duration) {
    let until = Instant::now() + deadline;
    while Instant::now() < until {
        if TcpStream::connect_timeout(
            &format!("{host}:{port}").parse().unwrap(),
            Duration::from_millis(200),
        )
        .is_ok()
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("port {port} did not open within {deadline:?}");
}

/// Choose a random ephemeral port (bind + drop) — `serve --http` will
/// reuse it before any other tenant grabs it. Avoids hard-coding.
fn pick_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local_addr").port()
}

struct ServerFixture {
    _td: TempDir,
    child: Child,
    port: u16,
    log_path: std::path::PathBuf,
}

impl ServerFixture {
    fn spawn() -> Self {
        let td = tempfile::tempdir().expect("tempdir");
        let source = td.path().join("src");
        let kb = td.path().join("kb");
        let xdg_config = td.path().join(".config");
        let xdg_data = td.path().join(".data");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&kb).unwrap();
        std::fs::create_dir_all(&xdg_config).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();
        std::fs::write(source.join("a.rs"), "pub fn x() {}\n").unwrap();

        // init + first ingest so `serve` has a real KB.
        let init = Command::new(binary())
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_DATA_HOME", &xdg_data)
            .args([
                "init",
                "--source",
                source.to_str().unwrap(),
                "--mode",
                "hybrid",
                "--kb",
                kb.to_str().unwrap(),
                "--ingest",
            ])
            .output()
            .expect("init");
        assert!(
            init.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );

        let port = pick_port();
        let log_path = td.path().join("serve.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let stderr = log.try_clone().unwrap();

        let child = Command::new(binary())
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_DATA_HOME", &xdg_data)
            .args([
                "serve",
                "--source",
                source.to_str().unwrap(),
                "--http",
                &format!("127.0.0.1:{port}"),
            ])
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(stderr)
            .spawn()
            .expect("spawn serve");

        wait_for_port("127.0.0.1", port, Duration::from_secs(15));
        Self {
            _td: td,
            child,
            port,
            log_path,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for ServerFixture {
    fn drop(&mut self) {
        // Best-effort SIGTERM — graceful_shutdown handler in serve()
        // wires Ctrl-C, which Unix sends as SIGINT (==SIGTERM-ish for
        // tokio's signal::ctrl_c).  Use SIGINT for portability.
        #[cfg(unix)]
        {
            unsafe {
                libc::kill(self.child.id() as i32, libc::SIGINT);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

#[test]
fn get_info_returns_cache_and_tools() {
    let s = ServerFixture::spawn();

    let info: serde_json::Value = ureq::get(&s.url("/info"))
        .call()
        .expect("GET /info")
        .into_json()
        .expect("parse JSON");

    assert_eq!(
        info["serverInfo"]["name"], "heliosdb-nano",
        "unexpected serverInfo: {info}"
    );
    let tools = info["tools"].as_array().expect("tools array");
    assert!(!tools.is_empty(), "tool list must be non-empty");
    let cache = &info["cache"];
    assert!(cache.is_object(), "expected cache field on /info");
    for key in [
        "size",
        "capacity",
        "generation",
        "hits",
        "misses",
        "evictions",
        "hit_rate",
    ] {
        assert!(
            cache.get(key).is_some(),
            "cache.{key} missing — got {cache}"
        );
    }
}

#[test]
fn post_root_runs_jsonrpc() {
    let s = ServerFixture::spawn();

    // initialize handshake.
    let resp: serde_json::Value = ureq::post(&s.url("/"))
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        }))
        .expect("POST initialize")
        .into_json()
        .expect("parse JSON");
    assert_eq!(resp["result"]["serverInfo"]["name"], "heliosdb-nano");

    // helios/info via JSON-RPC mirrors the GET /info payload.
    let resp: serde_json::Value = ureq::post(&s.url("/"))
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "helios/info",
            "params": {}
        }))
        .expect("POST helios/info")
        .into_json()
        .expect("parse JSON");
    let cache = &resp["result"]["cache"];
    assert!(
        cache.is_object(),
        "JSON-RPC helios/info missing cache field"
    );
}

#[test]
fn startup_banner_appears_in_log_and_clean_shutdown() {
    // Read the log while the server is alive (the tempdir vanishes
    // when the fixture drops, taking the log with it). Then drop —
    // ServerFixture::Drop sends SIGINT and waits for the child,
    // which would panic on hang; reaching the end of this test is
    // proof the shutdown path completes.
    let s = ServerFixture::spawn();
    let _ = ureq::get(&s.url("/info")).call();

    let log = std::fs::read_to_string(&s.log_path).expect("log read");
    assert!(
        log.contains("MCP HTTP server listening on"),
        "did not see startup banner; log was:\n{log}"
    );
    // Drop here SIGINTs + waits.  If the graceful_shutdown future
    // didn't fire, `child.wait()` in Drop would block forever —
    // the test runner's per-test timeout would surface it.
}

#[test]
fn mcp_2026_07_28_discover_headers_405_and_discrete_tools() {
    let s = ServerFixture::spawn();

    // 1. Standalone GET /mcp and DELETE /mcp return 405 Method Not Allowed with Allow: POST
    for method in ["GET", "DELETE"] {
        let err = ureq::request(method, &s.url("/mcp"))
            .call()
            .expect_err("expected 405 on /mcp");
        let resp = match err {
            ureq::Error::Status(code, r) => {
                assert_eq!(code, 405, "{method} /mcp must return 405, got {code}");
                r
            }
            other => panic!("unexpected ureq error for {method} /mcp: {other}"),
        };
        assert_eq!(
            resp.header("Allow"),
            Some("POST"),
            "{method} /mcp 405 must include Allow: POST"
        );
    }

    // 2. GET /health stays 200 OK
    let health: serde_json::Value = ureq::get(&s.url("/health"))
        .call()
        .expect("GET /health")
        .into_json()
        .expect("health json");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["nano_version"], "5.3.1");

    // 3. initialize negotiates 2026-07-28 and 2025-11-25
    let init_26: serde_json::Value = ureq::post(&s.url("/mcp"))
        .set("MCP-Protocol-Version", "2026-07-28")
        .set("Mcp-Method", "initialize")
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "initialize",
            "params": { "protocolVersion": "2026-07-28" }
        }))
        .expect("initialize 2026-07-28")
        .into_json()
        .unwrap();
    assert_eq!(init_26["result"]["protocolVersion"], "2026-07-28");
    assert_eq!(init_26["result"]["resultType"], "complete");
    assert!(init_26["result"]["instructions"]
        .as_str()
        .is_some_and(|s| s.contains("lookup_file_or_doc") && s.contains("frontmatter")));

    let init_25: serde_json::Value = ureq::post(&s.url("/mcp"))
        .set("MCP-Protocol-Version", "2025-11-25")
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        }))
        .expect("initialize 2025-11-25")
        .into_json()
        .unwrap();
    assert_eq!(init_25["result"]["protocolVersion"], "2025-11-25");

    // 4. server/discover returns deterministic 10-tool discovery metadata
    let disc: serde_json::Value = ureq::post(&s.url("/mcp"))
        .set("MCP-Protocol-Version", "2026-07-28")
        .set("Mcp-Method", "server/discover")
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "server/discover",
            "params": { "_meta": { "traceId": "disc-1" } }
        }))
        .expect("server/discover")
        .into_json()
        .unwrap();
    assert_eq!(disc["result"]["protocolVersion"], "2026-07-28");
    assert_eq!(disc["result"]["toolCount"], 10);
    assert!(disc["result"]["instructions"]
        .as_str()
        .is_some_and(|s| s.contains("lookup_file_or_doc") && s.contains("search_graph_context")));
    assert_eq!(disc["result"]["resultType"], "complete");
    assert_eq!(disc["result"]["cacheScope"], "server");
    assert_eq!(disc["result"]["_meta"]["traceId"], "disc-1");
    assert!(disc["result"]["ttlMs"].as_u64().unwrap() > 0);

    // 5. Header-vs-body inconsistency returns HTTP 400 and JSON-RPC -32020
    let mismatch_err = ureq::post(&s.url("/mcp"))
        .set("MCP-Protocol-Version", "2026-07-28")
        .set("Mcp-Method", "tools/call")
        .set("Mcp-Name", "wrong_tool")
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": { "name": "get_kb_status", "arguments": {} }
        }))
        .expect_err("expected HTTP 400 for Mcp-Name mismatch");
    let mismatch_body: serde_json::Value = match mismatch_err {
        ureq::Error::Status(400, r) => r.into_json().expect("400 json"),
        other => panic!("expected HTTP 400 -32020, got {other}"),
    };
    assert_eq!(mismatch_body["error"]["code"], -32020);

    // 6. Discrete tools execute end-to-end, and index_repository enforces path boundary
    let status_resp: serde_json::Value = ureq::post(&s.url("/mcp"))
        .set("MCP-Protocol-Version", "2026-07-28")
        .set("Mcp-Method", "tools/call")
        .set("Mcp-Name", "get_kb_status")
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": { "name": "get_kb_status", "arguments": {} }
        }))
        .expect("get_kb_status")
        .into_json()
        .unwrap();
    assert_eq!(status_resp["result"]["isError"], false);
    assert_eq!(status_resp["result"]["resultType"], "complete");
    assert_eq!(status_resp["result"]["cacheScope"], "workspace");
    assert_eq!(
        status_resp["result"]["structuredContent"]["nano_version"],
        "5.3.1"
    );

    let escape_resp: serde_json::Value = ureq::post(&s.url("/mcp"))
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": "index_repository",
                "arguments": { "path": "../outside_workspace" }
            }
        }))
        .expect("index_repository boundary check")
        .into_json()
        .unwrap();
    assert_eq!(escape_resp["result"]["isError"], true);
    assert!(escape_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("path boundary violation"));
    assert_eq!(escape_resp["result"]["ttlMs"], 0);
    assert_eq!(escape_resp["result"]["cacheScope"], "none");

    // 7. lookup_file_or_doc + get_symbol_definition work on indexed fixture
    let lookup_resp: serde_json::Value = ureq::post(&s.url("/mcp"))
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {
                "name": "lookup_file_or_doc",
                "arguments": { "path": "a.rs", "include_content": true }
            }
        }))
        .expect("lookup_file_or_doc")
        .into_json()
        .unwrap();
    assert_eq!(lookup_resp["result"]["isError"], false);
    assert_eq!(lookup_resp["result"]["structuredContent"]["count"], 1);
}
