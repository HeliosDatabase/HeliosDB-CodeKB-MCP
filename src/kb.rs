//! KB-location resolver.
//!
//! Three modes:
//!
//! * `co-located` — KB at `<source>/.helios-kb`. The init flow adds
//!   `.helios-kb/` to `<source>/.gitignore`.
//! * `global` — KB at `${XDG_DATA_HOME:-~/.local/share}/helios-kb/<slug>`
//!   where `<slug>` is a path-encoded form of the absolute source
//!   path.
//! * `hybrid` — KB at an explicit path the user provides via `--kb`;
//!   multiple sources can share the same directory by registering
//!   each via `init`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use directories::ProjectDirs;
use heliosdb_nano::{EmbeddedDatabase, Value};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KbMode {
    CoLocated,
    Global,
    Hybrid,
}

impl KbMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "co-located" | "colocated" => Ok(Self::CoLocated),
            "global" => Ok(Self::Global),
            "hybrid" => Ok(Self::Hybrid),
            other => bail!("unknown KB mode `{other}`. Expected co-located, global, or hybrid."),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CoLocated => "co-located",
            Self::Global => "global",
            Self::Hybrid => "hybrid",
        }
    }
}

#[derive(Debug, Clone)]
pub struct KbSpec {
    pub mode: KbMode,
    pub kb_dir: PathBuf,
}

impl KbSpec {
    pub fn resolve(source: &Path, mode: KbMode, kb_override: Option<&Path>) -> Result<Self> {
        let kb_dir = match (mode, kb_override) {
            (KbMode::CoLocated, None) => source.join(".helios-kb"),
            (KbMode::CoLocated, Some(_)) => {
                bail!(
                    "--kb is not used with --mode co-located; the KB lives at <source>/.helios-kb"
                )
            }
            (KbMode::Global, None) => global_default_kb_dir(source)?,
            (KbMode::Global, Some(p)) => p.to_path_buf(),
            (KbMode::Hybrid, Some(p)) => p.to_path_buf(),
            (KbMode::Hybrid, None) => {
                bail!("--mode hybrid requires --kb <PATH> (the shared KB directory)")
            }
        };
        Ok(Self { mode, kb_dir })
    }
}

fn global_default_kb_dir(source: &Path) -> Result<PathBuf> {
    let pd = ProjectDirs::from("", "", "helios-kb")
        .ok_or_else(|| anyhow!("could not resolve XDG data dir"))?;
    let root = pd.data_dir();
    std::fs::create_dir_all(root)
        .with_context(|| format!("failed to create {}", root.display()))?;
    Ok(root.join(slugify(source)))
}

fn slugify(p: &Path) -> String {
    let s = p.to_string_lossy();
    s.trim_start_matches('/')
        .replace(['/', '\\'], "-")
        .replace(' ', "_")
}

/// Sanitize a branch name (e.g. Git `feature/wt-alpha` or `release/v0.4`) into
/// a valid HeliosDB-Nano branch identifier (`[A-Za-z0-9_][A-Za-z0-9_-]{0,62}`).
#[allow(dead_code)]
pub fn sanitize_branch_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok("main".to_string());
    }
    let normalized = trimmed.replace(['/', '.'], "_");
    let mut chars = normalized.chars();
    let ok_first = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok_first
        || normalized.len() > 63
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        bail!(
            "invalid branch name `{raw}` (must start with ASCII alphanumeric/`_`, max 63 chars of ASCII alphanumeric/`_`/`-`)"
        );
    }
    Ok(normalized)
}

/// Detect the active Git branch (or `wt_<short_sha>` on detached HEAD) for `source_root`.
#[allow(dead_code)]
pub fn detect_git_branch(source_root: &Path) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(source_root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .with_context(|| format!("invoke git rev-parse in {}", source_root.display()))?;
    if !out.status.success() {
        bail!(
            "`--branch auto` requires a Git repository or worktree at `{}`: {}",
            source_root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if head.is_empty() || head == "HEAD" {
        let sha_out = Command::new("git")
            .arg("-C")
            .arg(source_root)
            .args(["rev-parse", "--short", "HEAD"])
            .output()
            .with_context(|| {
                format!(
                    "invoke git rev-parse --short HEAD in {}",
                    source_root.display()
                )
            })?;
        if !sha_out.status.success() {
            bail!(
                "could not resolve detached HEAD commit in `{}`",
                source_root.display()
            );
        }
        let sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_string();
        return sanitize_branch_name(&format!("wt_{sha}"));
    }
    sanitize_branch_name(&head)
}

/// Resolve an optional CLI/MCP branch selector (`None` / `""` -> `"main"`,
/// `"auto"` -> active Git branch at `source_root`, otherwise sanitized name).
#[allow(dead_code)]
pub fn resolve_branch_arg(raw: Option<&str>, source_root: Option<&Path>) -> Result<String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("main".to_string());
    };
    if s.eq_ignore_ascii_case("auto") {
        let root = source_root.ok_or_else(|| {
            anyhow!("`--branch auto` requires a `--source` repository/worktree path")
        })?;
        return detect_git_branch(root);
    }
    sanitize_branch_name(s)
}

/// For a Git worktree (or subdirectory/checkout sharing `.git`), return the
/// canonical root of the primary repository containing the common `.git` dir.
#[allow(dead_code)]
pub fn resolve_git_common_repo_root(source_root: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(source_root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let common_path = {
        let p = PathBuf::from(&raw);
        if p.is_absolute() {
            p
        } else {
            source_root.join(p)
        }
    };
    let canonical_common = std::fs::canonicalize(&common_path).unwrap_or(common_path);
    if canonical_common.file_name().is_some_and(|n| n == ".git") {
        return canonical_common
            .parent()
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    }
    None
}

/// Execute `f` scoped to `branch` (default `"main"`). Zero-overhead fast path
/// when the active thread is already bound to `branch`.
#[allow(dead_code)]
pub fn with_branch_scope<R>(
    db: &EmbeddedDatabase,
    branch: Option<&str>,
    f: impl FnOnce() -> Result<R>,
) -> Result<R> {
    let target = sanitize_branch_name(branch.unwrap_or("main"))?;
    if target == db.current_branch() {
        return f();
    }
    let mut slot: Option<Result<R>> = None;
    db.with_request_branch_scope(&target, || {
        slot = Some(f());
        Ok(())
    })
    .map_err(|e| anyhow!("branch scope `{target}` failed: {e}"))?;
    slot.unwrap_or_else(|| bail!("branch scope `{target}` did not invoke closure"))
}

/// String-error variant of [`with_branch_scope`] for MCP wrapper handlers.
#[allow(dead_code)]
pub fn with_branch_scope_str<R>(
    db: &EmbeddedDatabase,
    branch: Option<&str>,
    f: impl FnOnce() -> std::result::Result<R, String>,
) -> std::result::Result<R, String> {
    let target = sanitize_branch_name(branch.unwrap_or("main")).map_err(|e| e.to_string())?;
    if target == db.current_branch() {
        return f();
    }
    let mut slot: Option<std::result::Result<R, String>> = None;
    db.with_request_branch_scope(&target, || {
        slot = Some(f());
        Ok(())
    })
    .map_err(|e| format!("branch scope `{target}` failed: {e}"))?;
    slot.unwrap_or_else(|| Err(format!("branch scope `{target}` did not invoke closure")))
}

/// Return known CoW branch names on `db` (`main` always included).
#[allow(dead_code)]
pub fn list_branch_names(db: &EmbeddedDatabase) -> Vec<String> {
    let mut names = vec!["main".to_string()];
    if let Ok(rows) = db.list_branches() {
        for r in rows {
            if let Some(Value::String(name)) = r.values.first() {
                if !name.is_empty() && !names.iter().any(|n| n == name) {
                    names.push(name.clone());
                }
            }
        }
    }
    names
}

#[allow(dead_code)]
pub fn auto_detect_git_diff_base<'a>(source_root: &Path, candidate: &'a str) -> Option<&'a str> {
    let head = Command::new("git")
        .arg("-C")
        .arg(source_root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if head.status.success() {
        let head_name = String::from_utf8_lossy(&head.stdout).trim().to_string();
        if head_name == candidate {
            return None;
        }
    }
    let verify = Command::new("git")
        .arg("-C")
        .arg(source_root)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{candidate}^{{commit}}"),
        ])
        .output()
        .ok()?;
    verify.status.success().then_some(candidate)
}

/// Collect modified, staged, untracked, and optional `git diff <base>...HEAD`
/// paths relative to `source_root`. Includes both old and new paths for
/// renames/copies so deletions and moves are reflected cleanly in the KB.
#[allow(dead_code)]
pub fn collect_git_changed_paths(
    source_root: &Path,
    git_base: Option<&str>,
    include_working_tree: bool,
) -> Result<Vec<String>> {
    let toplevel_out = Command::new("git")
        .arg("-C")
        .arg(source_root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .with_context(|| format!("invoke git rev-parse in {}", source_root.display()))?;
    if !toplevel_out.status.success() {
        bail!(
            "`--git-changed` / `--git-base` requires a git repository at `{}`: {}",
            source_root.display(),
            String::from_utf8_lossy(&toplevel_out.stderr).trim()
        );
    }
    let toplevel_str = String::from_utf8_lossy(&toplevel_out.stdout)
        .trim()
        .to_string();
    let toplevel = PathBuf::from(&toplevel_str)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(toplevel_str));

    let mut seen = std::collections::HashSet::new();
    let mut paths = Vec::new();
    let mut push_repo_rel = |p: &str| {
        if p.is_empty() {
            return;
        }
        let abs = toplevel.join(p);
        if let Ok(rel) = abs.strip_prefix(source_root) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() && seen.insert(s.clone()) {
                paths.push(s);
            }
        }
    };

    if let Some(base_ref) = git_base {
        let diff_out = Command::new("git")
            .arg("-C")
            .arg(source_root)
            .args([
                "diff",
                "-z",
                "--no-renames",
                "--name-only",
                &format!("{base_ref}...HEAD"),
            ])
            .output()
            .with_context(|| format!("invoke git diff against `{base_ref}`"))?;
        if !diff_out.status.success() {
            bail!(
                "`git diff {base_ref}...HEAD` failed in `{}`: {}",
                source_root.display(),
                String::from_utf8_lossy(&diff_out.stderr).trim()
            );
        }
        for raw in diff_out.stdout.split(|&b| b == 0) {
            if !raw.is_empty() {
                push_repo_rel(&String::from_utf8_lossy(raw));
            }
        }
    }

    if include_working_tree {
        let out = Command::new("git")
            .arg("-C")
            .arg(source_root)
            .args(["status", "--porcelain", "-z", "-uall"])
            .output()
            .with_context(|| format!("invoke git status in {}", source_root.display()))?;
        if !out.status.success() {
            bail!(
                "`git status --porcelain` failed in `{}`: {}",
                source_root.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }

        let mut entries = out.stdout.split(|&b| b == 0).peekable();
        while let Some(raw) = entries.next() {
            if raw.len() < 4 {
                continue;
            }
            let x = raw[0];
            let y = raw[1];
            push_repo_rel(&String::from_utf8_lossy(&raw[3..]));
            if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
                if let Some(orig) = entries.next() {
                    push_repo_rel(&String::from_utf8_lossy(orig));
                }
            }
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parse_round_trip() {
        for v in ["co-located", "global", "hybrid"] {
            let m = KbMode::parse(v).unwrap();
            assert_eq!(m.as_str(), v);
        }
    }

    #[test]
    fn parse_unknown() {
        assert!(KbMode::parse("nope").is_err());
    }

    #[test]
    fn co_located_path() {
        let s = PathBuf::from("/work/repo");
        let spec = KbSpec::resolve(&s, KbMode::CoLocated, None).unwrap();
        assert_eq!(spec.kb_dir, PathBuf::from("/work/repo/.helios-kb"));
    }

    #[test]
    fn co_located_rejects_kb_override() {
        let s = PathBuf::from("/work/repo");
        assert!(KbSpec::resolve(&s, KbMode::CoLocated, Some(Path::new("/x"))).is_err());
    }

    #[test]
    fn hybrid_requires_kb() {
        let s = PathBuf::from("/work/repo");
        assert!(KbSpec::resolve(&s, KbMode::Hybrid, None).is_err());
        let spec = KbSpec::resolve(&s, KbMode::Hybrid, Some(Path::new("/shared"))).unwrap();
        assert_eq!(spec.kb_dir, PathBuf::from("/shared"));
    }

    #[test]
    fn slugify_strips_leading_slash() {
        assert_eq!(slugify(Path::new("/home/me/proj")), "home-me-proj");
    }

    #[test]
    fn branch_sanitization_normalizes_git_names() {
        assert_eq!(sanitize_branch_name("").unwrap(), "main");
        assert_eq!(
            sanitize_branch_name("feature/wt-alpha").unwrap(),
            "feature_wt-alpha"
        );
        assert_eq!(
            sanitize_branch_name("release/v0.4.0").unwrap(),
            "release_v0_4_0"
        );
        assert!(sanitize_branch_name("-bad-start").is_err());
        assert!(sanitize_branch_name(&"a".repeat(64)).is_err());
    }
}
