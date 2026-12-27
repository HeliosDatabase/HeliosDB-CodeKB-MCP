//! End-to-end integration tests for v0.5.0 Context Mode features:
//! sandboxed execution, batch commands, content indexing, search modes,
//! session compaction continuity, native lifecycle hooks, multi-agent
//! setup/rollback, and HTTP MCP 2026-07-28 resources.

use std::io::Write;
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};
use tempfile::TempDir;

fn binary() -> &'static Path {
    static BIN: OnceLock<&'static Path> = OnceLock::new();
    BIN.get_or_init(|| {
        let p = env!("CARGO_BIN_EXE_heliosdb-codekb-mcp");
        Box::leak(std::path::PathBuf::from(p).into_boxed_path())
    })
}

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

fn pick_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local_addr").port()
}

struct McpFixture {
    td: TempDir,
    source: std::path::PathBuf,
    child: Child,
    port: u16,
}

impl McpFixture {
    fn spawn() -> Self {
        let td = tempfile::tempdir().expect("tempdir");
        let source = td.path().join("workspace");
        let kb = td.path().join("kb");
        let xdg_config = td.path().join(".config");
        let xdg_data = td.path().join(".data");
        let ctx_dir = td.path().join("ctx");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&kb).unwrap();
        std::fs::create_dir_all(&xdg_config).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();
        std::fs::create_dir_all(&ctx_dir).unwrap();
        std::fs::write(source.join("lib.rs"), "pub fn sample_fn() -> i32 { 42 }\n").unwrap();
        std::fs::write(source.join("README.md"), "# Demo\n\nUses `sample_fn`.\n").unwrap();

        let init = Command::new(binary())
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_DATA_HOME", &xdg_data)
            .env("HELIOS_CONTEXT_DIR", &ctx_dir)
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
        let log = std::fs::File::create(td.path().join("serve.log")).unwrap();
        let stderr = log.try_clone().unwrap();
        let child = Command::new(binary())
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_DATA_HOME", &xdg_data)
            .env("HELIOS_CONTEXT_DIR", &ctx_dir)
            .env("OPENAI_API_KEY", "sk-secret-should-be-stripped")
            .env("AWS_SECRET_ACCESS_KEY", "aws-secret-should-be-stripped")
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
            td,
            source,
            child,
            port,
        }
    }

    fn post_rpc(&self, method: &str, params: JsonValue) -> JsonValue {
        let url = format!("http://127.0.0.1:{}/mcp", self.port);
        ureq::post(&url)
            .set("MCP-Protocol-Version", "2026-07-28")
            .set("Mcp-Method", method)
            .send_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params
            }))
            .expect("POST /mcp")
            .into_json()
            .expect("parse JSON")
    }

    fn call_tool(&self, name: &str, args: JsonValue, session_id: &str) -> JsonValue {
        let url = format!("http://127.0.0.1:{}/mcp", self.port);
        ureq::post(&url)
            .set("MCP-Protocol-Version", "2026-07-28")
            .set("Mcp-Method", "tools/call")
            .set("Mcp-Name", name)
            .send_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": name,
                    "arguments": args,
                    "_meta": { "sessionId": session_id }
                }
            }))
            .expect("POST tools/call")
            .into_json()
            .expect("parse JSON")
    }
}

impl Drop for McpFixture {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGINT);
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_hook(agent: &str, ctx_dir: &Path, payload: &str) -> (i32, String) {
    let mut child = Command::new(binary())
        .args([
            "hook",
            "--agent",
            agent,
            "--context-dir",
            ctx_dir.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hook");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait hook");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
    )
}

#[test]
fn run_sandbox_small_direct_and_large_auto_index() {
    let fx = McpFixture::spawn();

    // Small output passes through directly without indexing.
    let small = fx.call_tool(
        "run_sandbox",
        json!({ "language": "shell", "code": "echo hello_direct" }),
        "sess-a",
    );
    let sc = &small["result"]["structuredContent"];
    assert_eq!(small["result"]["isError"], false);
    assert_eq!(sc["indexed"], false);
    assert!(sc["output"].as_str().unwrap().contains("hello_direct"));

    // Large output (>16 KiB) auto-indexes into a compact preview + handle.
    let big = fx.call_tool(
        "run_sandbox",
        json!({
            "language": "python",
            "code": "for i in range(600):\n    print(f'row {i:04d} padding padding padding padding')\nprint('NEEDLE_OMEGA_555 failure marker')\nfor i in range(600, 1200):\n    print(f'row {i:04d} padding padding padding padding')",
            "intent": "NEEDLE_OMEGA_555"
        }),
        "sess-a",
    );
    let big_sc = &big["result"]["structuredContent"];
    assert_eq!(big_sc["indexed"], true);
    let handle = big_sc["source_handle"].as_str().unwrap();
    assert!(big_sc["sandbox_bytes"].as_u64().unwrap() > 16_384);
    assert!(big_sc["returned_bytes"].as_u64().unwrap() <= 4_096);
    assert!(big_sc["reduction_pct"].as_f64().unwrap() > 80.0);

    // Search retrieves the exact needle from the stored handle.
    let found = fx.call_tool(
        "search_context",
        json!({ "queries": ["NEEDLE_OMEGA_555"], "source": handle, "scope": "session" }),
        "sess-a",
    );
    assert!(found["result"]["structuredContent"]["text"]
        .as_str()
        .unwrap()
        .contains("NEEDLE_OMEGA_555"));
}

#[test]
fn run_sandbox_workspace_containment_and_env_isolation() {
    let fx = McpFixture::spawn();
    std::fs::write(fx.source.join("data.txt"), "inside_ok\n").unwrap();

    // File inside workspace succeeds and populates CODEKB_FILE & CTX_FILE.
    let ok = fx.call_tool(
        "run_sandbox",
        json!({
            "language": "shell",
            "file": "data.txt",
            "code": "echo \"$CODEKB_FILE|$CTX_FILE|$OPENAI_API_KEY|$AWS_SECRET_ACCESS_KEY\""
        }),
        "sess-env",
    );
    let out = ok["result"]["structuredContent"]["output"]
        .as_str()
        .unwrap();
    assert!(out.contains("data.txt"));
    assert!(!out.contains("sk-secret-should-be-stripped"));
    assert!(!out.contains("aws-secret-should-be-stripped"));

    // Traversal outside workspace is rejected.
    let outside = fx.td.path().join("outside.txt");
    std::fs::write(&outside, "secret").unwrap();
    let esc = fx.call_tool(
        "run_sandbox",
        json!({
            "language": "shell",
            "file": "../outside.txt",
            "code": "echo nope"
        }),
        "sess-env",
    );
    assert_eq!(esc["result"]["isError"], true);
    assert!(esc["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("path boundary violation"));

    // Timeout enforcement kills runaway child processes.
    let to = fx.call_tool(
        "run_sandbox",
        json!({
            "language": "shell",
            "code": "sleep 5",
            "timeout_ms": 250
        }),
        "sess-env",
    );
    assert_eq!(to["result"]["isError"], true);
    assert!(to["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("timed out"));
}

#[test]
fn batch_execute_and_index_content_search_modes() {
    let fx = McpFixture::spawn();

    let batch = fx.call_tool(
        "batch_execute",
        json!({
            "commands": [
                "echo 'service_alpha healthy port=8080'",
                "echo 'service_beta degraded error=disk_full'",
                "echo 'service_gamma healthy port=9090'"
            ],
            "queries": ["disk_full", "service_gamma"]
        }),
        "sess-b",
    );
    let bsc = &batch["result"]["structuredContent"];
    assert_eq!(bsc["commands_run"], 3);
    let btext = bsc["output"].as_str().unwrap();
    assert!(btext.contains("disk_full"));
    assert!(btext.contains("service_gamma"));

    // Inline markdown preserves headings and fenced code blocks.
    let md_idx = fx.call_tool(
        "index_content",
        json!({
            "content": "# Architecture\n\nOverview text.\n\n## Cache Layer\n\n```rust\npub fn warm_cache_v5() {}\n```\n",
            "source": "arch-note"
        }),
        "sess-b",
    );
    let md_handle = md_idx["result"]["structuredContent"]["source_handle"]
        .as_str()
        .unwrap();

    // Empty queries returns compact source card.
    let card = fx.call_tool(
        "search_context",
        json!({ "queries": [], "source": md_handle, "scope": "session" }),
        "sess-b",
    );
    assert_eq!(card["result"]["structuredContent"]["mode"], "source_card");

    // Ordered read-back returns full content in order.
    let ordered = fx.call_tool(
        "search_context",
        json!({ "queries": [""], "source": md_handle, "scope": "session" }),
        "sess-b",
    );
    assert_eq!(ordered["result"]["structuredContent"]["mode"], "ordered");
    assert!(ordered["result"]["structuredContent"]["text"]
        .as_str()
        .unwrap()
        .contains("warm_cache_v5"));

    // JSON array search returns matching object rows.
    let json_payload = json!([
        {"id": 1, "service": "auth", "status": "ok"},
        {"id": 2, "service": "billing", "status": "timeout_pg_pool"},
        {"id": 3, "service": "search", "status": "ok"}
    ])
    .to_string();
    let j_idx = fx.call_tool(
        "index_content",
        json!({ "content": json_payload, "source": "services.json" }),
        "sess-b",
    );
    let j_handle = j_idx["result"]["structuredContent"]["source_handle"]
        .as_str()
        .unwrap();
    let j_search = fx.call_tool(
        "search_context",
        json!({ "queries": ["timeout_pg_pool"], "source": j_handle, "scope": "session" }),
        "sess-b",
    );
    assert_eq!(j_search["result"]["structuredContent"]["mode"], "json_rows");
    assert!(j_search["result"]["structuredContent"]["text"]
        .as_str()
        .unwrap()
        .contains("billing"));

    // Timeline mode returns chronological entries.
    let tl = fx.call_tool(
        "search_context",
        json!({ "queries": [], "sort": "timeline", "scope": "session" }),
        "sess-b",
    );
    assert_eq!(tl["result"]["structuredContent"]["mode"], "timeline");
    assert!(
        tl["result"]["structuredContent"]["hit_count"]
            .as_u64()
            .unwrap()
            >= 2
    );

    // SSRF blocks loopback URLs.
    let ssrf = fx.call_tool(
        "index_content",
        json!({ "url": "http://127.0.0.1:1/secret" }),
        "sess-b",
    );
    assert_eq!(ssrf["result"]["isError"], true);
    assert!(ssrf["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("SSRF blocked"));
}

#[test]
fn hooks_claude_codex_gemini_and_compaction_continuity() {
    let td = tempfile::tempdir().unwrap();
    let ws = td.path().join("repo");
    let ctx_dir = td.path().join("ctx");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&ctx_dir).unwrap();

    // Create >16 KiB code file and >16 KiB log file + CLAUDE.md + small file.
    let big_rs = ws.join("big.rs");
    std::fs::write(&big_rs, "pub fn alpha() {}\n".repeat(1200)).unwrap();
    let big_log = ws.join("app.log");
    std::fs::write(&big_log, "INFO tick ok\n".repeat(1800)).unwrap();
    let small_txt = ws.join("small.txt");
    std::fs::write(&small_txt, "short note\n").unwrap();
    let claude_md = ws.join("CLAUDE.md");
    std::fs::write(&claude_md, "instructions\n".repeat(2000)).unwrap();

    // 1. Claude Code PreToolUse: large .rs steered to CodeKB; large .log to sandbox; small/ranged/CLAUDE.md allowed.
    let (c, out) = run_hook(
        "claude-code",
        &ctx_dir,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cc-e2e",
            "cwd": ws.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": { "file_path": big_rs.to_string_lossy() }
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    assert!(out.contains("lookup_file_or_doc"));

    let (c, out) = run_hook(
        "claude-code",
        &ctx_dir,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cc-e2e",
            "cwd": ws.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": { "file_path": big_log.to_string_lossy() }
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    assert!(out.contains("run_sandbox"));

    let (c, out) = run_hook(
        "claude-code",
        &ctx_dir,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cc-e2e",
            "cwd": ws.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": { "file_path": small_txt.to_string_lossy() }
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    assert!(out.trim().is_empty());

    let (c, out) = run_hook(
        "claude-code",
        &ctx_dir,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cc-e2e",
            "cwd": ws.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": { "file_path": big_rs.to_string_lossy(), "offset": 1, "limit": 50 }
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    assert!(out.trim().is_empty());

    let (c, out) = run_hook(
        "claude-code",
        &ctx_dir,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cc-e2e",
            "cwd": ws.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": { "file_path": claude_md.to_string_lossy() }
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    assert!(out.trim().is_empty());

    // 2. Claude Code UserPromptSubmit + PostToolUse replace + SessionStart(compact) state block.
    let _ = run_hook(
        "claude-code",
        &ctx_dir,
        &json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "cc-e2e",
            "cwd": ws.to_string_lossy(),
            "prompt": "Fix the failing parser test in src/lib.rs"
        })
        .to_string(),
    );

    let big_stdout = "test ok\n".repeat(1200) + "FAILED parser_edge_case\n";
    let (c, out) = run_hook(
        "claude-code",
        &ctx_dir,
        &json!({
            "hook_event_name": "PostToolUse",
            "session_id": "cc-e2e",
            "cwd": ws.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": { "command": "cargo test" },
            "tool_response": { "stdout": big_stdout, "stderr": "", "interrupted": false }
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    let parsed: JsonValue = serde_json::from_str(&out).unwrap();
    let replaced = parsed["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .unwrap();
    assert!(replaced.len() < big_stdout.len() / 5);

    let (c, out) = run_hook(
        "claude-code",
        &ctx_dir,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": "cc-e2e",
            "source": "compact",
            "cwd": ws.to_string_lossy()
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    let compact: JsonValue = serde_json::from_str(&out).unwrap();
    let state = compact["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(state.contains("<codekb_session_state"));
    assert!(state.len() <= 2048);
    assert!(state.contains("Fix the failing parser test"));

    // Malformed JSON fails open with exit 0.
    let (c, out) = run_hook("claude-code", &ctx_dir, "{bad json");
    assert_eq!(c, 0);
    assert!(out.is_empty());

    // 3. Codex: Stop is noop, noisy build denied.
    let (c, out) = run_hook(
        "codex",
        &ctx_dir,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cx-1",
            "cwd": ws.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": { "command": "cargo build --release" }
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    assert!(out.contains("run_sandbox"));

    // 4. Gemini: BeforeTool web_fetch denied, PreCompress + BeforeAgent emits state.
    let (c, out) = run_hook(
        "gemini",
        &ctx_dir,
        &json!({
            "hook_event_name": "BeforeTool",
            "session_id": "gem-1",
            "cwd": ws.to_string_lossy(),
            "tool_name": "web_fetch",
            "tool_input": { "prompt": "fetch https://example.com/docs" }
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    let gdeny: JsonValue = serde_json::from_str(&out).unwrap();
    assert_eq!(gdeny["decision"], "deny");

    let _ = run_hook(
        "gemini",
        &ctx_dir,
        &json!({
            "hook_event_name": "BeforeAgent",
            "session_id": "gem-1",
            "cwd": ws.to_string_lossy(),
            "prompt": "Audit memory usage"
        })
        .to_string(),
    );
    let _ = run_hook(
        "gemini",
        &ctx_dir,
        &json!({
            "hook_event_name": "PreCompress",
            "session_id": "gem-1",
            "cwd": ws.to_string_lossy()
        })
        .to_string(),
    );
    let (c, out) = run_hook(
        "gemini",
        &ctx_dir,
        &json!({
            "hook_event_name": "BeforeAgent",
            "session_id": "gem-1",
            "cwd": ws.to_string_lossy(),
            "prompt": "Continue"
        })
        .to_string(),
    );
    assert_eq!(c, 0);
    assert!(out.contains("<codekb_session_state"));
}

#[test]
fn setup_apply_verify_and_remove_in_sandbox_home() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    let ws = td.path().join("project");
    let xdg_data = td.path().join("data");
    let xdg_config = td.path().join("config");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::create_dir_all(home.join(".gemini")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&xdg_data).unwrap();
    std::fs::create_dir_all(&xdg_config).unwrap();

    // Seed pre-existing user entries that setup/remove must preserve.
    std::fs::write(
        home.join(".claude/settings.json"),
        json!({ "customSetting": true, "hooks": { "PreToolUse": [{ "hooks": [{ "type": "command", "command": "echo keep-me" }] }] } }).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join(".codex/config.toml"),
        "model = \"gpt-5\"\n[mcp_servers.other]\ncommand = \"other-mcp\"\n",
    )
    .unwrap();

    // Dry-run does not touch files.
    let dry = Command::new(binary())
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .args([
            "setup",
            "--agents",
            "claude-code,codex,gemini,cursor,vscode",
            "--source",
            ws.to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("setup dry-run");
    assert!(dry.status.success());
    assert!(!ws.join(".mcp.json").exists());

    // Apply setup.
    let apply = Command::new(binary())
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .args([
            "setup",
            "--agents",
            "claude-code,codex,gemini,cursor,vscode",
            "--source",
            ws.to_str().unwrap(),
        ])
        .output()
        .expect("setup apply");
    assert!(
        apply.status.success(),
        "setup failed: {}",
        String::from_utf8_lossy(&apply.stderr)
    );
    assert!(ws.join(".mcp.json").exists());
    assert!(ws.join(".cursor/mcp.json").exists());
    assert!(ws.join(".vscode/mcp.json").exists());

    let cc_settings = std::fs::read_to_string(home.join(".claude/settings.json")).unwrap();
    assert!(cc_settings.contains("keep-me"));
    assert!(cc_settings.contains("hook --agent claude-code"));

    let codex_cfg = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(codex_cfg.contains("other-mcp"));
    assert!(codex_cfg.contains("heliosdb_codekb"));

    // Doctor JSON reports registered agents.
    let doc = Command::new(binary())
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .args(["doctor", "--source", ws.to_str().unwrap(), "--json"])
        .output()
        .expect("doctor --json");
    assert!(doc.status.success());
    let doc_json: JsonValue = serde_json::from_slice(&doc.stdout).unwrap();
    assert!(doc_json["agents"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["agent"] == "claude-code"
            && a["mcp_registered"] == true
            && a["hooks_registered"] == true));

    // Remove cleans only HeliosDB entries and preserves user entries.
    let rem = Command::new(binary())
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .args([
            "setup",
            "--agents",
            "claude-code,codex,gemini,cursor,vscode",
            "--source",
            ws.to_str().unwrap(),
            "--remove",
        ])
        .output()
        .expect("setup remove");
    assert!(rem.status.success());

    let cc_after = std::fs::read_to_string(home.join(".claude/settings.json")).unwrap();
    assert!(cc_after.contains("keep-me"));
    assert!(!cc_after.contains("hook --agent claude-code"));

    let codex_after = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(codex_after.contains("other-mcp"));
    assert!(!codex_after.contains("heliosdb_codekb"));
}

#[test]
fn http_mcp_context_stats_and_resources_roundtrip() {
    let fx = McpFixture::spawn();
    let _ = fx.call_tool(
        "run_sandbox",
        json!({
            "language": "python",
            "code": "print('x' * 25000 + '\\nneedle_stats_marker')",
            "intent": "needle_stats_marker"
        }),
        "sess-stats",
    );

    let stats_res = fx.call_tool("get_context_stats", json!({}), "sess-stats");
    let st = &stats_res["result"]["structuredContent"];
    assert!(st["session"]["saved_bytes"].as_u64().unwrap() > 18_000);
    assert!(st["source_count"].as_u64().unwrap() >= 1);

    let res_read = fx.post_rpc(
        "resources/read",
        json!({ "uri": "helios://context-stats", "_meta": { "sessionId": "sess-stats" } }),
    );
    let txt = res_read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(txt.contains("saved_bytes"));
}
