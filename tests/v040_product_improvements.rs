//! End-to-end verification suite for v0.4.0 product improvements:
//! 1. Prose `ask` routing (EN & DE generic headings), `max_chunks_per_doc` diversity,
//!    and 24 KiB hard `answer_card` byte cap.
//! 2. YAML frontmatter stripping from `chunk:0`, inherited `doc_meta`, and bounded
//!    `doc_lookup` (`content_mode` + `line_range`).
//! 3. Fence-aware breadcrumb chunking, virtual `Artifact` extraction, `DOC_LINKS_TO`,
//!    1-call `artifact_fanout`, unified `atlas`, and `emit-agents-md`.
//! 4. Enterprise hygiene: `.gitignore` without `.git`, `.heliosignore`, `>64 KiB` JSON
//!    and lockfile exclusion, zero CWD `.fastembed_cache/`, and `doctor --hygiene`.
//! 5. `--mode hybrid` multi-repo non-pruning + `doc_drift` detection & CLI gate.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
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
        std::thread::sleep(Duration::from_millis(80));
    }
    panic!("port {port} did not open within {deadline:?}");
}

struct TestEnv {
    td: TempDir,
    source: PathBuf,
    kb: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    xdg_cache: PathBuf,
    cwd: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let td = tempfile::tempdir().expect("tempdir");
        let source = td.path().join(format!("{name}-src"));
        let kb = td.path().join(format!("{name}-kb"));
        let xdg_config = td.path().join(".config");
        let xdg_data = td.path().join(".data");
        let xdg_cache = td.path().join(".cache");
        let cwd = td.path().join("cwd");
        for d in [&source, &kb, &xdg_config, &xdg_data, &xdg_cache, &cwd] {
            std::fs::create_dir_all(d).unwrap();
        }
        Self {
            td,
            source,
            kb,
            xdg_config,
            xdg_data,
            xdg_cache,
            cwd,
        }
    }

    fn write_under(root: &Path, rel: &str, contents: &str) {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, contents).unwrap();
    }

    fn write(&self, rel: &str, contents: &str) {
        Self::write_under(&self.source, rel, contents);
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(binary())
            .current_dir(&self.cwd)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_CACHE_HOME", &self.xdg_cache)
            .args(args)
            .output()
            .expect("invoke binary")
    }

    fn run_ok(&self, args: &[&str]) -> std::process::Output {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "command {:?} failed (status {:?})\nstdout: {}\nstderr: {}",
            args,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        out
    }

    fn spawn_http(&self, source: &Path) -> HttpServer {
        let port = pick_port();
        let log = std::fs::File::create(self.td.path().join("serve.log")).unwrap();
        let stderr = log.try_clone().unwrap();
        let child = Command::new(binary())
            .current_dir(&self.cwd)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_CACHE_HOME", &self.xdg_cache)
            .args([
                "serve",
                "--source",
                source.to_str().unwrap(),
                "--http",
                &format!("127.0.0.1:{port}"),
                "--legacy-compact-tool",
            ])
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(stderr)
            .spawn()
            .expect("spawn serve");
        wait_for_port("127.0.0.1", port, Duration::from_secs(15));
        HttpServer {
            child,
            url: format!("http://127.0.0.1:{port}/"),
        }
    }
}

struct HttpServer {
    child: Child,
    url: String,
}

impl HttpServer {
    fn call_helios(&self, action: &str, args: Value) -> (Value, usize) {
        let resp: Value = ureq::post(&self.url)
            .send_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "helios",
                    "arguments": {
                        "action": action,
                        "args": args,
                    }
                }
            }))
            .expect("POST tools/call")
            .into_json()
            .expect("json response");
        assert!(
            !resp["result"]["isError"].as_bool().unwrap_or(false),
            "helios(action={action}) returned error: {resp}"
        );
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        let bytes = text.len();
        let inner: Value = serde_json::from_str(text).expect("parse inner json");
        (inner, bytes)
    }
}

impl Drop for HttpServer {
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
fn prose_ask_frontmatter_artifacts_atlas_and_hygiene() {
    let env = TestEnv::new("prose");

    // Enterprise walk-hygiene fixtures WITHOUT `.git` directory:
    env.write(".gitignore", "ignored_dir/\n");
    env.write(".heliosignore", "secret_notes/\n");
    env.write(
        "ignored_dir/skip_me.md",
        "# Ignored Git\n\nShould not ingest `skip_me.md`.\n",
    );
    env.write(
        "secret_notes/private.md",
        "# Secret\n\nShould not ingest `private.md`.\n",
    );
    env.write(
        "Cargo.lock",
        "[[package]]\nname = \"dummy\"\nversion = \"0.1.0\"\n",
    );
    // >64 KiB JSON index blob (must be excluded by default data-blob guard):
    let big_json = format!("{{\"items\":[{}]}}", "\"x\",".repeat(20_000));
    assert!(big_json.len() > 65_536);
    env.write("_index.json", &big_json);

    // Multilingual EN+DE runbooks with YAML frontmatter, generic headings, and code fences.
    env.write(
        "runbooks/01_sga_pga.md",
        "---\nid: \"1001\"\ntitle: \"2.8 SGA-PGA-RAM Optimierung\"\nupdated_at: \"2026-04-01T10:00:00Z\"\nversion: \"12\"\nsource_url: \"https://wiki.example.internal/pages/1001\"\ntags: [oracle, memory, exacc]\nstatus: published\n---\n\n## Ziel\n\nPrüfe Speicherparameter und Basisanforderungen für `exacc_adhoc_cmd.yml` über alle Cluster-Knoten.\nSiehe [AWR Tuning Guide](./02_awr_tuning.md#debugging) mit Empfehlungen zur Größe und Konfiguration.\n\n```bash\n# Nicht als Heading behandeln!\ndb_mem_opt.bash --target-host db01.prod.internal --apply\n```\n\n## Basisanforderungen\n\nPrerequisite requirement check: Verify HugePages and SGA sizing und prüfe nicht genutzte Puffer.\n",
    );
    env.write(
        "runbooks/02_awr_tuning.md",
        "---\nid: \"1002\"\npage_id: \"1002\"\ntitle: \"AWR Performance Analysis\"\nupdated_at: \"2026-04-05T12:00:00Z\"\nsource_url: \"https://wiki.example.internal/pages/1002\"\n---\n\n## Ziel\n\nDiagnose why AWR statistics and snapshot queries run slow on `sys.awr_pdb_snapshot`.\nRun `db_mem_opt.bash` and `exacc_adhoc_cmd.yml` for cluster-wide diagnostics.\n\n## Basisanforderungen\n\nPrerequisite requirement check: Enable timed_statistics on PDBs.\n",
    );
    env.write(
        "runbooks/03_rman_backup.md",
        "---\nid: \"1003\"\ntitle: \"RMAN Tape Recovery\"\n---\n\n## Remote\n\nExecute backup verification via `exacc_adhoc_cmd.yml`.\n\n## Basisanforderungen\n\nPrerequisite requirement check: Confirm ZDLRA wallet credentials.\n",
    );
    env.write(
        "runbooks/04_long_prereqs.md",
        "---\nid: \"1004\"\ntitle: \"Extended Checklist\"\n---\n\n## Check A\n\nPrerequisite requirement check alpha.\n\n## Check B\n\nPrerequisite requirement check beta.\n\n## Check C\n\nPrerequisite requirement check gamma.\n\n## Check D\n\nPrerequisite requirement check delta.\n\n## Check E\n\nPrerequisite requirement check epsilon.\n",
    );
    // Large >30 KiB guide to exercise hard 24 KiB answer_card cap.
    let huge_body = format!(
        "---\nid: \"1005\"\ntitle: \"Large Guide\"\n---\n\n## Big Blob\n\n{}\n",
        "This documentation line carries verbose trace logs.\n".repeat(700)
    );
    env.write("runbooks/05_large_guide.md", &huge_body);

    env.run_ok(&[
        "init",
        "--source",
        env.source.to_str().unwrap(),
        "--mode",
        "co-located",
        "--ingest",
    ]);

    // No `.fastembed_cache` leaked into cwd or source!
    assert!(!env.cwd.join(".fastembed_cache").exists());
    assert!(!env.source.join(".fastembed_cache").exists());

    // `doctor --hygiene` catches non-English prose ingested with English-only default preset.
    let doctor_out = env.run_ok(&[
        "doctor",
        "--source",
        env.source.to_str().unwrap(),
        "--hygiene",
    ]);
    let doctor_txt = String::from_utf8_lossy(&doctor_out.stdout);
    assert!(
        doctor_txt.contains("multilingual-e5-small"),
        "expected multilingual embedder hint in doctor output: {doctor_txt}"
    );

    // `emit-agents-md` produces non-empty managed atlas block and updates idempotently.
    let agents_file = env.td.path().join("AGENTS.md");
    std::fs::write(
        &agents_file,
        "# Workspace Rules\n\nKeep changes surgical.\n",
    )
    .unwrap();
    env.run_ok(&[
        "emit-agents-md",
        "--source",
        env.source.to_str().unwrap(),
        "--out",
        agents_file.to_str().unwrap(),
    ]);
    let agents_body = std::fs::read_to_string(&agents_file).unwrap();
    assert!(agents_body.contains("<!-- HELIOS-CODEKB-ATLAS:START -->"));
    assert!(agents_body.contains("lookup_file_or_doc"));
    assert!(agents_body.contains("search_graph_context"));
    assert!(agents_body.contains(r#"args={"question":"#));
    assert!(agents_body.contains("exacc_adhoc_cmd.yml"));
    assert!(agents_body.contains("# Workspace Rules"));
    env.run_ok(&[
        "emit-agents-md",
        "--source",
        env.source.to_str().unwrap(),
        "--out",
        agents_file.to_str().unwrap(),
    ]);
    let agents_body2 = std::fs::read_to_string(&agents_file).unwrap();
    assert_eq!(
        agents_body2.matches("HELIOS-CODEKB-ATLAS:START").count(),
        1,
        "emit-agents-md must update existing block idempotently"
    );

    let srv = env.spawn_http(&env.source);

    // 1. Verify ignored files & >64 KiB JSON blob did NOT get indexed.
    let (skip_json, _) = srv.call_helios("file_lookup", json!({"path": "_index.json"}));
    assert_eq!(
        skip_json["count"], 0,
        "_index.json should be skipped: {skip_json}"
    );
    let (skip_lock, _) = srv.call_helios("file_lookup", json!({"path": "Cargo.lock"}));
    assert_eq!(
        skip_lock["count"], 0,
        "Cargo.lock should be skipped: {skip_lock}"
    );
    let (skip_gi, _) = srv.call_helios("file_lookup", json!({"path": "ignored_dir/skip_me.md"}));
    assert_eq!(
        skip_gi["count"], 0,
        ".gitignore must work outside .git: {skip_gi}"
    );
    let (skip_hi, _) = srv.call_helios("file_lookup", json!({"path": "secret_notes/private.md"}));
    assert_eq!(skip_hi["count"], 0, ".heliosignore must work: {skip_hi}");

    // 2. German & English NL queries route to `hybrid_graph` (NOT `symbol_card`) and attach `doc_meta`.
    let (de_ask, _) = srv.call_helios(
        "ask",
        json!({"question": "Welche Basisanforderungen und Speicherparameter gelten fuer SGA?"}),
    );
    assert_eq!(de_ask["route"], "hybrid_graph", "got {de_ask}");
    let de_hits = de_ask["result"]["doc_hits"].as_array().unwrap();
    assert!(
        de_hits
            .iter()
            .any(|h| h["rel_path"] == "runbooks/01_sga_pga.md"
                && h["doc_meta"]["source_url"] == "https://wiki.example.internal/pages/1001"),
        "expected inherited doc_meta on chunk hit: {de_ask}"
    );

    let (en_ask, _) = srv.call_helios(
        "ask",
        json!({"question": "Why do AWR statistics and snapshot queries run slow?"}),
    );
    assert_eq!(en_ask["route"], "hybrid_graph", "got {en_ask}");
    let en_hits = en_ask["result"]["doc_hits"].as_array().unwrap();
    assert!(
        en_hits
            .iter()
            .any(|h| h["rel_path"] == "runbooks/02_awr_tuning.md"),
        "expected AWR doc match: {en_ask}"
    );

    // 3. `max_chunks_per_doc=2` diversity stops `04_long_prereqs.md` from crowding out the others.
    let (div_ask, _) = srv.call_helios(
        "ask",
        json!({
            "question": "prerequisite requirement check across all runbooks",
            "mode": "audit",
            "max_chunks_per_doc": 2
        }),
    );
    assert_eq!(div_ask["route"], "hybrid_graph", "got {div_ask}");
    let div_hits = div_ask["result"]["doc_hits"].as_array().unwrap();
    let distinct_docs: std::collections::HashSet<&str> = div_hits
        .iter()
        .filter_map(|h| h["rel_path"].as_str())
        .collect();
    assert!(
        distinct_docs.len() >= 3,
        "expected >= 3 distinct docs under max_chunks_per_doc=2, got {distinct_docs:?}"
    );

    // 4. Bounded `doc_lookup` modes & hard 24 KiB answer_card byte cap.
    let (fm_lookup, fm_bytes) = srv.call_helios(
        "doc_lookup",
        json!({"path": "runbooks/01_sga_pga.md", "content_mode": "frontmatter"}),
    );
    assert!(
        fm_bytes < 1200,
        "frontmatter mode should be compact: {fm_bytes} B"
    );
    assert_eq!(fm_lookup["matches"][0]["doc_meta"]["id"], "1001");
    assert!(fm_lookup["matches"][0].get("content").is_none());

    let (excerpt_lookup, _) = srv.call_helios(
        "doc_lookup",
        json!({"path": "runbooks/01_sga_pga.md", "content_mode": "excerpt", "line_range": [12, 20]}),
    );
    let excerpt_txt = excerpt_lookup["matches"][0]["content"]
        .as_str()
        .unwrap_or("");
    assert!(
        excerpt_txt.contains("db_mem_opt.bash"),
        "got {excerpt_lookup}"
    );

    let (_big_lookup, big_bytes) = srv.call_helios(
        "doc_lookup",
        json!({"path": "runbooks/05_large_guide.md", "content_mode": "full", "budget_tokens": 12000}),
    );
    assert!(
        big_bytes <= 24_576,
        "answer_card hard byte budget exceeded: {big_bytes} > 24576"
    );

    // 5. 1-call `artifact_fanout` on operational artifact and `atlas`.
    let (fanout_ask, _) = srv.call_helios(
        "ask",
        json!({"question": "Which runbooks reference exacc_adhoc_cmd.yml?"}),
    );
    assert_eq!(fanout_ask["route"], "artifact_fanout", "got {fanout_ask}");
    let refs = fanout_ask["result"]["references"].as_array().unwrap();
    assert!(
        refs.len() >= 3,
        "expected >=3 distinct docs referencing yml: {fanout_ask}"
    );

    let (atlas, _) = srv.call_helios("atlas", json!({"section": "all"}));
    assert!(
        atlas["top_artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |a| a["name"] == "exacc_adhoc_cmd.yml" && a["doc_count"].as_u64().unwrap_or(0) >= 3
            ),
        "expected exacc_adhoc_cmd.yml in atlas: {atlas}"
    );
    assert!(atlas["counts"]["doc_links"].as_u64().unwrap_or(0) >= 1);
}

#[test]
fn hybrid_multi_repo_prune_safety_and_doc_drift() {
    let env = TestEnv::new("hybrid");
    let docs_repo = env.td.path().join("docs-repo");
    let ops_repo = env.td.path().join("ops-repo");
    std::fs::create_dir_all(&docs_repo).unwrap();
    std::fs::create_dir_all(&ops_repo).unwrap();

    // Docs repo: runbook dated 2025-01-01 referencing `scripts/db_mem_opt.bash`.
    TestEnv::write_under(
        &docs_repo,
        "runbook.md",
        "---\nid: \"doc-1\"\nupdated_at: \"2025-01-01T00:00:00Z\"\n---\n\n## Ops\n\nExecute `scripts/db_mem_opt.bash`.\n",
    );

    // Ops repo: real git commit in 2026 so `last_commit_epoch` >> 2025 doc `updated_at`.
    TestEnv::write_under(
        &ops_repo,
        "scripts/db_mem_opt.bash",
        "#!/usr/bin/env bash\necho ok\n",
    );
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&ops_repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.internal")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.internal")
            .env("GIT_AUTHOR_DATE", "2026-06-01T12:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-06-01T12:00:00Z")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "update db_mem_opt script"]);

    // Register & ingest BOTH repos into the SAME shared `--mode hybrid` KB.
    env.run_ok(&[
        "init",
        "--source",
        docs_repo.to_str().unwrap(),
        "--mode",
        "hybrid",
        "--kb",
        env.kb.to_str().unwrap(),
        "--ingest",
    ]);
    env.run_ok(&[
        "init",
        "--source",
        ops_repo.to_str().unwrap(),
        "--mode",
        "hybrid",
        "--kb",
        env.kb.to_str().unwrap(),
        "--ingest",
    ]);

    let srv = env.spawn_http(&ops_repo);

    // `ops_repo` full ingest MUST NOT have pruned `docs-repo/runbook.md`!
    let (doc_check, _) = srv.call_helios("doc_lookup", json!({"path": "runbook.md"}));
    assert_eq!(
        doc_check["count"], 1,
        "hybrid ingest must retain other repo docs: {doc_check}"
    );

    // `helios(action="doc_drift")` detects `runbook.md -> scripts/db_mem_opt.bash`.
    let (drift, _) = srv.call_helios("doc_drift", json!({"limit": 10}));
    assert!(
        drift["stale_count"].as_u64().unwrap_or(0) >= 1,
        "expected drifted runbook: {drift}"
    );
    let stale = drift["stale_docs"].as_array().unwrap();
    assert!(
        stale
            .iter()
            .any(|d| d["doc_path"] == "runbook.md" && d["code_path"] == "scripts/db_mem_opt.bash"),
        "unexpected drift items: {drift}"
    );
    drop(srv);

    // CLI `drift --fail-on-drift` exits non-zero when drift exists.
    let cli_drift = env.run(&[
        "drift",
        "--kb",
        env.kb.to_str().unwrap(),
        "--fail-on-drift",
        "--json",
    ]);
    assert!(
        !cli_drift.status.success(),
        "drift --fail-on-drift should exit non-zero"
    );
    let parsed: Value = serde_json::from_slice(&cli_drift.stdout).expect("json drift report");
    assert!(!parsed["stale_docs"].as_array().unwrap().is_empty());
}

#[test]
fn bash_ast_symbols_and_runbook_binding() {
    let env = TestEnv::new("bash");

    env.write(
        "scripts/env.sh",
        "#!/usr/bin/env bash\nexport CLUSTER_ENV=prod\n",
    );
    env.write(
        "scripts/deploy_cluster.sh",
        "#!/usr/bin/env bash\nsource ./env.sh\n\ndeploy_service() {\n    verify_quorum\n}\n\nfunction verify_quorum() {\n    echo \"quorum ok\"\n}\n",
    );
    env.write(
        "docs/ops.md",
        "---\nid: \"ops-1\"\ntitle: \"Cluster Operations Runbook\"\n---\n\n## Deployment\n\nRun `scripts/deploy_cluster.sh` and inspect `deploy_service` before rolling nodes.\n",
    );

    env.run_ok(&[
        "init",
        "--source",
        env.source.to_str().unwrap(),
        "--mode",
        "co-located",
        "--ingest",
    ]);

    let srv = env.spawn_http(&env.source);

    // 1. Native tree-sitter-bash extracts bash functions as CodeSymbols.
    let (def, _) = srv.call_helios("lsp_definition", json!({"name": "deploy_service"}));
    assert_eq!(def["count"], 1, "expected deploy_service def: {def}");
    let def_json = serde_json::to_string(&def).unwrap();
    assert!(
        def_json.contains("scripts/deploy_cluster.sh"),
        "expected deploy_cluster.sh path in lsp_definition: {def}"
    );

    // 2. Symbol card recovers bash callee edge (`deploy_service` -> `verify_quorum`).
    let (card, _) = srv.call_helios("symbol_card", json!({"qualified_name": "deploy_service"}));
    assert_eq!(card["file"], "scripts/deploy_cluster.sh", "got {card}");
    let callees = card["callees"].as_array().expect("callees array");
    assert!(
        callees.iter().any(|c| c["qualified"] == "verify_quorum"),
        "expected verify_quorum callee in symbol_card: {card}"
    );

    // 3. Runbook Artifact fan-out binds `deploy_cluster.sh` to the extracted bash script/symbol.
    let (fanout, _) = srv.call_helios(
        "ask",
        json!({"question": "Which docs reference deploy_cluster.sh?"}),
    );
    assert_eq!(fanout["route"], "artifact_fanout", "got {fanout}");
    let resolved = fanout["result"]["resolved_targets"]
        .as_array()
        .expect("resolved_targets");
    assert!(
        !resolved.is_empty(),
        "expected resolved_targets for bash artifact: {fanout}"
    );
    let refs = fanout["result"]["references"]
        .as_array()
        .expect("references");
    assert!(
        refs.iter().any(|r| r["rel_path"] == "docs/ops.md"),
        "expected docs/ops.md reference: {fanout}"
    );
}

#[test]
fn zero_copy_git_worktree_cow_branch_views_and_cross_branch_diff() {
    let env = TestEnv::new("wt");
    let wt_dir = env.td.path().join("wt-feature");

    let run_git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.internal")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.internal")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    // Initialize primary repo on `main`.
    run_git(&env.source, &["init", "-b", "main"]);
    env.write(".gitignore", ".helios-kb/\n");
    env.write("src/lib.rs", "pub fn alpha() -> i32 {\n    1\n}\n");
    env.write(
        "docs/arch.md",
        "---\nid: \"main-arch\"\n---\n\n# Main Architecture\n\nPrimary module overview.\n",
    );
    run_git(&env.source, &["add", "."]);
    run_git(&env.source, &["commit", "-m", "initial main"]);

    // Init + full ingest on primary checkout (`co-located` -> `.helios-kb`).
    env.run_ok(&[
        "init",
        "--source",
        env.source.to_str().unwrap(),
        "--mode",
        "co-located",
        "--ingest",
    ]);

    // Add linked git worktree on branch `feature/wt-alpha`.
    let wt_str = wt_dir.to_str().unwrap();
    run_git(
        &env.source,
        &["worktree", "add", "-b", "feature/wt-alpha", wt_str],
    );

    // Commit code edits AND leave a new Markdown runbook untracked in the worktree.
    TestEnv::write_under(
        &wt_dir,
        "src/lib.rs",
        "pub fn alpha_v2() -> i32 {\n    2\n}\n\npub fn beta() -> i32 {\n    3\n}\n",
    );
    run_git(&wt_dir, &["add", "src/lib.rs"]);
    run_git(&wt_dir, &["commit", "-m", "worktree symbol changes"]);

    TestEnv::write_under(
        &wt_dir,
        "docs/wt_only.md",
        "---\nid: \"wt-99\"\ntitle: \"Worktree Runbook\"\nsource_url: \"https://wiki.example.internal/wt-99\"\n---\n\n## Ziel\n\nUnique token `worktreequorumsentinel` for `beta` checks.\n",
    );

    // Zero-copy ingest directly from linked worktree WITHOUT running `init` on `wt_dir`.
    env.run_ok(&[
        "ingest",
        "--source",
        wt_str,
        "--branch",
        "auto",
        "--git-changed",
    ]);
    assert!(
        !wt_dir.join(".helios-kb").exists(),
        "worktree must share primary repo .helios-kb without duplicating index on disk"
    );

    // CLI status from the worktree sees both `main` and `feature_wt-alpha`.
    let st_out = env.run_ok(&["status", "--source", wt_str, "--branch", "auto"]);
    let st_txt = String::from_utf8_lossy(&st_out.stdout);
    assert!(
        st_txt.contains("feature_wt-alpha"),
        "expected feature_wt-alpha in status output: {st_txt}"
    );

    let srv = env.spawn_http(&env.source);

    // 1. `branch_list` surfaces both `main` and `feature_wt-alpha`.
    let (bl, _) = srv.call_helios("branch_list", json!({}));
    let branches = bl["branches"].as_array().expect("branches array");
    assert!(
        branches.iter().any(|b| b == "main") && branches.iter().any(|b| b == "feature_wt-alpha"),
        "expected main and feature_wt-alpha in branch_list: {bl}"
    );

    // 2. Branch-scoped LSP lookups isolate `main` (`alpha`) vs `feature_wt-alpha` (`beta`).
    let (def_main_alpha, _) =
        srv.call_helios("lsp_definition", json!({"name": "alpha", "branch": "main"}));
    assert_eq!(def_main_alpha["count"], 1, "got {def_main_alpha}");

    let (def_wt_beta, _) = srv.call_helios(
        "lsp_definition",
        json!({"name": "beta", "branch": "feature_wt-alpha"}),
    );
    assert_eq!(def_wt_beta["count"], 1, "got {def_wt_beta}");

    let (def_wt_alpha, _) = srv.call_helios(
        "lsp_definition",
        json!({"name": "alpha", "branch": "feature_wt-alpha"}),
    );
    assert_eq!(
        def_wt_alpha["count"], 0,
        "renamed alpha should be absent on feature_wt-alpha: {def_wt_alpha}"
    );

    // 3. Branch-scoped `ask` isolates worktree-only Markdown docs with inherited `doc_meta`.
    let (ask_main, _) = srv.call_helios(
        "ask",
        json!({"question": "worktreequorumsentinel", "branch": "main"}),
    );
    let main_hits = ask_main["result"]["doc_hits"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !main_hits.iter().any(|h| h["rel_path"] == "docs/wt_only.md"),
        "worktree doc leaked onto main: {ask_main}"
    );

    let (ask_wt, _) = srv.call_helios(
        "ask",
        json!({"question": "worktreequorumsentinel", "branch": "feature_wt-alpha"}),
    );
    assert_eq!(ask_wt["route"], "hybrid_graph", "got {ask_wt}");
    let wt_hits = ask_wt["result"]["doc_hits"].as_array().unwrap();
    assert!(
        wt_hits
            .iter()
            .any(|h| h["rel_path"] == "docs/wt_only.md" && h["doc_meta"]["id"] == "wt-99"),
        "expected wt_only.md with inherited doc_meta on feature_wt-alpha: {ask_wt}"
    );

    // 4. Cross-branch AST diff & git_summary compare `main` vs `feature_wt-alpha`.
    let (ast, _) = srv.call_helios(
        "ast_diff",
        json!({
            "path": "src/lib.rs",
            "at_a": {"branch": "main"},
            "at_b": {"branch": "feature_wt-alpha"}
        }),
    );
    assert_eq!(ast["count"], 3, "expected 3 AST changes: {ast}");

    let (summary, _) = srv.call_helios(
        "git_summary",
        json!({"branch_a": "main", "branch_b": "feature_wt-alpha"}),
    );
    let removed = summary["removed"].as_array().expect("removed array");
    let added = summary["added"].as_array().expect("added array");
    assert!(
        removed
            .iter()
            .any(|r| r["path"] == "src/lib.rs" && r["qualified"] == "alpha"),
        "expected removed alpha in git_summary: {summary}"
    );
    assert!(
        added
            .iter()
            .any(|r| r["path"] == "src/lib.rs" && r["qualified"] == "alpha_v2")
            && added
                .iter()
                .any(|r| r["path"] == "src/lib.rs" && r["qualified"] == "beta"),
        "expected added alpha_v2 & beta in git_summary: {summary}"
    );
}
