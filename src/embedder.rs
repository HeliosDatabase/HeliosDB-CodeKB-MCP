//! Embedding model presets, deterministic XDG model cache resolution,
//! `_hdb_plugin_kb_meta` persistence, and query/passage prefix handling.
//!
//! All presets in v0.4.0 emit 384-dimensional vectors so they fit Nano's
//! existing `VECTOR(384)` / PQ-HNSW vector tables uniformly while giving
//! non-English KBs (`multilingual-e5-small`, `paraphrase-multilingual-minilm-l12-v2`)
//! full cross-lingual recall.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{bail, Result};
use heliosdb_nano::{EmbeddedDatabase, Value};

#[cfg(feature = "code-embed")]
use std::collections::HashMap;
#[cfg(feature = "code-embed")]
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(feature = "code-embed")]
use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};
#[cfg(feature = "code-embed")]
use heliosdb_nano::code_graph::embed::Embedder;

/// Vector dimensionality shared by every supported 0.4.0 preset.
pub const EMBED_DIM: usize = 384;

/// SQLite/Nano metadata table persisted inside the KB so query-time
/// readers load the same embedding preset & schema version used at ingest.
pub const KB_META_TABLE: &str = "_hdb_plugin_kb_meta";
pub const KB_META_KEY_EMBED_MODEL: &str = "embed_model";
pub const KB_META_KEY_EMBED_DIM: &str = "embed_dim";
pub const KB_META_KEY_SCHEMA_VERSION: &str = "schema_version";
pub const KB_SCHEMA_VERSION: &str = "0.4.0";

/// Supported in-process fastembed ONNX presets (all 384-dim).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EmbedModelPreset {
    #[default]
    BgeSmallEnV15,
    BgeSmallEnV15Q,
    MultilingualE5Small,
    ParaphraseMultilingualMiniLmL12V2,
}

impl EmbedModelPreset {
    /// Canonical CLI / metadata identifier for this preset.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::BgeSmallEnV15 => "bge-small-en-v1.5",
            Self::BgeSmallEnV15Q => "bge-small-en-v1.5-q",
            Self::MultilingualE5Small => "multilingual-e5-small",
            Self::ParaphraseMultilingualMiniLmL12V2 => "paraphrase-multilingual-minilm-l12-v2",
        }
    }

    /// Output vector width for this preset (always 384 in v0.4.0).
    #[must_use]
    pub const fn dim(&self) -> usize {
        EMBED_DIM
    }

    /// Whether the model supports non-English / cross-lingual corpora cleanly.
    #[must_use]
    pub const fn is_multilingual(&self) -> bool {
        matches!(
            self,
            Self::MultilingualE5Small | Self::ParaphraseMultilingualMiniLmL12V2
        )
    }

    /// Prefix applied before embedding search queries (E5 requires `"query: "`).
    #[cfg_attr(not(feature = "code-embed"), allow(dead_code))]
    #[must_use]
    pub const fn query_prefix(&self) -> &'static str {
        match self {
            Self::MultilingualE5Small => "query: ",
            _ => "",
        }
    }

    /// Prefix applied before embedding documents/passages (E5 requires `"passage: "`).
    #[cfg_attr(not(feature = "code-embed"), allow(dead_code))]
    #[must_use]
    pub const fn passage_prefix(&self) -> &'static str {
        match self {
            Self::MultilingualE5Small => "passage: ",
            _ => "",
        }
    }

    /// Prepare a search query string for embedding, avoiding double-prefixing.
    #[cfg_attr(not(feature = "code-embed"), allow(dead_code))]
    #[must_use]
    pub fn format_query<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let prefix = self.query_prefix();
        if prefix.is_empty() || text.starts_with(prefix) {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(format!("{prefix}{text}"))
        }
    }

    /// Prepare a passage/symbol/chunk string for embedding, avoiding double-prefixing.
    #[cfg_attr(not(feature = "code-embed"), allow(dead_code))]
    #[must_use]
    pub fn format_passage<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let prefix = self.passage_prefix();
        if prefix.is_empty() || text.starts_with(prefix) {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(format!("{prefix}{text}"))
        }
    }

    /// All canonical preset names accepted by CLI flags.
    #[must_use]
    pub const fn all_names() -> &'static [&'static str] {
        &[
            "bge-small-en-v1.5",
            "bge-small-en-v1.5-q",
            "multilingual-e5-small",
            "paraphrase-multilingual-minilm-l12-v2",
        ]
    }

    #[cfg(feature = "code-embed")]
    #[must_use]
    pub const fn to_fastembed(self) -> EmbeddingModel {
        match self {
            Self::BgeSmallEnV15 => EmbeddingModel::BGESmallENV15,
            Self::BgeSmallEnV15Q => EmbeddingModel::BGESmallENV15Q,
            Self::MultilingualE5Small => EmbeddingModel::MultilingualE5Small,
            Self::ParaphraseMultilingualMiniLmL12V2 => EmbeddingModel::ParaphraseMLMiniLML12V2,
        }
    }
}

impl std::fmt::Display for EmbedModelPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EmbedModelPreset {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let normalized = s.trim().to_ascii_lowercase().replace('_', "-");
        match normalized.as_str() {
            "bge-small-en-v1.5" | "bge-small-en" | "bge-small" | "bgesmallenv15" => {
                Ok(Self::BgeSmallEnV15)
            }
            "bge-small-en-v1.5-q" | "bge-small-q" | "bgesmallenv15q" => Ok(Self::BgeSmallEnV15Q),
            "multilingual-e5-small" | "e5-small" | "multilingual-e5" | "multilinguale5small" => {
                Ok(Self::MultilingualE5Small)
            }
            "paraphrase-multilingual-minilm-l12-v2"
            | "paraphrase-multilingual"
            | "minilm-multilingual"
            | "paraphrasemlminilml12v2" => Ok(Self::ParaphraseMultilingualMiniLmL12V2),
            other => bail!(
                "unknown --embed-model {other:?}; expected one of: {}",
                Self::all_names().join(", ")
            ),
        }
    }
}

/// Resolve the ONNX model cache directory deterministically so processes
/// launched from arbitrary working directories never dump `.fastembed_cache/`.
///
/// Precedence:
/// 1. `HF_HOME`
/// 2. `FASTEMBED_CACHE_DIR`
/// 3. `$XDG_CACHE_HOME/heliosdb-codekb-mcp/models`
/// 4. Platform user cache dir (`~/.cache/heliosdb-codekb-mcp/models`)
#[must_use]
pub fn resolve_cache_dir() -> PathBuf {
    let base_cache = directories::BaseDirs::new().map(|b| b.cache_dir().to_path_buf());
    resolve_cache_dir_from(
        non_empty_env("HF_HOME"),
        non_empty_env("FASTEMBED_CACHE_DIR"),
        non_empty_env("XDG_CACHE_HOME"),
        base_cache,
        non_empty_env("HOME"),
    )
}

fn non_empty_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn resolve_cache_dir_from(
    hf_home: Option<PathBuf>,
    fastembed_cache: Option<PathBuf>,
    xdg_cache_home: Option<PathBuf>,
    base_cache_dir: Option<PathBuf>,
    home_dir: Option<PathBuf>,
) -> PathBuf {
    if let Some(dir) = hf_home {
        return dir;
    }
    if let Some(dir) = fastembed_cache {
        return dir;
    }
    if let Some(xdg) = xdg_cache_home {
        return xdg.join("heliosdb-codekb-mcp").join("models");
    }
    if let Some(base) = base_cache_dir {
        return base.join("heliosdb-codekb-mcp").join("models");
    }
    if let Some(home) = home_dir {
        return home
            .join(".cache")
            .join("heliosdb-codekb-mcp")
            .join("models");
    }
    std::env::temp_dir()
        .join("heliosdb-codekb-mcp")
        .join("models")
}

/// Ensure `_hdb_plugin_kb_meta` exists. Safe to call repeatedly.
pub fn ensure_kb_meta_table(db: &EmbeddedDatabase) -> Result<()> {
    db.execute(&format!(
        "CREATE TABLE IF NOT EXISTS {KB_META_TABLE} (key TEXT PRIMARY KEY, value TEXT NOT NULL)"
    ))
    .map_err(|e| anyhow::anyhow!("create {KB_META_TABLE}: {e}"))?;
    Ok(())
}

/// Persist a single key/value pair into `_hdb_plugin_kb_meta`.
pub fn set_kb_meta(db: &EmbeddedDatabase, key: &str, value: &str) -> Result<()> {
    ensure_kb_meta_table(db)?;
    db.execute_params(
        &format!(
            "INSERT INTO {KB_META_TABLE} (key, value) VALUES ($1, $2) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value"
        ),
        &[
            Value::String(key.to_string()),
            Value::String(value.to_string()),
        ],
    )
    .map_err(|e| anyhow::anyhow!("upsert {KB_META_TABLE}.{key}: {e}"))?;
    Ok(())
}

/// Read a key from `_hdb_plugin_kb_meta`. Returns `None` if absent or if
/// the metadata table has not been created yet (pre-0.4.0 KBs).
#[must_use]
pub fn get_kb_meta(db: &EmbeddedDatabase, key: &str) -> Option<String> {
    let probe = db.query(&format!("SELECT 1 FROM {KB_META_TABLE} LIMIT 1"), &[]);
    if probe.is_err() {
        return None;
    }
    let rows = db
        .query_params(
            &format!("SELECT value FROM {KB_META_TABLE} WHERE key = $1 LIMIT 1"),
            &[Value::String(key.to_string())],
        )
        .ok()?;
    rows.first().and_then(|r| r.get(0)).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        _ => None,
    })
}

/// Record the embedding model preset and 0.4.0 schema version inside the KB.
pub fn save_kb_embed_model(db: &EmbeddedDatabase, preset: EmbedModelPreset) -> Result<()> {
    set_kb_meta(db, KB_META_KEY_EMBED_MODEL, preset.as_str())?;
    set_kb_meta(db, KB_META_KEY_EMBED_DIM, &preset.dim().to_string())?;
    set_kb_meta(db, KB_META_KEY_SCHEMA_VERSION, KB_SCHEMA_VERSION)?;
    Ok(())
}

/// Load the recorded embedding model preset from a KB, defaulting cleanly for legacy KBs.
#[must_use]
pub fn load_kb_embed_model(db: &EmbeddedDatabase) -> EmbedModelPreset {
    get_kb_meta(db, KB_META_KEY_EMBED_MODEL)
        .and_then(|s| EmbedModelPreset::from_str(&s).ok())
        .unwrap_or_default()
}

/// Inspect whether the configured cache path resolves cleanly without touching CWD.
#[must_use]
pub fn inspect_cache_dir_status(cache_dir: &Path) -> (&'static str, String) {
    let path_str = cache_dir.display().to_string();
    if cache_dir.exists() {
        ("present", path_str)
    } else {
        ("will_create", path_str)
    }
}

/// In-process fastembed wrapper supporting multiple presets, XDG cache dirs,
/// and E5 query/passage prompt prefixes.
#[cfg(feature = "code-embed")]
#[derive(Clone)]
pub struct CodeKbEmbedder {
    preset: EmbedModelPreset,
    cache_dir: PathBuf,
    inner: Arc<Mutex<TextEmbedding>>,
}

#[cfg(feature = "code-embed")]
impl std::fmt::Debug for CodeKbEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeKbEmbedder")
            .field("preset", &self.preset)
            .field("cache_dir", &self.cache_dir)
            .finish()
    }
}

#[cfg(feature = "code-embed")]
impl CodeKbEmbedder {
    /// Construct an embedder using [`resolve_cache_dir`] cleanly.
    pub fn try_new(preset: EmbedModelPreset) -> Result<Self> {
        Self::with_cache_dir(preset, resolve_cache_dir(), true)
    }

    /// Construct an embedder pinned to an explicit cache directory.
    pub fn with_cache_dir(
        preset: EmbedModelPreset,
        cache_dir: PathBuf,
        show_download_progress: bool,
    ) -> Result<Self> {
        if let Err(err) = std::fs::create_dir_all(&cache_dir) {
            bail!("create fastembed cache dir {}: {err}", cache_dir.display());
        }
        let opts = TextInitOptions::new(preset.to_fastembed())
            .with_cache_dir(cache_dir.clone())
            .with_show_download_progress(show_download_progress);
        let text_embedding = TextEmbedding::try_new(opts)
            .map_err(|e| anyhow::anyhow!("init fastembed preset {}: {e}", preset.as_str()))?;
        Ok(Self {
            preset,
            cache_dir,
            inner: Arc::new(Mutex::new(text_embedding)),
        })
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn preset(&self) -> EmbedModelPreset {
        self.preset
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Embed one query using the preset's query prefix (e.g. `"query: "` for E5).
    pub fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        let formatted = self.preset.format_query(query);
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!("fastembed mutex poisoned: {e}"))?;
        let mut out = guard
            .embed([formatted.as_ref()], None)
            .map_err(|e| anyhow::anyhow!("fastembed embed query: {e}"))?;
        out.pop()
            .ok_or_else(|| anyhow::anyhow!("fastembed returned empty embedding vector"))
    }

    /// Embed a slice of document passages using bounded sub-batches.
    pub fn embed_passages(&self, passages: &[&str]) -> Result<Vec<Vec<f32>>> {
        if passages.is_empty() {
            return Ok(Vec::new());
        }
        const MAX_BATCH: usize = 2048;
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| anyhow::anyhow!("fastembed mutex poisoned: {e}"))?;
        let mut all = Vec::with_capacity(passages.len());
        for chunk in passages.chunks(MAX_BATCH) {
            let formatted: Vec<Cow<'_, str>> = chunk
                .iter()
                .map(|p| self.preset.format_passage(p))
                .collect();
            let refs: Vec<&str> = formatted.iter().map(|s| s.as_ref()).collect();
            let batch_vecs = guard
                .embed(refs, Some(256))
                .map_err(|e| anyhow::anyhow!("fastembed embed batch: {e}"))?;
            all.extend(batch_vecs);
        }
        Ok(all)
    }
}

#[cfg(feature = "code-embed")]
impl Embedder for CodeKbEmbedder {
    fn dimension(&self) -> Option<usize> {
        Some(self.preset.dim())
    }

    fn embed_query(&self, text: &str) -> heliosdb_nano::Result<Option<Vec<f32>>> {
        CodeKbEmbedder::embed_query(self, text)
            .map(Some)
            .map_err(|e| {
                heliosdb_nano::Error::query_execution(format!("fastembed embed_query: {e}"))
            })
    }

    fn embed(&self, text: &str) -> heliosdb_nano::Result<Option<Vec<f32>>> {
        let formatted = self.preset.format_passage(text);
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| heliosdb_nano::Error::query_execution(format!("fastembed lock: {e}")))?;
        let mut out = guard
            .embed([formatted.as_ref()], None)
            .map_err(|e| heliosdb_nano::Error::query_execution(format!("fastembed embed: {e}")))?;
        Ok(out.pop())
    }

    fn embed_batch(&self, texts: &[&str]) -> heliosdb_nano::Result<Vec<Option<Vec<f32>>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        const MAX_BATCH: usize = 2048;
        let mut guard = self
            .inner
            .lock()
            .map_err(|e| heliosdb_nano::Error::query_execution(format!("fastembed lock: {e}")))?;
        let mut result = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(MAX_BATCH) {
            let formatted: Vec<Cow<'_, str>> = chunk
                .iter()
                .map(|t| self.preset.format_passage(t))
                .collect();
            let refs: Vec<&str> = formatted.iter().map(|s| s.as_ref()).collect();
            let vecs = guard.embed(refs, Some(256)).map_err(|e| {
                heliosdb_nano::Error::query_execution(format!("fastembed embed: {e}"))
            })?;
            result.extend(vecs.into_iter().map(Some));
        }
        Ok(result)
    }
}

/// Process-wide cache of initialized ORT sessions keyed by `(preset, cache_dir)`
/// so repeated query-time tool calls do not re-load ONNX weights from disk.
#[cfg(feature = "code-embed")]
type EmbedderCacheMap = Mutex<HashMap<(EmbedModelPreset, PathBuf), Arc<CodeKbEmbedder>>>;

#[cfg(feature = "code-embed")]
static EMBEDDER_CACHE: OnceLock<EmbedderCacheMap> = OnceLock::new();

#[cfg(feature = "code-embed")]
pub fn cached_embedder(preset: EmbedModelPreset) -> Result<Arc<CodeKbEmbedder>> {
    let cache_dir = resolve_cache_dir();
    let map = EMBEDDER_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(existing) = map
        .lock()
        .map_err(|e| anyhow::anyhow!("embedder cache lock poisoned: {e}"))?
        .get(&(preset, cache_dir.clone()))
        .cloned()
    {
        return Ok(existing);
    }
    let built = Arc::new(CodeKbEmbedder::with_cache_dir(
        preset,
        cache_dir.clone(),
        false,
    )?);
    let mut guard = map
        .lock()
        .map_err(|e| anyhow::anyhow!("embedder cache lock poisoned: {e}"))?;
    let entry = guard
        .entry((preset, cache_dir))
        .or_insert_with(|| Arc::clone(&built));
    Ok(Arc::clone(entry))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_parsing_and_e5_prefixes() {
        assert_eq!(
            EmbedModelPreset::from_str("bge-small-en-v1.5").unwrap(),
            EmbedModelPreset::BgeSmallEnV15
        );
        assert_eq!(
            EmbedModelPreset::from_str("multilingual-e5-small").unwrap(),
            EmbedModelPreset::MultilingualE5Small
        );
        assert_eq!(
            EmbedModelPreset::from_str("e5-small").unwrap(),
            EmbedModelPreset::MultilingualE5Small
        );
        assert!(EmbedModelPreset::from_str("nonexistent-model").is_err());

        let e5 = EmbedModelPreset::MultilingualE5Small;
        assert_eq!(
            e5.format_query("AWR Statspack").as_ref(),
            "query: AWR Statspack"
        );
        assert_eq!(
            e5.format_query("query: already prefixed").as_ref(),
            "query: already prefixed"
        );
        assert_eq!(
            e5.format_passage("[Title] body").as_ref(),
            "passage: [Title] body"
        );

        let bge = EmbedModelPreset::BgeSmallEnV15;
        assert_eq!(bge.format_query("plain query").as_ref(), "plain query");
        assert_eq!(bge.format_passage("plain text").as_ref(), "plain text");
    }

    #[test]
    fn cache_dir_resolution_precedence_avoids_cwd() {
        assert_eq!(
            resolve_cache_dir_from(
                Some(PathBuf::from("/opt/hf")),
                Some(PathBuf::from("/opt/fe")),
                Some(PathBuf::from("/opt/xdg")),
                Some(PathBuf::from("/home/u/.cache")),
                Some(PathBuf::from("/home/u")),
            ),
            PathBuf::from("/opt/hf")
        );
        assert_eq!(
            resolve_cache_dir_from(
                None,
                Some(PathBuf::from("/opt/fe")),
                Some(PathBuf::from("/opt/xdg")),
                None,
                None,
            ),
            PathBuf::from("/opt/fe")
        );
        assert_eq!(
            resolve_cache_dir_from(
                None,
                None,
                Some(PathBuf::from("/opt/xdg")),
                Some(PathBuf::from("/home/u/.cache")),
                Some(PathBuf::from("/home/u")),
            ),
            PathBuf::from("/opt/xdg/heliosdb-codekb-mcp/models")
        );
        assert_eq!(
            resolve_cache_dir_from(None, None, None, None, Some(PathBuf::from("/home/u"))),
            PathBuf::from("/home/u/.cache/heliosdb-codekb-mcp/models")
        );
    }

    #[test]
    fn kb_meta_round_trips_and_defaults_on_legacy_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = EmbeddedDatabase::new(dir.path()).unwrap();
        // Legacy DB without _hdb_plugin_kb_meta falls back to default without error.
        assert_eq!(load_kb_embed_model(&db), EmbedModelPreset::BgeSmallEnV15);

        save_kb_embed_model(&db, EmbedModelPreset::MultilingualE5Small).unwrap();
        assert_eq!(
            load_kb_embed_model(&db),
            EmbedModelPreset::MultilingualE5Small
        );
        assert_eq!(
            get_kb_meta(&db, KB_META_KEY_SCHEMA_VERSION).as_deref(),
            Some("0.4.0")
        );
        assert_eq!(
            get_kb_meta(&db, KB_META_KEY_EMBED_DIM).as_deref(),
            Some("384")
        );
    }
}
