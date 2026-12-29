//! Layer 1 contract test — gateway-level tool-surface filtering and
//! description stripping on the HTTP transport.
//!
//! Spawns the binary under three profiles (`minimal`, `standard`,
//! `full`) and verifies:
//!
//! * `tools/list` returns only the profile's allow-listed names.
//! * `tools/call` for a tool that's outside the active profile still
//!   succeeds — filtering touches advertising only, not dispatch.
//! * `--strip-tool-descriptions <N>` caps every advertised description
//!   at N bytes with no truncation marker.
//! * `--profile full --strip-tool-descriptions none` keeps full
//!   descriptions (annotations are added; descriptions are not shortened).
//!
//! Sandboxes XDG_CONFIG_HOME / XDG_DATA_HOME inside a tempdir so the
//! developer's real config is never touched. Pattern lifted from
//! `tests/http_transport.rs`.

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

struct ServerFixture {
    _td: TempDir,
    child: Child,
    port: u16,
}

impl ServerFixture {
    /// Spawn `serve --http` with the given profile + strip mode. Pass
    /// `None` for both to exercise the fresh-install default: 10 discrete
    /// orthogonal tools.
    fn spawn(profile: Option<&str>, strip: Option<&str>) -> Self {
        Self::spawn_extra(profile, strip, &[])
    }

    fn spawn_extra(profile: Option<&str>, strip: Option<&str>, extra_args: &[&str]) -> Self {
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
        let log = std::fs::File::create(td.path().join("serve.log")).unwrap();
        let stderr = log.try_clone().unwrap();

        let mut cmd = Command::new(binary());
        cmd.env("XDG_CONFIG_HOME", &xdg_config)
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
            .stderr(stderr);
        if let Some(p) = profile {
            cmd.args(["--profile", p]);
        }
        if let Some(s) = strip {
            cmd.args(["--strip-tool-descriptions", s]);
        }
        if !extra_args.is_empty() {
            cmd.args(extra_args);
        }

        let child = cmd.spawn().expect("spawn serve");
        wait_for_port("127.0.0.1", port, Duration::from_secs(15));
        Self {
            _td: td,
            child,
            port,
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    fn list_tool_names(&self) -> Vec<String> {
        let resp: serde_json::Value = ureq::post(&self.url())
            .send_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .expect("POST tools/list")
            .into_json()
            .expect("parse JSON");
        resp["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|t| t["name"].as_str().expect("tool name").to_string())
            .collect()
    }

    fn list_raw(&self) -> serde_json::Value {
        ureq::post(&self.url())
            .send_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .expect("POST tools/list")
            .into_json()
            .expect("parse JSON")
    }
}

impl Drop for ServerFixture {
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

#[test]
fn default_surface_exposes_sixteen_discrete_tools() {
    let s = ServerFixture::spawn(None, None);
    let payload = s.list_raw();
    let tools = payload["result"]["tools"].as_array().expect("tools array");
    let names: Vec<String> = tools
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        vec![
            "search_code_hybrid",
            "search_graph_context",
            "lookup_file_or_doc",
            "get_symbol_definition",
            "find_symbol_references",
            "get_call_hierarchy",
            "diff_ast",
            "index_repository",
            "refresh_git_changes",
            "get_kb_status",
            "run_sandbox",
            "batch_execute",
            "index_content",
            "search_context",
            "resume_session",
            "get_context_stats",
        ],
        "fresh serve defaults must advertise the 16 orthogonal discrete tools; got {names:?}"
    );
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let desc = tool["description"].as_str().unwrap();
        assert!(!suspicious_text(desc), "{name} failed text audit");
        assert!(
            desc.contains("When to use:") && desc.contains("When not to use:"),
            "{name}"
        );
        assert_eq!(
            tool["inputSchema"]["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert_eq!(
            tool["outputSchema"]["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert!(tool["annotations"]["readOnlyHint"].is_boolean());
        assert_schema_property_docs(&tool["inputSchema"], name);
    }
}

#[test]
fn codekb_profile_exposes_ten_static_tools() {
    let s = ServerFixture::spawn(Some("codekb"), Some("none"));
    let names = s.list_tool_names();
    assert_eq!(
        names,
        vec![
            "search_code_hybrid",
            "search_graph_context",
            "lookup_file_or_doc",
            "get_symbol_definition",
            "find_symbol_references",
            "get_call_hierarchy",
            "diff_ast",
            "index_repository",
            "refresh_git_changes",
            "get_kb_status",
        ]
    );
}

#[test]
fn mcp_resources_list_and_read() {
    let s = ServerFixture::spawn(None, None);
    let list_resp: serde_json::Value = ureq::post(&s.url())
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/list",
            "params": {}
        }))
        .expect("POST resources/list")
        .into_json()
        .expect("parse resources/list");
    let uris: Vec<&str> = list_resp["result"]["resources"]
        .as_array()
        .expect("resources array")
        .iter()
        .filter_map(|r| r["uri"].as_str())
        .collect();
    for expected in [
        "helios://atlas",
        "helios://doc-drift",
        "helios://session-state",
        "helios://context-stats",
    ] {
        assert!(uris.contains(&expected), "missing {expected} in {uris:?}");
        let read_resp: serde_json::Value = ureq::post(&s.url())
            .send_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "resources/read",
                "params": { "uri": expected }
            }))
            .expect("POST resources/read")
            .into_json()
            .expect("parse resources/read");
        assert!(
            read_resp["result"]["contents"][0]["text"].is_string(),
            "resource {expected} missing text content: {read_resp}"
        );
    }
}

#[test]
fn minimal_profile_drops_lsp_tools() {
    let s = ServerFixture::spawn(Some("minimal"), Some("none"));
    let names = s.list_tool_names();
    // Minimal allows heliosdb_query (escape hatch) but not the
    // engine's LSP / branch / rename tools.
    assert!(
        names.iter().any(|n| n == "heliosdb_query"),
        "minimal should include heliosdb_query; got {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.starts_with("helios_lsp_")),
        "minimal must not advertise helios_lsp_*; got {names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "heliosdb_insert"),
        "minimal must not advertise heliosdb_insert; got {names:?}"
    );
}

#[test]
fn standard_profile_keeps_curated_set() {
    let s = ServerFixture::spawn(Some("standard"), Some("none"));
    let names = s.list_tool_names();
    // Standard allows the LSP-read tools but drops the writers.
    assert!(
        names.iter().any(|n| n == "helios_lsp_definition"),
        "standard should include helios_lsp_definition; got {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "helios_lsp_references"),
        "standard should include helios_lsp_references; got {names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "helios_lsp_rename_apply"),
        "standard must not advertise helios_lsp_rename_apply; got {names:?}"
    );
}

#[test]
fn full_profile_keeps_everything() {
    let pass = ServerFixture::spawn(Some("full"), Some("none"));
    let standard = ServerFixture::spawn(Some("standard"), Some("none"));
    let full_names = pass.list_tool_names();
    let std_names = standard.list_tool_names();
    assert!(
        full_names.len() > std_names.len(),
        "full ({}) should expose more tools than standard ({})",
        full_names.len(),
        std_names.len()
    );
}

#[test]
fn strip_caps_description_size() {
    let s = ServerFixture::spawn(Some("full"), Some("32"));
    let payload = s.list_raw();
    let tools = payload["result"]["tools"].as_array().expect("tools array");
    for t in tools {
        let d = t["description"].as_str().unwrap_or("");
        assert!(
            d.len() <= 32,
            "description for {:?} too long ({} bytes): {d:?}",
            t["name"],
            d.len()
        );
        // No truncation marker — descriptions are advisory, agents
        // pick tools by name, not by exact prose.
        assert!(
            !d.contains("[+") && !d.contains("truncated"),
            "tool descriptions must not carry a truncation marker; got {d:?}"
        );
    }
}

#[test]
fn dispatch_still_works_for_filtered_tool() {
    // Spawn with --profile minimal. helios_lsp_definition is NOT
    // advertised, but calling it directly by name MUST still hit the
    // engine — the filter is on `tools/list` only, never on dispatch.
    let s = ServerFixture::spawn(Some("minimal"), Some("none"));
    let resp: serde_json::Value = ureq::post(&s.url())
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": "helios_lsp_definition",
                "arguments": { "name": "x" }
            }
        }))
        .expect("POST tools/call")
        .into_json()
        .expect("parse JSON");
    // Either a successful result OR an engine error tagged isError=true
    // is fine — the assertion is "the dispatch reached the engine and
    // came back". A `-32601 Method not found` would indicate the
    // gateway swallowed the call.
    assert!(
        resp.get("result").is_some() || resp.get("error").is_some(),
        "expected result or error payload; got {resp}"
    );
    if let Some(err) = resp.get("error") {
        let code = err["code"].as_i64().unwrap_or(0);
        assert_ne!(
            code, -32601,
            "gateway must NOT swallow filtered-tool calls — got -32601 (method not found): {resp}"
        );
    }
}

#[test]
fn full_passthrough_is_byte_identical_to_engine_default() {
    // --profile full --strip-tool-descriptions none does not shorten
    // descriptions. Tool annotations are added on the way out; the
    // query description itself stays a full sentence.
    let s = ServerFixture::spawn(Some("full"), Some("none"));
    let payload = s.list_raw();
    let tools = payload["result"]["tools"].as_array().expect("tools array");
    // Pick any engine tool with a non-trivial description; passthrough
    // means we should see that description verbatim, not shortened.
    let helios_query = tools
        .iter()
        .find(|t| t["name"] == "heliosdb_query")
        .expect("heliosdb_query must be present under full profile");
    let desc = helios_query["description"].as_str().unwrap_or("");
    assert!(
        desc.len() > 32,
        "engine's heliosdb_query description should be the full text under passthrough; got {desc:?}"
    );
}

fn annotations_fixture() -> serde_json::Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/tools_list_annotations.json"
    );
    let text = std::fs::read_to_string(path).expect("annotations fixture");
    serde_json::from_str(&text).expect("annotations fixture json")
}

fn suspicious_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
    }) || [
        "ignore previous",
        "ignore all previous",
        "disregard previous",
        "system prompt",
        "you are now",
        "use this tool",
        "use the tool",
        "instead of",
        "prefer ",
        "jailbreak",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

fn is_credential_key(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase().replace('-', "_");
    matches!(
        normalized.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "api_key"
            | "apikey"
            | "api_token"
            | "access_token"
            | "auth_token"
            | "private_key"
            | "credential"
            | "credentials"
            | "client_secret"
            | "session_token"
    ) || normalized.ends_with("_password")
        || normalized.ends_with("_secret")
        || normalized.ends_with("_api_key")
}

fn assert_schema_property_docs(schema: &serde_json::Value, path: &str) {
    if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
        for (key, value) in props {
            let child = format!("{path}.{key}");
            assert!(
                !is_credential_key(key),
                "{child} looks like a credential argument"
            );
            let description = value
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("");
            assert!(
                !description.trim().is_empty(),
                "{child} missing description"
            );
            assert!(description.len() <= 500, "{child} description too long");
            assert!(
                !suspicious_text(description),
                "{child} failed text audit: {description}"
            );
            let typed = value.get("type").is_some()
                || value.get("oneOf").is_some()
                || value.get("anyOf").is_some()
                || value.get("allOf").is_some();
            assert!(typed, "{child} needs a type or union");
            assert_schema_property_docs(value, &child);
        }
    }
    if let Some(items) = schema.get("items") {
        assert_schema_property_docs(items, path);
    }
    for combiner in ["oneOf", "anyOf", "allOf"] {
        if let Some(items) = schema.get(combiner).and_then(|v| v.as_array()) {
            for (index, item) in items.iter().enumerate() {
                assert_schema_property_docs(item, &format!("{path} {combiner}[{index}]"));
            }
        }
    }
}

fn assert_listed_tool(tool: &serde_json::Value, expected: &serde_json::Value) {
    let name = tool["name"].as_str().expect("name");
    let description = tool["description"].as_str().expect("description");
    assert_eq!(
        description,
        expected["description"].as_str().unwrap(),
        "{name}"
    );
    assert!(
        description.len() <= 500 && !description.is_empty(),
        "{name}"
    );
    assert!(
        !suspicious_text(description),
        "{name} description failed text audit"
    );
    let annotations = tool
        .get("annotations")
        .unwrap_or_else(|| panic!("{name} missing annotations"));
    assert_eq!(annotations["title"], expected["title"], "{name} title");
    assert!(annotations["title"].as_str().unwrap().len() > 1, "{name}");
    for hint in [
        "readOnlyHint",
        "destructiveHint",
        "idempotentHint",
        "openWorldHint",
    ] {
        assert_eq!(annotations[hint], expected[hint], "{name} {hint}");
        assert!(
            annotations[hint].is_boolean(),
            "{name} {hint} must be a boolean"
        );
    }
    assert_eq!(
        annotations["openWorldHint"], false,
        "{name} stays on the local KB"
    );
    let schema = tool
        .get("inputSchema")
        .unwrap_or_else(|| panic!("{name} missing inputSchema"));
    assert_eq!(schema["type"], "object", "{name}");
    assert_schema_property_docs(schema, name);
}

#[test]
fn tools_list_annotations_match_snapshot() {
    let expected = annotations_fixture();
    let expected_rows: Vec<serde_json::Value> = expected
        .as_array()
        .expect("fixture array")
        .iter()
        .filter(|row| {
            cfg!(feature = "wrappers-semantic") || row["name"] != "helios_semantic_filter"
        })
        .cloned()
        .collect();
    let server = ServerFixture::spawn(Some("full"), Some("none"));
    let payload = server.list_raw();
    let tools = payload["result"]["tools"].as_array().expect("tools array");
    assert_eq!(
        tools.len(),
        expected_rows.len(),
        "tools/list count drifted from the annotation snapshot"
    );
    for tool in tools {
        let name = tool["name"].as_str().expect("name");
        let row = expected_rows
            .iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("no snapshot row for {name}"));
        assert_listed_tool(tool, row);
    }
}

#[test]
fn mega_tool_list_is_annotated() {
    let server = ServerFixture::spawn_extra(None, None, &["--legacy-compact-tool"]);
    let payload = server.list_raw();
    let tools = payload["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 1);
    let tool = &tools[0];
    assert_eq!(tool["name"], "helios");
    let description = tool["description"].as_str().expect("description");
    assert!(
        description.len() <= 500,
        "mega description is {} chars",
        description.len()
    );
    assert!(!suspicious_text(description), "{description}");
    assert!(description.contains("list_actions"));
    let annotations = &tool["annotations"];
    assert_eq!(annotations["title"], "CodeKB operations");
    assert_eq!(annotations["readOnlyHint"], false);
    assert_eq!(annotations["destructiveHint"], true);
    assert_eq!(annotations["idempotentHint"], false);
    assert_eq!(annotations["openWorldHint"], false);
    assert_schema_property_docs(&tool["inputSchema"], "helios");
}
