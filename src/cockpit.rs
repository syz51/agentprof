//! Declarative Layer-3 cockpit & sovereign platform path registry loader.
//!
//! Reads `~/.config/agents/cockpit-paths.toml` (with optional host overlay
//! `~/.local/state/agents/cockpit-paths.local.toml`, `schema_version = 1`),
//! falling back cleanly when the registry file is absent so `agentprof` works
//! with zero T3 installation required.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::util::{normalise_root, within};

pub const SCHEMA_VERSION: u32 = 1;

pub const CLI_BRAIN_GLOB: &str =
    "~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl";
pub const AGENT_BOARD_TRANSCRIPTS_GLOB: &str =
    "~/.local/share/agent-board/state/transcripts/**/*.jsonl";
pub const AGENT_BOARD_WORKTREES_ROOT: &str = "~/.local/share/agent-board/worktrees";
pub const ORCA_AGY_SESSIONS_GLOB: &str = "~/Library/Application Support/orca/agy-sessions/*/brain/*/.system_generated/logs/transcript.jsonl";
pub const T3_ANTIGRAVITY_GLOB: &str = "~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain/*/.system_generated/logs/transcript.jsonl";
pub const T3_SQLITE_DB: &str = "~/.t3/userdata/statev2.sqlite";
pub const MANDATORY_SECRET_EXCLUDE: &str = "~/.local/state/agent-board/secrets";

/// Environment snapshot used for path expansion and config lookup.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub home: PathBuf,
    pub cockpit_paths_config: Option<String>,
    pub cockpit_paths_local: Option<String>,
    pub t3code_home: Option<String>,
    pub board_home: Option<String>,
    pub xdg_state_home: Option<String>,
}

impl Env {
    pub fn from_process() -> Self {
        let var = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        Self {
            home,
            cockpit_paths_config: var("COCKPIT_PATHS_CONFIG"),
            cockpit_paths_local: var("COCKPIT_PATHS_LOCAL"),
            t3code_home: var("T3CODE_HOME"),
            board_home: var("BOARD_HOME"),
            xdg_state_home: var("XDG_STATE_HOME"),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawRegistry {
    schema_version: Option<u32>,
    core: Option<RawCore>,
    cockpits: Option<Vec<RawCockpit>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawCore {
    transcript_globs: Option<Vec<String>>,
    worktree_roots: Option<Vec<String>>,
    exclude_paths: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawCockpit {
    id: String,
    enabled: Option<bool>,
    entrypoint: Option<String>,
    transcript_globs: Option<Vec<String>>,
    worktree_roots: Option<Vec<String>>,
    profiler: Option<RawProfiler>,
    backup: Option<RawBackup>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawProfiler {
    sqlite_db: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawBackup {
    sqlite_db: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Core {
    pub transcript_globs: Vec<String>,
    pub worktree_roots: Vec<String>,
    pub exclude_paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Cockpit {
    pub id: String,
    pub enabled: bool,
    pub entrypoint: String,
    pub transcript_globs: Vec<String>,
    pub worktree_roots: Vec<String>,
    pub sqlite_db: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Registry {
    /// `"file"` when loaded from `cockpit-paths.toml`, `"fallback"` when absent.
    pub source: &'static str,
    pub base_path: PathBuf,
    pub overlay_path: Option<PathBuf>,
    pub core: Core,
    pub cockpits: Vec<Cockpit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptGlob {
    pub raw_pattern: String,
    pub expanded_pattern: String,
    pub entrypoint: String,
    pub cockpit_id: Option<String>,
}

impl Registry {
    /// Loads `cockpit-paths.toml` (plus optional host-local overlay) when
    /// present, or falls back cleanly to sovereign defaults when absent.
    pub fn load(explicit_config: Option<&Path>, env: &Env) -> Result<Self> {
        let default_base = env.home.join(".config/agents/cockpit-paths.toml");
        let default_local = env
            .home
            .join(".local/state/agents/cockpit-paths.local.toml");

        let explicit_base = explicit_config.is_some() || env.cockpit_paths_config.is_some();
        let chosen_base = match explicit_config {
            Some(p) => p.to_path_buf(),
            None => match env.cockpit_paths_config.as_deref() {
                Some(p) => expand_path(p, env),
                None => default_base,
            },
        };

        let (mut raw, source) = if chosen_base.is_file() {
            let text = std::fs::read_to_string(&chosen_base)
                .with_context(|| format!("reading {}", chosen_base.display()))?;
            let parsed: RawRegistry = toml::from_str(&text)
                .with_context(|| format!("parsing {}", chosen_base.display()))?;
            if parsed.schema_version != Some(SCHEMA_VERSION) {
                bail!(
                    "{}: unsupported schema_version {:?} (expected {SCHEMA_VERSION})",
                    chosen_base.display(),
                    parsed.schema_version
                );
            }
            (parsed, "file")
        } else if explicit_base {
            bail!("cockpit-paths config {} not found", chosen_base.display());
        } else {
            return Ok(Self::fallback(chosen_base));
        };

        // Apply optional host overlay. When an explicit config path was given,
        // only apply an overlay if COCKPIT_PATHS_LOCAL was explicitly set so
        // tests and custom configs are not affected by host-local state.
        let mut overlay_path = None;
        let chosen_local = match env.cockpit_paths_local.as_deref() {
            Some(p) => Some((expand_path(p, env), true)),
            None if !explicit_base => Some((default_local, false)),
            None => None,
        };
        if let Some((lp, required)) = chosen_local {
            if lp.is_file() {
                let text = std::fs::read_to_string(&lp)
                    .with_context(|| format!("reading {}", lp.display()))?;
                let overlay: RawRegistry =
                    toml::from_str(&text).with_context(|| format!("parsing {}", lp.display()))?;
                if let Some(v) = overlay.schema_version
                    && v != SCHEMA_VERSION
                {
                    bail!(
                        "{}: unsupported schema_version {v} (expected {SCHEMA_VERSION})",
                        lp.display()
                    );
                }
                merge_overlay(&mut raw, overlay);
                overlay_path = Some(lp);
            } else if required {
                bail!("cockpit-paths overlay {} not found", lp.display());
            }
        }

        validate_registry(raw, source, chosen_base, overlay_path)
    }

    fn fallback(base_path: PathBuf) -> Self {
        Self {
            source: "fallback",
            base_path,
            overlay_path: None,
            core: Core {
                transcript_globs: vec![
                    CLI_BRAIN_GLOB.into(),
                    AGENT_BOARD_TRANSCRIPTS_GLOB.into(),
                    ORCA_AGY_SESSIONS_GLOB.into(),
                    T3_ANTIGRAVITY_GLOB.into(),
                ],
                worktree_roots: vec![AGENT_BOARD_WORKTREES_ROOT.into()],
                exclude_paths: vec![MANDATORY_SECRET_EXCLUDE.into()],
            },
            cockpits: Vec::new(),
        }
    }

    pub fn enabled_cockpits(&self) -> impl Iterator<Item = &Cockpit> {
        self.cockpits.iter().filter(|c| c.enabled)
    }

    /// Enabled cockpit ids in registry order.
    pub fn enabled_cockpit_ids(&self) -> Vec<String> {
        self.enabled_cockpits().map(|c| c.id.clone()).collect()
    }

    /// Resolves the T3 SQLite DB path when `--t3-db` was not explicitly set.
    ///
    /// - When loaded from `cockpit-paths.toml`: returns `Some(path)` only if a
    ///   cockpit with `id == "t3"` or `entrypoint == "t3-code"` is enabled.
    /// - When falling back (no `cockpit-paths.toml`): returns the optional
    ///   default `~/.t3/userdata/statev2.sqlite` (honoring `T3CODE_HOME`).
    pub fn default_t3_db(&self, env: &Env) -> Option<PathBuf> {
        if self.source == "fallback" {
            return Some(expand_path(T3_SQLITE_DB, env));
        }
        self.enabled_cockpits()
            .find(|c| c.id == "t3" || c.entrypoint == "t3-code")
            .map(|c| {
                let raw = c.sqlite_db.as_deref().unwrap_or(T3_SQLITE_DB);
                expand_path(raw, env)
            })
    }

    /// All active transcript globs from enabled `[[cockpits]]` (first, so
    /// cockpit-specific paths attribute to that cockpit's entrypoint) followed
    /// by `[core]`.
    pub fn active_transcript_globs(&self, env: &Env) -> Vec<TranscriptGlob> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut push = |raw: &str, entrypoint: &str, cockpit_id: Option<String>| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let expanded = expand_path_str(trimmed, env);
            if expanded.is_empty() || !seen.insert(expanded.clone()) {
                return;
            }
            out.push(TranscriptGlob {
                raw_pattern: trimmed.to_string(),
                expanded_pattern: expanded,
                entrypoint: entrypoint.to_string(),
                cockpit_id,
            });
        };

        for c in self.enabled_cockpits() {
            for g in &c.transcript_globs {
                push(g, &c.entrypoint, Some(c.id.clone()));
            }
            // Orca isolates agy transcripts under macOS Application Support.
            if (c.id == "orca" || c.entrypoint == "orca")
                && !c
                    .transcript_globs
                    .iter()
                    .any(|g| g.contains("agy-sessions"))
            {
                push(ORCA_AGY_SESSIONS_GLOB, &c.entrypoint, Some(c.id.clone()));
            }
        }
        for g in &self.core.transcript_globs {
            let ep = core_entrypoint(g);
            push(g, ep, None);
        }
        out
    }

    /// Expanded active worktree roots from `[core]` and enabled `[[cockpits]]`.
    pub fn active_worktree_roots(&self, env: &Env) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let all = self.core.worktree_roots.iter().chain(
            self.enabled_cockpits()
                .flat_map(|c| c.worktree_roots.iter()),
        );
        for raw in all {
            let p = expand_path(raw, env);
            if !p.as_os_str().is_empty() && seen.insert(p.clone()) {
                out.push(p);
            }
        }
        out
    }

    /// Mandatory and configured secret exclusion directories (normalized).
    pub fn exclude_paths(&self, env: &Env) -> Vec<PathBuf> {
        let mut raw: Vec<String> = vec![MANDATORY_SECRET_EXCLUDE.into()];
        if let Some(xdg) = env.xdg_state_home.as_deref() {
            let base = expand_path(xdg, env);
            if !base.as_os_str().is_empty() {
                raw.push(
                    base.join("agent-board/secrets")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        raw.extend(self.core.exclude_paths.iter().cloned());
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for item in raw {
            let p = expand_path(&item, env);
            if !p.as_os_str().is_empty() && seen.insert(p.clone()) {
                out.push(p);
            }
        }
        out
    }
}

fn core_entrypoint(raw_glob: &str) -> &'static str {
    if raw_glob.contains("antigravity-cli") {
        "antigravity-cli"
    } else if raw_glob.contains("agent-board") {
        "agent-board"
    } else if raw_glob.contains("orca") {
        "orca"
    } else if raw_glob.contains(".t3/") || raw_glob.contains("antigravity-acp") {
        "antigravity-acp"
    } else {
        "antigravity"
    }
}

fn merge_overlay(base: &mut RawRegistry, overlay: RawRegistry) {
    if let Some(ov_core) = overlay.core {
        let dst = base.core.get_or_insert_with(RawCore::default);
        if let Some(v) = ov_core.transcript_globs {
            dst.transcript_globs = Some(v);
        }
        if let Some(v) = ov_core.worktree_roots {
            dst.worktree_roots = Some(v);
        }
        if let Some(v) = ov_core.exclude_paths {
            let mut merged = dst.exclude_paths.clone().unwrap_or_default();
            for item in v {
                if !merged.contains(&item) {
                    merged.push(item);
                }
            }
            dst.exclude_paths = Some(merged);
        }
    }
    if let Some(ov_cockpits) = overlay.cockpits {
        let list = base.cockpits.get_or_insert_with(Vec::new);
        let mut by_id: HashMap<String, usize> = list
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.trim().to_string(), i))
            .collect();
        for ov in ov_cockpits {
            let id = ov.id.trim().to_string();
            if let Some(&idx) = by_id.get(&id) {
                let dst = &mut list[idx];
                if ov.enabled.is_some() {
                    dst.enabled = ov.enabled;
                }
                if ov.entrypoint.is_some() {
                    dst.entrypoint = ov.entrypoint;
                }
                if ov.transcript_globs.is_some() {
                    dst.transcript_globs = ov.transcript_globs;
                }
                if ov.worktree_roots.is_some() {
                    dst.worktree_roots = ov.worktree_roots;
                }
                if let Some(ov_prof) = ov.profiler {
                    let dst_prof = dst.profiler.get_or_insert_with(RawProfiler::default);
                    if ov_prof.sqlite_db.is_some() {
                        dst_prof.sqlite_db = ov_prof.sqlite_db;
                    }
                }
                if let Some(ov_bak) = ov.backup {
                    let dst_bak = dst.backup.get_or_insert_with(RawBackup::default);
                    if ov_bak.sqlite_db.is_some() {
                        dst_bak.sqlite_db = ov_bak.sqlite_db;
                    }
                }
            } else {
                by_id.insert(id, list.len());
                list.push(ov);
            }
        }
    }
}

fn validate_registry(
    raw: RawRegistry,
    source: &'static str,
    base_path: PathBuf,
    overlay_path: Option<PathBuf>,
) -> Result<Registry> {
    let label = match &overlay_path {
        Some(ov) => format!("{} + {}", base_path.display(), ov.display()),
        None => base_path.display().to_string(),
    };
    let raw_core = raw
        .core
        .with_context(|| format!("{label}: missing required [core] table"))?;
    let mut exclude_paths = raw_core.exclude_paths.unwrap_or_default();
    if !exclude_paths.iter().any(|s| s == MANDATORY_SECRET_EXCLUDE) {
        exclude_paths.push(MANDATORY_SECRET_EXCLUDE.into());
    }
    let core = Core {
        transcript_globs: clean_strings(raw_core.transcript_globs.unwrap_or_default()),
        worktree_roots: clean_strings(raw_core.worktree_roots.unwrap_or_default()),
        exclude_paths: clean_strings(exclude_paths),
    };

    let mut seen = HashSet::new();
    let mut cockpits = Vec::new();
    for c in raw.cockpits.unwrap_or_default() {
        let id = c.id.trim().to_string();
        if id.is_empty() {
            bail!("{label}: cockpit entry has empty id");
        }
        if !seen.insert(id.clone()) {
            bail!("{label}: duplicate cockpit id \"{id}\"");
        }
        let enabled = c
            .enabled
            .with_context(|| format!("{label}: cockpits[{id}].enabled must be a boolean"))?;
        let entrypoint = c
            .entrypoint
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        let sqlite_db = c
            .profiler
            .and_then(|p| p.sqlite_db)
            .or_else(|| c.backup.and_then(|b| b.sqlite_db))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        cockpits.push(Cockpit {
            id,
            enabled,
            entrypoint,
            transcript_globs: clean_strings(c.transcript_globs.unwrap_or_default()),
            worktree_roots: clean_strings(c.worktree_roots.unwrap_or_default()),
            sqlite_db,
        });
    }

    Ok(Registry {
        source,
        base_path,
        overlay_path,
        core,
        cockpits,
    })
}

fn clean_strings(v: Vec<String>) -> Vec<String> {
    v.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Lexically normalizes `.` and `..` without hitting the filesystem,
/// preserving leading `..` components on relative paths.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => {
                    out.push(Component::ParentDir);
                }
            },
            other => out.push(other),
        }
    }
    out
}

/// Expands `~`, `$T3CODE_HOME` (for `~/.t3/...`), and `$BOARD_HOME` (for
/// `~/.local/share/agent-board/...` or `$BOARD_HOME/...`).
pub fn expand_path(raw: &str, env: &Env) -> PathBuf {
    let s = expand_path_str(raw, env);
    if s.is_empty() {
        return PathBuf::new();
    }
    normalize_lexical(Path::new(&s))
}

pub fn expand_path_str(raw: &str, env: &Env) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let home = env.home.to_string_lossy();
    let home = home.trim_end_matches('/');

    if let Some(t3) = env.t3code_home.as_deref() {
        let t3 = t3.trim_end_matches('/');
        if trimmed == "~/.t3" {
            return normalize_lexical(Path::new(t3))
                .to_string_lossy()
                .into_owned();
        }
        if let Some(rest) = trimmed.strip_prefix("~/.t3/") {
            return normalize_lexical(&Path::new(t3).join(rest))
                .to_string_lossy()
                .into_owned();
        }
    }

    if let Some(board) = env.board_home.as_deref() {
        let board = board.trim_end_matches('/');
        for prefix in ["~/.local/share/agent-board", "$BOARD_HOME", "${BOARD_HOME}"] {
            if trimmed == prefix {
                return normalize_lexical(Path::new(board))
                    .to_string_lossy()
                    .into_owned();
            }
            if let Some(rest) = trimmed.strip_prefix(&format!("{prefix}/")) {
                return normalize_lexical(&Path::new(board).join(rest))
                    .to_string_lossy()
                    .into_owned();
            }
        }
    } else {
        for prefix in ["$BOARD_HOME", "${BOARD_HOME}"] {
            let default_board = format!("{home}/.local/share/agent-board");
            if trimmed == prefix {
                return normalize_lexical(Path::new(&default_board))
                    .to_string_lossy()
                    .into_owned();
            }
            if let Some(rest) = trimmed.strip_prefix(&format!("{prefix}/")) {
                return normalize_lexical(&Path::new(&default_board).join(rest))
                    .to_string_lossy()
                    .into_owned();
            }
        }
    }

    if trimmed == "~" {
        return normalize_lexical(Path::new(home))
            .to_string_lossy()
            .into_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return normalize_lexical(&Path::new(home).join(rest))
            .to_string_lossy()
            .into_owned();
    }
    normalize_lexical(Path::new(trimmed))
        .to_string_lossy()
        .into_owned()
}

/// True when `candidate` is at or under any path in `excludes`.
fn is_excluded(candidate: &Path, excludes: &[String]) -> bool {
    if excludes.is_empty() {
        return false;
    }
    let norm = normalize_lexical(candidate);
    let cand_str = normalise_root(&norm.to_string_lossy());
    if excludes.iter().any(|ex| within(&cand_str, ex)) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(candidate) {
        let cs = normalise_root(&canon.to_string_lossy());
        if excludes.iter().any(|ex| within(&cs, ex)) {
            return true;
        }
    }
    false
}

/// Glob wildcard match for a single path segment (`*` and `?`).
fn segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Expands a filesystem glob supporting `*`, `?`, and recursive `**` segments,
/// skipping any path under `excludes`. Returns `(matched_files, unreadable_dirs)`.
pub fn expand_glob(pattern: &str, excludes: &[PathBuf]) -> (Vec<PathBuf>, u64) {
    let clean = pattern.replace('\\', "/");
    let is_abs = clean.starts_with('/');
    let segs: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return (Vec::new(), 0);
    }
    let ex_strs: Vec<String> = excludes
        .iter()
        .flat_map(|p| {
            let mut v = vec![normalise_root(&normalize_lexical(p).to_string_lossy())];
            if let Ok(c) = std::fs::canonicalize(p) {
                let cs = normalise_root(&c.to_string_lossy());
                if !v.contains(&cs) {
                    v.push(cs);
                }
            }
            v
        })
        .collect();

    let start = if is_abs {
        PathBuf::from("/")
    } else {
        PathBuf::from(".")
    };
    let mut matches: BTreeSet<PathBuf> = BTreeSet::new();
    let mut unreadable_dirs = 0u64;
    let mut visited_globstar: HashSet<(PathBuf, usize)> = HashSet::new();
    walk_glob(
        &start,
        &segs,
        0,
        &ex_strs,
        &mut visited_globstar,
        &mut matches,
        &mut unreadable_dirs,
    );
    (matches.into_iter().collect(), unreadable_dirs)
}

fn walk_glob(
    dir: &Path,
    segs: &[&str],
    idx: usize,
    excludes: &[String],
    visited_globstar: &mut HashSet<(PathBuf, usize)>,
    out: &mut BTreeSet<PathBuf>,
    unreadable_dirs: &mut u64,
) {
    if is_excluded(dir, excludes) {
        return;
    }
    let Some(&seg) = segs.get(idx) else {
        if dir.is_file() {
            out.insert(dir.to_path_buf());
        }
        return;
    };
    let is_last = idx + 1 == segs.len();

    if seg == "**" {
        let key = (
            std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()),
            idx,
        );
        if !visited_globstar.insert(key) {
            return;
        }
        // Match 0 directories.
        walk_glob(
            dir,
            segs,
            idx + 1,
            excludes,
            visited_globstar,
            out,
            unreadable_dirs,
        );
        // Match 1+ directories.
        let Ok(rd) = std::fs::read_dir(dir) else {
            if dir.exists() {
                *unreadable_dirs += 1;
            }
            return;
        };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() && !is_excluded(&p, excludes) {
                walk_glob(
                    &p,
                    segs,
                    idx,
                    excludes,
                    visited_globstar,
                    out,
                    unreadable_dirs,
                );
            }
        }
        return;
    }

    if !seg.contains('*') && !seg.contains('?') {
        let next = dir.join(seg);
        if is_excluded(&next, excludes) {
            return;
        }
        if is_last {
            if next.is_file() {
                out.insert(next);
            }
        } else if next.is_dir() {
            walk_glob(
                &next,
                segs,
                idx + 1,
                excludes,
                visited_globstar,
                out,
                unreadable_dirs,
            );
        }
        return;
    }

    if !dir.is_dir() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        *unreadable_dirs += 1;
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !segment_matches(seg, name) || is_excluded(&p, excludes) {
            continue;
        }
        if is_last {
            if p.is_file() {
                out.insert(p);
            }
        } else if p.is_dir() {
            walk_glob(
                &p,
                segs,
                idx + 1,
                excludes,
                visited_globstar,
                out,
                unreadable_dirs,
            );
        }
    }
}

/// Matches a session's working directory against the target `--project` root,
/// including git worktrees under configured `worktree_roots` when `--project`
/// is a main git repository checkout.
#[derive(Debug, Clone)]
pub struct ProjectMatcher {
    root: String,
    git_worktrees_dir: Option<String>,
    git_worktrees_dir_canon: Option<String>,
    remote_slug: Option<String>,
    worktree_roots: Vec<String>,
}

impl ProjectMatcher {
    pub fn new(root: &str, worktree_roots: &[PathBuf]) -> Self {
        let root_path = Path::new(root);
        // Only expand worktrees when `root` is a main git repository checkout
        // (`.git` is a directory). When the user passes a specific worktree as
        // `--project`, stay scoped to that worktree.
        let dot_git = root_path.join(".git");
        let (git_worktrees_dir, git_worktrees_dir_canon, remote_slug) = if dot_git.is_dir() {
            let wt = dot_git.join("worktrees");
            let wt_str = normalise_root(&wt.to_string_lossy());
            let wt_canon = std::fs::canonicalize(&dot_git)
                .ok()
                .map(|c| normalise_root(&c.join("worktrees").to_string_lossy()));
            let slug = read_origin_slug(&dot_git.join("config"));
            (Some(wt_str), wt_canon, slug)
        } else {
            (None, None, None)
        };
        let worktree_roots = worktree_roots
            .iter()
            .map(|p| normalise_root(&normalize_lexical(p).to_string_lossy()))
            .filter(|s| !s.is_empty() && s != "/")
            .collect();
        Self {
            root: normalise_root(root),
            git_worktrees_dir,
            git_worktrees_dir_canon,
            remote_slug,
            worktree_roots,
        }
    }

    /// True when `cwd` belongs to this project directly or via a worktree of
    /// this repository under one of `worktree_roots`.
    pub fn matches(&self, cwd: &str) -> bool {
        let norm = normalise_root(cwd);
        if within(&norm, &self.root) {
            return true;
        }
        if self.git_worktrees_dir.is_none() {
            return false;
        }
        for wr in &self.worktree_roots {
            let Some(rest) = norm.strip_prefix(wr).and_then(|r| r.strip_prefix('/')) else {
                continue;
            };
            let mut comps = rest.split('/');
            let Some(first) = comps.next() else {
                continue;
            };
            let second = comps.next();
            // 1. Canonical host-owner-repo slug match on `<wr>/<slug>/<wt>`
            //    (works even after the ephemeral worktree directory has been deleted).
            if second.is_some()
                && let Some(slug) = &self.remote_slug
                && first.eq_ignore_ascii_case(slug)
            {
                return true;
            }
            // 2. Live worktree `.git` file pointing into `<root>/.git/worktrees/...`,
            //    supporting both one-level `<wr>/<wt>` and two-level `<wr>/<repo>/<wt>`.
            let one_level = Path::new(wr).join(first);
            if self.points_to_repo_git(&one_level) {
                return true;
            }
            if let Some(wt_dir) = second {
                let two_level = one_level.join(wt_dir);
                if self.points_to_repo_git(&two_level) {
                    return true;
                }
            }
        }
        false
    }

    fn points_to_repo_git(&self, wt_path: &Path) -> bool {
        let git_file = wt_path.join(".git");
        let Ok(text) = std::fs::read_to_string(&git_file) else {
            return false;
        };
        let Some(raw) = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))
            .map(str::trim)
        else {
            return false;
        };
        let resolved = if Path::new(raw).is_absolute() {
            normalize_lexical(Path::new(raw))
        } else {
            normalize_lexical(&wt_path.join(raw))
        };
        let res_str = normalise_root(&resolved.to_string_lossy());
        if self
            .git_worktrees_dir
            .as_deref()
            .is_some_and(|w| within(&res_str, w))
        {
            return true;
        }
        if let Ok(canon) = std::fs::canonicalize(&resolved) {
            let cs = normalise_root(&canon.to_string_lossy());
            if self
                .git_worktrees_dir_canon
                .as_deref()
                .is_some_and(|w| within(&cs, w))
            {
                return true;
            }
        }
        false
    }
}

/// Parses `[remote "origin"]` `url = ...` from a `.git/config` file into a
/// canonical `host-owner-repo` slug (e.g. `github.com-syz51-agent-board`).
pub fn read_origin_slug(git_config: &Path) -> Option<String> {
    let text = std::fs::read_to_string(git_config).ok()?;
    let mut in_origin = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_origin = trimmed == "[remote \"origin\"]";
            continue;
        }
        if in_origin
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == "url"
        {
            return remote_url_slug(v.trim());
        }
    }
    None
}

/// Converts a git remote URL (`git@github.com:org/repo.git` or
/// `https://github.com/org/repo.git`) to `github.com-org-repo`.
pub fn remote_url_slug(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let (host, path) = if let Some(rest) = url.split_once("://").map(|(_, r)| r) {
        let (auth, path) = rest.split_once('/')?;
        let host = auth.rsplit('@').next()?.split(':').next()?;
        (host, path)
    } else if let Some((auth, path)) = url.split_once(':') {
        let host = auth.rsplit('@').next()?;
        (host, path)
    } else {
        return None;
    };
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if host.is_empty() || parts.len() < 2 {
        return None;
    }
    let owner = parts[parts.len() - 2];
    let repo = parts[parts.len() - 1];
    Some(format!("{host}-{owner}-{repo}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env(home: &Path) -> Env {
        Env {
            home: home.to_path_buf(),
            ..Env::default()
        }
    }

    #[test]
    fn fallback_when_config_absent_uses_core_and_board_home() {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = test_env(tmp.path());
        env.board_home = Some("/custom/board".into());

        let reg = Registry::load(None, &env).unwrap();
        assert_eq!(reg.source, "fallback");
        let globs = reg.active_transcript_globs(&env);
        let expanded: Vec<&str> = globs.iter().map(|g| g.expanded_pattern.as_str()).collect();
        assert!(expanded.iter().any(|p| {
            p.ends_with(".gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl")
        }));
        assert!(expanded.contains(&"/custom/board/state/transcripts/**/*.jsonl"));
        assert!(
            expanded
                .iter()
                .any(|p| p.ends_with("Library/Application Support/orca/agy-sessions/*/brain/*/.system_generated/logs/transcript.jsonl"))
        );
        assert_eq!(
            reg.default_t3_db(&env),
            Some(tmp.path().join(".t3/userdata/statev2.sqlite"))
        );
    }

    #[test]
    fn loads_registry_merges_overlay_and_respects_enabled_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(".config/agents/cockpit-paths.toml");
        let local = tmp
            .path()
            .join(".local/state/agents/cockpit-paths.local.toml");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();

        std::fs::write(
            &cfg,
            r#"
schema_version = 1

[core]
transcript_globs = [
  "~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl",
  "~/.local/share/agent-board/state/transcripts/**/*.jsonl",
]
worktree_roots = ["~/.local/share/agent-board/worktrees"]

[[cockpits]]
id = "t3"
enabled = true
entrypoint = "t3-code"
transcript_globs = ["~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain/*/.system_generated/logs/transcript.jsonl"]
[cockpits.profiler]
sqlite_db = "~/.t3/userdata/statev2.sqlite"

[[cockpits]]
id = "orca"
enabled = false
entrypoint = "orca"
transcript_globs = ["~/.orca/sessions/**/*.jsonl"]
"#,
        )
        .unwrap();

        let env = test_env(tmp.path());
        let reg = Registry::load(None, &env).unwrap();
        assert_eq!(reg.source, "file");
        assert_eq!(reg.enabled_cockpit_ids(), vec!["t3"]);
        assert_eq!(
            reg.default_t3_db(&env),
            Some(tmp.path().join(".t3/userdata/statev2.sqlite"))
        );
        let globs = reg.active_transcript_globs(&env);
        assert!(!globs.iter().any(|g| g.entrypoint == "orca"));

        // Local overlay disables t3 and enables orca without touching base config.
        std::fs::write(
            &local,
            r#"
schema_version = 1

[[cockpits]]
id = "t3"
enabled = false

[[cockpits]]
id = "orca"
enabled = true
"#,
        )
        .unwrap();
        let reg = Registry::load(None, &env).unwrap();
        assert_eq!(reg.enabled_cockpit_ids(), vec!["orca"]);
        assert_eq!(reg.default_t3_db(&env), None);
        let globs = reg.active_transcript_globs(&env);
        assert!(
            globs
                .iter()
                .any(|g| g.entrypoint == "orca" && g.raw_pattern.contains("agy-sessions"))
        );
        assert!(!globs.iter().any(|g| g.entrypoint == "t3-code"));
    }

    #[test]
    fn expand_glob_handles_wildcards_globstar_spaces_and_excludes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let orca = root.join(
            "Library/Application Support/orca/agy-sessions/abc123/brain/11111111-1111-1111-1111-111111111111/.system_generated/logs/transcript.jsonl",
        );
        let ab1 = root.join("transcripts/run-1.jsonl");
        let ab2 = root.join("transcripts/nested/sub/run-2.jsonl");
        let secret = root.join("transcripts/secrets/run-secret.jsonl");
        for p in [&orca, &ab1, &ab2, &secret] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "{}\n").unwrap();
        }

        let (found_orca, _) = expand_glob(
            &format!(
                "{}/Library/Application Support/orca/agy-sessions/*/brain/*/.system_generated/logs/transcript.jsonl",
                root.display()
            ),
            &[],
        );
        assert_eq!(found_orca, vec![orca]);

        let (found_ab, _) = expand_glob(
            &format!("{}/transcripts/**/*.jsonl", root.display()),
            &[root.join("transcripts/secrets")],
        );
        assert_eq!(
            found_ab,
            vec![ab2, ab1]
                .into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn remote_url_slug_parses_ssh_and_https() {
        assert_eq!(
            remote_url_slug("git@github.com:syz51/agent-board.git").as_deref(),
            Some("github.com-syz51-agent-board")
        );
        assert_eq!(
            remote_url_slug("https://github.com/syz51/agentprof.git").as_deref(),
            Some("github.com-syz51-agentprof")
        );
        assert_eq!(
            remote_url_slug("ssh://git@github.com/syz51/dotfiles").as_deref(),
            Some("github.com-syz51-dotfiles")
        );
    }

    #[test]
    fn project_matcher_matches_direct_slug_and_live_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git/worktrees/t3-abc")).unwrap();
        std::fs::write(
            repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:syz51/demo.git\n",
        )
        .unwrap();
        let wt_root = tmp.path().join("worktrees");
        let live_wt = wt_root.join("demo/t3-abc");
        std::fs::create_dir_all(&live_wt).unwrap();
        std::fs::write(
            live_wt.join(".git"),
            format!("gitdir: {}\n", repo.join(".git/worktrees/t3-abc").display()),
        )
        .unwrap();

        // Live one-level worktree `<wr>/<wt>` (and a subdir inside it).
        let one_level_wt = wt_root.join("flat-wt");
        std::fs::create_dir_all(&one_level_wt).unwrap();
        std::fs::write(
            one_level_wt.join(".git"),
            format!("gitdir: {}\n", repo.join(".git/worktrees/t3-abc").display()),
        )
        .unwrap();

        let m = ProjectMatcher::new(&repo.to_string_lossy(), std::slice::from_ref(&wt_root));
        assert!(m.matches(&repo.to_string_lossy()));
        assert!(m.matches(&repo.join("sub").to_string_lossy()));
        // Deleted agent-board worktree matched via canonical host-owner-repo slug.
        assert!(
            m.matches(
                &wt_root
                    .join("github.com-syz51-demo/run-999")
                    .to_string_lossy()
            )
        );
        // Live two-level T3 worktree matched via `.git` gitdir pointer.
        assert!(m.matches(&live_wt.to_string_lossy()));
        // Live one-level worktree and subdirectory matched via `.git` gitdir pointer.
        assert!(m.matches(&one_level_wt.to_string_lossy()));
        assert!(m.matches(&one_level_wt.join("src").to_string_lossy()));
        // Unrelated repo must NOT match.
        assert!(
            !m.matches(
                &wt_root
                    .join("github.com-syz51-other/run-111")
                    .to_string_lossy()
            )
        );
    }

    #[test]
    fn normalize_lexical_preserves_leading_parent_dirs() {
        assert_eq!(
            normalize_lexical(Path::new("../foo/bar/../cockpit-paths.toml")),
            PathBuf::from("../foo/cockpit-paths.toml")
        );
        assert_eq!(
            normalize_lexical(Path::new("../../a/b")),
            PathBuf::from("../../a/b")
        );
        assert_eq!(normalize_lexical(Path::new("/a/../b")), PathBuf::from("/b"));
        assert_eq!(normalize_lexical(Path::new("/../b")), PathBuf::from("/b"));
    }
}
