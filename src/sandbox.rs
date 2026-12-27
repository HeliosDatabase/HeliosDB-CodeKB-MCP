//! Workspace-confined sandbox executor, sequential batch runner, and
//! SSRF-safe URL fetcher for `index_content(url=...)`.
//!
//! Only what the executed script prints is returned to the model. Outputs
//! exceeding [`OUTPUT_CAP_BYTES`] (or calls supplying an `intent`) are
//! losslessly chunked and stored in [`ContextStore`], returning a compact
//! BM25-selected preview plus a `search_context` handle.

use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::ctx_chunk::{
    cap_utf8_bytes, chunk_text, select_chunks_budgeted, ChunkKind, EXEC_PREVIEW_BYTES,
    MAX_CHUNK_BYTES, OUTPUT_CAP_BYTES,
};
use crate::ctx_store::{
    now_epoch_ms, ContextStore, NewJournalEvent, SearchRequest, StoreSourceReq,
    DEFAULT_LOCK_TIMEOUT_MS,
};
use crate::discrete_tools;

/// Default sandbox timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Maximum allowed sandbox timeout in milliseconds.
pub const MAX_TIMEOUT_MS: u64 = 300_000;

/// Hard upper bound on combined stdout+stderr collected from a child process.
pub const COLLECT_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Maximum remote URL response body accepted by [`safe_fetch_url`].
pub const FETCH_MAX_BYTES: usize = 8 * 1024 * 1024;

const FETCH_MAX_REDIRECTS: usize = 5;
const SOURCE_LABEL_MAX_CHARS: usize = 80;

/// Request for [`execute_sandbox`].
#[derive(Debug, Clone)]
pub struct SandboxRequest {
    pub language: String,
    pub code: String,
    pub file: Option<String>,
    pub intent: Option<String>,
    pub timeout_ms: u64,
    pub summary: bool,
}

/// Structured reply from [`execute_sandbox`].
#[derive(Debug, Clone, Serialize)]
pub struct SandboxReply {
    pub exit_code: i32,
    pub is_error: bool,
    pub output: String,
    pub indexed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_handle: Option<String>,
    pub sandbox_bytes: usize,
    pub returned_bytes: usize,
    pub saved_bytes: usize,
    pub reduction_pct: f64,
}

/// Request for [`execute_batch`].
#[derive(Debug, Clone)]
pub struct BatchRequest {
    pub commands: Vec<String>,
    pub queries: Vec<String>,
    pub timeout_ms: u64,
}

/// Structured reply from [`execute_batch`].
#[derive(Debug, Clone, Serialize)]
pub struct BatchReply {
    pub commands_run: usize,
    pub commands_total: usize,
    pub output: String,
    pub source_handle: String,
    pub sandbox_bytes: usize,
    pub returned_bytes: usize,
    pub saved_bytes: usize,
    pub reduction_pct: f64,
}

/// Fetched HTTP(S) payload returned by [`safe_fetch_url`].
#[derive(Debug, Clone)]
pub struct FetchedUrl {
    pub final_url: String,
    pub content_type: String,
    pub body_text: String,
}

struct ProcessResult {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
    timed_out: bool,
    overflowed: bool,
}

/// Resolve a requested language name into `(executable_path, takes_dash_c, script_ext)`.
fn resolve_runtime(language: &str) -> Result<(PathBuf, bool, &'static str), String> {
    let lang = language.trim();
    if lang.is_empty() || lang.contains("..") || lang.contains('\0') {
        return Err(format!("invalid sandbox language `{language}`"));
    }

    let lower = lang.to_ascii_lowercase();
    let (candidates, takes_dash_c, ext): (&[&str], bool, &'static str) = match lower.as_str() {
        "shell" | "sh" | "bash" => (&["bash", "sh"], true, ".sh"),
        "zsh" => (&["zsh"], true, ".zsh"),
        "python" | "python3" | "py" => (&["python3", "python"], false, ".py"),
        "javascript" | "js" | "node" => (&["node", "bun"], false, ".js"),
        "typescript" | "ts" => (&["tsx", "bun", "node"], false, ".ts"),
        "ruby" | "rb" => (&["ruby"], false, ".rb"),
        "perl" | "pl" => (&["perl"], false, ".pl"),
        "awk" => (&["awk"], true, ".awk"),
        "jq" => (&["jq"], false, ".jq"),
        other => {
            if !other
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                return Err(format!("unsupported sandbox language `{language}`"));
            }
            return find_on_path(other)
                .map(|p| (p, false, ""))
                .ok_or_else(|| format!("runtime `{language}` not found on PATH"));
        }
    };

    for name in candidates {
        if let Some(path) = find_on_path(name) {
            return Ok((path, takes_dash_c, ext));
        }
    }
    Err(format!(
        "no runtime found on PATH for language `{language}` (tried: {})",
        candidates.join(", ")
    ))
}

fn find_on_path(exe: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = candidate.metadata() {
                    if meta.permissions().mode() & 0o111 != 0 {
                        return Some(candidate);
                    }
                }
            }
            #[cfg(not(unix))]
            {
                return Some(candidate);
            }
        }
    }
    None
}

/// Build a sanitized child environment that preserves execution paths while
/// stripping credentials and API tokens unless `HELIOS_SANDBOX_INHERIT_ENV=1`.
pub fn build_sandbox_env(file_override: Option<&Path>) -> HashMap<String, String> {
    let inherit_all = std::env::var("HELIOS_SANDBOX_INHERIT_ENV").as_deref() == Ok("1");
    let mut env = HashMap::new();

    for (key, val) in std::env::vars() {
        if inherit_all || !is_sensitive_env_key(&key) {
            env.insert(key, val);
        }
    }

    env.insert("NO_COLOR".to_string(), "1".to_string());
    env.insert("FORCE_COLOR".to_string(), "0".to_string());
    if let Some(path) = file_override {
        let s = path.to_string_lossy().into_owned();
        env.insert("CODEKB_FILE".to_string(), s.clone());
        env.insert("CTX_FILE".to_string(), s);
    }
    env
}

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    const SUBSTRINGS: &[&str] = &[
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "PRIVATE_KEY",
        "API_KEY",
        "CREDENTIAL",
    ];
    const PREFIXES: &[&str] = &[
        "AWS_",
        "ANTHROPIC_",
        "OPENAI_",
        "GEMINI_",
        "GH_",
        "GITHUB_",
        "GOOGLE_API_",
    ];
    SUBSTRINGS.iter().any(|s| upper.contains(s)) || PREFIXES.iter().any(|p| upper.starts_with(p))
}

fn spawn_and_collect(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    timeout_ms: u64,
) -> Result<ProcessResult, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Put child in its own process group on Unix so timeout kills descendants too.
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{}`: {e}", program.display()))?;

    let overflow = Arc::new(AtomicBool::new(false));
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_flag = Arc::clone(&overflow);
    let out_thread = thread::spawn(move || read_bounded(stdout_pipe, COLLECT_MAX_BYTES, out_flag));
    let err_flag = Arc::clone(&overflow);
    let err_thread = thread::spawn(move || read_bounded(stderr_pipe, COLLECT_MAX_BYTES, err_flag));

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(100, MAX_TIMEOUT_MS));
    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;

    loop {
        if overflow.load(Ordering::Relaxed) {
            kill_process_tree(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_process_tree(&mut child);
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                kill_process_tree(&mut child);
                return Err(format!("wait failed: {e}"));
            }
        }
    }

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    let overflowed = overflow.load(Ordering::Relaxed);

    Ok(ProcessResult {
        stdout,
        stderr,
        exit_code,
        timed_out,
        overflowed,
    })
}

fn read_bounded<R: Read>(pipe: Option<R>, max_bytes: usize, overflow: Arc<AtomicBool>) -> Vec<u8> {
    let Some(mut reader) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > max_bytes {
                    overflow.store(true, Ordering::Relaxed);
                    buf.clear();
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(_) => break,
        }
    }
    buf
}

fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    unsafe {
        let pgid = child.id() as i32;
        if pgid > 0 {
            let _ = libc::kill(-pgid, libc::SIGTERM);
            thread::sleep(Duration::from_millis(150));
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Run code inside the workspace-confined sandbox, keeping raw large outputs
/// in `store` and returning only printed/selected output.
pub fn execute_sandbox(
    workspace: &Path,
    store: &ContextStore,
    session_id: &str,
    agent: &str,
    req: &SandboxRequest,
) -> Result<SandboxReply, String> {
    if req.code.trim().is_empty() {
        return Err("run_sandbox requires non-empty `code`".to_string());
    }
    let canonical_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let worktree_str = canonical_ws.to_string_lossy().into_owned();

    let validated_file = if let Some(ref raw_file) = req.file {
        Some(discrete_tools::validate_workspace_path(
            &canonical_ws,
            Path::new(raw_file),
            false,
        )?)
    } else {
        None
    };

    let (runtime, takes_dash_c, ext) = resolve_runtime(&req.language)?;
    let env = build_sandbox_env(validated_file.as_deref());
    let _tmp_dir: Option<tempfile::TempDir>;
    let args: Vec<String>;

    if takes_dash_c {
        _tmp_dir = None;
        args = vec!["-c".to_string(), req.code.clone()];
    } else {
        let td = tempfile::tempdir().map_err(|e| format!("create sandbox tempdir: {e}"))?;
        let script_path = td.path().join(format!("code{ext}"));
        std::fs::write(&script_path, &req.code)
            .map_err(|e| format!("write sandbox script: {e}"))?;
        args = vec![script_path.to_string_lossy().into_owned()];
        _tmp_dir = Some(td);
    }

    let timeout_ms = req.timeout_ms.clamp(100, MAX_TIMEOUT_MS);
    let res = spawn_and_collect(&runtime, &args, &canonical_ws, &env, timeout_ms)?;

    if res.timed_out {
        let msg = format!("sandbox timed out after {timeout_ms} ms");
        record_cmd_event(
            store,
            session_id,
            &worktree_str,
            agent,
            "run_sandbox",
            &req.code,
            req.file.as_deref(),
            false,
            None,
            0,
            msg.len(),
        );
        return Err(msg);
    }
    if res.overflowed {
        let msg = format!("sandbox output exceeded {} bytes cap", COLLECT_MAX_BYTES);
        record_cmd_event(
            store,
            session_id,
            &worktree_str,
            agent,
            "run_sandbox",
            &req.code,
            req.file.as_deref(),
            false,
            None,
            COLLECT_MAX_BYTES,
            msg.len(),
        );
        return Err(msg);
    }

    let exit_code = res.exit_code.unwrap_or(-1);
    let stdout_str = String::from_utf8_lossy(&res.stdout);
    let stderr_str = String::from_utf8_lossy(&res.stderr);
    let is_shell = matches!(
        req.language.to_ascii_lowercase().as_str(),
        "shell" | "sh" | "bash" | "zsh"
    );
    // Shell exit 1 with empty stderr commonly means "no match" (e.g. grep/rg).
    let is_error = exit_code != 0 && !(is_shell && exit_code == 1 && stderr_str.is_empty());

    let combined = if exit_code != 0 && !stderr_str.is_empty() {
        format!("{stdout_str}{stderr_str}")
    } else {
        stdout_str.into_owned()
    };
    let sandbox_bytes = combined.len();
    let intent = req.intent.as_deref().unwrap_or("").trim();

    let echo = if req.summary {
        format!("```{}\n{}\n```\n", req.language, req.code)
    } else {
        String::new()
    };
    let head = format!("exit {exit_code} · {sandbox_bytes} B\n");
    let direct_len = head.len() + echo.len() + combined.len();
    let fits = direct_len <= OUTPUT_CAP_BYTES;

    let (output, indexed, source_handle) = if intent.is_empty() && fits {
        let body = if exit_code == 0 && !req.summary && !combined.is_empty() {
            combined.clone()
        } else {
            format!("{head}{echo}{combined}")
        };
        (body, false, None)
    } else {
        let label = make_source_label("run_sandbox", &req.code);
        let chunks = chunk_text(&combined, ChunkKind::Text, MAX_CHUNK_BYTES);
        let stored = store
            .store_source(
                StoreSourceReq {
                    session_id: session_id.to_string(),
                    worktree: worktree_str.clone(),
                    agent: agent.to_string(),
                    kind: "sandbox".to_string(),
                    label,
                    bytes_total: sandbox_bytes,
                    dedup_doc: false,
                    bet_key: None,
                },
                chunks.clone(),
                DEFAULT_LOCK_TIMEOUT_MS,
            )
            .map_err(|e| format!("store sandbox output: {e}"))?;

        let footer = if intent.is_empty() {
            format!(
                "\nmore: search_context({{queries:[\"\"], source:\"{}\"}})",
                stored.handle
            )
        } else {
            format!(
                "\nmore: search_context({{queries:[{:?}], source:\"{}\"}})",
                cap_utf8_bytes(intent, 120),
                stored.handle
            )
        };
        let target_budget = if fits {
            OUTPUT_CAP_BYTES
        } else {
            EXEC_PREVIEW_BYTES
        };
        let room = target_budget.saturating_sub(head.len() + footer.len() + 2);
        let (selected, had_skipped) =
            select_chunks_budgeted(&chunks, intent, room, Some(target_budget));
        let mut text = format!("{head}{selected}");
        if had_skipped || !fits {
            text.push_str(&footer);
        }
        (
            cap_utf8_bytes(&text, OUTPUT_CAP_BYTES),
            true,
            Some(stored.handle),
        )
    };

    let returned_bytes = output.len();
    let saved_bytes = sandbox_bytes.saturating_sub(returned_bytes);
    let reduction_pct = reduction_pct(saved_bytes, sandbox_bytes);

    record_cmd_event(
        store,
        session_id,
        &worktree_str,
        agent,
        "run_sandbox",
        &req.code,
        req.file.as_deref(),
        !is_error,
        Some(exit_code),
        sandbox_bytes,
        returned_bytes,
    );

    Ok(SandboxReply {
        exit_code,
        is_error,
        output,
        indexed,
        source_handle,
        sandbox_bytes,
        returned_bytes,
        saved_bytes,
        reduction_pct,
    })
}

/// Run multiple shell commands sequentially under one shared deadline, index
/// the combined output into `store`, and answer all `queries` with cross-query
/// deduplication.
pub fn execute_batch(
    workspace: &Path,
    store: &ContextStore,
    session_id: &str,
    agent: &str,
    req: &BatchRequest,
) -> Result<BatchReply, String> {
    if req.commands.is_empty() {
        return Err("batch_execute requires at least one command".to_string());
    }
    if req.queries.is_empty() {
        return Err("batch_execute requires at least one query".to_string());
    }

    let canonical_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let worktree_str = canonical_ws.to_string_lossy().into_owned();
    let (shell, _, _) = resolve_runtime("shell")?;
    let env = build_sandbox_env(None);

    let total_budget = req.timeout_ms.clamp(100, MAX_TIMEOUT_MS);
    let deadline = Instant::now() + Duration::from_millis(total_budget);

    let mut blocks: Vec<String> = Vec::with_capacity(req.commands.len());
    let mut exit_notes: Vec<String> = Vec::new();
    let mut sandbox_bytes = 0usize;
    let mut commands_run = 0usize;

    for (idx, cmd_str) in req.commands.iter().enumerate() {
        let now = Instant::now();
        if now >= deadline {
            exit_notes.push(format!("timeout before command {}", idx + 1));
            break;
        }
        let left_ms = deadline.duration_since(now).as_millis().max(100) as u64;
        let res = spawn_and_collect(
            &shell,
            &["-c".to_string(), cmd_str.clone()],
            &canonical_ws,
            &env,
            left_ms,
        )?;
        commands_run += 1;

        if res.timed_out {
            let err = format!("timed out after {left_ms} ms");
            exit_notes.push(format!("timeout (command {})", idx + 1));
            blocks.push(format!("$ {cmd_str}\n{err}"));
            break;
        }
        let exit_code = res.exit_code.unwrap_or(-1);
        let stdout_str = String::from_utf8_lossy(&res.stdout);
        let stderr_str = String::from_utf8_lossy(&res.stderr);
        let body = if exit_code != 0 && !stderr_str.is_empty() {
            format!("{stdout_str}{stderr_str}")
        } else {
            stdout_str.into_owned()
        };
        if exit_code != 0 {
            exit_notes.push(format!("exit {exit_code} (command {})", idx + 1));
        }
        sandbox_bytes = sandbox_bytes.saturating_add(body.len());
        blocks.push(format!("$ {cmd_str}\n{body}"));
    }

    let combined = blocks.join("\n\n");
    let label = format!("batch_execute:{}", now_epoch_ms());
    let chunks = chunk_text(&combined, ChunkKind::Text, MAX_CHUNK_BYTES);
    let stored = store
        .store_source(
            StoreSourceReq {
                session_id: session_id.to_string(),
                worktree: worktree_str.clone(),
                agent: agent.to_string(),
                kind: "sandbox".to_string(),
                label,
                bytes_total: sandbox_bytes,
                dedup_doc: false,
                bet_key: None,
            },
            chunks,
            DEFAULT_LOCK_TIMEOUT_MS,
        )
        .map_err(|e| format!("store batch output: {e}"))?;

    let search_resp = store
        .search(SearchRequest {
            session_id,
            worktree: &worktree_str,
            queries: &req.queries,
            scope: "session",
            source: Some(&stored.handle),
            offset: 0,
            sort: "relevance",
            after: None,
        })
        .map_err(|e| format!("search batch output: {e}"))?;

    let mut parts: Vec<String> = Vec::new();
    if !exit_notes.is_empty() {
        parts.push(exit_notes.join("\n"));
    }
    if commands_run < req.commands.len() {
        parts.push(format!(
            "Not run: commands {} to {}.",
            commands_run + 1,
            req.commands.len()
        ));
    }
    parts.push(search_resp.text);
    parts.push(format!(
        "more: search_context({{queries:[...], source:\"{}\"}})",
        stored.handle
    ));
    let output = cap_utf8_bytes(&parts.join("\n"), OUTPUT_CAP_BYTES);
    let returned_bytes = output.len();
    let saved_bytes = sandbox_bytes.saturating_sub(returned_bytes);

    let joined_cmds = req.commands.join("\n");
    record_cmd_event(
        store,
        session_id,
        &worktree_str,
        agent,
        "batch_execute",
        &joined_cmds,
        None,
        exit_notes.is_empty(),
        if exit_notes.is_empty() {
            Some(0)
        } else {
            Some(1)
        },
        sandbox_bytes,
        returned_bytes,
    );

    Ok(BatchReply {
        commands_run,
        commands_total: req.commands.len(),
        output,
        source_handle: stored.handle,
        sandbox_bytes,
        returned_bytes,
        saved_bytes,
        reduction_pct: reduction_pct(saved_bytes, sandbox_bytes),
    })
}

/// Fetch an HTTP(S) URL with strict SSRF protection (blocks loopback, private,
/// link-local, unspecified, and multicast IPs across up to 5 redirect hops).
/// HTTPS is fetched through `curl --resolve` pinned to the validated IP.
pub fn safe_fetch_url(raw_url: &str, allow_private_for_tests: bool) -> Result<FetchedUrl, String> {
    let mut current_url = raw_url.trim().to_string();

    for _hop in 0..=FETCH_MAX_REDIRECTS {
        let (scheme, host, port) = parse_http_url(&current_url)?;
        let validated_ip = validate_host_ssrf(&host, port, allow_private_for_tests)?;

        let (status, content_type, location, body) = if scheme == "http" {
            fetch_http_no_redirect(&current_url)?
        } else {
            fetch_https_curl_pinned(&current_url, &host, port, validated_ip)?
        };

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = location else {
                return Err(format!("redirect HTTP {status} missing Location header"));
            };
            current_url = resolve_redirect_url(&current_url, &loc)?;
            continue;
        }

        if !(200..300).contains(&status) {
            return Err(format!("fetch failed with HTTP {status} for {current_url}"));
        }

        let body_text = String::from_utf8_lossy(&body).into_owned();
        return Ok(FetchedUrl {
            final_url: current_url,
            content_type,
            body_text,
        });
    }

    Err(format!(
        "exceeded maximum redirect hops ({FETCH_MAX_REDIRECTS})"
    ))
}

fn parse_http_url(url: &str) -> Result<(String, String, u16), String> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err("url must start with http:// or https://".to_string());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("url is missing host".to_string());
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let default_port = if scheme == "https" { 443 } else { 80 };

    let (host, port) = if let Some(bracketed) = host_port.strip_prefix('[') {
        let Some((h, tail)) = bracketed.split_once(']') else {
            return Err("invalid IPv6 host in url".to_string());
        };
        let p = if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| "invalid port in url".to_string())?
        } else {
            default_port
        };
        (h.to_string(), p)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| "invalid port in url".to_string())?;
        (h.to_string(), p)
    } else {
        (host_port.to_string(), default_port)
    };

    if host.is_empty() {
        return Err("url host is empty".to_string());
    }
    Ok((scheme.to_string(), host, port))
}

fn validate_host_ssrf(host: &str, port: u16, allow_private: bool) -> Result<IpAddr, String> {
    if !allow_private && host.eq_ignore_ascii_case("localhost") {
        return Err(format!("SSRF blocked: localhost target `{host}` is denied"));
    }

    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve host `{host}`: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("host `{host}` resolved to no addresses"));
    }

    for sock in &addrs {
        let ip = sock.ip();
        if !allow_private && is_blocked_ip(ip) {
            return Err(format!(
                "SSRF blocked: host `{host}` resolved to disallowed address {ip}"
            ));
        }
    }

    Ok(addrs[0].ip())
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                // Carrier-grade NAT 100.64.0.0/10
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                // Link-local fe80::/10
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| is_blocked_ip(IpAddr::V4(v4)))
        }
    }
}

fn fetch_http_no_redirect(url: &str) -> Result<(u16, String, Option<String>, Vec<u8>), String> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(30))
        .build();
    let resp = match agent.get(url).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(_code, r)) => r,
        Err(e) => return Err(format!("HTTP fetch error: {e}")),
    };
    let status = resp.status();
    let content_type = resp.header("content-type").unwrap_or("").to_string();
    let location = resp.header("location").map(str::to_string);
    let mut reader = resp.into_reader().take((FETCH_MAX_BYTES + 1) as u64);
    let mut body = Vec::new();
    reader
        .read_to_end(&mut body)
        .map_err(|e| format!("read HTTP body: {e}"))?;
    if body.len() > FETCH_MAX_BYTES {
        return Err(format!("response exceeded {FETCH_MAX_BYTES} bytes limit"));
    }
    Ok((status, content_type, location, body))
}

fn fetch_https_curl_pinned(
    url: &str,
    host: &str,
    port: u16,
    ip: IpAddr,
) -> Result<(u16, String, Option<String>, Vec<u8>), String> {
    let Some(curl) = find_on_path("curl") else {
        return Err("HTTPS fetching requires `curl` on PATH".to_string());
    };
    let td = tempfile::tempdir().map_err(|e| format!("create fetch tempdir: {e}"))?;
    let hdr_path = td.path().join("headers.txt");
    let resolve_ip = match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    let resolve_arg = format!("{host}:{port}:{resolve_ip}");

    let out = Command::new(curl)
        .args([
            "-sS",
            "--max-redirs",
            "0",
            "--max-time",
            "30",
            "--max-filesize",
            &FETCH_MAX_BYTES.to_string(),
            "--resolve",
            &resolve_arg,
            "-D",
            &hdr_path.to_string_lossy(),
            url,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("invoke curl: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("HTTPS fetch failed: {}", stderr.trim()));
    }

    let hdr_raw = std::fs::read_to_string(&hdr_path).unwrap_or_default();
    let mut status = 200u16;
    let mut content_type = String::new();
    let mut location: Option<String> = None;

    for line in hdr_raw.lines() {
        if line.starts_with("HTTP/") {
            if let Some(code) = line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
            {
                status = code;
            }
        } else if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim();
            if kl == "content-type" {
                content_type = vt.to_string();
            } else if kl == "location" {
                location = Some(vt.to_string());
            }
        }
    }

    if out.stdout.len() > FETCH_MAX_BYTES {
        return Err(format!("response exceeded {FETCH_MAX_BYTES} bytes limit"));
    }
    Ok((status, content_type, location, out.stdout))
}

fn resolve_redirect_url(base: &str, location: &str) -> Result<String, String> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_string());
    }
    let (scheme, host, port) = parse_http_url(base)?;
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port_part = if port == default_port {
        String::new()
    } else {
        format!(":{port}")
    };
    let host_part = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    if location.starts_with('/') {
        Ok(format!("{scheme}://{host_part}{port_part}{location}"))
    } else {
        let base_prefix = base.rsplit_once('/').map(|(p, _)| p).unwrap_or(base);
        Ok(format!("{base_prefix}/{location}"))
    }
}

fn make_source_label(prefix: &str, code: &str) -> String {
    let first = code.lines().next().unwrap_or("").trim();
    let full = format!("{prefix}:{first}");
    cap_utf8_bytes(&full, SOURCE_LABEL_MAX_CHARS)
}

fn reduction_pct(saved: usize, produced: usize) -> f64 {
    if produced == 0 {
        0.0
    } else {
        ((saved as f64 / produced as f64) * 1000.0).round() / 10.0
    }
}

#[allow(clippy::too_many_arguments)]
fn record_cmd_event(
    store: &ContextStore,
    session_id: &str,
    worktree: &str,
    agent: &str,
    tool: &str,
    body: &str,
    path: Option<&str>,
    ok: bool,
    exit_code: Option<i32>,
    sandbox_bytes: usize,
    returned_bytes: usize,
) {
    let _ = store.append_event(
        NewJournalEvent {
            session_id: session_id.to_string(),
            worktree: worktree.to_string(),
            agent: agent.to_string(),
            subagent: None,
            kind: if ok { "cmd" } else { "toolerr" }.to_string(),
            tool: Some(tool.to_string()),
            key: Some(format!("{tool}:{}", cap_utf8_bytes(body, 120))),
            path: path.map(str::to_string),
            ok,
            exit_code,
            bytes: body.len(),
            body: cap_utf8_bytes(body, 1024),
            turn: 0,
            sandbox_bytes,
            returned_bytes,
        },
        DEFAULT_LOCK_TIMEOUT_MS,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_env_vars_are_stripped() {
        assert!(is_sensitive_env_key("OPENAI_API_KEY"));
        assert!(is_sensitive_env_key("AWS_SECRET_ACCESS_KEY"));
        assert!(is_sensitive_env_key("GITHUB_TOKEN"));
        assert!(is_sensitive_env_key("DB_PASSWORD"));
        assert!(!is_sensitive_env_key("PATH"));
        assert!(!is_sensitive_env_key("HOME"));
        assert!(!is_sensitive_env_key("CARGO_HOME"));
    }

    #[test]
    fn ssrf_blocks_loopback_and_private_ips() {
        assert!(is_blocked_ip("127.0.0.1".parse().unwrap()));
        assert!(is_blocked_ip("10.0.0.5".parse().unwrap()));
        assert!(is_blocked_ip("192.168.1.1".parse().unwrap()));
        assert!(is_blocked_ip("169.254.169.254".parse().unwrap()));
        assert!(is_blocked_ip("100.64.0.1".parse().unwrap()));
        assert!(is_blocked_ip("::1".parse().unwrap()));
        assert!(is_blocked_ip("fe80::1".parse().unwrap()));
        assert!(!is_blocked_ip("93.184.216.34".parse().unwrap()));
    }

    #[test]
    fn safe_fetch_url_blocks_loopback() {
        let err = safe_fetch_url("http://127.0.0.1:1/test", false).unwrap_err();
        assert!(err.contains("SSRF blocked"), "got: {err}");
    }
}
