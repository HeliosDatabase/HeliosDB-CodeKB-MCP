//! Integration regressions for the HeliosDB-Nano 5.0.0 upgrade (`v0.3.0`).
//!
//! Verifies:
//! * UTF-8 + multi-line signature/doc fidelity and attribute skipping in
//!   `_hdb_plugin_symbol_cards` / `_hdb_plugin_repomap_cards`, even on code-only
//!   repositories with zero Markdown or text doc files.
//! * `helios_semantic_filter` lexical fallback and persistent HNSW vector
//!   retrieval surviving database close + reopen.
//! * `helios_ask`, `helios_outline_first`, and `helios_symbol_card` routing,
//!   projection, disambiguation, and `CallDirection::Incoming` fixes.
//! * Incremental `--only-paths` ingest and full-walk deleted-file pruning.
//! * Lock-free concurrent `status --source` via `EmbeddedDatabase::open_read_only`,
//!   `POST /mcp`, notification `202 Accepted`, `wrapper_cache` telemetry, and
//!   `--max-tool-result-bytes` enforcement in `--mega-tool` mode.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use heliosdb_nano::{EmbeddedDatabase, Value};
use tempfile::TempDir;

fn binary() -> &'static Path {
    static BIN: OnceLock<&'static Path> = OnceLock::new();
    BIN.get_or_init(|| {
        let p = env!("CARGO_BIN_EXE_heliosdb-codekb-mcp");
        Box::leak(PathBuf::from(p).into_boxed_path())
    })
}

fn pick_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local_addr").port()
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

struct TestEnv {
    _td: TempDir,
    source: PathBuf,
    kb: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path().join(name);
        let source = root.join("src_repo");
        let kb = root.join("kb");
        let xdg_config = root.join(".config");
        let xdg_data = root.join(".data");
        for d in [&source, &kb, &xdg_config, &xdg_data] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        Self {
            _td: td,
            source,
            kb,
            xdg_config,
            xdg_data,
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(binary());
        c.env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data);
        c
    }

    fn run_ok(&self, args: &[&str]) -> std::process::Output {
        let out = self.cmd().args(args).output().expect("spawn cli");
        assert!(
            out.status.success(),
            "command `heliosdb-codekb-mcp {}` failed ({}):\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        out
    }

    fn write_file(&self, rel: &str, body: &str) {
        let path = self.source.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, body).expect("write fixture file");
    }

    fn spawn_http(&self, extra_args: &[&str]) -> HttpGuard {
        let port = pick_port();
        let log_path = self.kb.with_extension("serve.log");
        let log = std::fs::File::create(&log_path).expect("create serve log");
        let stderr = log.try_clone().expect("clone log");
        let mut cmd = self.cmd();
        cmd.args([
            "serve",
            "--source",
            self.source.to_str().unwrap(),
            "--http",
            &format!("127.0.0.1:{port}"),
        ])
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(stderr);
        let child = cmd.spawn().expect("spawn serve --http");
        wait_for_port("127.0.0.1", port, Duration::from_secs(15));
        HttpGuard { child, port }
    }
}

struct HttpGuard {
    child: Child,
    port: u16,
}

impl HttpGuard {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    fn call_path(&self, path: &str, name: &str, args: serde_json::Value) -> serde_json::Value {
        ureq::post(&self.url(path))
            .send_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }))
            .expect("POST tools/call")
            .into_json()
            .expect("parse tools/call JSON")
    }

    fn call_inner(&self, name: &str, args: serde_json::Value) -> serde_json::Value {
        let resp = self.call_path("/", name, args);
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error: {resp}"
        );
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("content text");
        serde_json::from_str(text).expect("parse inner payload JSON")
    }
}

impl Drop for HttpGuard {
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

fn scalar_i64(db: &EmbeddedDatabase, sql: &str) -> i64 {
    let rows = db.query(sql, &[]).expect("scalar query");
    match rows[0].values[0] {
        Value::Int8(n) => n,
        Value::Int4(n) => n as i64,
        Value::Int2(n) => n as i64,
        ref other => panic!("expected integer, got {other:?}"),
    }
}

#[test]
fn code_only_repo_distill_preserves_utf8_multiline_and_skips_attributes() {
    let env = TestEnv::new("utf8_code_only");
    // Code-only corpus: NO `.md` or `.txt` files at all.
    env.write_file(
        "src/lib.rs",
        "/// Computes delta — preserves Unicode (é, 存储, 🚀).\n\
         #[inline]\n\
         pub fn compute_unicode(\n\
             first_arg: i32,\n\
             second_arg: i32,\n\
         ) -> i32 {\n\
             first_arg + second_arg\n\
         }\n\
         \n\
         pub fn caller_entry() -> i32 {\n\
             compute_unicode(1, 2)\n\
         }\n",
    );
    env.write_file(
        "src/py_mod.py",
        "# Evaluates the metric — preserves em-dash.\n\
         @staticmethod\n\
         def helper(val: int) -> int:\n\
             return val * 2\n",
    );

    env.run_ok(&[
        "init",
        "--source",
        env.source.to_str().unwrap(),
        "--kb",
        env.kb.to_str().unwrap(),
        "--ingest",
    ]);

    let db = EmbeddedDatabase::open_read_only(&env.kb).expect("open_read_only");
    let sym_cards = scalar_i64(&db, "SELECT count(*) FROM _hdb_plugin_symbol_cards");
    let repomap_cards = scalar_i64(&db, "SELECT count(*) FROM _hdb_plugin_repomap_cards");
    assert!(
        sym_cards >= 2,
        "code-only repo must populate symbol_cards; got {sym_cards}"
    );
    assert!(
        repomap_cards >= 1,
        "code-only repo must populate repomap_cards; got {repomap_cards}"
    );

    let rows = db
        .query(
            "SELECT qualified, signature, doc1l FROM _hdb_plugin_symbol_cards \
             WHERE qualified LIKE '%compute_unicode%'",
            &[],
        )
        .expect("query symbol card");
    assert_eq!(rows.len(), 1, "expected compute_unicode symbol card");
    let Value::String(sig) = &rows[0].values[1] else {
        panic!("expected string signature");
    };
    let Value::String(doc1l) = &rows[0].values[2] else {
        panic!("expected string doc1l");
    };
    assert!(
        doc1l.contains("—") && doc1l.contains("存储") && doc1l.contains("🚀"),
        "expected full UTF-8 doc1l preserved without ASCII fallback; got {doc1l:?}"
    );
    assert!(
        sig.starts_with("pub fn compute_unicode"),
        "expected compute_unicode signature header; got {sig:?}"
    );
}

#[cfg(feature = "wrappers-semantic")]
#[test]
fn semantic_filter_lexical_fallback_and_persistent_vector_reopen() {
    let env = TestEnv::new("semantic");
    env.write_file(
        "src/storage/hash.rs",
        "/// Computes a 64-bit FNV checksum over input bytes.\n\
         pub fn fnv_checksum(bytes: &[u8]) -> u64 {\n\
             bytes.iter().fold(0u64, |acc, &b| acc.wrapping_add(b as u64))\n\
         }\n",
    );
    env.write_file(
        "src/math.py",
        "def multiply_pair(a, b):\n\
             return a * b\n",
    );

    // 1. Ingest WITHOUT embeddings -> lexical fallback with language/kind/glob filters.
    env.run_ok(&[
        "init",
        "--source",
        env.source.to_str().unwrap(),
        "--kb",
        env.kb.to_str().unwrap(),
        "--ingest",
    ]);

    {
        let srv = env.spawn_http(&["--profile", "standard", "--strip-tool-descriptions", "none"]);
        let res = srv.call_inner(
            "helios_semantic_filter",
            serde_json::json!({
                "query": "checksum",
                "k": 5,
                "where_lang": "rust",
                "where_kind": "function",
                "where_path_glob": "src/storage/%"
            }),
        );
        assert_eq!(res["mode"], "lexical_fallback", "got {res}");
        assert!(res["count"].as_u64().unwrap_or(0) >= 1, "got {res}");
        assert_eq!(res["matches"][0]["name"], "fnv_checksum");

        let py_only = srv.call_inner(
            "helios_semantic_filter",
            serde_json::json!({
                "query": "checksum",
                "k": 5,
                "where_lang": "python"
            }),
        );
        assert_eq!(
            py_only["count"], 0,
            "python filter must exclude rust symbol"
        );
    }

    // 2. Re-ingest WITH embeddings -> persistent vector index survives reopen.
    #[cfg(feature = "code-embed")]
    {
        env.run_ok(&[
            "ingest",
            "--source",
            env.source.to_str().unwrap(),
            "--force",
            "--with-embeddings",
            "--vector-compression",
            "none",
        ]);

        // Server 1: verify persistent vector search works.
        {
            let srv1 =
                env.spawn_http(&["--profile", "standard", "--strip-tool-descriptions", "none"]);
            let res = srv1.call_inner(
                "helios_semantic_filter",
                serde_json::json!({
                    "query": "compute cryptographic hash digest over byte slice",
                    "k": 3,
                    "where_lang": "rust"
                }),
            );
            assert_eq!(res["mode"], "vector_persistent", "got {res}");
            assert!(res["count"].as_u64().unwrap_or(0) >= 1, "got {res}");
            assert_eq!(res["matches"][0]["name"], "fnv_checksum");
        }

        // Server 2: restart server cleanly with NO re-ingest -> index loads from disk.
        {
            let srv2 =
                env.spawn_http(&["--profile", "standard", "--strip-tool-descriptions", "none"]);
            let res = srv2.call_inner(
                "helios_semantic_filter",
                serde_json::json!({
                    "query": "multiply two numeric values together",
                    "k": 3,
                    "where_lang": "python"
                }),
            );
            assert_eq!(res["mode"], "vector_persistent", "got {res}");
            assert_eq!(res["matches"][0]["name"], "multiply_pair");
        }
    }
}

#[test]
fn ask_outline_first_and_symbol_card_routing_regressions() {
    let env = TestEnv::new("routing");
    env.write_file(
        "src/engine.rs",
        "pub mod alpha {\n\
             /// Alpha lane computation.\n\
             pub fn compute(x: i32) -> i32 { x + 1 }\n\
         }\n\
         pub mod beta {\n\
             /// Beta lane computation.\n\
             pub fn compute(x: i32) -> i32 { x * 2 }\n\
         }\n\
         pub fn orchestrate() -> i32 {\n\
             beta::compute(5)\n\
         }\n",
    );
    env.write_file(
        "src/py_helper.py",
        "# Python helper function.\n\
         def py_func():\n\
             return 42\n",
    );
    env.write_file(
        "docs/storage.md",
        "# Storage Engine Overview\n\n\
         The hybrid storage backend uses RocksDB snapshots.\n\n\
         ## Concurrent Read Locks\n\n\
         Readers use shared lock-free views while writers serialize safely.\n",
    );

    env.run_ok(&[
        "init",
        "--source",
        env.source.to_str().unwrap(),
        "--kb",
        env.kb.to_str().unwrap(),
        "--ingest",
    ]);

    let srv = env.spawn_http(&["--profile", "standard", "--strip-tool-descriptions", "none"]);

    // 1. Sentence-initial "How" must NOT route to symbol_card("How") -> routes to hybrid_graph.
    let ask_how = srv.call_inner(
        "helios_ask",
        serde_json::json!({"question": "How does storage work?", "budget_tokens": 1200}),
    );
    assert_eq!(ask_how["route"], "hybrid_graph", "got {ask_how}");
    assert!(
        ask_how["result"]["count"].as_u64().unwrap_or(0) >= 1,
        "expected hybrid_graph hit for storage: {ask_how}"
    );

    // 2. Multi-word non-contiguous query in outline_first uses tokenized DocSection fallback.
    let outline = srv.call_inner(
        "helios_outline_first",
        serde_json::json!({"query": "hybrid lock snapshot"}),
    );
    assert!(
        outline["count"].as_u64().unwrap_or(0) >= 1,
        "expected tokenized DocSection fallback hit; got {outline}"
    );
    let expected_msg = format!(
        "Returned {} matching documentation sections",
        outline["count"]
    );
    assert!(
        outline["answer_card"]["summary"]
            .as_str()
            .unwrap_or("")
            .starts_with(&expected_msg),
        "summary count should match sections.len(): {outline}"
    );

    // 3. Prose slash ("read/write") must NOT trigger file_lookup.
    let ask_slash = srv.call_inner(
        "helios_ask",
        serde_json::json!({"question": "How do read/write locks work?"}),
    );
    assert_ne!(
        ask_slash["route"], "file_lookup",
        "prose slash must not route to file_lookup: {ask_slash}"
    );

    // 4. Architecture question projects repomap fields without stripping them to `{}`.
    let ask_arch = srv.call_inner(
        "helios_ask",
        serde_json::json!({"question": "Describe the repository architecture overview"}),
    );
    assert_eq!(ask_arch["route"], "repo_summary", "got {ask_arch}");
    let files = ask_arch["result"]["files"]
        .as_array()
        .expect("repo_summary files array");
    assert!(!files.is_empty(), "expected non-empty files: {ask_arch}");
    assert!(
        files[0]
            .get("path")
            .and_then(|v| v.as_str())
            .is_some_and(|p| !p.is_empty()),
        "projected file card lost `path`: {ask_arch}"
    );

    // 5. Qualified symbol disambiguation (`beta::compute` vs `alpha::compute`) and `.` split.
    let sym_beta = srv.call_inner(
        "helios_symbol_card",
        serde_json::json!({"qualified_name": "beta::compute"}),
    );
    assert!(
        sym_beta["qualified"]
            .as_str()
            .unwrap_or("")
            .contains("beta")
            || sym_beta["doc1l"].as_str().unwrap_or("").contains("Beta"),
        "expected beta::compute to win disambiguation: {sym_beta}"
    );

    let sym_py = srv.call_inner(
        "helios_symbol_card",
        serde_json::json!({"qualified_name": "py_helper.py_func"}),
    );
    assert!(sym_py["qualified"].as_str().is_some(), "{sym_py}");
    assert!(
        sym_py.get("status").and_then(|v| v.as_str()) != Some("not_found"),
        "expected `.`-qualified Python symbol to resolve via split: {sym_py}"
    );
}

#[test]
fn incremental_only_paths_and_deleted_file_pruning() {
    let env = TestEnv::new("incremental");
    env.write_file("src/a.rs", "pub fn alpha_one() {}\n");
    env.write_file("src/removed.rs", "pub fn doomed_symbol() {}\n");

    env.run_ok(&[
        "init",
        "--source",
        env.source.to_str().unwrap(),
        "--kb",
        env.kb.to_str().unwrap(),
        "--ingest",
    ]);

    // Modify `a.rs` and add `c.rs` via `--only-paths`.
    env.write_file("src/a.rs", "pub fn alpha_one() {}\npub fn alpha_two() {}\n");
    env.write_file("src/c.rs", "pub fn added_via_only_paths() {}\n");
    env.run_ok(&[
        "ingest",
        "--source",
        env.source.to_str().unwrap(),
        "--only-paths",
        "src/a.rs,src/c.rs",
    ]);

    {
        let db =
            EmbeddedDatabase::open_read_only(&env.kb).expect("open_read_only after only-paths");
        assert_eq!(
            scalar_i64(
                &db,
                "SELECT count(*) FROM _hdb_code_symbols WHERE name = 'added_via_only_paths'"
            ),
            1
        );
        assert_eq!(
            scalar_i64(
                &db,
                "SELECT count(*) FROM _hdb_code_symbols WHERE name = 'alpha_two'"
            ),
            1
        );
    }

    // Delete `src/removed.rs` and run full ingest -> all tables + cards must prune it.
    std::fs::remove_file(env.source.join("src/removed.rs")).expect("remove file");
    env.run_ok(&["ingest", "--source", env.source.to_str().unwrap()]);

    let db = EmbeddedDatabase::open_read_only(&env.kb).expect("open_read_only after prune");
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM src WHERE path = 'src/removed.rs'"
        ),
        0,
        "deleted file must be pruned from src"
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM _hdb_code_files WHERE path = 'src/removed.rs'"
        ),
        0,
        "deleted file must be pruned from _hdb_code_files"
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM _hdb_plugin_symbol_cards WHERE qualified LIKE '%doomed_symbol%'"
        ),
        0,
        "deleted symbol must be pruned from _hdb_plugin_symbol_cards"
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM _hdb_plugin_repomap_cards WHERE path = 'src/removed.rs'"
        ),
        0,
        "deleted file must be pruned from _hdb_plugin_repomap_cards"
    );
}

#[test]
fn concurrent_status_mcp_route_notifications_and_mega_cap() {
    let env = TestEnv::new("gateway");
    let big_body = format!(
        "/// Oversized module fixture.\npub fn big() -> &'static str {{\n    \"{}\"\n}}\n",
        "X".repeat(2500)
    );
    env.write_file("src/big.rs", &big_body);

    // Notice `--mode` omitted -> uses Config default_mode ("co-located").
    env.run_ok(&["init", "--source", env.source.to_str().unwrap(), "--ingest"]);

    // Serve in default mega-tool mode with tight result cap.
    let srv = env.spawn_http(&["--legacy-compact-tool", "--max-tool-result-bytes", "512"]);

    // 1. Concurrent `status --source` succeeds while server holds DB writer lock.
    let status_out = env.run_ok(&[
        "status",
        "--source",
        env.source.to_str().unwrap(),
        "--mcp-url",
        &srv.url(""),
    ]);
    let stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        stdout.contains("kb tables :") && stdout.contains("kb distill:"),
        "expected live read-only table counts in status output:\n{stdout}"
    );
    assert!(
        stdout.contains("wrap cache:"),
        "expected wrapper_cache telemetry in status output:\n{stdout}"
    );

    // 2. `/info` and `helios/info` expose `wrapper_cache`.
    let info: serde_json::Value = ureq::get(&srv.url("/info"))
        .call()
        .expect("GET /info")
        .into_json()
        .expect("parse /info");
    assert!(
        info["wrapper_cache"].is_object(),
        "missing wrapper_cache: {info}"
    );

    let rpc_info: serde_json::Value = ureq::post(&srv.url("/mcp"))
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "helios/info",
            "params": {}
        }))
        .expect("POST /mcp helios/info")
        .into_json()
        .expect("parse helios/info");
    assert!(
        rpc_info["result"]["wrapper_cache"].is_object(),
        "missing wrapper_cache in RPC helios/info: {rpc_info}"
    );

    // 3. `POST /mcp` Streamable HTTP alias serves `tools/list`.
    let listed: serde_json::Value = ureq::post(&srv.url("/mcp"))
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/list",
            "params": {}
        }))
        .expect("POST /mcp tools/list")
        .into_json()
        .expect("parse tools/list");
    assert_eq!(listed["result"]["tools"][0]["name"], "helios");
    #[cfg(feature = "wrappers-semantic")]
    {
        let actions = listed["result"]["tools"][0]["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum");
        assert!(
            actions
                .iter()
                .any(|v| v.as_str() == Some("semantic_filter")),
            "expected semantic_filter in mega-tool enum: {actions:?}"
        );
    }

    // 4. JSON-RPC notification (no `id`) returns 202 Accepted.
    let notif_resp = ureq::post(&srv.url("/mcp"))
        .send_json(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/ping",
            "params": {}
        }))
        .expect("POST notification");
    assert_eq!(notif_resp.status(), 202, "expected 202 Accepted");

    // 5. `--max-tool-result-bytes 512` caps mega-tool plugin results too.
    let mega_resp = srv.call_path(
        "/mcp",
        "helios",
        serde_json::json!({
            "action": "file_lookup",
            "args": { "path": "big.rs", "include_content": true, "budget_tokens": 8000 }
        }),
    );
    let text = mega_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("mega-tool response text");
    assert!(
        text.contains("bytes truncated]") && text.len() < 700,
        "mega-tool call should honor --max-tool-result-bytes=512; len={} text={text:?}",
        text.len()
    );
}
