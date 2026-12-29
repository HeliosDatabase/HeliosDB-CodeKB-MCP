//! Multi-agent setup, safe rollback backups, removal, and doctor inspection
//! for Claude Code, Codex CLI, Gemini CLI, Cursor, and VS Code.
//!
//! All edits are surgical and preserve pre-existing user MCP servers, hooks,
//! and configuration keys. Backups are written before modifying files under
//! `${XDG_DATA_HOME:-~/.local/share}/heliosdb-codekb-mcp/backups/<run-id>/`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as JsonValue};

use crate::ctx_store::now_epoch_ms;

const MCP_KEY: &str = "heliosdb-codekb";
const CODEX_MCP_KEY: &str = "heliosdb_codekb";
const HOOK_MARKER: &str = "hook --agent ";

/// Supported coding-agent targets for `setup` and `doctor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupAgent {
    ClaudeCode,
    Codex,
    Gemini,
    Cursor,
    VsCode,
}

impl SetupAgent {
    pub const ALL: &'static [SetupAgent] = &[
        SetupAgent::ClaudeCode,
        SetupAgent::Codex,
        SetupAgent::Gemini,
        SetupAgent::Cursor,
        SetupAgent::VsCode,
    ];

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude-code" | "claude" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "cursor" => Ok(Self::Cursor),
            "vscode" | "vs-code" => Ok(Self::VsCode),
            other => Err(format!(
                "unsupported agent `{other}` (expected claude-code|codex|gemini|cursor|vscode|all)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Cursor => "cursor",
            Self::VsCode => "vscode",
        }
    }

    const fn hook_agent_id(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some("claude-code"),
            Self::Codex => Some("codex"),
            Self::Gemini => Some("gemini"),
            Self::Cursor | Self::VsCode => None,
        }
    }
}

/// Options controlling [`run_setup`].
#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub agents: Option<String>,
    pub source: PathBuf,
    pub http_url: Option<String>,
    pub no_hooks: bool,
    pub dry_run: bool,
    pub remove: bool,
}

/// Per-agent setup outcome.
#[derive(Debug, Clone, Serialize)]
pub struct AgentSetupOutcome {
    pub agent: String,
    pub mcp_status: String,
    pub hooks_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_latency_ms: Option<u64>,
    pub status: String,
    pub files_touched: Vec<String>,
    pub notes: Vec<String>,
}

/// Aggregate result of [`run_setup`].
#[derive(Debug, Clone, Serialize)]
pub struct SetupReport {
    pub mode: String,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_dir: Option<String>,
    pub agents: Vec<AgentSetupOutcome>,
}

/// Live agent inspection record reported by `doctor`.
#[derive(Debug, Clone, Serialize)]
pub struct AgentDoctorStatus {
    pub agent: String,
    pub installed: bool,
    pub mcp_registered: bool,
    pub hooks_registered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupManifest {
    run_id: String,
    created_ms: u64,
    files: Vec<BackupFileEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupFileEntry {
    original_path: String,
    existed: bool,
    backup_name: Option<String>,
}

/// Execute `setup` (install, update, dry-run, or remove) across selected agents.
pub fn run_setup(opts: &SetupOptions) -> Result<SetupReport> {
    let home = resolve_home_dir().context("could not determine user HOME directory")?;
    let exe = std::env::current_exe().context("resolve current binary path")?;
    let source = fs::canonicalize(&opts.source).unwrap_or_else(|_| opts.source.clone());
    let targets = resolve_target_agents(opts.agents.as_deref(), &home);

    let backup_dir = if !opts.dry_run {
        let run_id = format!("{}", now_epoch_ms());
        let dir = resolve_backup_root()?.join(&run_id);
        fs::create_dir_all(&dir)?;
        Some(dir)
    } else {
        None
    };

    let mut manifest = BackupManifest {
        run_id: backup_dir
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("dry-run")
            .to_string(),
        created_ms: now_epoch_ms(),
        files: Vec::new(),
    };

    let mut outcomes = Vec::new();
    for agent in targets {
        let outcome = if opts.remove {
            remove_agent(
                agent,
                &home,
                &source,
                opts.dry_run,
                backup_dir.as_deref(),
                &mut manifest,
            )
        } else {
            configure_agent(
                agent,
                &home,
                &source,
                &exe,
                opts.http_url.as_deref(),
                !opts.no_hooks,
                opts.dry_run,
                backup_dir.as_deref(),
                &mut manifest,
            )
        };
        outcomes.push(outcome);
    }

    if let Some(ref bdir) = backup_dir {
        let raw = serde_json::to_string_pretty(&manifest).context("serialize backup manifest")?;
        fs::write(bdir.join("manifest.json"), raw)?;
    }

    Ok(SetupReport {
        mode: if opts.remove { "remove" } else { "install" }.to_string(),
        dry_run: opts.dry_run,
        backup_dir: backup_dir.map(|p| p.display().to_string()),
        agents: outcomes,
    })
}

/// Print a concise ASCII summary table for a [`SetupReport`].
pub fn print_setup_report(report: &SetupReport) {
    let mode_note = if report.dry_run {
        format!("{} (dry-run)", report.mode)
    } else {
        report.mode.clone()
    };
    println!("heliosdb-codekb-mcp setup [{mode_note}]");
    println!(
        "{:<13} {:<10} {:<10} {:<10} Status",
        "Agent", "MCP", "Hooks", "Latency"
    );
    println!("{}", "-".repeat(56));
    for a in &report.agents {
        let lat = a
            .hook_latency_ms
            .map(|ms| format!("{ms}ms"))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:<13} {:<10} {:<10} {:<10} {}",
            a.agent, a.mcp_status, a.hooks_status, lat, a.status
        );
        for note in &a.notes {
            println!("  note: {note}");
        }
    }
    if let Some(ref bdir) = report.backup_dir {
        println!("backup: {bdir}");
    }
}

/// Inspect installed coding agents and report MCP/hook status for `doctor`.
pub fn inspect_agents_for_doctor(source: Option<&Path>) -> Vec<AgentDoctorStatus> {
    let Some(home) = resolve_home_dir() else {
        return Vec::new();
    };
    let mut out = Vec::new();

    for agent in SetupAgent::ALL {
        let (installed, mcp_ok, hooks_ok, warning) = match agent {
            SetupAgent::ClaudeCode => {
                let installed = home.join(".claude").exists();
                let project_mcp = source.map(|s| s.join(".mcp.json"));
                let mcp_ok = project_mcp
                    .as_deref()
                    .is_some_and(|p| json_has_mcp_entry(p, "mcpServers", MCP_KEY))
                    || json_has_mcp_entry(&home.join(".claude.json"), "mcpServers", MCP_KEY);
                let hooks_ok =
                    json_has_hook_marker(&home.join(".claude/settings.json"), "claude-code");
                (installed, mcp_ok, hooks_ok, None)
            }
            SetupAgent::Codex => {
                let installed = home.join(".codex").exists();
                let mcp_ok = toml_has_codex_mcp(&home.join(".codex/config.toml"));
                let hooks_ok = json_has_hook_marker(&home.join(".codex/hooks.json"), "codex");
                (installed, mcp_ok, hooks_ok, None)
            }
            SetupAgent::Gemini => {
                let settings = home.join(".gemini/settings.json");
                let installed = home.join(".gemini").exists();
                let mcp_ok = json_has_mcp_entry(&settings, "mcpServers", MCP_KEY);
                let hooks_ok = json_has_hook_marker(&settings, "gemini");
                let warn = if hooks_ok && !gemini_enable_hooks_true(&settings) {
                    Some(
                        "~/.gemini/settings.json: set `tools.enableHooks = true` so Gemini runs hooks"
                            .to_string(),
                    )
                } else {
                    None
                };
                (installed, mcp_ok, hooks_ok, warn)
            }
            SetupAgent::Cursor => {
                let installed = home.join(".cursor").exists()
                    || source.is_some_and(|s| s.join(".cursor").exists());
                let mcp_ok = source
                    .map(|s| s.join(".cursor/mcp.json"))
                    .is_some_and(|p| json_has_mcp_entry(&p, "mcpServers", MCP_KEY));
                (installed, mcp_ok, false, None)
            }
            SetupAgent::VsCode => {
                let installed = source.is_some_and(|s| s.join(".vscode").exists())
                    || home.join(".config/Code").exists();
                let mcp_ok = source
                    .map(|s| s.join(".vscode/mcp.json"))
                    .is_some_and(|p| json_has_mcp_entry(&p, "servers", MCP_KEY));
                (installed, mcp_ok, false, None)
            }
        };

        out.push(AgentDoctorStatus {
            agent: agent.as_str().to_string(),
            installed,
            mcp_registered: mcp_ok,
            hooks_registered: hooks_ok,
            warning,
        });
    }

    out
}

// ---------------------------------------------------------------------------
// Per-agent configure & remove
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn configure_agent(
    agent: SetupAgent,
    home: &Path,
    source: &Path,
    exe: &Path,
    http_url: Option<&str>,
    install_hooks: bool,
    dry_run: bool,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> AgentSetupOutcome {
    let mut files_touched = Vec::new();
    let mut notes = Vec::new();
    let mut mcp_status = "ok".to_string();
    let mut hooks_status = if install_hooks && agent.hook_agent_id().is_some() {
        "ok".to_string()
    } else {
        "n/a".to_string()
    };

    let mcp_json_entry = if let Some(url) = http_url {
        json!({ "url": url })
    } else {
        json!({
            "command": exe.to_string_lossy(),
            "args": ["serve", "--source", source.to_string_lossy()]
        })
    };

    let res: Result<()> = (|| match agent {
        SetupAgent::ClaudeCode => {
            let mcp_path = source.join(".mcp.json");
            let r = merge_json_mcp_entry(
                &mcp_path,
                "mcpServers",
                MCP_KEY,
                mcp_json_entry,
                dry_run,
                backup_dir,
                manifest,
            );
            if r.is_ok() {
                files_touched.push(mcp_path.display().to_string());
            }
            if r.is_ok() && install_hooks {
                let settings_path = home.join(".claude/settings.json");
                let hook_cmd = format!(
                    "{} hook --agent claude-code",
                    shell_quote(&exe.to_string_lossy())
                );
                merge_json_hooks(
                    &settings_path,
                    "claude-code",
                    &hook_cmd,
                    &[
                        ("SessionStart", ""),
                        ("UserPromptSubmit", ""),
                        ("PreToolUse", "Read|Bash|WebFetch"),
                        ("PostToolUse", ""),
                        ("PostToolUseFailure", ""),
                    ],
                    dry_run,
                    backup_dir,
                    manifest,
                )?;
                files_touched.push(settings_path.display().to_string());
            }
            r
        }
        SetupAgent::Codex => {
            let config_path = home.join(".codex/config.toml");
            upsert_codex_toml_mcp(
                &config_path,
                exe,
                source,
                http_url,
                dry_run,
                backup_dir,
                manifest,
            )?;
            files_touched.push(config_path.display().to_string());
            if install_hooks {
                let hooks_path = home.join(".codex/hooks.json");
                let hook_cmd =
                    format!("{} hook --agent codex", shell_quote(&exe.to_string_lossy()));
                merge_json_hooks(
                    &hooks_path,
                    "codex",
                    &hook_cmd,
                    &[
                        ("SessionStart", ""),
                        ("UserPromptSubmit", ""),
                        ("PreToolUse", "Bash|Read|WebFetch"),
                        ("PostToolUse", ""),
                        ("Stop", ""),
                    ],
                    dry_run,
                    backup_dir,
                    manifest,
                )?;
                files_touched.push(hooks_path.display().to_string());
            }
            Ok(())
        }
        SetupAgent::Gemini => {
            let settings_path = home.join(".gemini/settings.json");
            merge_json_mcp_entry(
                &settings_path,
                "mcpServers",
                MCP_KEY,
                mcp_json_entry,
                dry_run,
                backup_dir,
                manifest,
            )?;
            files_touched.push(settings_path.display().to_string());
            if install_hooks {
                let hook_cmd = format!(
                    "{} hook --agent gemini",
                    shell_quote(&exe.to_string_lossy())
                );
                merge_json_hooks(
                    &settings_path,
                    "gemini",
                    &hook_cmd,
                    &[
                        ("BeforeAgent", ""),
                        ("BeforeTool", ""),
                        ("AfterTool", ""),
                        ("PreCompress", ""),
                    ],
                    dry_run,
                    backup_dir,
                    manifest,
                )?;
                if !dry_run && !gemini_enable_hooks_true(&settings_path) {
                    notes.push(
                        "set `tools.enableHooks: true` in ~/.gemini/settings.json so Gemini runs hooks"
                            .to_string(),
                    );
                }
            }
            Ok(())
        }
        SetupAgent::Cursor => {
            let mcp_path = source.join(".cursor/mcp.json");
            merge_json_mcp_entry(
                &mcp_path,
                "mcpServers",
                MCP_KEY,
                mcp_json_entry,
                dry_run,
                backup_dir,
                manifest,
            )?;
            files_touched.push(mcp_path.display().to_string());
            Ok(())
        }
        SetupAgent::VsCode => {
            let mcp_path = source.join(".vscode/mcp.json");
            merge_json_mcp_entry(
                &mcp_path,
                "servers",
                MCP_KEY,
                mcp_json_entry,
                dry_run,
                backup_dir,
                manifest,
            )?;
            files_touched.push(mcp_path.display().to_string());
            Ok(())
        }
    })();

    let mut status = "PASS".to_string();
    let mut hook_latency_ms = None;

    if let Err(e) = res {
        mcp_status = "fail".to_string();
        if hooks_status == "ok" {
            hooks_status = "fail".to_string();
        }
        status = "FAIL".to_string();
        notes.push(e.to_string());
    } else if !dry_run && install_hooks {
        if let Some(hid) = agent.hook_agent_id() {
            match smoke_test_hook(exe, hid, source) {
                Ok(ms) => hook_latency_ms = Some(ms),
                Err(e) => {
                    hooks_status = "warn".to_string();
                    notes.push(format!("hook smoke check warning: {e}"));
                }
            }
        }
    }

    AgentSetupOutcome {
        agent: agent.as_str().to_string(),
        mcp_status,
        hooks_status,
        hook_latency_ms,
        status,
        files_touched,
        notes,
    }
}

fn remove_agent(
    agent: SetupAgent,
    home: &Path,
    source: &Path,
    dry_run: bool,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> AgentSetupOutcome {
    let mut files_touched = Vec::new();
    let mut notes = Vec::new();

    let res: Result<()> = (|| match agent {
        SetupAgent::ClaudeCode => {
            let mcp_path = source.join(".mcp.json");
            if remove_json_mcp_entry(
                &mcp_path,
                "mcpServers",
                MCP_KEY,
                dry_run,
                backup_dir,
                manifest,
            )? {
                files_touched.push(mcp_path.display().to_string());
            }
            let settings_path = home.join(".claude/settings.json");
            if remove_json_hooks(&settings_path, "claude-code", dry_run, backup_dir, manifest)? {
                files_touched.push(settings_path.display().to_string());
            }
            Ok(())
        }
        SetupAgent::Codex => {
            let config_path = home.join(".codex/config.toml");
            if remove_codex_toml_mcp(&config_path, dry_run, backup_dir, manifest)? {
                files_touched.push(config_path.display().to_string());
            }
            let hooks_path = home.join(".codex/hooks.json");
            if remove_json_hooks(&hooks_path, "codex", dry_run, backup_dir, manifest)? {
                files_touched.push(hooks_path.display().to_string());
            }
            Ok(())
        }
        SetupAgent::Gemini => {
            let settings_path = home.join(".gemini/settings.json");
            let m = remove_json_mcp_entry(
                &settings_path,
                "mcpServers",
                MCP_KEY,
                dry_run,
                backup_dir,
                manifest,
            )?;
            let h = remove_json_hooks(&settings_path, "gemini", dry_run, backup_dir, manifest)?;
            if m || h {
                files_touched.push(settings_path.display().to_string());
            }
            Ok(())
        }
        SetupAgent::Cursor => {
            let mcp_path = source.join(".cursor/mcp.json");
            if remove_json_mcp_entry(
                &mcp_path,
                "mcpServers",
                MCP_KEY,
                dry_run,
                backup_dir,
                manifest,
            )? {
                files_touched.push(mcp_path.display().to_string());
            }
            Ok(())
        }
        SetupAgent::VsCode => {
            let mcp_path = source.join(".vscode/mcp.json");
            if remove_json_mcp_entry(&mcp_path, "servers", MCP_KEY, dry_run, backup_dir, manifest)?
            {
                files_touched.push(mcp_path.display().to_string());
            }
            Ok(())
        }
    })();

    let status = if let Err(e) = res {
        notes.push(e.to_string());
        "FAIL".to_string()
    } else if files_touched.is_empty() {
        "SKIPPED".to_string()
    } else {
        "REMOVED".to_string()
    };

    AgentSetupOutcome {
        agent: agent.as_str().to_string(),
        mcp_status: if files_touched.is_empty() {
            "none"
        } else {
            "removed"
        }
        .to_string(),
        hooks_status: if agent.hook_agent_id().is_some() {
            if files_touched.is_empty() {
                "none"
            } else {
                "removed"
            }
        } else {
            "n/a"
        }
        .to_string(),
        hook_latency_ms: None,
        status,
        files_touched,
        notes,
    }
}

// ---------------------------------------------------------------------------
// File editors (surgical, backup-first)
// ---------------------------------------------------------------------------

fn merge_json_mcp_entry(
    path: &Path,
    container_key: &str,
    server_key: &str,
    entry: JsonValue,
    dry_run: bool,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> Result<()> {
    let mut doc = read_json_object(path)?;
    let servers = doc
        .entry(container_key.to_string())
        .or_insert_with(|| json!({}));
    let Some(map) = servers.as_object_mut() else {
        anyhow::bail!(
            "`{}` in {} is not a JSON object",
            container_key,
            path.display()
        );
    };
    map.insert(server_key.to_string(), entry);
    if !dry_run {
        backup_and_write(
            path,
            &serde_json::to_string_pretty(&JsonValue::Object(doc))?,
            backup_dir,
            manifest,
        )?;
    }
    Ok(())
}

fn remove_json_mcp_entry(
    path: &Path,
    container_key: &str,
    server_key: &str,
    dry_run: bool,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = read_json_object(path)?;
    let removed = doc
        .get_mut(container_key)
        .and_then(|v| v.as_object_mut())
        .and_then(|m| m.remove(server_key))
        .is_some();
    if removed && !dry_run {
        backup_and_write(
            path,
            &serde_json::to_string_pretty(&JsonValue::Object(doc))?,
            backup_dir,
            manifest,
        )?;
    }
    Ok(removed)
}

#[allow(clippy::too_many_arguments)]
fn merge_json_hooks(
    path: &Path,
    agent_id: &str,
    command: &str,
    events: &[(&str, &str)],
    dry_run: bool,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> Result<()> {
    let mut doc = read_json_object(path)?;
    let hooks_val = doc.entry("hooks".to_string()).or_insert_with(|| json!({}));
    let Some(hooks_obj) = hooks_val.as_object_mut() else {
        anyhow::bail!("`hooks` in {} is not a JSON object", path.display());
    };

    let marker = format!("{HOOK_MARKER}{agent_id}");
    for &(event, matcher) in events {
        let arr = hooks_obj
            .entry(event.to_string())
            .or_insert_with(|| json!([]));
        let Some(groups) = arr.as_array_mut() else {
            continue;
        };
        // Remove previous entries belonging to this hook agent.
        groups.retain(|g| !group_contains_marker(g, &marker));

        let mut group = json!({
            "hooks": [{
                "type": "command",
                "command": command,
                "timeout": 5
            }]
        });
        if !matcher.is_empty() {
            if let Some(obj) = group.as_object_mut() {
                obj.insert("matcher".to_string(), json!(matcher));
            }
        }
        groups.push(group);
    }

    if !dry_run {
        backup_and_write(
            path,
            &serde_json::to_string_pretty(&JsonValue::Object(doc))?,
            backup_dir,
            manifest,
        )?;
    }
    Ok(())
}

fn remove_json_hooks(
    path: &Path,
    agent_id: &str,
    dry_run: bool,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = read_json_object(path)?;
    let marker = format!("{HOOK_MARKER}{agent_id}");
    let mut changed = false;

    if let Some(hooks_obj) = doc.get_mut("hooks").and_then(|v| v.as_object_mut()) {
        let keys: Vec<String> = hooks_obj.keys().cloned().collect();
        for key in keys {
            if let Some(groups) = hooks_obj.get_mut(&key).and_then(|v| v.as_array_mut()) {
                let before = groups.len();
                groups.retain(|g| !group_contains_marker(g, &marker));
                if groups.len() != before {
                    changed = true;
                }
            }
            if hooks_obj
                .get(&key)
                .and_then(|v| v.as_array())
                .is_some_and(|a| a.is_empty())
            {
                hooks_obj.remove(&key);
            }
        }
    }

    if changed && !dry_run {
        backup_and_write(
            path,
            &serde_json::to_string_pretty(&JsonValue::Object(doc))?,
            backup_dir,
            manifest,
        )?;
    }
    Ok(changed)
}

fn upsert_codex_toml_mcp(
    path: &Path,
    exe: &Path,
    source: &Path,
    http_url: Option<&str>,
    dry_run: bool,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> Result<()> {
    let mut root: toml::Table = if path.exists() {
        let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?
    } else {
        toml::Table::new()
    };

    let servers = root
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let Some(servers_tbl) = servers.as_table_mut() else {
        anyhow::bail!("`mcp_servers` in {} is not a TOML table", path.display());
    };

    let mut entry = toml::Table::new();
    if let Some(url) = http_url {
        entry.insert("url".to_string(), toml::Value::String(url.to_string()));
    } else {
        entry.insert(
            "command".to_string(),
            toml::Value::String(exe.to_string_lossy().into_owned()),
        );
        entry.insert(
            "args".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("serve".to_string()),
                toml::Value::String("--source".to_string()),
                toml::Value::String(source.to_string_lossy().into_owned()),
            ]),
        );
    }
    servers_tbl.insert(CODEX_MCP_KEY.to_string(), toml::Value::Table(entry));

    if !dry_run {
        let serialized = toml::to_string_pretty(&root).context("serialize codex config.toml")?;
        backup_and_write(path, &serialized, backup_dir, manifest)?;
    }
    Ok(())
}

fn remove_codex_toml_mcp(
    path: &Path,
    dry_run: bool,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut root: toml::Table =
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?;
    let removed = root
        .get_mut("mcp_servers")
        .and_then(|v| v.as_table_mut())
        .and_then(|t| t.remove(CODEX_MCP_KEY))
        .is_some();
    if removed && !dry_run {
        let serialized = toml::to_string_pretty(&root).context("serialize codex config.toml")?;
        backup_and_write(path, &serialized, backup_dir, manifest)?;
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// Verification & helpers
// ---------------------------------------------------------------------------

fn smoke_test_hook(exe: &Path, agent_id: &str, source: &Path) -> Result<u64, String> {
    let payload = json!({
        "hook_event_name": if agent_id == "gemini" { "BeforeTool" } else { "PreToolUse" },
        "session_id": "setup-smoke-check",
        "cwd": source.to_string_lossy(),
        "tool_name": if agent_id == "gemini" { "read_file" } else { "Read" },
        "tool_input": { "file_path": "README.md", "offset": 1, "limit": 10 }
    })
    .to_string();

    let start = Instant::now();
    let mut child = Command::new(exe)
        .args(["hook", "--agent", agent_id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn hook smoke check: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait hook smoke check: {e}"))?;
    let elapsed_ms = start.elapsed().as_millis() as u64;

    if !out.status.success() {
        return Err(format!("hook exited with {}", out.status));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.trim().is_empty() && serde_json::from_str::<JsonValue>(stdout.trim()).is_err() {
        return Err("hook emitted invalid JSON".to_string());
    }
    Ok(elapsed_ms)
}

fn read_json_object(path: &Path) -> Result<Map<String, JsonValue>> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let val: JsonValue =
        serde_json::from_str(&raw).with_context(|| format!("parse JSON {}", path.display()))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("{} root must be a JSON object", path.display()))
}

fn backup_and_write(
    path: &Path,
    content: &str,
    backup_dir: Option<&Path>,
    manifest: &mut BackupManifest,
) -> Result<()> {
    if let Some(bdir) = backup_dir {
        let existed = path.exists();
        let backup_name = if existed {
            let idx = manifest.files.len();
            let name = format!("backup-{idx}");
            let _ = fs::copy(path, bdir.join(&name));
            Some(name)
        } else {
            None
        };
        manifest.files.push(BackupFileEntry {
            original_path: path.display().to_string(),
            existed,
            backup_name,
        });
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp-{}-{nanos}", std::process::id()));
    let mut text = content.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    fs::write(&tmp, text).with_context(|| format!("write temp {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| {
        let _ = fs::remove_file(&tmp);
        format!("rename {} -> {}", tmp.display(), path.display())
    })
}

fn group_contains_marker(group: &JsonValue, marker: &str) -> bool {
    if let Some(cmd) = group.get("command").and_then(|v| v.as_str()) {
        if cmd.contains(marker) {
            return true;
        }
    }
    if let Some(list) = group.get("hooks").and_then(|v| v.as_array()) {
        for h in list {
            if let Some(cmd) = h.get("command").and_then(|v| v.as_str()) {
                if cmd.contains(marker) {
                    return true;
                }
            }
        }
    }
    false
}

fn json_has_mcp_entry(path: &Path, container_key: &str, server_key: &str) -> bool {
    read_json_object(path)
        .ok()
        .and_then(|m| m.get(container_key)?.as_object()?.get(server_key).cloned())
        .is_some()
}

fn json_has_hook_marker(path: &Path, agent_id: &str) -> bool {
    let marker = format!("{HOOK_MARKER}{agent_id}");
    read_json_object(path)
        .ok()
        .and_then(|m| m.get("hooks")?.as_object().cloned())
        .is_some_and(|hooks| {
            hooks.values().any(|arr| {
                arr.as_array()
                    .is_some_and(|groups| groups.iter().any(|g| group_contains_marker(g, &marker)))
            })
        })
}

fn toml_has_codex_mcp(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(tbl) = toml::from_str::<toml::Table>(&raw) else {
        return false;
    };
    tbl.get("mcp_servers")
        .and_then(|v| v.as_table())
        .is_some_and(|m| m.contains_key(CODEX_MCP_KEY))
}

fn gemini_enable_hooks_true(path: &Path) -> bool {
    read_json_object(path)
        .ok()
        .and_then(|m| m.get("tools")?.as_object()?.get("enableHooks")?.as_bool())
        .unwrap_or(false)
}

fn resolve_target_agents(spec: Option<&str>, home: &Path) -> Vec<SetupAgent> {
    if let Some(raw) = spec.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.eq_ignore_ascii_case("all") {
            return SetupAgent::ALL.to_vec();
        }
        let mut out = Vec::new();
        for part in raw.split(',') {
            if let Ok(a) = SetupAgent::parse(part) {
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    // Auto-detect installed agents when --agents is omitted.
    let mut detected = Vec::new();
    if home.join(".claude").exists() {
        detected.push(SetupAgent::ClaudeCode);
    }
    if home.join(".codex").exists() {
        detected.push(SetupAgent::Codex);
    }
    if home.join(".gemini").exists() {
        detected.push(SetupAgent::Gemini);
    }
    if home.join(".cursor").exists() {
        detected.push(SetupAgent::Cursor);
    }
    if detected.is_empty() {
        detected.push(SetupAgent::ClaudeCode);
    }
    detected
}

fn resolve_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn resolve_backup_root() -> Result<PathBuf> {
    let pd = ProjectDirs::from("", "", "heliosdb-codekb-mcp")
        .context("could not resolve data directory for setup backups")?;
    Ok(pd.data_dir().join("backups"))
}

fn shell_quote(s: &str) -> String {
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}
