//! Antigravity / Gemini 4 Neon & headless ACP transcripts:
//! - Native brain transcripts (`<brain>/<uuid>/.system_generated/logs/transcript.jsonl`)
//!   discovered via `cockpit-paths.toml` (`[core]` + enabled `[[cockpits]]`), fallback
//!   defaults (`~/.gemini/antigravity-cli/brain`, Orca `agy-sessions`, T3), or
//!   `--antigravity-dir`.
//! - Sibling `conversation_summaries.db` workspace/title/parent metadata.
//! - Headless ACP JSON-RPC transcripts (`$BOARD_HOME/state/transcripts/**/*.jsonl`, etc.).
//! - Child transcripts referenced by `invoke_subagent` `conversationId`s and
//!   `run_workflow` task logs / outputs.
//! - Rotated-log reconstruction from T3 `orchestration_v2_projection_turn_items`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use jiff::tz::TimeZone;
use serde::Deserialize;
use serde_json::Value;

use crate::claude::classify_web_error;
use crate::cockpit::{self, TranscriptGlob};
use crate::detect::Trace;
use crate::pricing::{Pricing, RequestCost};
use crate::session::{
    Acc, CACHE_BUST_IDLE_GAP_SECS, CACHE_BUST_SPIKE_THRESHOLD, CacheBusts, Reads, Session, Spawn,
    Tokens, ToolBatching, Transcript, classify_system_message_trigger, classify_turn_trigger,
    parse_antigravity_message, unwrap_system_message,
};
use crate::t3::{self, TurnItem};
use crate::util::{
    day, display_path, host_of, is_uuid_bytes, normalise_root, parse_ts, resolve_path, shell_read,
    tilde,
};

const TRANSCRIPT_REL: &str = ".system_generated/logs/transcript.jsonl";

/// Metadata for a conversation loaded from a sibling `conversation_summaries.db`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationSummary {
    pub title: Option<String>,
    pub workspace_paths: Vec<String>,
    pub parent_id: Option<String>,
    pub nesting_depth: Option<u64>,
}

/// One indexed Antigravity brain `transcript.jsonl`.
#[derive(Debug, Clone)]
pub struct BrainEntry {
    pub path: PathBuf,
    pub client: Option<String>,
    pub summary: Option<ConversationSummary>,
}

/// One indexed headless ACP JSON-RPC transcript file (e.g. `agent-board` `run-*.jsonl`).
#[derive(Debug, Clone)]
pub struct AcpFile {
    pub path: PathBuf,
    pub client: String,
}

/// Index of Antigravity conversation UUIDs and headless ACP transcript files.
#[derive(Default, Debug)]
pub struct Index {
    pub transcripts: BTreeMap<String, BrainEntry>,
    pub acp_files: Vec<AcpFile>,
    pub unreadable_dirs: u64,
}

impl Index {
    pub fn is_empty(&self) -> bool {
        self.transcripts.is_empty() && self.acp_files.is_empty()
    }

    /// Scans an explicit `--antigravity-dir` root. Supports:
    /// - `<root>/<hash>/antigravity-acp/brain/<uuid>/.system_generated/logs/transcript.jsonl`
    /// - `<root>/antigravity-acp/brain/<uuid>/.system_generated/logs/transcript.jsonl`
    /// - `<root>/<hash>/brain/<uuid>/.system_generated/logs/transcript.jsonl` (Orca `agy-sessions`)
    /// - `<root>/brain/<uuid>/.system_generated/logs/transcript.jsonl` (`~/.gemini/antigravity-cli`)
    /// - `<root>/<uuid>/.system_generated/logs/transcript.jsonl` (direct `brain/` dir)
    /// - `<root>/*.jsonl` (direct headless ACP transcript dir)
    pub fn build(root: &Path) -> Self {
        let mut idx = Index::default();
        if !root.is_dir() {
            return idx;
        }
        let mut summary_cache: HashMap<PathBuf, Option<HashMap<String, ConversationSummary>>> =
            HashMap::new();
        for sub in ["antigravity-acp/brain", "brain"] {
            let direct_brain = root.join(sub);
            if direct_brain.is_dir() {
                idx.scan_brain(&direct_brain, None, &mut summary_cache);
            }
        }
        let Ok(rd) = std::fs::read_dir(root) else {
            idx.unreadable_dirs += 1;
            return idx;
        };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for entry in entries {
            if entry.is_file() && entry.extension().is_some_and(|e| e == "jsonl") {
                idx.acp_files.push(AcpFile {
                    path: entry,
                    client: "agent-board".into(),
                });
                continue;
            }
            if !entry.is_dir() {
                continue;
            }
            let acp_brain = entry.join("antigravity-acp/brain");
            if acp_brain.is_dir() {
                idx.scan_brain(&acp_brain, None, &mut summary_cache);
                continue;
            }
            let hash_brain = entry.join("brain");
            if hash_brain.is_dir() {
                idx.scan_brain(&hash_brain, None, &mut summary_cache);
                continue;
            }
            let direct = entry.join(TRANSCRIPT_REL);
            if direct.is_file()
                && let Some(uuid) = entry.file_name().and_then(|n| n.to_str())
            {
                let summary = idx.lookup_summary(root, uuid, &mut summary_cache);
                idx.transcripts
                    .entry(uuid.to_string())
                    .or_insert(BrainEntry {
                        path: direct,
                        client: None,
                        summary,
                    });
            }
        }
        idx
    }

    /// Discovers transcripts by expanding active `cockpit-paths.toml` (or
    /// fallback) globs while skipping `excludes`.
    pub fn from_globs(globs: &[TranscriptGlob], excludes: &[PathBuf]) -> Self {
        let mut idx = Index::default();
        let mut summary_cache: HashMap<PathBuf, Option<HashMap<String, ConversationSummary>>> =
            HashMap::new();
        let mut seen_acp: HashSet<PathBuf> = HashSet::new();
        for g in globs {
            let (files, unreadable) = cockpit::expand_glob(&g.expanded_pattern, excludes);
            idx.unreadable_dirs += unreadable;
            for file in files {
                if let Some((brain_dir, conv_id)) = brain_layout_of(&file) {
                    let summary = idx.lookup_summary(&brain_dir, &conv_id, &mut summary_cache);
                    idx.transcripts.entry(conv_id).or_insert(BrainEntry {
                        path: file,
                        client: Some(g.entrypoint.clone()),
                        summary,
                    });
                } else {
                    let canon = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
                    if seen_acp.insert(canon) {
                        idx.acp_files.push(AcpFile {
                            path: file,
                            client: g.entrypoint.clone(),
                        });
                    }
                }
            }
        }
        idx
    }

    fn scan_brain(
        &mut self,
        brain: &Path,
        client: Option<&str>,
        summary_cache: &mut HashMap<PathBuf, Option<HashMap<String, ConversationSummary>>>,
    ) {
        let Ok(rd) = std::fs::read_dir(brain) else {
            self.unreadable_dirs += 1;
            return;
        };
        let mut dirs: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let tr = dir.join(TRANSCRIPT_REL);
            if tr.is_file()
                && let Some(uuid) = dir.file_name().and_then(|n| n.to_str())
            {
                let summary = self.lookup_summary(brain, uuid, summary_cache);
                self.transcripts
                    .entry(uuid.to_string())
                    .or_insert(BrainEntry {
                        path: tr,
                        client: client.map(str::to_string),
                        summary,
                    });
            }
        }
    }

    fn lookup_summary(
        &mut self,
        brain_dir: &Path,
        conv_id: &str,
        cache: &mut HashMap<PathBuf, Option<HashMap<String, ConversationSummary>>>,
    ) -> Option<ConversationSummary> {
        let entry = cache
            .entry(brain_dir.to_path_buf())
            .or_insert_with(|| load_conversation_summaries(brain_dir));
        entry.as_ref().and_then(|m| m.get(conv_id).cloned())
    }
}

/// If `path` is `<brain>/<conv-id>/.system_generated/logs/transcript.jsonl`,
/// returns `(brain_dir, conv_id)`.
fn brain_layout_of(path: &Path) -> Option<(PathBuf, String)> {
    if path.file_name().and_then(|n| n.to_str()) != Some("transcript.jsonl") {
        return None;
    }
    let logs = path.parent()?;
    if logs.file_name().and_then(|n| n.to_str()) != Some("logs") {
        return None;
    }
    let sysgen = logs.parent()?;
    if sysgen.file_name().and_then(|n| n.to_str()) != Some(".system_generated") {
        return None;
    }
    let conv_dir = sysgen.parent()?;
    let conv_id = conv_dir.file_name()?.to_str()?.to_string();
    let brain_dir = conv_dir.parent()?.to_path_buf();
    Some((brain_dir, conv_id))
}

/// Normalizes a `file://...` URI or absolute path into a plain absolute path.
fn normalize_uri_or_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = if let Some(rest) = trimmed.strip_prefix("file://") {
        let decoded = t3::percent_decode(rest);
        if decoded.starts_with('/') {
            decoded
        } else {
            return None;
        }
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        return None;
    };
    Some(normalise_root(&path))
}

fn parse_workspace_uris(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
        return list
            .iter()
            .filter_map(|s| normalize_uri_or_path(s))
            .collect();
    }
    normalize_uri_or_path(trimmed).into_iter().collect()
}

/// Loads `conversation_summaries` metadata from `<brain>/../conversation_summaries.db`
/// when present. Returns `None` if no readable database exists.
pub fn load_conversation_summaries(
    brain_dir: &Path,
) -> Option<HashMap<String, ConversationSummary>> {
    let db_path = brain_dir.parent()?.join("conversation_summaries.db");
    if !db_path.is_file() {
        return None;
    }
    let (conn, _) = crate::codex::open_ro(&db_path).ok()?;
    let mut cols: HashSet<String> = HashSet::new();
    {
        let mut st = conn
            .prepare("PRAGMA table_info(conversation_summaries)")
            .ok()?;
        let rows = st.query_map([], |r| r.get::<_, String>(1)).ok()?;
        for col in rows.flatten() {
            cols.insert(col);
        }
    }
    if !cols.contains("conversation_id") || !cols.contains("workspace_uris") {
        return None;
    }
    let title_expr = if cols.contains("title") {
        "title"
    } else {
        "''"
    };
    let parent_expr = if cols.contains("parent_conversation_id") {
        "parent_conversation_id"
    } else {
        "''"
    };
    let spawner_expr = if cols.contains("spawner_conversation_id") {
        "spawner_conversation_id"
    } else {
        "''"
    };
    let depth_expr = if cols.contains("nesting_depth") {
        "nesting_depth"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT conversation_id, {title_expr}, workspace_uris, {parent_expr}, {spawner_expr}, {depth_expr} FROM conversation_summaries"
    );
    let mut st = conn.prepare(&sql).ok()?;
    let mut map = HashMap::new();
    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        })
        .ok()?;
    for row in rows.flatten() {
        let (conv_id, title, uris, parent, spawner, depth) = row;
        if conv_id.is_empty() {
            continue;
        }
        let parent_id = parent
            .filter(|s| !s.trim().is_empty() && s.trim() != conv_id)
            .or_else(|| spawner.filter(|s| !s.trim().is_empty() && s.trim() != conv_id));
        let nesting_depth = depth.and_then(|d| (d > 0).then_some(d as u64));
        map.insert(
            conv_id,
            ConversationSummary {
                title: title.filter(|s| !s.trim().is_empty()),
                workspace_paths: uris
                    .as_deref()
                    .map(parse_workspace_uris)
                    .unwrap_or_default(),
                parent_id,
                nesting_depth,
            },
        );
    }
    Some(map)
}

#[derive(Deserialize, Default)]
struct CwdProbe {
    #[serde(rename = "type")]
    kind: Option<String>,
    cwd: Option<String>,
    working_directory: Option<String>,
    workspace: Option<String>,
    workspace_uri: Option<String>,
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

fn line_may_carry_cwd(line: &str) -> bool {
    line.contains("\"USER_INPUT\"")
        || line.contains("\"SYSTEM_MESSAGE\"")
        || line.contains("\"cwd\"")
        || line.contains("\"Cwd\"")
        || line.contains("\"working_directory\"")
        || line.contains("\"workspace\"")
        || line.contains("\"workspace_uri\"")
}

fn probe_cwd_line(line: &str, fallback_tool_cwd: &mut Option<String>) -> Option<String> {
    if line.trim().is_empty() || !line_may_carry_cwd(line) {
        return None;
    }
    let Ok(r) = serde_json::from_str::<CwdProbe>(line) else {
        return None;
    };
    for cand in [
        r.cwd.as_deref(),
        r.working_directory.as_deref(),
        r.workspace.as_deref(),
        r.workspace_uri.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(p) = normalize_uri_or_path(cand) {
            return Some(p);
        }
    }
    if matches!(r.kind.as_deref(), Some("USER_INPUT" | "SYSTEM_MESSAGE"))
        && let Some(content) = r.content.as_deref()
        && let Some(p) = extract_cwd_from_prompt(content)
    {
        return Some(p);
    }
    if fallback_tool_cwd.is_none() && r.kind.as_deref() == Some("PLANNER_RESPONSE") {
        for tc in &r.tool_calls {
            if let Some(p) =
                arg_str(tc.args.as_ref(), &["Cwd", "cwd"]).and_then(|s| normalize_uri_or_path(&s))
            {
                *fallback_tool_cwd = Some(p);
                break;
            }
        }
    }
    None
}

/// Extracts an explicit session working directory from an Antigravity
/// `transcript.jsonl` when `conversation_summaries.db` is absent or lacks the
/// conversation. Checks only strong cwd signals (record cwd fields, prompt
/// `Command Working Directory:` / `Active Workspaces:` / `<RULE[...]>`, or
/// explicit `Cwd` tool args) so file reads of another project never trigger
/// cross-project misattribution.
#[cfg(test)]
pub fn extract_transcript_cwd(text: &str) -> Option<String> {
    let mut fallback_tool_cwd: Option<String> = None;
    for line in text.lines() {
        if let Some(p) = probe_cwd_line(line, &mut fallback_tool_cwd) {
            return Some(p);
        }
    }
    fallback_tool_cwd
}

/// Streaming variant of [`extract_transcript_cwd`] that scans a file line by
/// line and skips JSON deserialization on non-candidate lines (such as large
/// `GENERIC` tool outputs).
pub fn extract_transcript_cwd_file(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut fallback_tool_cwd: Option<String> = None;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        if let Some(p) = probe_cwd_line(&line, &mut fallback_tool_cwd) {
            return Some(p);
        }
    }
    fallback_tool_cwd
}

fn extract_cwd_from_prompt(content: &str) -> Option<String> {
    let mut lines = content.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command Working Directory:") {
            let val = rest.trim();
            if let Some(p) = normalize_uri_or_path(val) {
                return Some(p);
            }
            if let Some(next) = lines.peek()
                && let Some(p) = normalize_uri_or_path(next.trim())
            {
                return Some(p);
            }
        } else if trimmed == "Active Workspaces:"
            && let Some(next) = lines.peek()
            && let Some(rest) = next.trim().strip_prefix('-')
            && let Some(p) = normalize_uri_or_path(rest.trim())
        {
            return Some(p);
        }
        if let Some(start) = trimmed.find("<RULE[/") {
            let tail = &trimmed[start + "<RULE[".len()..];
            if let Some(end) = tail.find("]>") {
                let inner = &tail[..end];
                for suffix in ["/AGENTS.md", "/CLAUDE.md", "/GEMINI.md"] {
                    if let Some(dir) = inner.strip_suffix(suffix)
                        && let Some(p) = normalize_uri_or_path(dir)
                    {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub files: u64,
    pub lines: u64,
    pub bad_lines: u64,
    pub invalid_utf8_lines: u64,
    pub unreadable_files: u64,
}

/// Optional user-configured billing policy for Antigravity sessions, since
/// Antigravity transcripts carry no per-session billing/plan metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BillingPolicy {
    pub mode: Option<String>,
    pub plan_type: Option<String>,
    pub basis: Option<String>,
}

fn apply_billing(s: &mut Session, policy: &BillingPolicy) {
    match policy.mode.as_deref() {
        Some(mode) if mode != "unknown" => {
            s.billing.mode = mode.to_string();
            s.billing.plan_type = policy.plan_type.clone();
            s.billing.basis = policy
                .basis
                .clone()
                .unwrap_or_else(|| "configured antigravity billing policy".into());
        }
        _ => {
            s.billing.mode = "unknown".into();
            s.billing.plan_type = None;
            s.billing.basis = "antigravity transcripts carry no billing mode".into();
        }
    }
}

pub struct Ctx<'a> {
    pub pricing: &'a Pricing,
    pub tz: &'a TimeZone,
    pub include_titles: bool,
    pub large_output_chars: u64,
    pub context_ratio: f64,
    pub archive: &'a crate::archive::Config,
    pub billing: &'a BillingPolicy,
}

/// Session-level metadata known from T3, `conversation_summaries.db`, an ACP
/// transcript, or a parent's `invoke_subagent`.
#[derive(Debug, Clone)]
pub struct Meta {
    pub raw_cwd: Option<String>,
    pub role: String,
    pub parent_id: Option<String>,
    pub spawn: Option<Spawn>,
    pub match_basis: String,
    pub title: Option<String>,
    pub client: Option<String>,
}

/// Child conversation spawned by an `invoke_subagent` or `run_workflow` tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpawn {
    pub conversation_id: String,
    pub mechanism: String,
    pub agent_type: Option<String>,
    pub raw_cwd: Option<String>,
}

pub struct Parsed {
    pub session: Session,
    pub trace: Trace,
    pub children: Vec<ChildSpawn>,
}

#[derive(Deserialize, Default)]
struct Rec {
    source: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    status: Option<String>,
    created_at: Option<String>,
    model: Option<String>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
    content: Option<String>,
    error: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

#[derive(Deserialize, Default)]
struct ToolCall {
    name: Option<String>,
    args: Option<serde_json::Map<String, Value>>,
}

struct PendingCall {
    name: String,
    ts: Option<i64>,
    url: Option<String>,
    read: bool,
    query: bool,
    subagent_type: Option<String>,
    workflow_cwd: Option<String>,
}

/// Splits an optional trailing reasoning-effort suffix (`-minimal`, `-low`,
/// `-medium`, `-high`, `-xhigh`) off an Antigravity model string.
pub fn split_model_effort(model: &str) -> (String, Option<String>) {
    for suffix in ["minimal", "low", "medium", "high", "xhigh"] {
        if let Some(base) = model.strip_suffix(&format!("-{suffix}"))
            && !base.is_empty()
        {
            return (base.to_string(), Some(suffix.to_string()));
        }
    }
    (model.to_string(), None)
}

/// Decodes a `tool_calls[].args` value. Antigravity transcripts serialize each
/// arg value as a JSON-encoded string (e.g. `"\"/path\""` or `"5000"`), while
/// turn items or synthetic fixtures may store plain JSON values.
pub fn decode_arg_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            if s.starts_with('"')
                && s.ends_with('"')
                && s.len() >= 2
                && let Ok(unquoted) = serde_json::from_str::<String>(s)
            {
                return Some(unquoted);
            }
            Some(s.clone())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn decode_arg_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(_) => decode_arg_str(v)?.parse::<u64>().ok(),
        _ => None,
    }
}

fn arg_str(args: Option<&serde_json::Map<String, Value>>, keys: &[&str]) -> Option<String> {
    let args = args?;
    for k in keys {
        if let Some(v) = args.get(*k)
            && let Some(s) = decode_arg_str(v)
        {
            return Some(s);
        }
    }
    None
}

fn arg_u64(args: Option<&serde_json::Map<String, Value>>, keys: &[&str]) -> Option<u64> {
    let args = args?;
    for k in keys {
        if let Some(v) = args.get(*k)
            && let Some(n) = decode_arg_u64(v)
        {
            return Some(n);
        }
    }
    None
}

/// Range key for `read_file` / `view_file` / turn-item `Read`, matching
/// Claude `Read` and `sed -n 'a,bp'` keys (`whole` or `lines a-b`).
pub fn read_range(args: Option<&serde_json::Map<String, Value>>) -> String {
    let start = arg_u64(args, &["StartLine", "start_line", "offset"]);
    let end = arg_u64(args, &["EndLine", "end_line"]);
    let limit = arg_u64(args, &["limit"]);
    let byte_offset = arg_u64(args, &["ByteOffset", "byte_offset"]);
    if byte_offset.is_none() {
        if let (Some(a), Some(b)) = (start, end)
            && b >= a
        {
            return format!("lines {a}-{b}");
        }
        if let Some(n) = limit.filter(|&n| n > 0) {
            let a = start.unwrap_or(1).max(1);
            return format!("lines {a}-{}", a.saturating_add(n - 1));
        }
    }
    match (start, end, byte_offset) {
        (None, None, None) => "whole".into(),
        (s, e, b) => format!(
            "start {} end {} byte_offset {}",
            s.map(|v| v.to_string()).unwrap_or_default(),
            e.map(|v| v.to_string()).unwrap_or_default(),
            b.map(|v| v.to_string()).unwrap_or_default(),
        ),
    }
}

/// Extracts `"conversationId": "<uuid>"` from an `invoke_subagent` result body.
pub fn extract_subagent_conversation_id(content: &str) -> Option<String> {
    let idx = content.find("\"conversationId\"")?;
    let rest = &content[idx + "\"conversationId\"".len()..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let id = &rest[..end];
    if !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        Some(id.to_string())
    } else {
        None
    }
}

fn is_safe_task_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_safe_log_filename(s: &str) -> bool {
    s.strip_suffix(".log").is_some_and(is_safe_task_name)
}

fn is_valid_task_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/'))
}

fn is_workflow_agent_status(s: &str) -> bool {
    let head = s.trim().split(',').next().unwrap_or("").trim();
    matches!(
        head,
        "done"
            | "error"
            | "running"
            | "failed"
            | "cancelled"
            | "canceled"
            | "killed"
            | "timeout"
            | "timed out"
            | "stopped"
    )
}

fn preceding_path_segment(prefix: &str) -> &str {
    let trimmed = prefix.trim_end_matches('/');
    trimmed
        .rsplit_once(['/', '\\'])
        .map_or(trimmed, |(_, seg)| seg)
}

/// Extracts `(conversation_id, agent_type)` pairs from `run_workflow` logs or
/// result text (`- [agent:<type>] <role>: <status> (<uuid>)[: <result>]`).
/// Stops at a top-level `Output:` header so script stdout cannot inject fake
/// child agents.
pub fn extract_workflow_children(text: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim_end() == "Output:" {
            break;
        }
        let trimmed = line.trim_start();
        let Some(after) = trimmed.strip_prefix("- [agent:") else {
            continue;
        };
        let Some((raw_type, rest)) = after.split_once(']') else {
            continue;
        };
        let agent_type = (!raw_type.is_empty()
            && raw_type
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/')))
        .then(|| raw_type.to_string());
        let bytes = rest.as_bytes();
        let mut offset = 0;
        while let Some(rel) = rest[offset..].find(" (") {
            let open = offset + rel;
            let uuid_start = open + 2;
            let uuid_end = uuid_start + 36;
            if uuid_end < bytes.len()
                && bytes[uuid_end] == b')'
                && rest[..open]
                    .rsplit_once(": ")
                    .is_some_and(|(_, status)| is_workflow_agent_status(status))
                && is_uuid_bytes(&bytes[uuid_start..uuid_end])
                && bytes
                    .get(uuid_end + 1)
                    .is_none_or(|&b| b == b':' || b.is_ascii_whitespace())
            {
                // All 36 bytes are ASCII hex/hyphens, so uuid_start..uuid_end is valid UTF-8.
                out.push((rest[uuid_start..uuid_end].to_string(), agent_type));
                break;
            }
            offset = open + 2;
        }
    }
    out
}

/// Extracts the task id from a backgrounded tool result
/// (`Tool is running as a background task with task id: <conv>/task-<n>`).
pub fn extract_background_task_id(body: &str) -> Option<String> {
    for line in body.lines() {
        if line.trim_end() == "Output:" {
            break;
        }
        if let Some(rest) = line
            .trim_start()
            .strip_prefix("Tool is running as a background task with task id:")
        {
            let tid = rest.trim();
            if is_valid_task_id(tid) {
                return Some(tid.to_string());
            }
        }
    }
    None
}

/// Extracts a safe `.log` filename under `<conv_id>/.system_generated/tasks/`
/// from a background-task header line before any `Output:` section.
fn extract_task_log_filename(body: &str, conv_id: &str) -> Option<String> {
    const NEEDLE: &str = "/.system_generated/tasks/";
    for line in body.lines() {
        if line.trim_end() == "Output:" {
            break;
        }
        let trimmed = line.trim_start();
        if !trimmed.starts_with("Task logs are available at:") {
            continue;
        }
        let mut start = 0;
        while let Some(rel) = trimmed[start..].find(NEEDLE) {
            let idx = start + rel;
            if preceding_path_segment(&trimmed[..idx]) == conv_id {
                let tail = &trimmed[idx + NEEDLE.len()..];
                let name = tail
                    .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>'))
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('.');
                if is_safe_log_filename(name) {
                    return Some(name.to_string());
                }
            }
            start = idx + NEEDLE.len();
        }
    }
    None
}

fn task_log_filename(task_id: &str, body: &str, conv_id: &str) -> Option<String> {
    if let Some((prefix, name)) = task_id.split_once('/') {
        if prefix == conv_id && is_safe_task_name(name) {
            return Some(format!("{name}.log"));
        }
    } else if is_safe_task_name(task_id) {
        return Some(format!("{task_id}.log"));
    }
    extract_task_log_filename(body, conv_id)
}

/// Extracts `<step>` from a tool-output truncation header referencing
/// `<conv_id>/.system_generated/steps/<step>/output.txt` before `Output:`.
pub fn extract_truncated_step_output(body: &str, conv_id: &str) -> Option<String> {
    const NEEDLE: &str = "/.system_generated/steps/";
    const SUFFIX: &str = "/output.txt";
    for line in body.lines() {
        if line.trim_end() == "Output:" {
            break;
        }
        if !line.contains("full output in a file at ") {
            continue;
        }
        let mut start = 0;
        while let Some(rel) = line[start..].find(NEEDLE) {
            let idx = start + rel;
            if preceding_path_segment(&line[..idx]) == conv_id {
                let tail = &line[idx + NEEDLE.len()..];
                if let Some((step, _)) = tail.split_once(SUFFIX)
                    && !step.is_empty()
                    && step.bytes().all(|b| b.is_ascii_digit())
                {
                    return Some(step.to_string());
                }
            }
            start = idx + NEEDLE.len();
        }
    }
    None
}

/// Extracts candidate task ids from a background-task completion/failure
/// `SYSTEM_MESSAGE` envelope (header lines before `Logs:`/`Output:`).
pub fn extract_system_message_task_ids(content: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for line in content.lines() {
        let trimmed_end = line.trim_end();
        if matches!(trimmed_end, "Logs:" | "Output:") {
            break;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("[Message] ")
            && let Some(idx) = trimmed.find("sender=")
        {
            let tail = &trimmed[idx + "sender=".len()..];
            let tok = tail.split_whitespace().next().unwrap_or("");
            if is_valid_task_id(tok) && !ids.iter().any(|x| x == tok) {
                ids.push(tok.to_string());
            }
        }
        if let Some(idx) = trimmed.find("Task id \"") {
            let tail = &trimmed[idx + "Task id \"".len()..];
            if let Some((tok, _)) = tail.split_once('"')
                && is_valid_task_id(tok)
                && !ids.iter().any(|x| x == tok)
            {
                ids.push(tok.to_string());
            }
        }
    }
    ids
}

/// Returns `<brain>/<uuid>/.system_generated` when `transcript_path` is
/// `.../.system_generated/logs/<file>`.
fn sysgen_dir(transcript_path: &Path) -> Option<&Path> {
    let logs = transcript_path.parent()?;
    if logs.file_name().and_then(|n| n.to_str()) != Some("logs") {
        return None;
    }
    let sysgen = logs.parent()?;
    if sysgen.file_name().and_then(|n| n.to_str()) != Some(".system_generated") {
        return None;
    }
    Some(sysgen)
}

fn read_lossy_if_exists(path: &Path) -> Option<String> {
    std::fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn push_child(children: &mut Vec<ChildSpawn>, parent_id: &str, child: ChildSpawn) {
    if child.conversation_id == parent_id {
        return;
    }
    if !children
        .iter()
        .any(|c| c.conversation_id == child.conversation_id)
    {
        children.push(child);
    }
}

fn push_workflow_children(
    children: &mut Vec<ChildSpawn>,
    parent_id: &str,
    text: &str,
    workflow_cwd: &Option<String>,
) {
    for (cid, agent_type) in extract_workflow_children(text) {
        push_child(
            children,
            parent_id,
            ChildSpawn {
                conversation_id: cid,
                mechanism: "antigravity-workflow".into(),
                agent_type,
                raw_cwd: workflow_cwd.clone(),
            },
        );
    }
}

struct WorkflowCompanions<'a> {
    sysgen: Option<&'a Path>,
    parent_id: &'a str,
    read_task_logs: BTreeSet<String>,
    read_step_outputs: BTreeSet<String>,
}

impl<'a> WorkflowCompanions<'a> {
    fn new(transcript_path: &'a Path, parent_id: &'a str) -> Self {
        Self {
            sysgen: sysgen_dir(transcript_path),
            parent_id,
            read_task_logs: BTreeSet::new(),
            read_step_outputs: BTreeSet::new(),
        }
    }

    fn ingest_step_output(
        &mut self,
        text: &str,
        workflow_cwd: &Option<String>,
        children: &mut Vec<ChildSpawn>,
    ) {
        if let Some(sg) = self.sysgen
            && let Some(step) = extract_truncated_step_output(text, self.parent_id)
            && self.read_step_outputs.insert(step.clone())
            && let Some(out) =
                read_lossy_if_exists(&sg.join("steps").join(&step).join("output.txt"))
        {
            push_workflow_children(children, self.parent_id, &out, workflow_cwd);
        }
    }

    fn ingest_task_log(
        &mut self,
        log_name: Option<String>,
        workflow_cwd: &Option<String>,
        children: &mut Vec<ChildSpawn>,
    ) {
        if let Some(sg) = self.sysgen
            && let Some(name) = log_name
            && self.read_task_logs.insert(name.clone())
            && let Some(log_text) = read_lossy_if_exists(&sg.join("tasks").join(&name))
        {
            push_workflow_children(children, self.parent_id, &log_text, workflow_cwd);
        }
    }
}

/// Strips leading `Created At:` / `Completed At:` lines from a `GENERIC` step
/// result and returns `(created_ms, completed_ms, body)`.
pub fn parse_header_timestamps(content: &str) -> (Option<i64>, Option<i64>, &str) {
    let mut created = None;
    let mut completed = None;
    let mut rest = content;
    loop {
        if let Some(after) = rest.strip_prefix("Created At:") {
            let (line, tail) = split_line(after);
            if created.is_none() {
                created = parse_ts(line.trim());
            }
            rest = tail;
        } else if let Some(after) = rest.strip_prefix("Completed At:") {
            let (line, tail) = split_line(after);
            completed = parse_ts(line.trim()).or(completed);
            rest = tail;
        } else {
            break;
        }
    }
    (created, completed, rest)
}

fn split_line(s: &str) -> (&str, &str) {
    match s.find('\n') {
        Some(i) => (s[..i].trim_end_matches('\r'), &s[i + 1..]),
        None => (s.trim_end_matches('\r'), ""),
    }
}

/// Parses `Command exited with code <n>.` at the start of a `run_command` body.
pub fn command_exit_code(body: &str) -> Option<i32> {
    let rest = body
        .trim_start()
        .strip_prefix("Command exited with code ")?;
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse::<i32>().ok()
}

fn is_poll_tool(name: &str, args: Option<&serde_json::Map<String, Value>>) -> bool {
    let tail = name.rsplit('.').next().unwrap_or(name);
    if matches!(tail, "task_status" | "command_status" | "wait")
        || name.ends_with("task_status")
        || name == "Run manage_task"
    {
        return true;
    }
    if tail == "manage_task" {
        return arg_str(args, &["Action", "action"])
            .is_some_and(|a| matches!(a.as_str(), "status" | "list"));
    }
    false
}

/// Classifies an Antigravity `ERROR_MESSAGE` string into a privacy-safe
/// `(api_error_key, optional_rate_limit_kind)`. Returns `None` for non-API
/// harness notices (such as board pause messages).
pub fn classify_error_message(err: &str) -> Option<(String, Option<String>)> {
    let lower = err.to_ascii_lowercase();
    let is_api = lower.starts_with("api error")
        || lower.contains("http ")
        || lower.contains("transport error")
        || lower.contains("stream reading error")
        || lower.contains("resource_exhausted")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("quota");
    if !is_api {
        return None;
    }
    if lower.contains("http 429")
        || lower.contains("resource_exhausted")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("quota")
    {
        let kind = if lower.contains("http 429") {
            "http_429"
        } else if lower.contains("resource_exhausted") {
            "resource_exhausted"
        } else if lower.contains("quota") {
            "quota"
        } else {
            "rate_limit"
        };
        return Some((format!("rate_limit:{kind}"), Some(kind.to_string())));
    }
    if let Some(i) = lower.find("http ") {
        let digits: String = lower[i + 5..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.len() == 3 {
            return Some((format!("http_{digits}"), None));
        }
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        Some(("timeout".into(), None))
    } else if lower.contains("stream reading error") {
        Some(("stream_error".into(), None))
    } else if lower.contains("transport error") {
        Some(("transport_error".into(), None))
    } else if lower.contains("request failed") {
        Some(("request_failed".into(), None))
    } else {
        Some(("api_error".into(), None))
    }
}

fn is_sdk_hook_injection(source: Option<&str>, unwrapped: &str) -> bool {
    source == Some("SYSTEM_SDK")
        || unwrapped.starts_with("The following system message was injected by a ")
}

/// Parses one Antigravity `transcript.jsonl` already read into memory.
pub fn parse_transcript(
    id: &str,
    path: &Path,
    text: &str,
    meta: Meta,
    cx: &Ctx,
    stats: &mut Stats,
) -> Parsed {
    let mut s = Session::new("antigravity", id);
    s.role = meta.role;
    s.parent_id = meta.parent_id;
    s.spawn = meta.spawn;
    s.match_basis = meta.match_basis;
    s.client = Some(meta.client.unwrap_or_else(|| "antigravity-acp".into()));
    s.cwd = meta.raw_cwd.as_deref().map(tilde);
    if cx.include_titles {
        s.title = meta.title;
    }
    let mut reads = Reads::default();
    let mut arch = crate::archive::Counter::new(cx.archive);
    if let Some(cwd) = meta.raw_cwd.as_deref() {
        arch.see_cwd(cwd);
    }
    let mut tr = Trace {
        evidence: display_path(path),
        ..Trace::default()
    };
    let mut transcript = Transcript {
        path: Some(display_path(path)),
        status: "present".into(),
        ..Transcript::default()
    };

    stats.files += 1;

    let mut pending: VecDeque<PendingCall> = VecDeque::new();
    let mut children: Vec<ChildSpawn> = Vec::new();
    let mut workflow_tasks: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut scheduled_tasks: HashSet<String> = HashSet::new();
    let mut wf_companions = WorkflowCompanions::new(path, id);
    let mut total = Acc::default();
    let mut batching = ToolBatching::default();
    let mut cache_busts = CacheBusts {
        spike_threshold_tokens: CACHE_BUST_SPIKE_THRESHOLD,
        idle_gap_secs: CACHE_BUST_IDLE_GAP_SECS,
        ..CacheBusts::default()
    };
    let mut planner_calls = 0u64;
    let mut prev_planner_ts: Option<i64> = None;
    let mut prev_step_kind: Option<String> = None;
    let mut current_trigger: Option<String> = None;
    let mut has_requests = false;
    let mut last_model: Option<String> = None;
    let mut last_effort: Option<String> = None;
    let mut start: Option<i64> = None;
    let mut end: Option<i64> = None;
    let mut turn_start: Option<i64> = None;
    let mut last_ts: Option<i64> = None;
    let mut turn_ended = false;
    let mut turns = 0u64;
    let mut active = 0i64;
    let mut timed = 0u64;
    let mut orphan_results = 0u64;

    let cwd = meta.raw_cwd.as_deref();

    for (i, line) in text.lines().enumerate() {
        let ln = i as u64 + 1;
        if line.trim().is_empty() {
            continue;
        }
        transcript.lines += 1;
        stats.lines += 1;
        let r: Rec = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(_) => {
                transcript.bad_lines += 1;
                stats.bad_lines += 1;
                continue;
            }
        };
        let kind = r.kind.as_deref().unwrap_or("");
        let status = r.status.as_deref().unwrap_or("");
        let ts = r.created_at.as_deref().and_then(parse_ts);

        if let Some(t) = ts {
            start = Some(start.map_or(t, |cur| cur.min(t)));
            end = Some(end.map_or(t, |cur| cur.max(t)));
            if matches!(
                kind,
                "USER_INPUT" | "PLANNER_RESPONSE" | "GENERIC" | "CHECKPOINT" | "ERROR_MESSAGE"
            ) {
                tr.times.push(t);
            }
        }

        match kind {
            "USER_INPUT" => {
                if let (Some(st), Some(lt)) = (turn_start, last_ts) {
                    active += (lt - st).max(0);
                    timed += 1;
                    tr.intervals.push((st, lt.max(st)));
                }
                turn_start = ts;
                last_ts = None;
                turn_ended = false;
                let trig = classify_turn_trigger(r.content.as_deref().unwrap_or(""), turns == 0);
                current_trigger = Some(trig.to_string());
                s.turns_by_trigger
                    .entry(trig.to_string())
                    .or_default()
                    .add_turn();
                turns += 1;
            }
            "SYSTEM_MESSAGE" => {
                let content = r.content.as_deref().unwrap_or("");
                let unwrapped = unwrap_system_message(content);
                if turn_start.is_none()
                    && !is_sdk_hook_injection(r.source.as_deref(), unwrapped)
                    && let Some(t) = ts
                {
                    // Subagent transcripts begin with a SYSTEM_MESSAGE prompt rather
                    // than USER_INPUT.
                    turn_start = Some(t);
                    last_ts = None;
                    turn_ended = false;
                    tr.times.push(t);
                    current_trigger = Some("first_prompt".into());
                    s.turns_by_trigger
                        .entry("first_prompt".into())
                        .or_default()
                        .add_turn();
                    turns += 1;
                } else if turn_ended
                    && pending.is_empty()
                    && !is_sdk_hook_injection(r.source.as_deref(), unwrapped)
                    && let Some(t) = ts
                {
                    // Reactive wakeup after a completed no-tool PLANNER_RESPONSE:
                    // close the previous turn so the idle wait is excluded from
                    // active_ms, then open a new turn for the wakeup.
                    if let (Some(st), Some(lt)) = (turn_start, last_ts) {
                        active += (lt - st).max(0);
                        timed += 1;
                        tr.intervals.push((st, lt.max(st)));
                    }
                    turn_start = Some(t);
                    last_ts = None;
                    turn_ended = false;
                    tr.times.push(t);
                    let is_scheduled = parse_antigravity_message(unwrapped)
                        .and_then(|(sender, _)| sender)
                        .is_some_and(|sender| scheduled_tasks.contains(sender));
                    let trig = classify_system_message_trigger(content, false, is_scheduled);
                    current_trigger = Some(trig.to_string());
                    s.turns_by_trigger
                        .entry(trig.to_string())
                        .or_default()
                        .add_turn();
                    turns += 1;
                }
                if !workflow_tasks.is_empty()
                    && let Some((tid, wf_cwd)) = extract_system_message_task_ids(content)
                        .into_iter()
                        .find_map(|tid| workflow_tasks.get(&tid).cloned().map(|cwd| (tid, cwd)))
                {
                    push_workflow_children(&mut children, id, content, &wf_cwd);
                    wf_companions.ingest_step_output(content, &wf_cwd, &mut children);
                    wf_companions.ingest_task_log(
                        task_log_filename(&tid, "", id),
                        &wf_cwd,
                        &mut children,
                    );
                }
            }
            "PLANNER_RESPONSE" => {
                if let Some(t) = ts {
                    last_ts = Some(last_ts.map_or(t, |cur| cur.max(t)));
                }
                if turn_start.is_none()
                    && let Some(t) = ts
                {
                    turn_start = Some(t);
                    current_trigger = Some("unknown".into());
                    s.turns_by_trigger
                        .entry("unknown".into())
                        .or_default()
                        .add_turn();
                    turns += 1;
                }
                if status == "CANCELED" {
                    s.aborts += 1;
                }
                let raw_model = r.model.as_deref().unwrap_or("unknown");
                let (model, effort) = split_model_effort(raw_model);
                if raw_model != "unknown" {
                    last_model = Some(model.clone());
                    last_effort = effort.clone();
                }
                if r.input_tokens.is_some()
                    || r.cache_read_tokens.is_some()
                    || r.output_tokens.is_some()
                {
                    let tokens = Tokens {
                        input: r.input_tokens.unwrap_or(0),
                        cache_read: r.cache_read_tokens.unwrap_or(0),
                        output: r.output_tokens.unwrap_or(0),
                        ..Tokens::default()
                    };
                    let cost = record_request(
                        &mut s,
                        &mut tr,
                        &mut total,
                        &model,
                        effort.as_deref(),
                        &tokens,
                        ts,
                        ln,
                        cx,
                    );
                    if let Some(prev_kind) = prev_step_kind.as_deref() {
                        s.by_step
                            .entry(prev_kind.to_string())
                            .or_default()
                            .caused_cache_write_tokens += tokens.cache_writes();
                    }
                    let tool_calls = r.tool_calls.len() as u64;
                    let step_kind = r
                        .tool_calls
                        .first()
                        .map(|tc| tc.name.clone().unwrap_or_else(|| "unknown".into()))
                        .unwrap_or_else(|| "(no-tool)".into());
                    s.by_step
                        .entry(step_kind.clone())
                        .or_default()
                        .add_request(tool_calls, &tokens, cost);
                    batching.add_request(tool_calls);
                    prev_step_kind = Some(step_kind);
                    if let Some(trig) = current_trigger.as_deref() {
                        s.turns_by_trigger
                            .entry(trig.to_string())
                            .or_default()
                            .add_request(&tokens, cost);
                    }
                    if tokens.prompt() > 0 || tokens.output > 0 {
                        planner_calls += 1;
                        if planner_calls > 1 {
                            cache_busts.max_uncached_input_after_first =
                                cache_busts.max_uncached_input_after_first.max(tokens.input);
                            if tokens.input > cache_busts.spike_threshold_tokens {
                                cache_busts.spikes += 1;
                                cache_busts.spike_tokens += tokens.input;
                                if let (Some(prev), Some(cur)) = (prev_planner_ts, ts)
                                    && cur - prev >= cache_busts.idle_gap_secs as i64 * 1_000
                                {
                                    cache_busts.idle_evictions += 1;
                                    cache_busts.idle_eviction_tokens += tokens.input;
                                }
                            }
                        }
                        if ts.is_some() {
                            prev_planner_ts = ts;
                        }
                    }
                    has_requests = true;
                }
                // Any leftover unreturned calls from an earlier response will not
                // match subsequent GENERIC steps after a new PLANNER_RESPONSE.
                pending.clear();
                turn_ended = r.tool_calls.is_empty();
                for tc in &r.tool_calls {
                    let name = tc.name.clone().unwrap_or_else(|| "unknown".into());
                    s.tools.entry(name.clone()).or_default().calls += 1;
                    let args = tc.args.as_ref();
                    let mut query = false;
                    let mut url = None;
                    let mut subagent_type = None;
                    let mut workflow_cwd = None;
                    let read = match name.as_str() {
                        "read_file" | "view_file" => {
                            if let Some(p) = arg_str(args, &["Path", "AbsolutePath", "file_path"]) {
                                tr.read(&p, &read_range(args), ln);
                                if let Some(abs) = resolve_path(cwd, &p) {
                                    arch.read(&abs);
                                }
                            }
                            true
                        }
                        "run_command" => {
                            if let Some(cmd) = arg_str(args, &["CommandLine", "command"]) {
                                tr.command(&cmd, ln);
                                query = arch.shell(&cmd, cwd);
                                let read = shell_read(&cmd, cwd);
                                if let Some((p, range)) = &read {
                                    tr.read(p, range, ln);
                                    arch.read(p);
                                }
                                read.is_some()
                            } else {
                                false
                            }
                        }
                        "grep_search" => {
                            let sp = arg_str(args, &["SearchPath", "path"]);
                            arch.grep_tool(sp.as_deref(), cwd);
                            false
                        }
                        "call_mcp_tool" => {
                            if let Some(tn) = arg_str(args, &["ToolName", "tool_name"]) {
                                arch.tool(&tn);
                            }
                            false
                        }
                        "search_web" => {
                            url = Some("(web-search)".into());
                            false
                        }
                        "read_url_content" | "fetch_url" => {
                            url = arg_str(args, &["Url", "url"]);
                            false
                        }
                        "invoke_subagent" => {
                            subagent_type = arg_str(args, &["TypeName", "Role"]);
                            false
                        }
                        "run_workflow" => {
                            workflow_cwd = arg_str(args, &["Cwd", "cwd"]).filter(|s| !s.is_empty());
                            false
                        }
                        _ => {
                            arch.tool(&name);
                            false
                        }
                    };
                    if read {
                        reads.calls += 1;
                    }
                    if is_poll_tool(&name, args) {
                        *tr.polls.entry(name.clone()).or_default() += 1;
                    }
                    pending.push_back(PendingCall {
                        name,
                        ts,
                        url,
                        read,
                        query,
                        subagent_type,
                        workflow_cwd,
                    });
                }
            }
            "GENERIC" => {
                if let Some(t) = ts {
                    last_ts = Some(last_ts.map_or(t, |cur| cur.max(t)));
                }
                if status == "CANCELED" {
                    s.aborts += 1;
                }
                let content = r.content.as_deref().unwrap_or("");
                let (hdr_created, hdr_completed, body) = parse_header_timestamps(content);
                if let Some(t) = hdr_completed {
                    end = Some(end.map_or(t, |cur| cur.max(t)));
                    last_ts = Some(last_ts.map_or(t, |cur| cur.max(t)));
                }
                let p = pending.pop_front();
                // Extract child conversationIds only from `invoke_subagent` and
                // `run_workflow` results so unrelated read_file / run_command
                // outputs cannot inject bogus children.
                if let Some(pc) = p.as_ref() {
                    if pc.name == "invoke_subagent"
                        && let Some(cid) = extract_subagent_conversation_id(body)
                    {
                        push_child(
                            &mut children,
                            id,
                            ChildSpawn {
                                conversation_id: cid,
                                mechanism: "antigravity-subagent".into(),
                                agent_type: pc.subagent_type.clone(),
                                raw_cwd: None,
                            },
                        );
                    } else if pc.name == "run_workflow" {
                        push_workflow_children(&mut children, id, body, &pc.workflow_cwd);
                        wf_companions.ingest_step_output(body, &pc.workflow_cwd, &mut children);
                        if let Some(task_id) = extract_background_task_id(body) {
                            workflow_tasks.insert(task_id.clone(), pc.workflow_cwd.clone());
                            wf_companions.ingest_task_log(
                                task_log_filename(&task_id, body, id),
                                &pc.workflow_cwd,
                                &mut children,
                            );
                        } else {
                            wf_companions.ingest_task_log(
                                extract_task_log_filename(body, id),
                                &pc.workflow_cwd,
                                &mut children,
                            );
                        }
                    } else if pc.name == "schedule"
                        && let Some(task_id) = extract_background_task_id(body)
                    {
                        scheduled_tasks.insert(task_id);
                    }
                }
                let Some(p) = p else {
                    orphan_results += 1;
                    continue;
                };
                let chars = body.chars().count() as u64;
                if p.read {
                    reads.result_chars += chars;
                }
                let exit_code = (p.name == "run_command")
                    .then(|| command_exit_code(body))
                    .flatten();
                let no_hit = p.query && exit_code == Some(1);
                if no_hit {
                    arch.no_hit();
                }
                let is_err = !no_hit
                    && (matches!(status, "ERROR" | "INVALID")
                        || r.error.is_some()
                        || exit_code.is_some_and(|code| code != 0));
                let stat = s.tools.entry(p.name.clone()).or_default();
                stat.results += 1;
                if is_err {
                    stat.errors += 1;
                }
                let lat = match (hdr_created, hdr_completed) {
                    (Some(a), Some(b)) => Some((b - a).max(0) as u64),
                    _ => p.ts.zip(ts).map(|(a, b)| (b - a).max(0) as u64),
                };
                if let Some(lat) = lat {
                    stat.latency_ms_total += lat;
                    stat.latency_ms_max = stat.latency_ms_max.max(lat);
                }
                stat.result_chars_total += chars;
                stat.result_chars_max = stat.result_chars_max.max(chars);
                tr.outcomes.push((is_err, ln));
                if chars >= cx.large_output_chars {
                    tr.large_outputs.push((p.name.clone(), chars, ln));
                }
                if let Some(u) = &p.url {
                    if u == "(web-search)" {
                        let st = if is_err {
                            classify_web_error(r.error.as_deref().unwrap_or(body))
                        } else {
                            "ok".into()
                        };
                        *s.web
                            .entry("(web-search)".into())
                            .or_default()
                            .entry(st)
                            .or_default() += 1;
                    } else if let Some(host) = host_of(u) {
                        let st = if is_err {
                            classify_web_error(r.error.as_deref().unwrap_or(body))
                        } else {
                            "ok-no-status".into()
                        };
                        *s.web.entry(host).or_default().entry(st).or_default() += 1;
                    }
                }
            }
            "CHECKPOINT" => {
                s.compactions.count += 1;
                s.compactions.unknown += 1;
                prev_step_kind = None;
                if let Some(t) = ts {
                    last_ts = Some(last_ts.map_or(t, |cur| cur.max(t)));
                }
                if r.input_tokens.is_some()
                    || r.cache_read_tokens.is_some()
                    || r.output_tokens.is_some()
                {
                    let tokens = Tokens {
                        input: r.input_tokens.unwrap_or(0),
                        cache_read: r.cache_read_tokens.unwrap_or(0),
                        output: r.output_tokens.unwrap_or(0),
                        ..Tokens::default()
                    };
                    let model = last_model.as_deref().unwrap_or("unknown");
                    let cost = record_request(
                        &mut s,
                        &mut tr,
                        &mut total,
                        model,
                        last_effort.as_deref(),
                        &tokens,
                        ts,
                        ln,
                        cx,
                    );
                    s.by_step
                        .entry("(checkpoint)".into())
                        .or_default()
                        .add_request(0, &tokens, cost);
                    if let Some(trig) = current_trigger.as_deref() {
                        s.turns_by_trigger
                            .entry(trig.to_string())
                            .or_default()
                            .add_request(&tokens, cost);
                    }
                    has_requests = true;
                }
            }
            "ERROR_MESSAGE" => {
                if let Some(err) = r.error.as_deref()
                    && let Some((key, rl_kind)) = classify_error_message(err)
                {
                    *s.api_errors.entry(key).or_default() += 1;
                    tr.api_error_lines.push(ln);
                    if let Some(rl) = rl_kind {
                        s.rate_limits.limit_errors += 1;
                        tr.rate_limit_lines.push(ln);
                        *s.rate_limits.limit_types.entry(rl).or_default() += 1;
                    }
                }
            }
            _ => {}
        }
    }

    if let (Some(st), Some(lt)) = (turn_start, last_ts) {
        active += (lt - st).max(0);
        timed += 1;
        tr.intervals.push((st, lt.max(st)));
    } else if turn_start.is_some() {
        s.open_turns += 1;
    }

    s.set_span(start, end);
    s.turns = (turns > 0).then_some(turns);
    s.active_ms = (timed > 0).then_some(active);
    s.active_basis =
        "antigravity: sum over turns of (last PLANNER_RESPONSE/GENERIC/CHECKPOINT - turn start USER_INPUT or reactive SYSTEM_MESSAGE)"
            .into();
    s.error_basis =
        "antigravity: GENERIC status ERROR/INVALID, error field, or non-zero run_command exit code"
            .into();
    s.token_basis =
        "antigravity: per-request PLANNER_RESPONSE and CHECKPOINT input_tokens + cache_read_tokens + output_tokens"
            .into();
    s.reads = Some(reads);
    s.archive = Some(arch.finish());
    if has_requests {
        s.total = Some(total);
        s.tool_batching = Some(batching);
    }
    if planner_calls > 0 {
        s.cache_busts = Some(cache_busts);
    }
    let cost_basis = cx
        .pricing
        .basis_for_models(s.by_model.keys().map(String::as_str), "google");
    s.finish_cost(&cost_basis, 0.0);
    apply_billing(&mut s, cx.billing);
    if orphan_results > 0 {
        s.notes.push(format!(
            "{orphan_results} GENERIC result(s) had no preceding tool call"
        ));
    }
    s.transcript = Some(transcript);

    Parsed {
        session: s,
        trace: tr,
        children,
    }
}

#[allow(clippy::too_many_arguments)]
fn record_request(
    s: &mut Session,
    tr: &mut Trace,
    total: &mut Acc,
    model: &str,
    effort: Option<&str>,
    tokens: &Tokens,
    ts: Option<i64>,
    ln: u64,
    cx: &Ctx,
) -> Option<RequestCost> {
    let prompt = tokens.prompt();
    s.max_prompt_tokens = Some(s.max_prompt_tokens.map_or(prompt, |m| m.max(prompt)));
    if let Some(w) = cx.pricing.model(model).and_then(|m| m.context_window) {
        s.context_window = Some(s.context_window.map_or(w, |c| c.max(w)));
        if prompt as f64 >= cx.context_ratio * w as f64 {
            tr.near_context.push((prompt, w, ln));
        }
    }
    let cost = cx.pricing.request_cost(model, tokens, prompt, 1.0);
    if cost.is_some_and(|c| c.long_context) {
        tr.long_context.push((prompt, ln));
    }
    total.add_request(tokens, cost);
    s.by_model
        .entry(model.to_string())
        .or_default()
        .add_request(tokens, cost);
    let eff = effort.unwrap_or("unknown");
    s.by_effort
        .entry(eff.to_string())
        .or_default()
        .add_request(tokens, cost);
    let d = ts
        .map(|t| day(t, cx.tz))
        .unwrap_or_else(|| "unknown".into());
    s.by_day.entry(d).or_default().add_request(tokens, cost);
    cost
}

#[derive(Deserialize, Default)]
struct TurnItemPayload {
    #[serde(rename = "startedAt")]
    started_at: Option<String>,
    #[serde(rename = "completedAt")]
    completed_at: Option<String>,
    #[serde(rename = "updatedAt")]
    updated_at: Option<String>,
    #[serde(rename = "toolName")]
    tool_name: Option<String>,
    input: Option<Value>,
    output: Option<Value>,
    failure: Option<FailurePayload>,
    text: Option<Value>,
    #[serde(rename = "scheduledTaskId")]
    scheduled_task_id: Option<Value>,
    #[serde(rename = "senderThreadId")]
    sender_thread_id: Option<Value>,
    #[serde(rename = "linkedSender")]
    linked_sender: Option<Value>,
    #[serde(rename = "createdBy")]
    created_by: Option<Value>,
    #[serde(rename = "idleCompaction")]
    idle_compaction: Option<Value>,
}

fn is_present_json(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Bool(b)) => *b,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(_)) => true,
    }
}

fn classify_turn_item_user_trigger(p: &TurnItemPayload, is_first: bool) -> &'static str {
    if is_first {
        return "first_prompt";
    }
    if is_present_json(p.scheduled_task_id.as_ref()) {
        return "monitor_event";
    }
    if is_present_json(p.sender_thread_id.as_ref()) || is_present_json(p.linked_sender.as_ref()) {
        return "subagent_message";
    }
    let text = p.text.as_ref().and_then(Value::as_str).unwrap_or("");
    let trig = classify_turn_trigger(text, false);
    if trig == "user_prompt"
        && p.created_by
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|by| !by.is_empty() && by != "user")
    {
        "system_message"
    } else {
        trig
    }
}

fn maybe_start_promptless_turn(
    s: &mut Session,
    turn_start: &mut Option<i64>,
    turns: &mut u64,
    item_ts: Option<i64>,
) {
    if turn_start.is_none()
        && let Some(t) = item_ts
    {
        *turn_start = Some(t);
        s.turns_by_trigger
            .entry("unknown".into())
            .or_default()
            .add_turn();
        *turns += 1;
    }
}

#[derive(Deserialize, Default)]
struct FailurePayload {
    class: Option<String>,
}

fn value_text_len(v: Option<&Value>) -> (u64, Option<&str>) {
    match v {
        Some(Value::String(s)) => (s.chars().count() as u64, Some(s.as_str())),
        Some(Value::Null) | None => (0, None),
        Some(other) => (other.to_string().chars().count() as u64, None),
    }
}

#[derive(Debug, Clone, Default)]
pub struct AcpMeta {
    pub is_acp: bool,
    pub run_id: Option<String>,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub title: Option<String>,
}

#[derive(Deserialize, Default)]
struct AcpLine {
    at: Option<String>,
    dir: Option<String>,
    run_id: Option<String>,
    session_id: Option<String>,
    payload: Option<AcpPayload>,
}

#[derive(Deserialize, Default)]
struct AcpPayload {
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: Option<String>,
    params: Option<Value>,
    result: Option<Value>,
    error: Option<Value>,
}

fn json_id_key(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn peek_acp_line(line: &str, meta: &mut AcpMeta) {
    if line.trim().is_empty() {
        return;
    }
    let Ok(rec) = serde_json::from_str::<AcpLine>(line) else {
        return;
    };
    if meta.run_id.is_none() {
        meta.run_id = rec.run_id.filter(|s| !s.trim().is_empty());
    }
    if meta.session_id.is_none() {
        meta.session_id = rec.session_id.filter(|s| !s.trim().is_empty());
    }
    let Some(p) = rec.payload else { return };
    if p.jsonrpc.as_deref() == Some("2.0")
        || matches!(
            p.method.as_deref(),
            Some(
                "initialize" | "session/new" | "session/load" | "session/prompt" | "session/update"
            )
        )
    {
        meta.is_acp = true;
    }
    match p.method.as_deref() {
        Some("session/new" | "session/load") => {
            if meta.cwd.is_none()
                && let Some(cwd) = p
                    .params
                    .as_ref()
                    .and_then(|v| v.get("cwd"))
                    .and_then(|v| v.as_str())
                    .and_then(normalize_uri_or_path)
            {
                meta.cwd = Some(cwd);
            }
            if meta.session_id.is_none()
                && let Some(sid) = p
                    .params
                    .as_ref()
                    .and_then(|v| v.get("sessionId"))
                    .and_then(|v| v.as_str())
                && !sid.trim().is_empty()
            {
                meta.session_id = Some(sid.to_string());
            }
        }
        Some("session/update") => {
            if meta.title.is_none()
                && let Some(u) = p.params.as_ref().and_then(|v| v.get("update"))
                && u.get("sessionUpdate").and_then(|v| v.as_str()) == Some("session_info_update")
                && let Some(t) = u.get("title").and_then(|v| v.as_str())
                && !t.trim().is_empty()
            {
                meta.title = Some(t.to_string());
            }
        }
        _ => {}
    }
    if meta.session_id.is_none()
        && let Some(sid) = p
            .result
            .as_ref()
            .and_then(|r| r.get("sessionId"))
            .and_then(|v| v.as_str())
        && !sid.trim().is_empty()
    {
        meta.session_id = Some(sid.to_string());
    }
}

/// Inspects an ACP JSON-RPC transcript (`agent-board` `state/transcripts/run-*.jsonl`)
/// to extract `session_id`, `run_id`, `cwd`, and `title`.
#[cfg(test)]
pub fn peek_acp_meta(text: &str) -> AcpMeta {
    let mut meta = AcpMeta::default();
    for line in text.lines() {
        peek_acp_line(line, &mut meta);
        if meta.is_acp && meta.cwd.is_some() && meta.session_id.is_some() && meta.title.is_some() {
            break;
        }
    }
    meta
}

/// Streaming variant of [`peek_acp_meta`] that reads from disk and stops as
/// soon as header metadata is resolved (at most the first 256 lines once
/// `is_acp` and `cwd` are known).
pub fn peek_acp_meta_file(path: &Path) -> std::io::Result<AcpMeta> {
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut meta = AcpMeta::default();
    let mut lines = 0usize;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        lines += 1;
        let line = String::from_utf8_lossy(&buf);
        peek_acp_line(&line, &mut meta);
        if meta.is_acp && meta.cwd.is_some() && meta.session_id.is_some() && meta.title.is_some() {
            break;
        }
        // `session/new` / `session/load` / `session_info_update` occur near the start of ACP runs.
        if lines >= 256 && (!meta.is_acp || (meta.cwd.is_some() && meta.session_id.is_some())) {
            break;
        }
    }
    Ok(meta)
}

fn acp_prompt_text(params: Option<&Value>) -> String {
    let Some(prompt) = params.and_then(|v| v.get("prompt")) else {
        return String::new();
    };
    match prompt {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        parts.push(s);
                    }
                    continue;
                }
                let ty = item.get("type").and_then(|v| v.as_str());
                if matches!(ty, None | Some("text"))
                    && let Some(t) = item.get("text").and_then(|v| v.as_str())
                    && !t.is_empty()
                {
                    parts.push(t);
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

fn acp_update_output_text(u: &Value) -> String {
    if let Some(items) = u.get("content").and_then(|v| v.as_array()) {
        let mut parts = Vec::new();
        for item in items {
            if let Some(t) = item
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(|v| v.as_str())
                .or_else(|| item.get("text").and_then(|v| v.as_str()))
            {
                parts.push(t);
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    match u.get("rawOutput") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Parses one headless ACP JSON-RPC transcript (`$BOARD_HOME/state/transcripts/run-*.jsonl`
/// or a cockpit's ACP session log) when no native Antigravity `transcript.jsonl` is
/// available for the session.
#[cfg(test)]
pub fn parse_acp_transcript(
    id: &str,
    path: &Path,
    text: &str,
    meta: Meta,
    cx: &Ctx,
    stats: &mut Stats,
) -> Parsed {
    parse_acp_transcripts(id, &[(path, text)], meta, cx, stats)
}

/// Parses one or more headless ACP JSON-RPC transcript segments belonging to
/// the same session (e.g. a resumed `session/load` run sharing `session_id`).
pub fn parse_acp_transcripts(
    id: &str,
    segments: &[(&Path, &str)],
    meta: Meta,
    cx: &Ctx,
    stats: &mut Stats,
) -> Parsed {
    let mut s = Session::new("antigravity", id);
    s.role = meta.role;
    s.parent_id = meta.parent_id;
    s.spawn = meta.spawn;
    s.match_basis = meta.match_basis;
    s.client = Some(meta.client.unwrap_or_else(|| "agent-board".into()));
    s.cwd = meta.raw_cwd.as_deref().map(tilde);
    if cx.include_titles {
        s.title = meta.title;
    }

    let mut reads = Reads::default();
    let mut arch = crate::archive::Counter::new(cx.archive);
    if let Some(cwd) = meta.raw_cwd.as_deref() {
        arch.see_cwd(cwd);
    }
    let primary_path = segments.last().map(|(p, _)| display_path(p));
    let mut tr = Trace {
        evidence: primary_path.clone().unwrap_or_default(),
        ..Trace::default()
    };
    let mut transcript = Transcript {
        path: primary_path,
        status: "present".into(),
        segments: if segments.len() > 1 {
            segments.iter().map(|(p, _)| display_path(p)).collect()
        } else {
            Vec::new()
        },
        ..Transcript::default()
    };

    let cwd = meta.raw_cwd.as_deref();
    let mut total = Acc::default();
    let mut has_requests = false;
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut start: Option<i64> = None;
    let mut end: Option<i64> = None;
    let mut turns = 0u64;
    let mut active = 0i64;
    let mut timed = 0u64;
    let mut children: Vec<ChildSpawn> = Vec::new();

    for &(seg_path, text) in segments {
        stats.files += 1;
        tr.evidence = display_path(seg_path);
        let mut turn_start: Option<i64> = None;
        let mut last_ts: Option<i64> = None;
        let mut prompt_triggers: HashMap<String, &'static str> = HashMap::new();
        let mut current_trigger: Option<&'static str> = None;
        let mut pending_calls: HashMap<String, PendingCall> = HashMap::new();
        let mut completed_calls: HashSet<String> = HashSet::new();

        for (i, line) in text.lines().enumerate() {
            let ln = i as u64 + 1;
            if line.trim().is_empty() {
                continue;
            }
            transcript.lines += 1;
            stats.lines += 1;
            let rec: AcpLine = match serde_json::from_str(line) {
                Ok(r) => r,
                Err(_) => {
                    transcript.bad_lines += 1;
                    stats.bad_lines += 1;
                    continue;
                }
            };
            let ts = rec.at.as_deref().and_then(parse_ts);
            if let Some(t) = ts {
                start = Some(start.map_or(t, |cur| cur.min(t)));
                end = Some(end.map_or(t, |cur| cur.max(t)));
            }
            let Some(p) = rec.payload else { continue };
            let dir = rec.dir.as_deref().unwrap_or("");

            match (dir, p.method.as_deref()) {
                ("client", Some("session/new" | "session/load")) => {
                    if let Some(params) = p.params.as_ref() {
                        if let Some(m) = params.get("model").and_then(|v| v.as_str()) {
                            let (base, eff) = split_model_effort(m);
                            model = Some(base);
                            if eff.is_some() {
                                effort = eff;
                            }
                        }
                        if let Some(opts) = params.get("options")
                            && let Some(e) = opts
                                .get("thought_level")
                                .or_else(|| opts.get("effort"))
                                .and_then(|v| v.as_str())
                        {
                            effort = Some(e.to_string());
                        }
                    }
                }
                ("client", Some("session/set_config_option")) => {
                    if let Some(params) = p.params.as_ref() {
                        let cid = params
                            .get("configId")
                            .or_else(|| params.get("id"))
                            .and_then(|v| v.as_str());
                        let val = params.get("value").and_then(|v| v.as_str());
                        match (cid, val) {
                            (Some("model"), Some(m)) => {
                                let (base, eff) = split_model_effort(m);
                                model = Some(base);
                                if eff.is_some() {
                                    effort = eff;
                                }
                            }
                            (Some("thought_level" | "effort"), Some(e)) => {
                                effort = Some(e.to_string());
                            }
                            _ => {}
                        }
                    }
                }
                ("client", Some("session/prompt")) => {
                    if let (Some(st), Some(lt)) = (turn_start, last_ts) {
                        active += (lt - st).max(0);
                        timed += 1;
                        tr.intervals.push((st, lt.max(st)));
                    }
                    if let Some(t) = ts {
                        tr.times.push(t);
                    }
                    turn_start = ts;
                    last_ts = None;
                    let prompt_text = acp_prompt_text(p.params.as_ref());
                    let trig = classify_turn_trigger(&prompt_text, turns == 0);
                    s.turns_by_trigger
                        .entry(trig.to_string())
                        .or_default()
                        .add_turn();
                    current_trigger = Some(trig);
                    turns += 1;
                    if let Some(req_id) = p.id.as_ref().and_then(json_id_key) {
                        prompt_triggers.insert(req_id, trig);
                    }
                }
                ("agent", Some("session/update")) => {
                    let Some(u) = p.params.as_ref().and_then(|v| v.get("update")) else {
                        continue;
                    };
                    let kind = u
                        .get("sessionUpdate")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if let Some(t) = ts {
                        last_ts = Some(last_ts.map_or(t, |cur| cur.max(t)));
                        tr.times.push(t);
                    }
                    match kind {
                        "session_info_update" => {
                            if cx.include_titles
                                && s.title.is_none()
                                && let Some(t) = u.get("title").and_then(|v| v.as_str())
                                && !t.trim().is_empty()
                            {
                                s.title = Some(t.to_string());
                            }
                        }
                        "usage_update" => {
                            if let Some(sz) = u.get("size").and_then(|v| v.as_u64())
                                && sz > 0
                            {
                                s.context_window = Some(s.context_window.map_or(sz, |c| c.max(sz)));
                                if let Some(used) = u.get("used").and_then(|v| v.as_u64())
                                    && used > 0
                                {
                                    s.max_prompt_tokens =
                                        Some(s.max_prompt_tokens.map_or(used, |m| m.max(used)));
                                    if used as f64 >= cx.context_ratio * sz as f64 {
                                        tr.near_context.push((used, sz, ln));
                                    }
                                }
                            }
                        }
                        "tool_call" => {
                            let call_id = u
                                .get("toolCallId")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if !call_id.is_empty() && pending_calls.contains_key(&call_id) {
                                continue;
                            }
                            // Never fall back to `title`, which may carry file paths or shell args.
                            let name = u
                                .get("name")
                                .or_else(|| u.get("kind"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown")
                                .to_string();
                            let args = u
                                .get("args")
                                .or_else(|| u.get("rawInput"))
                                .and_then(|v| v.as_object());
                            s.tools.entry(name.clone()).or_default().calls += 1;
                            let mut query = false;
                            let mut url = None;
                            let mut subagent_type = None;
                            let mut workflow_cwd = None;
                            let read = match name.as_str() {
                                "read_file" | "view_file" | "Read" => {
                                    if let Some(fp) = arg_str(
                                        args,
                                        &["Path", "AbsolutePath", "path", "file_path"],
                                    ) {
                                        tr.read(&fp, &read_range(args), ln);
                                        if let Some(abs) = resolve_path(cwd, &fp) {
                                            arch.read(&abs);
                                        }
                                    }
                                    true
                                }
                                "run_command" => {
                                    if let Some(cmd) = arg_str(args, &["CommandLine", "command"]) {
                                        tr.command(&cmd, ln);
                                        query = arch.shell(&cmd, cwd);
                                        let read = shell_read(&cmd, cwd);
                                        if let Some((fp, range)) = &read {
                                            tr.read(fp, range, ln);
                                            arch.read(fp);
                                        }
                                        read.is_some()
                                    } else {
                                        false
                                    }
                                }
                                "grep_search" => {
                                    let sp = arg_str(args, &["SearchPath", "path"]);
                                    arch.grep_tool(sp.as_deref(), cwd);
                                    false
                                }
                                "call_mcp_tool" => {
                                    if let Some(tn) = arg_str(args, &["ToolName", "tool_name"]) {
                                        arch.tool(&tn);
                                    }
                                    false
                                }
                                "search_web" => {
                                    url = Some("(web-search)".into());
                                    false
                                }
                                "read_url_content" | "fetch_url" => {
                                    url = arg_str(args, &["Url", "url"]);
                                    false
                                }
                                "invoke_subagent" => {
                                    subagent_type = arg_str(args, &["TypeName", "Role"]);
                                    false
                                }
                                "run_workflow" => {
                                    workflow_cwd =
                                        arg_str(args, &["Cwd", "cwd"]).filter(|s| !s.is_empty());
                                    false
                                }
                                _ => {
                                    arch.tool(&name);
                                    false
                                }
                            };
                            if read {
                                reads.calls += 1;
                            }
                            if is_poll_tool(&name, args) {
                                *tr.polls.entry(name.clone()).or_default() += 1;
                            }
                            if !call_id.is_empty() {
                                pending_calls.insert(
                                    call_id,
                                    PendingCall {
                                        name,
                                        ts,
                                        url,
                                        read,
                                        query,
                                        subagent_type,
                                        workflow_cwd,
                                    },
                                );
                            }
                        }
                        "tool_call_update" => {
                            let status = u.get("status").and_then(|v| v.as_str()).unwrap_or("");
                            if !matches!(
                                status,
                                "completed" | "failed" | "error" | "cancelled" | "canceled"
                            ) {
                                continue;
                            }
                            let call_id = u
                                .get("toolCallId")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if !call_id.is_empty() && !completed_calls.insert(call_id.clone()) {
                                continue;
                            }
                            let pc = if !call_id.is_empty() {
                                pending_calls.remove(&call_id)
                            } else {
                                None
                            };
                            let pc = pc.unwrap_or_else(|| {
                                // Never fall back to `title`, which may carry file paths or shell args.
                                let name = u
                                    .get("name")
                                    .or_else(|| u.get("kind"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown")
                                    .to_string();
                                s.tools.entry(name.clone()).or_default().calls += 1;
                                PendingCall {
                                    name,
                                    ts: None,
                                    url: None,
                                    read: false,
                                    query: false,
                                    subagent_type: None,
                                    workflow_cwd: None,
                                }
                            });
                            let body = acp_update_output_text(u);
                            if pc.name == "invoke_subagent"
                                && let Some(cid) = extract_subagent_conversation_id(&body)
                            {
                                push_child(
                                    &mut children,
                                    id,
                                    ChildSpawn {
                                        conversation_id: cid,
                                        mechanism: "antigravity-subagent".into(),
                                        agent_type: pc.subagent_type.clone(),
                                        raw_cwd: None,
                                    },
                                );
                            } else if pc.name == "run_workflow" {
                                push_workflow_children(&mut children, id, &body, &pc.workflow_cwd);
                            }
                            let chars = body.chars().count() as u64;
                            if pc.read {
                                reads.result_chars += chars;
                            }
                            let exit_code = (pc.name == "run_command")
                                .then(|| command_exit_code(&body))
                                .flatten();
                            let no_hit = pc.query && exit_code == Some(1);
                            if no_hit {
                                arch.no_hit();
                            }
                            let is_err = !no_hit
                                && (matches!(status, "failed" | "error")
                                    || exit_code.is_some_and(|c| c != 0));
                            let stat = s.tools.entry(pc.name.clone()).or_default();
                            stat.results += 1;
                            if is_err {
                                stat.errors += 1;
                            }
                            if let Some(lat) = pc.ts.zip(ts).map(|(a, b)| (b - a).max(0) as u64) {
                                stat.latency_ms_total += lat;
                                stat.latency_ms_max = stat.latency_ms_max.max(lat);
                            }
                            stat.result_chars_total += chars;
                            stat.result_chars_max = stat.result_chars_max.max(chars);
                            tr.outcomes.push((is_err, ln));
                            if chars >= cx.large_output_chars {
                                tr.large_outputs.push((pc.name.clone(), chars, ln));
                            }
                            if let Some(u_url) = &pc.url {
                                if u_url == "(web-search)" {
                                    let st = if is_err {
                                        classify_web_error(&body)
                                    } else {
                                        "ok".into()
                                    };
                                    *s.web
                                        .entry("(web-search)".into())
                                        .or_default()
                                        .entry(st)
                                        .or_default() += 1;
                                } else if let Some(host) = host_of(u_url) {
                                    let st = if is_err {
                                        classify_web_error(&body)
                                    } else {
                                        "ok-no-status".into()
                                    };
                                    *s.web.entry(host).or_default().entry(st).or_default() += 1;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                ("agent", None) => {
                    if let Some(res) = p.result.as_ref() {
                        if let Some(opts) = res.get("configOptions").and_then(|v| v.as_array()) {
                            for opt in opts {
                                let oid = opt.get("id").and_then(|v| v.as_str());
                                let cur = opt.get("currentValue").and_then(|v| v.as_str());
                                match (oid, cur) {
                                    (Some("model"), Some(m)) if model.is_none() => {
                                        let (base, eff) = split_model_effort(m);
                                        model = Some(base);
                                        if effort.is_none() && eff.is_some() {
                                            effort = eff;
                                        }
                                    }
                                    (Some("thought_level" | "effort"), Some(e))
                                        if effort.is_none() =>
                                    {
                                        effort = Some(e.to_string());
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let req_key = p.id.as_ref().and_then(json_id_key);
                        let matched_trigger =
                            req_key.as_deref().and_then(|k| prompt_triggers.remove(k));
                        let is_prompt_res = matched_trigger.is_some()
                            || res.get("stopReason").is_some()
                            || res.get("usage").is_some();
                        if is_prompt_res {
                            let trig = matched_trigger.or(current_trigger).unwrap_or("unknown");
                            if matched_trigger.is_none() || prompt_triggers.is_empty() {
                                current_trigger = None;
                            }
                            if let Some(t) = ts {
                                last_ts = Some(last_ts.map_or(t, |cur| cur.max(t)));
                                tr.times.push(t);
                            }
                            if let Some(sr) = res.get("stopReason").and_then(|v| v.as_str())
                                && matches!(sr, "cancelled" | "canceled" | "interrupted")
                            {
                                s.aborts += 1;
                            }
                            if let Some(u) = res.get("usage") {
                                let inp =
                                    u.get("inputTokens").and_then(|v| v.as_u64()).unwrap_or(0);
                                let cr = u
                                    .get("cachedReadTokens")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0);
                                let cw = u
                                    .get("cachedWriteTokens")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0);
                                let out =
                                    u.get("outputTokens").and_then(|v| v.as_u64()).unwrap_or(0);
                                let thought =
                                    u.get("thoughtTokens").and_then(|v| v.as_u64()).unwrap_or(0);
                                if inp > 0 || cr > 0 || cw > 0 || out > 0 {
                                    let tokens = Tokens {
                                        input: inp,
                                        cache_write_unknown: cw,
                                        cache_read: cr,
                                        output: out,
                                        reasoning: thought.min(out),
                                        ..Tokens::default()
                                    };
                                    let m = model.as_deref().unwrap_or("unknown");
                                    let cost = record_acp_turn_usage(
                                        &mut s,
                                        &mut total,
                                        m,
                                        effort.as_deref(),
                                        &tokens,
                                        ts,
                                        cx,
                                    );
                                    s.turns_by_trigger
                                        .entry(trig.to_string())
                                        .or_default()
                                        .add_request(&tokens, cost);
                                    has_requests = true;
                                }
                            }
                            if let (Some(st), Some(lt)) = (turn_start.take(), last_ts.take()) {
                                active += (lt - st).max(0);
                                timed += 1;
                                tr.intervals.push((st, lt.max(st)));
                            }
                        }
                    } else if let Some(err) = p.error.as_ref() {
                        let msg = err
                            .get("message")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| err.to_string());
                        let (key, rl_kind) = classify_error_message(&msg)
                            .unwrap_or_else(|| ("rpc_error".into(), None));
                        *s.api_errors.entry(key).or_default() += 1;
                        tr.api_error_lines.push(ln);
                        if let Some(rl) = rl_kind {
                            s.rate_limits.limit_errors += 1;
                            tr.rate_limit_lines.push(ln);
                            *s.rate_limits.limit_types.entry(rl).or_default() += 1;
                        }
                        if let Some(req_key) = p.id.as_ref().and_then(json_id_key)
                            && prompt_triggers.remove(&req_key).is_some()
                        {
                            if prompt_triggers.is_empty() {
                                current_trigger = None;
                            }
                            if let Some(t) = ts {
                                last_ts = Some(last_ts.map_or(t, |cur| cur.max(t)));
                            }
                            if let (Some(st), Some(lt)) = (turn_start.take(), last_ts.take()) {
                                active += (lt - st).max(0);
                                timed += 1;
                                tr.intervals.push((st, lt.max(st)));
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if let (Some(st), Some(lt)) = (turn_start, last_ts) {
            active += (lt - st).max(0);
            timed += 1;
            tr.intervals.push((st, lt.max(st)));
        } else if turn_start.is_some() {
            s.open_turns += 1;
        }
    }

    s.set_span(start, end);
    s.turns = (turns > 0).then_some(turns);
    s.active_ms = (timed > 0).then_some(active);
    s.active_basis =
        "antigravity-acp: sum over turns of (session/prompt result or last update - session/prompt)"
            .into();
    s.error_basis =
        "antigravity-acp: tool_call_update status failed/error or non-zero run_command exit code"
            .into();
    s.token_basis =
        "antigravity-acp: per-turn session/prompt result.usage (inputTokens + cachedWriteTokens + cachedReadTokens + outputTokens)"
            .into();
    s.reads = Some(reads);
    s.archive = Some(arch.finish());
    if has_requests {
        s.total = Some(total);
        s.notes.push(
            "ACP session/prompt result.usage aggregates tokens per turn rather than per model request; max_prompt_tokens comes from usage_update"
                .into(),
        );
    }
    let cost_basis = format!(
        "{} (ACP per-turn token aggregates)",
        cx.pricing
            .basis_for_models(s.by_model.keys().map(String::as_str), "google")
    );
    s.finish_cost(&cost_basis, 0.0);
    apply_billing(&mut s, cx.billing);
    s.transcript = Some(transcript);

    Parsed {
        session: s,
        trace: tr,
        children,
    }
}

/// Records an ACP `session/prompt` turn-level usage aggregate without treating
/// the cumulative multi-step sum as a single request's prompt size (preventing
/// bogus `max_prompt_tokens`, `near-context-window`, or long-context tier hits).
fn record_acp_turn_usage(
    s: &mut Session,
    total: &mut Acc,
    model: &str,
    effort: Option<&str>,
    tokens: &Tokens,
    ts: Option<i64>,
    cx: &Ctx,
) -> Option<RequestCost> {
    if let Some(w) = cx.pricing.model(model).and_then(|m| m.context_window) {
        s.context_window = Some(s.context_window.map_or(w, |c| c.max(w)));
    }
    // Pass prompt=0 so the multi-request turn sum never falsely crosses a
    // single-request long-context pricing threshold.
    let cost = cx.pricing.request_cost(model, tokens, 0, 1.0);
    total.add_request(tokens, cost);
    s.by_model
        .entry(model.to_string())
        .or_default()
        .add_request(tokens, cost);
    let eff = effort.unwrap_or("unknown");
    s.by_effort
        .entry(eff.to_string())
        .or_default()
        .add_request(tokens, cost);
    let d = ts
        .map(|t| day(t, cx.tz))
        .unwrap_or_else(|| "unknown".into());
    s.by_day.entry(d).or_default().add_request(tokens, cost);
    cost
}

/// Reconstructs an Antigravity session from T3's
/// `orchestration_v2_projection_turn_items` when `transcript.jsonl` has been
/// rotated off disk. Token counts remain `None` (unknown).
pub fn parse_turn_items(
    id: &str,
    t3_thread_id: &str,
    t3_db_path: &Path,
    items: &[TurnItem],
    meta: Meta,
    cx: &Ctx,
) -> Parsed {
    let mut s = Session::new("antigravity", id);
    s.role = meta.role;
    s.parent_id = meta.parent_id;
    s.spawn = meta.spawn;
    s.match_basis = meta.match_basis;
    s.client = Some(meta.client.unwrap_or_else(|| "antigravity-acp".into()));
    s.cwd = meta.raw_cwd.as_deref().map(tilde);
    if cx.include_titles {
        s.title = meta.title;
    }

    let mut reads = Reads::default();
    let mut arch = crate::archive::Counter::new(cx.archive);
    if let Some(cwd) = meta.raw_cwd.as_deref() {
        arch.see_cwd(cwd);
    }
    let db_disp = display_path(t3_db_path);
    let mut tr = Trace {
        evidence: db_disp.clone(),
        locator_prefix: Some(format!("thread:{t3_thread_id} ordinal ")),
        ..Trace::default()
    };

    let cwd = meta.raw_cwd.as_deref();
    let mut start: Option<i64> = None;
    let mut end: Option<i64> = None;
    let mut turn_start: Option<i64> = None;
    let mut last_ts: Option<i64> = None;
    let mut turns = 0u64;
    let mut active = 0i64;
    let mut timed = 0u64;
    let mut bad_items = 0u64;

    for item in items {
        let ord = item.ordinal.max(0) as u64;
        let p: TurnItemPayload = match serde_json::from_str(&item.payload_json) {
            Ok(p) => p,
            Err(_) => {
                bad_items += 1;
                continue;
            }
        };
        let st_ts = p.started_at.as_deref().and_then(parse_ts);
        let en_ts = p
            .completed_at
            .as_deref()
            .and_then(parse_ts)
            .or_else(|| p.updated_at.as_deref().and_then(parse_ts))
            .or_else(|| parse_ts(&item.updated_at));
        let item_ts = st_ts.or(en_ts);
        if let Some(t) = st_ts {
            start = Some(start.map_or(t, |c| c.min(t)));
            end = Some(end.map_or(t, |c| c.max(t)));
        }
        if let Some(t) = en_ts {
            start = Some(start.map_or(t, |c| c.min(t)));
            end = Some(end.map_or(t, |c| c.max(t)));
        }
        if let Some(t) = item_ts {
            tr.times.push(t);
        }

        let latency = match (st_ts, en_ts) {
            (Some(a), Some(b)) => Some((b - a).max(0) as u64),
            _ => None,
        };
        let failed = item.status == "failed";
        let finished = matches!(
            item.status.as_str(),
            "completed" | "failed" | "interrupted" | "cancelled"
        );

        match item.kind.as_str() {
            "user_message" => {
                if is_present_json(p.idle_compaction.as_ref()) {
                    continue;
                }
                if let (Some(st), Some(lt)) = (turn_start, last_ts) {
                    active += (lt - st).max(0);
                    timed += 1;
                    tr.intervals.push((st, lt.max(st)));
                }
                turn_start = item_ts;
                last_ts = None;
                let trig = classify_turn_item_user_trigger(&p, turns == 0);
                s.turns_by_trigger
                    .entry(trig.to_string())
                    .or_default()
                    .add_turn();
                turns += 1;
            }
            "assistant_message" | "reasoning" => {
                maybe_start_promptless_turn(&mut s, &mut turn_start, &mut turns, item_ts);
                if let Some(t) = en_ts.or(st_ts) {
                    last_ts = Some(last_ts.map_or(t, |c| c.max(t)));
                }
            }
            "command_execution" => {
                maybe_start_promptless_turn(&mut s, &mut turn_start, &mut turns, item_ts);
                if let Some(t) = en_ts.or(st_ts) {
                    last_ts = Some(last_ts.map_or(t, |c| c.max(t)));
                }
                let cmd = p.input.as_ref().and_then(|v| v.as_str());
                let (chars, out_str) = value_text_len(p.output.as_ref());
                let mut query = false;
                if let Some(cmd) = cmd {
                    tr.command(cmd, ord);
                    query = arch.shell(cmd, cwd);
                    if let Some((path, range)) = shell_read(cmd, cwd) {
                        tr.read(&path, &range, ord);
                        arch.read(&path);
                        reads.calls += 1;
                        reads.result_chars += chars;
                    }
                }
                let exit_code = out_str.and_then(command_exit_code);
                let no_hit = query && exit_code == Some(1);
                if no_hit {
                    arch.no_hit();
                }
                let is_err = !no_hit && (failed || exit_code.is_some_and(|c| c != 0));
                let stat = s.tools.entry("run_command".into()).or_default();
                stat.calls += 1;
                if finished {
                    stat.results += 1;
                    if is_err {
                        stat.errors += 1;
                    }
                    if let Some(lat) = latency {
                        stat.latency_ms_total += lat;
                        stat.latency_ms_max = stat.latency_ms_max.max(lat);
                    }
                    stat.result_chars_total += chars;
                    stat.result_chars_max = stat.result_chars_max.max(chars);
                    tr.outcomes.push((is_err, ord));
                    if chars >= cx.large_output_chars {
                        tr.large_outputs.push(("run_command".into(), chars, ord));
                    }
                }
            }
            "dynamic_tool" => {
                maybe_start_promptless_turn(&mut s, &mut turn_start, &mut turns, item_ts);
                if let Some(t) = en_ts.or(st_ts) {
                    last_ts = Some(last_ts.map_or(t, |c| c.max(t)));
                }
                let name = p.tool_name.unwrap_or_else(|| "dynamic_tool".into());
                let args = p.input.as_ref().and_then(|v| v.as_object());
                let (chars, _) = value_text_len(p.output.as_ref());
                match name.as_str() {
                    "Read" | "read_file" | "view_file" => {
                        if let Some(path) =
                            arg_str(args, &["Path", "AbsolutePath", "path", "file_path"])
                        {
                            tr.read(&path, &read_range(args), ord);
                            if let Some(abs) = resolve_path(cwd, &path) {
                                arch.read(&abs);
                            }
                        }
                        reads.calls += 1;
                        reads.result_chars += chars;
                    }
                    "grep_search" => {
                        let sp = arg_str(args, &["SearchPath", "path"]);
                        arch.grep_tool(sp.as_deref(), cwd);
                    }
                    "call_mcp_tool" => {
                        if let Some(tn) = arg_str(args, &["ToolName", "tool_name"]) {
                            arch.tool(&tn);
                        }
                    }
                    _ => {
                        arch.tool(&name);
                    }
                }
                if is_poll_tool(&name, args) {
                    *tr.polls.entry(name.clone()).or_default() += 1;
                }
                let stat = s.tools.entry(name.clone()).or_default();
                stat.calls += 1;
                if finished {
                    stat.results += 1;
                    if failed {
                        stat.errors += 1;
                    }
                    if let Some(lat) = latency {
                        stat.latency_ms_total += lat;
                        stat.latency_ms_max = stat.latency_ms_max.max(lat);
                    }
                    stat.result_chars_total += chars;
                    stat.result_chars_max = stat.result_chars_max.max(chars);
                    tr.outcomes.push((failed, ord));
                    if chars >= cx.large_output_chars {
                        tr.large_outputs.push((name, chars, ord));
                    }
                }
            }
            "file_change" | "file_search" => {
                maybe_start_promptless_turn(&mut s, &mut turn_start, &mut turns, item_ts);
                if let Some(t) = en_ts.or(st_ts) {
                    last_ts = Some(last_ts.map_or(t, |c| c.max(t)));
                }
                let stat = s.tools.entry(item.kind.clone()).or_default();
                stat.calls += 1;
                if finished {
                    stat.results += 1;
                    if failed {
                        stat.errors += 1;
                    }
                    if let Some(lat) = latency {
                        stat.latency_ms_total += lat;
                        stat.latency_ms_max = stat.latency_ms_max.max(lat);
                    }
                    tr.outcomes.push((failed, ord));
                }
            }
            "web_search" => {
                maybe_start_promptless_turn(&mut s, &mut turn_start, &mut turns, item_ts);
                if let Some(t) = en_ts.or(st_ts) {
                    last_ts = Some(last_ts.map_or(t, |c| c.max(t)));
                }
                let stat = s.tools.entry("search_web".into()).or_default();
                stat.calls += 1;
                if finished {
                    stat.results += 1;
                    if failed {
                        stat.errors += 1;
                    }
                    if let Some(lat) = latency {
                        stat.latency_ms_total += lat;
                        stat.latency_ms_max = stat.latency_ms_max.max(lat);
                    }
                    tr.outcomes.push((failed, ord));
                    *s.web
                        .entry("(web-search)".into())
                        .or_default()
                        .entry(if failed { "error-other" } else { "ok" }.into())
                        .or_default() += 1;
                }
            }
            "compaction" => {
                s.compactions.count += 1;
                s.compactions.unknown += 1;
            }
            "error" => {
                let raw_class = p
                    .failure
                    .and_then(|f| f.class)
                    .unwrap_or_else(|| "provider_error".into());
                let lower = raw_class.to_ascii_lowercase();
                if lower.starts_with("rate_limit")
                    || lower.contains("quota")
                    || lower.contains("resource_exhausted")
                {
                    let key = if lower.starts_with("rate_limit") {
                        raw_class.clone()
                    } else {
                        format!("rate_limit:{raw_class}")
                    };
                    *s.api_errors.entry(key).or_default() += 1;
                    s.rate_limits.limit_errors += 1;
                    tr.rate_limit_lines.push(ord);
                    *s.rate_limits.limit_types.entry(raw_class).or_default() += 1;
                } else {
                    *s.api_errors.entry(raw_class).or_default() += 1;
                    tr.api_error_lines.push(ord);
                }
            }
            "run_interrupt_result" => {
                s.aborts += 1;
            }
            _ => {}
        }
    }

    if let (Some(st), Some(lt)) = (turn_start, last_ts) {
        active += (lt - st).max(0);
        timed += 1;
        tr.intervals.push((st, lt.max(st)));
    } else if turn_start.is_some() {
        s.open_turns += 1;
    }

    s.set_span(start, end);
    s.turns = (turns > 0).then_some(turns);
    s.active_ms = (timed > 0).then_some(active);
    s.active_basis =
        "antigravity: reconstructed from T3 orchestration_v2_projection_turn_items".into();
    s.error_basis =
        "antigravity: T3 turn_item status == failed or non-zero command_execution exit code".into();
    s.token_basis =
        "antigravity: transcript.jsonl rotated; reconstructed from T3 orchestration_v2_projection_turn_items (no token data)"
            .into();
    s.reads = Some(reads);
    s.archive = Some(arch.finish());
    s.finish_cost(
        "antigravity: transcript.jsonl rotated; token counts unavailable in T3 turn items",
        0.0,
    );
    apply_billing(&mut s, cx.billing);
    s.transcript = Some(Transcript {
        path: Some(db_disp),
        status: "turn-items".into(),
        lines: items.len() as u64,
        bad_lines: bad_items,
        ..Transcript::default()
    });
    s.notes.push(
        "transcript.jsonl rotated; tools, commands and timing reconstructed from T3 orchestration_v2_projection_turn_items without token counts"
            .into(),
    );

    Parsed {
        session: s,
        trace: tr,
        children: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static DEFAULT_BILLING: BillingPolicy = BillingPolicy {
        mode: None,
        plan_type: None,
        basis: None,
    };

    fn test_ctx<'a>(pricing: &'a Pricing, tz: &'a TimeZone) -> Ctx<'a> {
        Ctx {
            pricing,
            tz,
            include_titles: false,
            large_output_chars: 100_000,
            context_ratio: 0.9,
            archive: &crate::archive::TEST,
            billing: &DEFAULT_BILLING,
        }
    }

    fn base_meta() -> Meta {
        Meta {
            raw_cwd: Some("/work/proj".into()),
            role: "main".into(),
            parent_id: None,
            spawn: None,
            match_basis: "t3-link".into(),
            title: Some("SECRET".into()),
            client: None,
        }
    }

    #[test]
    fn model_and_effort_split() {
        assert_eq!(
            split_model_effort("gemini-4-neon-high"),
            ("gemini-4-neon".into(), Some("high".into()))
        );
        assert_eq!(
            split_model_effort("gemini-4-neon-xhigh"),
            ("gemini-4-neon".into(), Some("xhigh".into()))
        );
        assert_eq!(
            split_model_effort("gemini-helium-xhigh"),
            ("gemini-helium".into(), Some("xhigh".into()))
        );
        assert_eq!(
            split_model_effort("claude-opus-5-5-medium"),
            ("claude-opus-5-5".into(), Some("medium".into()))
        );
        assert_eq!(
            split_model_effort("gemini-4-neon"),
            ("gemini-4-neon".into(), None)
        );
        assert_eq!(split_model_effort("-high"), ("-high".into(), None));
    }

    #[test]
    fn args_headers_and_subagent_id_parse() {
        assert_eq!(
            decode_arg_str(&serde_json::json!("\"/work/proj/a.rs\"")).as_deref(),
            Some("/work/proj/a.rs")
        );
        assert_eq!(
            decode_arg_str(&serde_json::json!("/work/proj/a.rs")).as_deref(),
            Some("/work/proj/a.rs")
        );
        let m: serde_json::Map<String, Value> =
            serde_json::from_str(r#"{"StartLine":"10","EndLine":"40"}"#).unwrap();
        assert_eq!(read_range(Some(&m)), "lines 10-40");
        assert_eq!(read_range(None), "whole");

        let body = "Created At: 2026-11-30T18:36:51+09:00\nCompleted At: 2026-11-30T18:36:53+09:00\nCreated the following subagent:\n{\n  \"conversationId\":  \"2498ee4c-4269-48aa-ba7c-dfa8bb0e43a6\"\n}\n";
        let (c, d, rest) = parse_header_timestamps(body);
        assert_eq!(d.unwrap() - c.unwrap(), 2000);
        assert_eq!(
            extract_subagent_conversation_id(rest).as_deref(),
            Some("2498ee4c-4269-48aa-ba7c-dfa8bb0e43a6")
        );
        assert_eq!(
            command_exit_code("Command exited with code 0.\n\nok"),
            Some(0)
        );
        assert_eq!(command_exit_code("Command exited with code 1.\n"), Some(1));
        assert_eq!(command_exit_code("Showing lines 1-5"), None);
    }

    #[test]
    fn error_message_classification() {
        assert_eq!(
            classify_error_message(
                "API error (attempt 1): transport error (Unavailable, HTTP 503): No capacity"
            ),
            Some(("http_503".into(), None))
        );
        assert_eq!(
            classify_error_message("API error (attempt 1): HTTP 429 RESOURCE_EXHAUSTED"),
            Some(("rate_limit:http_429".into(), Some("http_429".into())))
        );
        assert_eq!(
            classify_error_message("board: repo paused, so this turn stopped."),
            None
        );
    }

    #[test]
    fn transcript_parses_tokens_tools_archive_compactions_and_children() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);
        let mut stats = Stats::default();
        let text = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-30T09:00:00Z","content":"hi"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-30T09:00:02Z","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":5000,"output_tokens":200,"tool_calls":[{"name":"read_file","args":{"Path":"\"/work/proj/docs/research/START.md\"","StartLine":"1","EndLine":"50"}},{"name":"run_command","args":{"CommandLine":"\"lab search nothing\""}},{"name":"invoke_subagent","args":{"TypeName":"\"self\"","Role":"\"Diff Reviewer\""}}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:03Z","content":"Created At: 2026-11-30T09:00:02Z\nCompleted At: 2026-11-30T09:00:03Z\nline1\n"}"#,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:04Z","content":"Created At: 2026-11-30T09:00:03Z\nCompleted At: 2026-11-30T09:00:04Z\nCommand exited with code 1.\n\nno hit"}"#,
            r#"{"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:05Z","content":"Created At: 2026-11-30T09:00:04Z\nCompleted At: 2026-11-30T09:00:05Z\nCreated the following subagent:\n{\n  \"conversationId\": \"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\"\n}\n"}"#,
            r##"{"step_index":5,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-11-30T09:00:10Z","input_tokens":500,"cache_read_tokens":20000,"output_tokens":300,"content":"# Resuming"}"##,
            r#"{"step_index":6,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","created_at":"2026-11-30T09:00:11Z","error":"API error (attempt 1): transport error (Unavailable, HTTP 503): No capacity"}"#,
        ]
        .join("\n");

        let p = parse_transcript(
            "11111111-2222-3333-4444-555555555555",
            Path::new("/tmp/transcript.jsonl"),
            &text,
            base_meta(),
            &cx,
            &mut stats,
        );
        assert_eq!(p.session.source, "antigravity");
        assert_eq!(p.session.turns, Some(1));
        assert_eq!(p.session.active_ms, Some(10_000));
        let tot = p.session.total.as_ref().unwrap();
        assert_eq!(tot.requests, 2);
        assert_eq!(tot.tokens.input, 1500);
        assert_eq!(tot.tokens.cache_read, 25_000);
        assert_eq!(tot.tokens.output, 500);
        assert_eq!(tot.unpriced_requests, 0);
        let expect_usd = (1500.0 * 3.00 + 25_000.0 * 0.15 + 500.0 * 15.00) / 1e6;
        assert!((p.session.cost.usd.unwrap() - expect_usd).abs() < 1e-12);
        assert!(p.session.cost.unpriced_models.is_empty());
        assert!(
            p.session
                .cost
                .basis
                .contains("google standard service tier")
        );
        assert_eq!(p.session.context_window, Some(1_048_576));
        assert_eq!(p.session.billing.mode, "unknown");
        assert!(p.session.by_effort.contains_key("high"));
        assert_eq!(p.session.compactions.count, 1);
        assert_eq!(p.session.api_errors.get("http_503"), Some(&1));
        // lab search exit 1 is a no-hit, not a tool error.
        assert_eq!(p.session.tools["run_command"].errors, 0);
        let arch = p.session.archive.as_ref().unwrap();
        assert_eq!(arch.searches, 1);
        assert_eq!(arch.no_hit_searches, 1);
        assert_eq!(arch.reads, Some(1));
        assert_eq!(p.session.reads.as_ref().unwrap().calls, 1);
        assert_eq!(
            p.children,
            vec![ChildSpawn {
                conversation_id: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
                mechanism: "antigravity-subagent".into(),
                agent_type: Some("self".into()),
                raw_cwd: None,
            }]
        );
    }

    #[test]
    fn parallel_out_of_order_tool_completion_keeps_max_turn_time_and_ignores_non_subagent_bodies() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);
        let mut stats = Stats::default();
        // Tool 1 takes 60s; Tool 2 finishes in 1s and prints a fake subagent snippet.
        let text = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-30T09:00:00Z","content":"hi"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-30T09:00:02Z","model":"gemini-4-neon-high","input_tokens":100,"cache_read_tokens":0,"output_tokens":10,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"sleep 60\""}},{"name":"read_file","args":{"Path":"\"/work/proj/log.txt\""}}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:02Z","content":"Created At: 2026-11-30T09:00:02Z\nCompleted At: 2026-11-30T09:01:02Z\nCommand exited with code 0.\n"}"#,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:02Z","content":"Created At: 2026-11-30T09:00:02Z\nCompleted At: 2026-11-30T09:00:03Z\nCreated the following subagent:\n{\"conversationId\": \"99999999-9999-9999-9999-999999999999\"}\n"}"#,
        ]
        .join("\n");
        let p = parse_transcript(
            "11111111-2222-3333-4444-555555555555",
            Path::new("/tmp/transcript.jsonl"),
            &text,
            base_meta(),
            &cx,
            &mut stats,
        );
        // Active turn time must keep the 09:01:02 max completion (62s), not regress to 09:00:03 (3s).
        assert_eq!(p.session.active_ms, Some(62_000));
        // read_file body must NOT inject a child subagent.
        assert!(p.children.is_empty());
    }

    #[test]
    fn turn_items_reconstruct_rotated_session() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);
        let items = vec![
            TurnItem {
                ordinal: 1,
                kind: "user_message".into(),
                status: "completed".into(),
                updated_at: "2026-11-28T13:00:00Z".into(),
                payload_json: r#"{"startedAt":"2026-11-28T13:00:00Z","completedAt":"2026-11-28T13:00:00Z"}"#.into(),
            },
            TurnItem {
                ordinal: 2,
                kind: "dynamic_tool".into(),
                status: "completed".into(),
                updated_at: "2026-11-28T13:00:02Z".into(),
                payload_json: r#"{"startedAt":"2026-11-28T13:00:01Z","completedAt":"2026-11-28T13:00:02Z","toolName":"Read","input":{"Path":"/work/proj/docs/research/START.md"},"output":"hello"}"#.into(),
            },
            TurnItem {
                ordinal: 3,
                kind: "command_execution".into(),
                status: "failed".into(),
                updated_at: "2026-11-28T13:00:05Z".into(),
                payload_json: r#"{"startedAt":"2026-11-28T13:00:03Z","completedAt":"2026-11-28T13:00:05Z","input":"cargo test","output":"Command exited with code 101.\nfailed"}"#.into(),
            },
            TurnItem {
                ordinal: 4,
                kind: "compaction".into(),
                status: "completed".into(),
                updated_at: "2026-11-28T13:00:06Z".into(),
                payload_json: r#"{"startedAt":"2026-11-28T13:00:06Z","completedAt":"2026-11-28T13:00:06Z"}"#.into(),
            },
            TurnItem {
                ordinal: 5,
                kind: "error".into(),
                status: "failed".into(),
                updated_at: "2026-11-28T13:00:07Z".into(),
                payload_json: r#"{"startedAt":"2026-11-28T13:00:07Z","completedAt":"2026-11-28T13:00:07Z","failure":{"class":"provider_error"}}"#.into(),
            },
            TurnItem {
                ordinal: 6,
                kind: "error".into(),
                status: "failed".into(),
                updated_at: "2026-11-28T13:00:08Z".into(),
                payload_json: r#"{"startedAt":"2026-11-28T13:00:08Z","completedAt":"2026-11-28T13:00:08Z","failure":{"class":"rate_limit_exceeded"}}"#.into(),
            },
            TurnItem {
                ordinal: 7,
                kind: "dynamic_tool".into(),
                status: "completed".into(),
                updated_at: "2026-11-28T13:00:09Z".into(),
                payload_json: r#"{"startedAt":"2026-11-28T13:00:08Z","completedAt":"2026-11-28T13:00:09Z","toolName":"grep_search","input":{"SearchPath":"docs/research"},"output":"hit"}"#.into(),
            },
            TurnItem {
                ordinal: 8,
                kind: "dynamic_tool".into(),
                status: "completed".into(),
                updated_at: "2026-11-28T13:00:10Z".into(),
                payload_json: r#"{"startedAt":"2026-11-28T13:00:09Z","completedAt":"2026-11-28T13:00:10Z","toolName":"call_mcp_tool","input":{"ToolName":"archive_search"},"output":"[]"}"#.into(),
            },
        ];
        let p = parse_turn_items(
            "bbbbbbbb-cccc-dddd-eeee-ffffffffffff",
            "T-rot",
            Path::new("/tmp/statev2.sqlite"),
            &items,
            base_meta(),
            &cx,
        );
        assert_eq!(p.session.source, "antigravity");
        assert_eq!(p.session.total, None);
        assert_eq!(p.session.transcript.as_ref().unwrap().status, "turn-items");
        assert_eq!(p.session.turns, Some(1));
        assert_eq!(p.session.turns_by_trigger.len(), 1);
        assert_eq!(p.session.turns_by_trigger["first_prompt"].turns, 1);
        assert_eq!(p.session.turns_by_trigger["first_prompt"].requests, 0);
        assert_eq!(p.session.active_ms, Some(10_000));
        assert_eq!(p.session.tools["Read"].calls, 1);
        assert_eq!(p.session.tools["run_command"].errors, 1);
        assert_eq!(p.session.reads.as_ref().unwrap().calls, 1);
        let arch = p.session.archive.as_ref().unwrap();
        assert_eq!(arch.reads, Some(1));
        assert_eq!(arch.greps, Some(1));
        assert_eq!(arch.searches, 1);
        assert_eq!(p.session.compactions.count, 1);
        assert_eq!(p.session.api_errors.get("provider_error"), Some(&1));
        assert_eq!(p.session.rate_limits.limit_errors, 1);
        assert_eq!(
            p.session.rate_limits.limit_types.get("rate_limit_exceeded"),
            Some(&1)
        );
        assert_eq!(
            p.trace.locator_prefix.as_deref(),
            Some("thread:T-rot ordinal ")
        );
    }

    #[test]
    fn turn_items_classify_turns_by_trigger_and_preserve_turn_partition() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);

        let user_item = |ordinal: i64, ts: &str, payload: serde_json::Value| TurnItem {
            ordinal,
            kind: "user_message".into(),
            status: "completed".into(),
            updated_at: ts.into(),
            payload_json: payload.to_string(),
        };
        let assistant_item = |ordinal: i64, ts: &str| TurnItem {
            ordinal,
            kind: "assistant_message".into(),
            status: "completed".into(),
            updated_at: ts.into(),
            payload_json: serde_json::json!({
                "startedAt": ts,
                "completedAt": ts,
            })
            .to_string(),
        };

        let items = vec![
            // Turn 1: turns == 0 must always classify as first_prompt even with
            // automated metadata or wake-up text.
            user_item(
                1,
                "2026-12-30T01:00:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:00:00Z",
                    "createdBy": "agent",
                    "scheduledTaskId": "sched-initial",
                    "text": "Stop hook feedback:\ninitial task prompt",
                }),
            ),
            assistant_item(2, "2026-12-30T01:00:05Z"),
            // Turn 2: explicit user follow-up (with null/empty automated fields ignored).
            user_item(
                3,
                "2026-12-30T01:01:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:01:00Z",
                    "createdBy": "user",
                    "scheduledTaskId": null,
                    "senderThreadId": "",
                    "linkedSender": null,
                    "text": "Please also check the edge cases.",
                }),
            ),
            assistant_item(4, "2026-12-30T01:01:04Z"),
            // Turn 3: scheduledTaskId -> monitor_event (even if text looks like a plain prompt).
            user_item(
                5,
                "2026-12-30T01:02:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:02:00Z",
                    "createdBy": "user",
                    "scheduledTaskId": "sched-42",
                    "text": "Run the nightly health check.",
                }),
            ),
            assistant_item(6, "2026-12-30T01:02:03Z"),
            // Turn 4: senderThreadId -> subagent_message.
            user_item(
                7,
                "2026-12-30T01:03:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:03:00Z",
                    "createdBy": "agent",
                    "senderThreadId": "thread-child-1",
                    "text": "Subagent finished indexing.",
                }),
            ),
            assistant_item(8, "2026-12-30T01:03:02Z"),
            // Turn 5: linkedSender (object payload) -> subagent_message.
            user_item(
                9,
                "2026-12-30T01:04:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:04:00Z",
                    "createdBy": "agent",
                    "linkedSender": {"threadId": "thread-peer-2", "name": "reviewer"},
                    "text": "Peer review ready.",
                }),
            ),
            assistant_item(10, "2026-12-30T01:04:02Z"),
            // Turn 6: T3/Antigravity wrapped wake_up_hook text.
            user_item(
                11,
                "2026-12-30T01:05:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:05:00Z",
                    "createdBy": "system",
                    "text": "<t3_code_instructions>rules</t3_code_instructions>\n<user_request>\nStop hook feedback:\n[open-items]: finish filing\n</user_request>",
                }),
            ),
            assistant_item(12, "2026-12-30T01:05:02Z"),
            // Turn 7: Antigravity wrapped background_task text.
            user_item(
                13,
                "2026-12-30T01:06:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:06:00Z",
                    "createdBy": "user",
                    "text": "<USER_REQUEST>\n<task-notification><task-id>bg-1</task-id><status>completed</status></task-notification>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>",
                }),
            ),
            assistant_item(14, "2026-12-30T01:06:02Z"),
            // Turn 8: non-"user" createdBy whose text classifies as user_prompt -> system_message.
            user_item(
                15,
                "2026-12-30T01:07:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:07:00Z",
                    "createdBy": "system",
                    "text": "Automated orchestration check-in.",
                }),
            ),
            assistant_item(16, "2026-12-30T01:07:02Z"),
            // Turn 9: omitted createdBy with normal text -> user_prompt.
            user_item(
                17,
                "2026-12-30T01:08:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:08:00Z",
                    "text": "Looks good, wrap up.",
                }),
            ),
            assistant_item(18, "2026-12-30T01:08:02Z"),
        ];

        let p = parse_turn_items(
            "11111111-2222-3333-4444-555555555555",
            "T-trig",
            Path::new("/tmp/statev2.sqlite"),
            &items,
            base_meta(),
            &cx,
        );
        let s = &p.session;
        assert_eq!(s.transcript.as_ref().unwrap().bad_lines, 0);
        assert_eq!(s.turns, Some(9));
        assert_eq!(s.turns_by_trigger["first_prompt"].turns, 1);
        assert_eq!(s.turns_by_trigger["user_prompt"].turns, 2);
        assert_eq!(s.turns_by_trigger["monitor_event"].turns, 1);
        assert_eq!(s.turns_by_trigger["subagent_message"].turns, 2);
        assert_eq!(s.turns_by_trigger["wake_up_hook"].turns, 1);
        assert_eq!(s.turns_by_trigger["background_task"].turns, 1);
        assert_eq!(s.turns_by_trigger["system_message"].turns, 1);
        assert!(!s.turns_by_trigger.contains_key("unknown"));
        let trig_turns: u64 = s.turns_by_trigger.values().map(|v| v.turns).sum();
        assert_eq!(trig_turns, s.turns.unwrap());
        for st in s.turns_by_trigger.values() {
            assert_eq!(st.requests, 0);
            assert_eq!(st.tokens, Tokens::default());
        }

        // Prompt-less session starting with assistant/tool items records "unknown",
        // and any subsequent user_message classifies as a follow-up while preserving
        // sum(turns_by_trigger[k].turns) == s.turns.unwrap().
        let promptless_items = vec![
            TurnItem {
                ordinal: 1,
                kind: "dynamic_tool".into(),
                status: "completed".into(),
                updated_at: "2026-12-30T02:00:02Z".into(),
                payload_json: serde_json::json!({
                    "startedAt": "2026-12-30T02:00:00Z",
                    "completedAt": "2026-12-30T02:00:02Z",
                    "toolName": "Read",
                    "input": {"Path": "/work/proj/README.md"},
                    "output": "hi",
                })
                .to_string(),
            },
            TurnItem {
                ordinal: 2,
                kind: "command_execution".into(),
                status: "completed".into(),
                updated_at: "2026-12-30T02:00:05Z".into(),
                payload_json: serde_json::json!({
                    "startedAt": "2026-12-30T02:00:03Z",
                    "completedAt": "2026-12-30T02:00:05Z",
                    "input": "git status",
                    "output": "Command exited with code 0.\n",
                })
                .to_string(),
            },
            user_item(
                3,
                "2026-12-30T02:01:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T02:01:00Z",
                    "createdBy": "user",
                    "text": "Continue from here.",
                }),
            ),
            assistant_item(4, "2026-12-30T02:01:03Z"),
            // Timestamp-less user_message leaves turn_start=None, so the following
            // activity item opens a prompt-less "unknown" turn; both must be counted
            // in turns_by_trigger to preserve the partition invariant.
            TurnItem {
                ordinal: 5,
                kind: "user_message".into(),
                status: "completed".into(),
                updated_at: "not-a-timestamp".into(),
                payload_json: serde_json::json!({
                    "createdBy": "agent",
                    "text": "Orchestrator nudge",
                })
                .to_string(),
            },
            TurnItem {
                ordinal: 6,
                kind: "web_search".into(),
                status: "completed".into(),
                updated_at: "2026-12-30T02:02:05Z".into(),
                payload_json: serde_json::json!({
                    "startedAt": "2026-12-30T02:02:01Z",
                    "completedAt": "2026-12-30T02:02:05Z",
                })
                .to_string(),
            },
        ];
        let p2 = parse_turn_items(
            "22222222-3333-4444-5555-666666666666",
            "T-promptless",
            Path::new("/tmp/statev2.sqlite"),
            &promptless_items,
            base_meta(),
            &cx,
        );
        let s2 = &p2.session;
        assert_eq!(s2.turns, Some(4));
        assert_eq!(s2.turns_by_trigger["unknown"].turns, 2);
        assert_eq!(s2.turns_by_trigger["user_prompt"].turns, 1);
        assert_eq!(s2.turns_by_trigger["system_message"].turns, 1);
        let trig_turns_2: u64 = s2.turns_by_trigger.values().map(|v| v.turns).sum();
        assert_eq!(trig_turns_2, s2.turns.unwrap());
    }

    #[test]
    fn turn_items_exclude_idle_compaction_user_messages() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);

        let user_item = |ordinal: i64, ts: &str, payload: serde_json::Value| TurnItem {
            ordinal,
            kind: "user_message".into(),
            status: "completed".into(),
            updated_at: ts.into(),
            payload_json: payload.to_string(),
        };
        let assistant_item = |ordinal: i64, ts: &str| TurnItem {
            ordinal,
            kind: "assistant_message".into(),
            status: "completed".into(),
            updated_at: ts.into(),
            payload_json: serde_json::json!({
                "startedAt": ts,
                "completedAt": ts,
            })
            .to_string(),
        };

        let items = vec![
            // Leading idleCompaction row must not claim first_prompt or open a turn.
            user_item(
                1,
                "2026-12-30T00:55:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T00:55:00Z",
                    "createdBy": "user",
                    "idleCompaction": {"reason": "idle"},
                    "text": "Compacted context summary",
                }),
            ),
            // Turn 1: first real user message -> first_prompt (active interval: 01:00:00..01:00:10 = 10s).
            user_item(
                2,
                "2026-12-30T01:00:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:00:00Z",
                    "createdBy": "user",
                    "text": "Start working on the task.",
                }),
            ),
            assistant_item(3, "2026-12-30T01:00:03Z"),
            // Mid-turn idleCompaction row must not split or reset turn 1's active interval.
            user_item(
                4,
                "2026-12-30T01:00:05Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:00:05Z",
                    "createdBy": "user",
                    "idleCompaction": true,
                    "text": "Mid-turn compaction note",
                }),
            ),
            assistant_item(5, "2026-12-30T01:00:10Z"),
            // Between-turns idleCompaction row must not open a fake turn or affect turn 1's interval.
            user_item(
                6,
                "2026-12-30T01:30:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T01:30:00Z",
                    "createdBy": "user",
                    "idleCompaction": {"reason": "idle", "compactedAt": "2026-12-30T01:30:00Z"},
                    "text": "Session compacted while idle",
                }),
            ),
            // Turn 2: explicit null idleCompaction is still a real user turn (02:00:00..02:00:05 = 5s).
            user_item(
                7,
                "2026-12-30T02:00:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T02:00:00Z",
                    "createdBy": "user",
                    "idleCompaction": null,
                    "text": "Now run the verification checks.",
                }),
            ),
            assistant_item(8, "2026-12-30T02:00:05Z"),
            // Turn 3: false/empty idleCompaction is still a real user turn (02:01:00..02:01:03 = 3s).
            user_item(
                9,
                "2026-12-30T02:01:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T02:01:00Z",
                    "createdBy": "user",
                    "idleCompaction": false,
                    "text": "Looks good, wrap up.",
                }),
            ),
            assistant_item(10, "2026-12-30T02:01:03Z"),
            // Trailing idleCompaction row must not increment turns or open_turns.
            user_item(
                11,
                "2026-12-30T02:30:00Z",
                serde_json::json!({
                    "startedAt": "2026-12-30T02:30:00Z",
                    "createdBy": "user",
                    "idleCompaction": {"reason": "idle"},
                    "text": "Final idle compaction summary",
                }),
            ),
        ];

        let p = parse_turn_items(
            "33333333-4444-5555-6666-777777777777",
            "T-idle-compact",
            Path::new("/tmp/statev2.sqlite"),
            &items,
            base_meta(),
            &cx,
        );
        let s = &p.session;
        assert_eq!(s.turns, Some(3));
        assert_eq!(s.open_turns, 0);
        assert_eq!(s.active_ms, Some(18_000));
        assert_eq!(
            p.trace.intervals,
            vec![
                (
                    parse_ts("2026-12-30T01:00:00Z").unwrap(),
                    parse_ts("2026-12-30T01:00:10Z").unwrap(),
                ),
                (
                    parse_ts("2026-12-30T02:00:00Z").unwrap(),
                    parse_ts("2026-12-30T02:00:05Z").unwrap(),
                ),
                (
                    parse_ts("2026-12-30T02:01:00Z").unwrap(),
                    parse_ts("2026-12-30T02:01:03Z").unwrap(),
                ),
            ]
        );
        assert_eq!(s.turns_by_trigger.len(), 2);
        assert_eq!(s.turns_by_trigger["first_prompt"].turns, 1);
        assert_eq!(s.turns_by_trigger["user_prompt"].turns, 2);
        let trig_turns: u64 = s.turns_by_trigger.values().map(|v| v.turns).sum();
        assert_eq!(trig_turns, s.turns.unwrap());

        // Session with only an idleCompaction user_message has no turns or active time.
        let only_compaction = vec![user_item(
            1,
            "2026-12-30T03:00:00Z",
            serde_json::json!({
                "startedAt": "2026-12-30T03:00:00Z",
                "createdBy": "user",
                "idleCompaction": {"reason": "idle"},
                "text": "Only compaction",
            }),
        )];
        let p_only = parse_turn_items(
            "44444444-5555-6666-7777-888888888888",
            "T-only-idle-compact",
            Path::new("/tmp/statev2.sqlite"),
            &only_compaction,
            base_meta(),
            &cx,
        );
        assert_eq!(p_only.session.turns, None);
        assert_eq!(p_only.session.open_turns, 0);
        assert_eq!(p_only.session.active_ms, None);
        assert!(p_only.session.turns_by_trigger.is_empty());
    }

    #[test]
    fn index_discovers_nested_orca_cli_and_direct_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join(
            "hash1/antigravity-acp/brain/11111111-1111-1111-1111-111111111111/.system_generated/logs/transcript.jsonl",
        );
        let p2 = tmp.path().join(
            "hash2/brain/22222222-2222-2222-2222-222222222222/.system_generated/logs/transcript.jsonl",
        );
        let p3 = tmp.path().join(
            "brain/33333333-3333-3333-3333-333333333333/.system_generated/logs/transcript.jsonl",
        );
        for p in [&p1, &p2, &p3] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "{}\n").unwrap();
        }
        let idx = Index::build(tmp.path());
        assert_eq!(
            idx.transcripts
                .get("11111111-1111-1111-1111-111111111111")
                .map(|e| e.path.as_path()),
            Some(p1.as_path())
        );
        assert_eq!(
            idx.transcripts
                .get("22222222-2222-2222-2222-222222222222")
                .map(|e| e.path.as_path()),
            Some(p2.as_path())
        );
        assert_eq!(
            idx.transcripts
                .get("33333333-3333-3333-3333-333333333333")
                .map(|e| e.path.as_path()),
            Some(p3.as_path())
        );
    }

    #[test]
    fn conversation_summaries_db_and_transcript_cwd_extraction() {
        let tmp = tempfile::tempdir().unwrap();
        let brain = tmp.path().join("brain");
        std::fs::create_dir_all(&brain).unwrap();
        let db = tmp.path().join("conversation_summaries.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                workspace_uris TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER
            );
            INSERT INTO conversation_summaries VALUES (
                'u1',
                'Orca Check',
                '[\"file:///Users/test/Application%20Support/proj\",\"file:///tmp/scratch\"]',
                '',
                0
            );
            INSERT INTO conversation_summaries VALUES (
                'u2',
                'Child',
                '[\"file:///Users/test/Application%20Support/proj\"]',
                'u1',
                1
            );",
        )
        .unwrap();
        drop(conn);

        let map = load_conversation_summaries(&brain).unwrap();
        let s1 = &map["u1"];
        assert_eq!(s1.title.as_deref(), Some("Orca Check"));
        assert_eq!(
            s1.workspace_paths,
            vec!["/Users/test/Application Support/proj", "/tmp/scratch"]
        );
        assert_eq!(s1.parent_id, None);
        let s2 = &map["u2"];
        assert_eq!(s2.parent_id.as_deref(), Some("u1"));
        assert_eq!(s2.nesting_depth, Some(1));

        // Fallback transcript cwd extraction handles prompt headers & explicit Cwd,
        // while ignoring unrelated read_file paths.
        assert_eq!(
            extract_transcript_cwd(
                r#"{"type":"USER_INPUT","content":"Command Working Directory: /work/proj\n"}"#
            )
            .as_deref(),
            Some("/work/proj")
        );
        assert_eq!(
            extract_transcript_cwd(
                r#"{"type":"USER_INPUT","content":"Active Workspaces:\n- /work/proj/\n"}"#
            )
            .as_deref(),
            Some("/work/proj")
        );
        assert_eq!(
            extract_transcript_cwd(
                r#"{"type":"PLANNER_RESPONSE","tool_calls":[{"name":"read_file","args":{"Path":"\"/work/proj/a.rs\""}}]}"#
            ),
            None
        );
    }

    #[test]
    fn acp_transcript_parses_turns_tokens_tools_errors_and_children() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);
        let mut stats = Stats::default();
        let u_child = "cccccccc-1111-2222-3333-444444444444";
        let text = [
            r#"{"at":"2026-12-25T19:46:46.000Z","dir":"client","payload":{"id":1,"jsonrpc":"2.0","method":"initialize","params":{}},"run_id":"run-1","session_id":null}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:46.500Z","dir":"client","payload":{"id":2,"jsonrpc":"2.0","method":"session/new","params":{"cwd":"/work/proj","model":"gemini-4-neon","options":{"thought_level":"high"}}},"run_id":"run-1","session_id":null}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:47.000Z","dir":"agent","payload":{"id":2,"jsonrpc":"2.0","result":{"sessionId":"11111111-aaaa-bbbb-cccc-222222222222"}},"run_id":"run-1","session_id":null}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:48.000Z","dir":"client","payload":{"id":3,"jsonrpc":"2.0","method":"session/prompt","params":{"prompt":[{"text":"SECRET","type":"text"}],"sessionId":"11111111-aaaa-bbbb-cccc-222222222222"}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:49.000Z","dir":"agent","payload":{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"session_info_update","title":"SECRET TITLE"}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:49.500Z","dir":"agent","payload":{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update","size":1048576,"used":50000}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:50.000Z","dir":"agent","payload":{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"c1","name":"run_command","args":{"CommandLine":"cargo test"}}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:52.000Z","dir":"agent","payload":{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","name":"run_command","status":"failed","content":[{"content":{"text":"Command exited with code 101.\nfailed"}}]}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            // Duplicate terminal update for c1 must be ignored.
            r#"{"at":"2026-12-25T19:46:52.100Z","dir":"agent","payload":{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","name":"run_command","status":"failed","content":[{"content":{"text":"Command exited with code 101.\nfailed"}}]}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:53.000Z","dir":"agent","payload":{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"c2","name":"invoke_subagent","args":{"TypeName":"self"}}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            // Standard ACP tool_call without `name`: must fall back to `kind`, NEVER `title` (privacy).
            r#"{"at":"2026-12-25T19:46:53.500Z","dir":"agent","payload":{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"c3","kind":"read","title":"Read /Users/alice/SECRET-TOKEN.txt"}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            r#"{"at":"2026-12-25T19:46:53.600Z","dir":"agent","payload":{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"c3","kind":"read","title":"Read /Users/alice/SECRET-TOKEN.txt","status":"completed"}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
            format!(
                r#"{{"at":"2026-12-25T19:46:54.000Z","dir":"agent","payload":{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"tool_call_update","toolCallId":"c2","name":"invoke_subagent","status":"completed","content":[{{"content":{{"text":"{{\"conversationId\": \"{u_child}\"}}"}}}}]}}}}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}}"#
            ),
            // Large multi-step turn aggregate (1.5M cachedRead) must NOT overwrite usage_update max_prompt_tokens (50k)
            // or falsely trigger near-context-window.
            r#"{"at":"2026-12-25T19:47:00.000Z","dir":"agent","payload":{"id":3,"jsonrpc":"2.0","result":{"stopReason":"end_turn","usage":{"cachedReadTokens":1500000,"cachedWriteTokens":0,"inputTokens":2000,"outputTokens":500,"thoughtTokens":200,"totalTokens":1502500}}},"run_id":"run-1","session_id":"11111111-aaaa-bbbb-cccc-222222222222"}"#.to_string(),
        ]
        .join("\n");

        let peeked = peek_acp_meta(&text);
        assert!(peeked.is_acp);
        assert_eq!(peeked.cwd.as_deref(), Some("/work/proj"));
        assert_eq!(
            peeked.session_id.as_deref(),
            Some("11111111-aaaa-bbbb-cccc-222222222222")
        );
        assert_eq!(peeked.title.as_deref(), Some("SECRET TITLE"));

        let mut meta = base_meta();
        meta.match_basis = "cwd".into();
        meta.client = Some("agent-board".into());
        meta.title = None;
        let p = parse_acp_transcript(
            "11111111-aaaa-bbbb-cccc-222222222222",
            Path::new("/tmp/run-1.jsonl"),
            &text,
            meta,
            &cx,
            &mut stats,
        );
        assert_eq!(p.session.source, "antigravity");
        assert_eq!(p.session.client.as_deref(), Some("agent-board"));
        assert_eq!(p.session.title, None); // include_titles is false
        assert_eq!(p.session.turns, Some(1));
        assert_eq!(p.session.active_ms, Some(12_000));
        assert_eq!(p.session.context_window, Some(1_048_576));
        // max_prompt_tokens stays 50,000 from usage_update, NOT 1,502,000 turn sum.
        assert_eq!(p.session.max_prompt_tokens, Some(50_000));
        assert!(p.trace.near_context.is_empty());
        assert!(p.session.tools.contains_key("read"));
        assert!(!p.session.tools.keys().any(|k| k.contains("SECRET-TOKEN")));
        let tot = p.session.total.as_ref().unwrap();
        assert_eq!(tot.requests, 1);
        assert_eq!(tot.tokens.input, 2000);
        assert_eq!(tot.tokens.cache_read, 1_500_000);
        assert_eq!(tot.tokens.output, 500);
        assert_eq!(tot.tokens.reasoning, 200);
        assert_eq!(p.session.turns_by_trigger.len(), 1);
        let fp = &p.session.turns_by_trigger["first_prompt"];
        assert_eq!(fp.turns, 1);
        assert_eq!(fp.requests, 1);
        assert_eq!(fp.tokens, tot.tokens);
        assert!((fp.priced_usd - p.session.cost.priced_usd).abs() < 1e-12);
        assert!(p.session.by_effort.contains_key("high"));
        assert_eq!(p.session.tools["run_command"].calls, 1);
        assert_eq!(p.session.tools["run_command"].results, 1);
        assert_eq!(p.session.tools["run_command"].errors, 1);
        assert_eq!(
            p.children,
            vec![ChildSpawn {
                conversation_id: u_child.into(),
                mechanism: "antigravity-subagent".into(),
                agent_type: Some("self".into()),
                raw_cwd: None,
            }]
        );
    }

    #[test]
    fn workflow_log_and_task_id_extractors() {
        let log = "\
Duration: 12m1s
Workflow \"SMH\" completed.
Logs:
- [phase] Scouts
- [agent:self] ETF Scout (NVDA): done (6e775c14-f86c-4718-a787-d4330a204e73): see (99999999-9999-9999-9999-999999999999)
- [agent:self] Review: PR (11111111-1111-1111-1111-111111111111): done, turn 2 (f2e5c2da-1858-4044-b413-c4987bae91a1): {\"ok\":true}
- [agent:research] 日本語ロール (テスト): error (e1ec2574-e7ce-4a20-872e-6a0f35032f3c): missing
- [agent:self] Running scout: running (22244c5c-5d60-4006-b16f-320df22a6658)
Output:
- [agent:self] Fake stdout: done (aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee): nope
";
        assert_eq!(
            extract_workflow_children(log),
            vec![
                (
                    "6e775c14-f86c-4718-a787-d4330a204e73".into(),
                    Some("self".into())
                ),
                (
                    "f2e5c2da-1858-4044-b413-c4987bae91a1".into(),
                    Some("self".into())
                ),
                (
                    "e1ec2574-e7ce-4a20-872e-6a0f35032f3c".into(),
                    Some("research".into())
                ),
                (
                    "22244c5c-5d60-4006-b16f-320df22a6658".into(),
                    Some("self".into())
                ),
            ]
        );
        // Output: stops parsing even when no Logs: header precedes it.
        assert!(
            extract_workflow_children(
                "Workflow \"Empty\" completed.\nOutput:\n- [agent:self] Fake: done (aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee): nope\n"
            )
            .is_empty()
        );

        let conv = "a9c2b776-74ff-45e4-b646-84ae2648c45a";
        let bg = format!(
            "Tool is running as a background task with task id: {conv}/task-102\n\
             Task logs are available at: file:///x/brain/{conv}/.system_generated/tasks/task-102.log"
        );
        let tid = extract_background_task_id(&bg).unwrap();
        assert_eq!(tid, format!("{conv}/task-102"));
        assert_eq!(
            task_log_filename(&tid, &bg, conv).as_deref(),
            Some("task-102.log")
        );
        // Reject path traversal, foreign conversation paths, and paths inside Output:.
        assert_eq!(
            extract_task_log_filename(
                &format!(
                    "Task logs are available at: file:///x/brain/{conv}/.system_generated/tasks/../../etc/passwd"
                ),
                conv
            ),
            None
        );
        assert_eq!(
            extract_task_log_filename(
                &format!(
                    "Workflow done.\nOutput:\nTask logs are available at: file:///x/brain/{conv}/.system_generated/tasks/task-999.log"
                ),
                conv
            ),
            None
        );
        assert_eq!(
            extract_truncated_step_output(
                &format!(
                    "The tool's output was truncated due to being too long. You can find the full output in a file at file:///x/brain/other-conv/.system_generated/steps/99/output.txt and file:///x/brain/{conv}/.system_generated/steps/146/output.txt."
                ),
                conv
            )
            .as_deref(),
            Some("146")
        );
        assert_eq!(
            extract_truncated_step_output(
                &format!(
                    "Workflow done.\nOutput:\nYou can find the full output in a file at file:///x/brain/{conv}/.system_generated/steps/99/output.txt"
                ),
                conv
            ),
            None
        );
        assert_eq!(
            extract_system_message_task_ids(&format!(
                "[Message] timestamp=2026-12-18T19:43:56Z sender=system content=Task id \"{conv}/task-146\" finished\nOutput:\nsender=bogus"
            )),
            vec!["system".to_string(), format!("{conv}/task-146")]
        );
    }

    #[test]
    fn transcript_discovers_run_workflow_children_and_ignores_non_workflow_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let conv = "a9c2b776-74ff-45e4-b646-84ae2648c45a";
        let brain_conv = tmp.path().join(conv);
        let tr_path = brain_conv.join(".system_generated/logs/transcript.jsonl");
        let task_wf = brain_conv.join(".system_generated/tasks/task-102.log");
        let task_cmd = brain_conv.join(".system_generated/tasks/task-215.log");
        let step_out = brain_conv.join(".system_generated/steps/102/output.txt");
        std::fs::create_dir_all(tr_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(task_wf.parent().unwrap()).unwrap();
        std::fs::create_dir_all(step_out.parent().unwrap()).unwrap();

        let child1 = "6e775c14-f86c-4718-a787-d4330a204e73";
        let child2 = "f2e5c2da-1858-4044-b413-c4987bae91a1";
        let ignored = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
        // Include a self-reference to `conv` to verify self-cycles are dropped.
        std::fs::write(
            &task_wf,
            format!(
                "- [agent:self] Self: done ({conv}): loop\n\
                 - [agent:self] Scout 1: done ({child1}): ok\n"
            ),
        )
        .unwrap();
        std::fs::write(
            &step_out,
            format!(
                "Logs:\n- [agent:self] Scout 1: done ({child1}): ok\n\
                 - [agent:pro] Referee: done, turn 2 ({child2}): ok\n"
            ),
        )
        .unwrap();
        std::fs::write(
            &task_cmd,
            format!("- [agent:self] Bogus from run_command: done ({ignored}): nope\n"),
        )
        .unwrap();

        let text = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-18T19:20:00Z","content":"run"}"#.to_string(),
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T19:22:00Z","model":"gemini-4-neon-high","input_tokens":100,"cache_read_tokens":0,"output_tokens":20,"tool_calls":[{"name":"run_workflow","args":{"Cwd":"\"/work/proj/sub\""}},{"name":"run_command","args":{"CommandLine":"\"echo hi\""}}]}"#.to_string(),
            format!(
                r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-18T19:22:01Z","content":"Created At: 2026-12-18T19:22:01Z\nTool is running as a background task with task id: {conv}/task-102\nTask logs are available at: file:///ignored/{conv}/.system_generated/tasks/task-102.log"}}"#
            ),
            format!(
                r#"{{"step_index":3,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-18T19:22:02Z","content":"Created At: 2026-12-18T19:22:02Z\nTool is running as a background task with task id: {conv}/task-215\nTask logs are available at: file:///ignored/{conv}/.system_generated/tasks/task-215.log"}}"#
            ),
            format!(
                r#"{{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-18T19:25:00Z","content":"[Message] sender=system content=Task id \"{conv}/task-102\" finished with result:\nThe tool's output was truncated due to being too long. You can find the full output in a file at file:///ignored/{conv}/.system_generated/steps/102/output.txt."}}"#
            ),
            format!(
                r#"{{"step_index":5,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-18T19:25:01Z","content":"[Message] sender={conv}/task-215 content=Logs:\n- [agent:self] Bogus: done ({ignored}): nope"}}"#
            ),
        ]
        .join("\n");

        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);
        let mut stats = Stats::default();
        let p = parse_transcript(conv, &tr_path, &text, base_meta(), &cx, &mut stats);
        assert_eq!(
            p.children,
            vec![
                ChildSpawn {
                    conversation_id: child1.into(),
                    mechanism: "antigravity-workflow".into(),
                    agent_type: Some("self".into()),
                    raw_cwd: Some("/work/proj/sub".into()),
                },
                ChildSpawn {
                    conversation_id: child2.into(),
                    mechanism: "antigravity-workflow".into(),
                    agent_type: Some("pro".into()),
                    raw_cwd: Some("/work/proj/sub".into()),
                },
            ]
        );
    }

    #[test]
    fn pricing_and_billing_policy_for_gemini_partner_and_unlisted_models() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let sub_policy = BillingPolicy {
            mode: Some("subscription".into()),
            plan_type: Some("google-ai-ultra".into()),
            basis: Some("configured via --antigravity-billing and --antigravity-plan".into()),
        };
        let cx = Ctx {
            pricing: &pricing,
            tz: &tz,
            include_titles: false,
            large_output_chars: 100_000,
            context_ratio: 0.9,
            archive: &crate::archive::TEST,
            billing: &sub_policy,
        };
        let mut stats = Stats::default();

        // Active Gemini 4 models (including -xhigh) plus partner Claude model in one session.
        let mixed_tr = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-27T01:00:00Z","content":"hi"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:02Z","model":"gemini-4-neon-xhigh","input_tokens":100000,"cache_read_tokens":200000,"output_tokens":10000,"tool_calls":[]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:04Z","model":"gemini-helium-low","input_tokens":100000,"cache_read_tokens":0,"output_tokens":10000,"tool_calls":[]}"#,
            r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:06Z","model":"claude-opus-5-5-high","input_tokens":100000,"cache_read_tokens":0,"output_tokens":10000,"tool_calls":[]}"#,
        ]
        .join("\n");
        let p = parse_transcript(
            "aaaaaaaa-1111-2222-3333-444444444444",
            Path::new("/tmp/mixed.jsonl"),
            &mixed_tr,
            base_meta(),
            &cx,
            &mut stats,
        );
        let expect_neon = (100_000.0 * 3.00 + 200_000.0 * 0.15 + 10_000.0 * 15.00) / 1e6;
        let expect_helium = (100_000.0 * 1.50 + 10_000.0 * 7.50) / 1e6;
        let expect_opus = (100_000.0 * 4.00 + 10_000.0 * 20.00) / 1e6;
        assert_eq!(p.session.cost.unpriced_requests, 0);
        assert!(p.session.cost.unpriced_models.is_empty());
        assert!(
            (p.session.cost.usd.unwrap() - (expect_neon + expect_helium + expect_opus)).abs()
                < 1e-12
        );
        assert!(p.session.cost.basis.contains("anthropic, google"));
        assert!(p.session.by_effort.contains_key("xhigh"));
        assert_eq!(p.session.context_window, Some(1_048_576));
        assert_eq!(p.session.billing.mode, "subscription");
        assert_eq!(
            p.session.billing.plan_type.as_deref(),
            Some("google-ai-ultra")
        );
        assert_eq!(
            p.session.billing.basis,
            "configured via --antigravity-billing and --antigravity-plan"
        );

        // Unlisted model stays unknown/unpriced even when subscription policy is configured.
        let unlisted_tr = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-27T01:00:00Z","content":"hi"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:02Z","model":"gemini-4-nonesuch-high","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100,"tool_calls":[]}"#,
        ]
        .join("\n");
        let pu = parse_transcript(
            "bbbbbbbb-1111-2222-3333-444444444444",
            Path::new("/tmp/unlisted.jsonl"),
            &unlisted_tr,
            base_meta(),
            &cx,
            &mut stats,
        );
        assert_eq!(pu.session.cost.usd, None);
        assert_eq!(pu.session.cost.unpriced_requests, 1);
        assert_eq!(pu.session.cost.unpriced_models, vec!["gemini-4-nonesuch"]);
        assert_eq!(pu.session.billing.mode, "subscription");

        // ACP turn with zero cachedWriteTokens is priced; non-zero cachedWriteTokens stays unpriced.
        let acp_tr = [
            r#"{"at":"2026-12-27T01:00:00Z","dir":"client","payload":{"id":1,"jsonrpc":"2.0","method":"session/new","params":{"cwd":"/work/proj","model":"gemini-4-neon"}},"run_id":"r1","session_id":"s-acp"}"#,
            r#"{"at":"2026-12-27T01:00:01Z","dir":"client","payload":{"id":2,"jsonrpc":"2.0","method":"session/prompt","params":{"prompt":[{"text":"a","type":"text"}],"sessionId":"s-acp"}},"run_id":"r1","session_id":"s-acp"}"#,
            r#"{"at":"2026-12-27T01:00:02Z","dir":"agent","payload":{"id":2,"jsonrpc":"2.0","result":{"stopReason":"end_turn","usage":{"cachedReadTokens":10000,"cachedWriteTokens":0,"inputTokens":2000,"outputTokens":500,"thoughtTokens":100,"totalTokens":12500}}},"run_id":"r1","session_id":"s-acp"}"#,
            r#"{"at":"2026-12-27T01:00:03Z","dir":"client","payload":{"id":3,"jsonrpc":"2.0","method":"session/prompt","params":{"prompt":[{"text":"b","type":"text"}],"sessionId":"s-acp"}},"run_id":"r1","session_id":"s-acp"}"#,
            r#"{"at":"2026-12-27T01:00:04Z","dir":"agent","payload":{"id":3,"jsonrpc":"2.0","result":{"stopReason":"end_turn","usage":{"cachedReadTokens":0,"cachedWriteTokens":500,"inputTokens":1000,"outputTokens":100,"thoughtTokens":0,"totalTokens":1600}}},"run_id":"r1","session_id":"s-acp"}"#,
        ]
        .join("\n");
        let pa = parse_acp_transcript(
            "s-acp",
            Path::new("/tmp/acp.jsonl"),
            &acp_tr,
            base_meta(),
            &cx,
            &mut stats,
        );
        let expect_t1 = (2000.0 * 3.00 + 10_000.0 * 0.15 + 500.0 * 15.00) / 1e6;
        assert_eq!(pa.session.cost.usd, None);
        assert_eq!(pa.session.cost.unpriced_requests, 1);
        assert!((pa.session.cost.priced_usd - expect_t1).abs() < 1e-12);
        assert!(
            pa.session
                .cost
                .basis
                .contains("google standard service tier")
        );
        assert!(pa.session.cost.basis.contains("ACP per-turn"));
        assert_eq!(pa.session.billing.mode, "subscription");
    }

    #[test]
    fn antigravity_step_kinds_single_tool_ratio_and_cache_busts() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let billing = BillingPolicy::default();
        let cx = Ctx {
            pricing: &pricing,
            tz: &tz,
            include_titles: false,
            large_output_chars: 100_000,
            context_ratio: 0.9,
            archive: &crate::archive::TEST,
            billing: &billing,
        };
        let mut stats = Stats::default();

        // Call 1 (cold start, 35k uncached): NOT counted as a spike; 1 tool call (read_file)
        // Call 2 (+10s, 20000 uncached): boundary <= 20k, NOT a spike; 2 tool calls (read_file + grep_search)
        // Call 3 (+20s, 25000 uncached): > 20k spike, gap 20s < 90s -> spike only, NOT idle eviction; 1 tool call (run_command)
        // Call 4 (+90s, 40000 uncached): > 20k spike, gap == 90s -> BOTH spike and idle eviction; 0 tool calls ((no-tool))
        // CHECKPOINT: compaction step -> (checkpoint), NOT counted as a planner cache bust
        // Call 5 (+89s, 20001 uncached): > 20k spike, gap 89s < 90s -> spike only; 1 tool call (read_file)
        let tr = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-27T01:00:00Z","content":"start"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:05Z","model":"gemini-4-neon-high","input_tokens":35000,"cache_read_tokens":0,"output_tokens":500,"tool_calls":[{"name":"read_file","args":{"Path":"\"/work/proj/a.rs\""}}]}"#,
            r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:15Z","model":"gemini-4-neon-high","input_tokens":20000,"cache_read_tokens":35000,"output_tokens":400,"tool_calls":[{"name":"read_file","args":{"Path":"\"/work/proj/b.rs\""}},{"name":"grep_search","args":{"SearchPath":"\"/work/proj\""}}]}"#,
            r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:35Z","model":"gemini-4-neon-high","input_tokens":25000,"cache_read_tokens":10000,"output_tokens":300,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"cargo test\""}}]}"#,
            r#"{"step_index":4,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-27T01:02:00Z","content":"continue"}"#,
            r#"{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:02:05Z","model":"gemini-4-neon-high","input_tokens":40000,"cache_read_tokens":0,"output_tokens":200,"tool_calls":[]}"#,
            r#"{"step_index":6,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-27T01:02:10Z","input_tokens":1000,"cache_read_tokens":30000,"output_tokens":100}"#,
            r#"{"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:03:34Z","model":"gemini-4-neon-high","input_tokens":20001,"cache_read_tokens":20000,"output_tokens":150,"tool_calls":[{"name":"read_file","args":{"Path":"\"/work/proj/c.rs\""}}]}"#,
        ]
        .join("\n");

        let p = parse_transcript(
            "cccccccc-1111-2222-3333-444444444444",
            Path::new("/tmp/ag714.jsonl"),
            &tr,
            base_meta(),
            &cx,
            &mut stats,
        );
        let s = &p.session;

        // Step kinds: read_file (3 reqs, 2 single-tool), run_command (1 req, 1 single-tool),
        // (no-tool) (1 req, 0 tool), (checkpoint) (1 req, 0 tool).
        assert_eq!(s.by_step.len(), 4);
        let rf = &s.by_step["read_file"];
        assert_eq!(rf.requests, 3);
        assert_eq!(rf.tool_requests, 3);
        assert_eq!(rf.single_tool_requests, 2);
        assert!((rf.single_tool_ratio.unwrap() - 2.0 / 3.0).abs() < 1e-12);
        assert_eq!(rf.tokens.input, 35_000 + 20_000 + 20_001);
        assert_eq!(rf.caused_cache_write_tokens, 0);

        let rc = &s.by_step["run_command"];
        assert_eq!(rc.requests, 1);
        assert_eq!(rc.single_tool_requests, 1);
        assert_eq!(rc.single_tool_ratio, Some(1.0));

        assert_eq!(s.by_step["(no-tool)"].requests, 1);
        assert_eq!(s.by_step["(no-tool)"].single_tool_ratio, None);
        assert_eq!(s.by_step["(checkpoint)"].requests, 1);
        assert_eq!(s.by_step["(checkpoint)"].tokens.output, 100);

        // Session-level tool batching: 4 tool requests (calls 1, 2, 3, 5), 3 single-tool -> 0.75.
        let tb = s.tool_batching.as_ref().unwrap();
        assert_eq!(tb.tool_requests, 4);
        assert_eq!(tb.single_tool_requests, 3);
        assert!((tb.single_tool_ratio.unwrap() - 0.75).abs() < 1e-12);

        // Cache busts:
        // - Call 1 (35k): ignored (cold start)
        // - Call 2 (20000): <= 20000, ignored
        // - Call 3 (25000, +20s): spike #1
        // - Call 4 (40000, +90s): spike #2 + idle eviction #1
        // - Call 5 (20001, +89s from call 4): spike #3 (not idle eviction since 89s < 90s)
        let cb = s.cache_busts.as_ref().unwrap();
        assert_eq!(cb.spike_threshold_tokens, 20_000);
        assert_eq!(cb.idle_gap_secs, 90);
        assert_eq!(cb.spikes, 3);
        assert_eq!(cb.spike_tokens, 25_000 + 40_000 + 20_001);
        assert_eq!(cb.idle_evictions, 1);
        assert_eq!(cb.idle_eviction_tokens, 40_000);
        assert_eq!(cb.max_uncached_input_after_first, 40_000);

        // Turns by trigger: first_prompt (1 turn, 3 reqs), user_prompt (1 turn, 3 reqs incl checkpoint).
        assert_eq!(s.turns, Some(2));
        assert_eq!(s.turns_by_trigger["first_prompt"].turns, 1);
        assert_eq!(s.turns_by_trigger["first_prompt"].requests, 3);
        assert_eq!(s.turns_by_trigger["user_prompt"].turns, 1);
        assert_eq!(s.turns_by_trigger["user_prompt"].requests, 3);

        // Exact partition of total.
        let step_reqs: u64 = s.by_step.values().map(|v| v.requests).sum();
        assert_eq!(step_reqs, s.total.as_ref().unwrap().requests);
    }

    #[test]
    fn antigravity_reactive_system_message_wakeups_split_turns_and_exclude_idle_ms() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let billing = BillingPolicy::default();
        let cx = Ctx {
            pricing: &pricing,
            tz: &tz,
            include_titles: false,
            large_output_chars: 100_000,
            context_ratio: 0.9,
            archive: &crate::archive::TEST,
            billing: &billing,
        };
        let mut stats = Stats::default();
        let conv = "dddddddd-1111-2222-3333-444444444444";
        let child = "eeeeeeee-1111-2222-3333-444444444444";

        // Turn 1 (first_prompt): 01:00:00 -> 01:00:10 (10s active)
        //   includes SessionStart SYSTEM_SDK hook right after USER_INPUT (must not split)
        //   schedules task-2 and runs background command task-1, then ends with no-tool PLANNER_RESPONSE
        // Idle gap: 5m (01:00:10 -> 01:05:10, 300s excluded)
        //   PreInvocation SYSTEM_SDK arrives right before reactive wakeup (must not steal trigger)
        // Turn 2 (background_task): 01:05:10 -> 01:05:18 (8s active)
        //   also has a back-to-back second SYSTEM_MESSAGE before PLANNER_RESPONSE (must not open empty turn)
        // Idle gap: 3m (01:05:18 -> 01:08:18, 180s excluded)
        // Turn 3 (monitor_event from tracked schedule task-2): 01:08:18 -> 01:08:23 (5s active)
        // Idle gap: 2m (01:08:23 -> 01:10:23, 120s excluded)
        // Turn 4 (subagent_message from child UUID): 01:10:23 -> 01:10:30 (7s active)
        // Idle gap: 1m (01:10:30 -> 01:11:30, 60s excluded)
        // Turn 5 (wake_up_hook Stop hook blocked termination): 01:11:30 -> 01:11:34 (4s active)
        let tr = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-28T01:00:00Z","content":"run checks"}"#.to_string(),
            r#"{"step_index":1,"source":"SYSTEM_SDK","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T01:00:01Z","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\nThe following system message was injected by a SessionStart hook:\nboard state\n</SYSTEM_MESSAGE>"}"#.to_string(),
            r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T01:00:04Z","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"cargo test\""}},{"name":"schedule","args":{"DurationSeconds":"180","Prompt":"\"check status\""}}]}"#.to_string(),
            format!(
                r#"{{"step_index":3,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-28T01:00:05Z","content":"Created At: 2026-12-28T01:00:05Z\nTool is running as a background task with task id: {conv}/task-1"}}"#
            ),
            format!(
                r#"{{"step_index":4,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-28T01:00:06Z","content":"Created At: 2026-12-28T01:00:06Z\nTool is running as a background task with task id: {conv}/task-2\nTask Description: Timer: 3m, Prompt: check status"}}"#
            ),
            r#"{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T01:00:10Z","model":"gemini-4-neon-high","input_tokens":500,"cache_read_tokens":1000,"output_tokens":50,"tool_calls":[]}"#.to_string(),
            r#"{"step_index":6,"source":"SYSTEM_SDK","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T01:05:10Z","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\nThe following system message was injected by a PreInvocation hook:\nreminder\n</SYSTEM_MESSAGE>"}"#.to_string(),
            format!(
                r#"{{"step_index":7,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T01:05:10Z","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-28T01:05:10Z sender={conv}/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"{conv}/task-1\" finished with result:\nCommand exited with code 0.\n</SYSTEM_MESSAGE>"}}"#
            ),
            format!(
                r#"{{"step_index":8,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T01:05:10Z","content":"[Message] sender={conv}/task-99 content=Background command is still running after 180s: other"}}"#
            ),
            r#"{"step_index":9,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T01:05:18Z","model":"gemini-4-neon-high","input_tokens":2000,"cache_read_tokens":1500,"output_tokens":200,"tool_calls":[]}"#.to_string(),
            format!(
                r#"{{"step_index":10,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T01:08:18Z","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-28T01:08:18Z sender={conv}/task-2 priority=MESSAGE_PRIORITY_HIGH content=check status\n</SYSTEM_MESSAGE>"}}"#
            ),
            r#"{"step_index":11,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T01:08:23Z","model":"gemini-4-neon-high","input_tokens":800,"cache_read_tokens":3000,"output_tokens":80,"tool_calls":[]}"#.to_string(),
            format!(
                r#"{{"step_index":12,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T01:10:23Z","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-28T01:10:23Z sender={child} priority=MESSAGE_PRIORITY_HIGH content=diff review ok\n</SYSTEM_MESSAGE>"}}"#
            ),
            r#"{"step_index":13,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T01:10:30Z","model":"gemini-4-neon-high","input_tokens":900,"cache_read_tokens":4000,"output_tokens":90,"tool_calls":[]}"#.to_string(),
            r#"{"step_index":14,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T01:11:30Z","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\nStop hook blocked termination: Your tool-using reply has no `Open items:` label.\n</SYSTEM_MESSAGE>"}"#.to_string(),
            r#"{"step_index":15,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T01:11:34Z","model":"gemini-4-neon-high","input_tokens":400,"cache_read_tokens":5000,"output_tokens":40,"tool_calls":[]}"#.to_string(),
        ]
        .join("\n");

        let p = parse_transcript(
            conv,
            Path::new("/tmp/ag-wakeup.jsonl"),
            &tr,
            base_meta(),
            &cx,
            &mut stats,
        );
        let s = &p.session;

        assert_eq!(s.turns, Some(5));
        assert_eq!(s.open_turns, 0);
        // Active time = 10s + 8s + 5s + 7s + 4s = 34s (660s of idle waits excluded).
        assert_eq!(s.active_ms, Some(34_000));
        assert_eq!(s.wall_ms, Some(694_000));
        assert_eq!(p.trace.intervals.len(), 5);

        assert_eq!(s.turns_by_trigger["first_prompt"].turns, 1);
        assert_eq!(s.turns_by_trigger["first_prompt"].requests, 2);
        assert_eq!(s.turns_by_trigger["first_prompt"].tokens.input, 1500);
        assert_eq!(s.turns_by_trigger["first_prompt"].tokens.cache_read, 1000);
        assert_eq!(s.turns_by_trigger["first_prompt"].tokens.output, 150);

        let bg = &s.turns_by_trigger["background_task"];
        assert_eq!(bg.turns, 1);
        assert_eq!(bg.requests, 1);
        assert_eq!(bg.tokens.input, 2000);
        assert_eq!(bg.tokens.cache_read, 1500);
        assert_eq!(bg.tokens.output, 200);
        let expect_bg_usd = (2000.0 * 3.00 + 1500.0 * 0.15 + 200.0 * 15.00) / 1e6;
        assert!((bg.usd.unwrap() - expect_bg_usd).abs() < 1e-12);

        assert_eq!(s.turns_by_trigger["monitor_event"].turns, 1);
        assert_eq!(s.turns_by_trigger["monitor_event"].requests, 1);
        assert_eq!(s.turns_by_trigger["monitor_event"].tokens.input, 800);

        assert_eq!(s.turns_by_trigger["subagent_message"].turns, 1);
        assert_eq!(s.turns_by_trigger["subagent_message"].requests, 1);
        assert_eq!(s.turns_by_trigger["subagent_message"].tokens.input, 900);

        assert_eq!(s.turns_by_trigger["wake_up_hook"].turns, 1);
        assert_eq!(s.turns_by_trigger["wake_up_hook"].requests, 1);
        assert_eq!(s.turns_by_trigger["wake_up_hook"].tokens.input, 400);

        // Exact partition of total requests and cost.
        let trig_reqs: u64 = s.turns_by_trigger.values().map(|v| v.requests).sum();
        let trig_usd: f64 = s.turns_by_trigger.values().map(|v| v.priced_usd).sum();
        assert_eq!(trig_reqs, s.total.as_ref().unwrap().requests);
        assert!((trig_usd - s.cost.priced_usd).abs() < 1e-12);
    }

    #[test]
    fn antigravity_subagent_initial_and_mid_tool_loop_system_messages() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);
        let mut stats = Stats::default();
        let parent = "11111111-2222-3333-4444-555555555555";
        let conv = "ffffffff-1111-2222-3333-444444444444";

        // Subagent starts with SYSTEM_MESSAGE (turn 1 -> first_prompt), enters an active tool loop,
        // receives a mid-turn SYSTEM_MESSAGE both before and after GENERIC (neither must split the
        // turn or corrupt active_ms), and finishes with a no-tool PLANNER_RESPONSE at +12s.
        let tr = [
            format!(
                r#"{{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T02:00:00Z","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-28T02:00:00Z sender={parent} priority=MESSAGE_PRIORITY_HIGH content=review diff\n</SYSTEM_MESSAGE>"}}"#
            ),
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T02:00:03Z","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100,"tool_calls":[{"name":"read_file","args":{"Path":"\"/work/proj/a.rs\""}}]}"#.to_string(),
            format!(
                r#"{{"step_index":2,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T02:00:04Z","content":"[Message] sender={conv}/task-1 content=Task id \"{conv}/task-1\" finished with result:\nok"}}"#
            ),
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-28T02:00:05Z","content":"Created At: 2026-12-28T02:00:04Z\nCompleted At: 2026-12-28T02:00:05Z\nfn main() {}"}"#.to_string(),
            format!(
                r#"{{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-28T02:00:06Z","content":"[Message] sender={conv}/task-2 content=Task id \"{conv}/task-2\" finished with result:\nok"}}"#
            ),
            r#"{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T02:00:12Z","model":"gemini-4-neon-high","input_tokens":600,"cache_read_tokens":1000,"output_tokens":80,"tool_calls":[]}"#.to_string(),
        ]
        .join("\n");

        let p = parse_transcript(
            conv,
            Path::new("/tmp/ag-sub-midturn.jsonl"),
            &tr,
            base_meta(),
            &cx,
            &mut stats,
        );
        let s = &p.session;

        assert_eq!(s.turns, Some(1));
        assert_eq!(s.open_turns, 0);
        assert_eq!(s.active_ms, Some(12_000));
        assert_eq!(s.turns_by_trigger.len(), 1);
        assert_eq!(s.turns_by_trigger["first_prompt"].turns, 1);
        assert_eq!(s.turns_by_trigger["first_prompt"].requests, 2);
        assert_eq!(s.turns_by_trigger["first_prompt"].tokens.input, 1600);
    }

    #[test]
    fn antigravity_wrapped_user_request_and_t3_turn_triggers() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);
        let mut stats = Stats::default();
        let conv = "aaaa1111-2222-3333-4444-555566667777";

        let user_rec = |idx: u64, ts: &str, content: &str| {
            serde_json::json!({
                "step_index": idx,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": ts,
                "content": content,
            })
            .to_string()
        };
        let resp_rec = |idx: u64, ts: &str, input: u64, cache_read: u64, output: u64| {
            serde_json::json!({
                "step_index": idx,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": ts,
                "model": "gemini-4-neon-high",
                "input_tokens": input,
                "cache_read_tokens": cache_read,
                "output_tokens": output,
                "tool_calls": [],
            })
            .to_string()
        };

        let tr = [
            // Turn 1: T3-wrapped first prompt -> first_prompt
            user_rec(
                0,
                "2026-12-30T01:00:00Z",
                "<USER_REQUEST>\n<t3_code_instructions>\nT3 rules\n</t3_code_instructions>\n<user_request>\nstart task\n</user_request>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>",
            ),
            resp_rec(1, "2026-12-30T01:00:05Z", 1000, 0, 100),
            // Turn 2: Antigravity <USER_REQUEST>-wrapped Stop hook feedback -> wake_up_hook
            user_rec(
                2,
                "2026-12-30T01:01:00Z",
                "<USER_REQUEST>\nStop hook feedback:\n[open-items]: finish filing\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nModel set\n</USER_SETTINGS_CHANGE>",
            ),
            resp_rec(3, "2026-12-30T01:01:04Z", 500, 1000, 50),
            // Turn 3: T3 orchestration-wrapped <task-notification> -> background_task
            user_rec(
                4,
                "2026-12-30T01:02:00Z",
                "<USER_REQUEST>\n<t3_code_orchestration_instructions>\nOrch rules\n</t3_code_orchestration_instructions>\n<user_request>\n<task-notification><task-id>t1</task-id><summary>bg done</summary></task-notification>\n</user_request>\n</USER_REQUEST>",
            ),
            resp_rec(5, "2026-12-30T01:02:06Z", 700, 1500, 70),
            // Turn 4: T3 <user_request>-wrapped [Message] timer -> monitor_event
            user_rec(
                6,
                "2026-12-30T01:03:00Z",
                &format!(
                    "<USER_REQUEST>\n<user_request>\n[Message] sender={conv}/task-2 content=Timer: 5m elapsed\n</user_request>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"
                ),
            ),
            resp_rec(7, "2026-12-30T01:03:05Z", 600, 2000, 60),
            // Turn 5: T3-wrapped ordinary follow-up (with <task-notification> in instructions boilerplate) -> user_prompt
            user_rec(
                8,
                "2026-12-30T01:04:00Z",
                "<USER_REQUEST>\n<t3_code_instructions>\nDocs mention <task-notification> tags\n</t3_code_instructions>\n<user_request>\nlooks good, please ship it\n</user_request>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>",
            ),
            resp_rec(9, "2026-12-30T01:04:03Z", 400, 2500, 40),
            // Turn 6: <USER_REQUEST>-wrapped <SYSTEM_MESSAGE> wake-up hook -> wake_up_hook
            user_rec(
                10,
                "2026-12-30T01:05:00Z",
                "<USER_REQUEST>\n<SYSTEM_MESSAGE>\nStop hook blocked termination: missing Open items:\n</SYSTEM_MESSAGE>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>",
            ),
            resp_rec(11, "2026-12-30T01:05:02Z", 300, 3000, 30),
        ]
        .join("\n");

        let p = parse_transcript(
            conv,
            Path::new("/tmp/ag-wrapped-triggers.jsonl"),
            &tr,
            base_meta(),
            &cx,
            &mut stats,
        );
        let s = &p.session;

        assert_eq!(s.turns, Some(6));
        assert_eq!(s.open_turns, 0);

        assert_eq!(s.turns_by_trigger["first_prompt"].turns, 1);
        assert_eq!(s.turns_by_trigger["first_prompt"].requests, 1);
        assert_eq!(s.turns_by_trigger["first_prompt"].tokens.input, 1000);

        assert_eq!(s.turns_by_trigger["wake_up_hook"].turns, 2);
        assert_eq!(s.turns_by_trigger["wake_up_hook"].requests, 2);
        assert_eq!(s.turns_by_trigger["wake_up_hook"].tokens.input, 800);

        assert_eq!(s.turns_by_trigger["background_task"].turns, 1);
        assert_eq!(s.turns_by_trigger["background_task"].requests, 1);
        assert_eq!(s.turns_by_trigger["background_task"].tokens.input, 700);

        assert_eq!(s.turns_by_trigger["monitor_event"].turns, 1);
        assert_eq!(s.turns_by_trigger["monitor_event"].requests, 1);
        assert_eq!(s.turns_by_trigger["monitor_event"].tokens.input, 600);

        assert_eq!(s.turns_by_trigger["user_prompt"].turns, 1);
        assert_eq!(s.turns_by_trigger["user_prompt"].requests, 1);
        assert_eq!(s.turns_by_trigger["user_prompt"].tokens.input, 400);

        // Exact partition of turns, requests, tokens, and cost against session totals.
        let total = s.total.as_ref().unwrap();
        let trig_turns: u64 = s.turns_by_trigger.values().map(|v| v.turns).sum();
        let trig_reqs: u64 = s.turns_by_trigger.values().map(|v| v.requests).sum();
        let trig_input: u64 = s.turns_by_trigger.values().map(|v| v.tokens.input).sum();
        let trig_cache: u64 = s
            .turns_by_trigger
            .values()
            .map(|v| v.tokens.cache_read)
            .sum();
        let trig_output: u64 = s.turns_by_trigger.values().map(|v| v.tokens.output).sum();
        let trig_usd: f64 = s.turns_by_trigger.values().map(|v| v.priced_usd).sum();
        assert_eq!(trig_turns, s.turns.unwrap());
        assert_eq!(trig_reqs, total.requests);
        assert_eq!(trig_input, total.tokens.input);
        assert_eq!(trig_cache, total.tokens.cache_read);
        assert_eq!(trig_output, total.tokens.output);
        assert!((trig_usd - s.cost.priced_usd).abs() < 1e-12);
    }

    #[test]
    fn acp_turns_by_trigger_classification_and_partition_invariants() {
        let pricing = Pricing::load(None).unwrap();
        let tz = TimeZone::UTC;
        let cx = test_ctx(&pricing, &tz);
        let mut stats = Stats::default();
        let sid = "acp-triggers-1111-2222-3333-444444444444";

        let prompt_rec = |at: &str, id: Option<u64>, prompt: serde_json::Value, run_id: &str| {
            let mut payload = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/prompt",
                "params": {
                    "prompt": prompt,
                    "sessionId": sid,
                }
            });
            if let Some(i) = id {
                payload["id"] = serde_json::json!(i);
            }
            serde_json::json!({
                "at": at,
                "dir": "client",
                "payload": payload,
                "run_id": run_id,
                "session_id": sid,
            })
            .to_string()
        };

        let result_rec = |at: &str,
                          id: Option<u64>,
                          inp: u64,
                          cr: u64,
                          cw: u64,
                          out: u64,
                          thought: u64,
                          run_id: &str| {
            let mut payload = serde_json::json!({
                "jsonrpc": "2.0",
                "result": {
                    "stopReason": "end_turn",
                    "usage": {
                        "inputTokens": inp,
                        "cachedReadTokens": cr,
                        "cachedWriteTokens": cw,
                        "outputTokens": out,
                        "thoughtTokens": thought,
                        "totalTokens": inp + cr + cw + out,
                    }
                }
            });
            if let Some(i) = id {
                payload["id"] = serde_json::json!(i);
            }
            serde_json::json!({
                "at": at,
                "dir": "agent",
                "payload": payload,
                "run_id": run_id,
                "session_id": sid,
            })
            .to_string()
        };

        // Segment 1: multi-turn session covering block array, plain string, non-text block,
        // id-less fallback, RPC error (0 requests), and unpriced cachedWriteTokens.
        let seg1 = [
            serde_json::json!({
                "at": "2026-12-29T10:00:00Z",
                "dir": "client",
                "payload": {
                    "id": 1,
                    "jsonrpc": "2.0",
                    "method": "session/new",
                    "params": {"cwd": "/work/proj", "model": "gemini-4-neon"}
                },
                "run_id": "run-1",
                "session_id": sid,
            })
            .to_string(),
            // Turn 1: array of text blocks (even with wake-up text, turn 1 is first_prompt)
            prompt_rec(
                "2026-12-29T10:00:01Z",
                Some(2),
                serde_json::json!([{"type": "text", "text": "Stop hook feedback:\nignored on turn 1"}]),
                "run-1",
            ),
            result_rec(
                "2026-12-29T10:00:05Z",
                Some(2),
                2000,
                10000,
                0,
                500,
                100,
                "run-1",
            ),
            // Turn 2: ordinary follow-up as text block array -> user_prompt
            prompt_rec(
                "2026-12-29T10:01:00Z",
                Some(3),
                serde_json::json!([{"type": "text", "text": "please check the failing test"}]),
                "run-1",
            ),
            result_rec(
                "2026-12-29T10:01:04Z",
                Some(3),
                1200,
                12000,
                0,
                300,
                50,
                "run-1",
            ),
            // Turn 3: plain string prompt -> wake_up_hook
            prompt_rec(
                "2026-12-29T10:02:00Z",
                Some(4),
                serde_json::json!("Stop hook feedback:\n[open-items]: finish filing"),
                "run-1",
            ),
            result_rec(
                "2026-12-29T10:02:03Z",
                Some(4),
                800,
                14000,
                0,
                200,
                40,
                "run-1",
            ),
            // Turn 4: non-text block + text block, NO JSON-RPC id (tests current_trigger fallback) -> background_task
            prompt_rec(
                "2026-12-29T10:03:00Z",
                None,
                serde_json::json!([
                    {"type": "image", "data": "base64"},
                    {"type": "text", "text": "<task-notification><task-id>t1</task-id><summary>bg done</summary></task-notification>"}
                ]),
                "run-1",
            ),
            result_rec(
                "2026-12-29T10:03:05Z",
                None,
                1500,
                15000,
                0,
                250,
                60,
                "run-1",
            ),
            // Turn 5: wrapped monitor task-notification -> monitor_event
            prompt_rec(
                "2026-12-29T10:04:00Z",
                Some(5),
                serde_json::json!([
                    {"type": "text", "text": "<USER_REQUEST>\n<task-notification><task-type>monitor</task-type><summary>Monitor event fired</summary></task-notification>\n</USER_REQUEST>"}
                ]),
                "run-1",
            ),
            result_rec(
                "2026-12-29T10:04:04Z",
                Some(5),
                600,
                16000,
                0,
                150,
                20,
                "run-1",
            ),
            // Turn 6: wake_up_hook that fails with RPC error (no usage; turns += 1, requests += 0)
            prompt_rec(
                "2026-12-29T10:05:00Z",
                Some(6),
                serde_json::json!([{"type": "text", "text": "Stop hook blocked termination: missing Open items:"}]),
                "run-1",
            ),
            serde_json::json!({
                "at": "2026-12-29T10:05:01Z",
                "dir": "agent",
                "payload": {
                    "id": 6,
                    "jsonrpc": "2.0",
                    "error": {"code": -32000, "message": "internal error"}
                },
                "run_id": "run-1",
                "session_id": sid,
            })
            .to_string(),
        ]
        .join("\n");

        // Segment 2 (resumed via session/load): first prompt in segment 2 is NOT first_prompt,
        // and carries non-zero cachedWriteTokens (unpriced) to verify usd/unpriced_requests partition.
        let seg2 = [
            serde_json::json!({
                "at": "2026-12-29T10:10:00Z",
                "dir": "client",
                "payload": {
                    "id": 1,
                    "jsonrpc": "2.0",
                    "method": "session/load",
                    "params": {"cwd": "/work/proj", "sessionId": sid}
                },
                "run_id": "run-2",
                "session_id": sid,
            })
            .to_string(),
            prompt_rec(
                "2026-12-29T10:10:01Z",
                Some(2),
                serde_json::json!([{"type": "text", "text": "continue with final check"}]),
                "run-2",
            ),
            result_rec(
                "2026-12-29T10:10:06Z",
                Some(2),
                900,
                5000,
                400,
                100,
                30,
                "run-2",
            ),
        ]
        .join("\n");

        let p = parse_acp_transcripts(
            sid,
            &[
                (Path::new("/tmp/acp-seg1.jsonl"), &seg1),
                (Path::new("/tmp/acp-seg2.jsonl"), &seg2),
            ],
            base_meta(),
            &cx,
            &mut stats,
        );
        let s = &p.session;
        let total = s.total.as_ref().unwrap();

        assert_eq!(s.turns, Some(7));
        assert_eq!(total.requests, 6);

        let fp = &s.turns_by_trigger["first_prompt"];
        assert_eq!(fp.turns, 1);
        assert_eq!(fp.requests, 1);
        assert_eq!(fp.tokens.input, 2000);
        assert_eq!(fp.tokens.cache_read, 10000);
        assert_eq!(fp.tokens.output, 500);
        assert_eq!(fp.tokens.reasoning, 100);
        let expect_fp_usd = (2000.0 * 3.00 + 10_000.0 * 0.15 + 500.0 * 15.00) / 1e6;
        assert!((fp.usd.unwrap() - expect_fp_usd).abs() < 1e-12);
        assert!((fp.priced_usd - expect_fp_usd).abs() < 1e-12);
        assert_eq!(fp.unpriced_requests, 0);

        let up = &s.turns_by_trigger["user_prompt"];
        assert_eq!(up.turns, 2);
        assert_eq!(up.requests, 2);
        assert_eq!(up.tokens.input, 1200 + 900);
        assert_eq!(up.tokens.cache_read, 12000 + 5000);
        assert_eq!(up.tokens.cache_write_unknown, 400);
        assert_eq!(up.tokens.output, 300 + 100);
        assert_eq!(up.tokens.reasoning, 50 + 30);
        let expect_up_priced = (1200.0 * 3.00 + 12_000.0 * 0.15 + 300.0 * 15.00) / 1e6;
        assert_eq!(up.usd, None);
        assert_eq!(up.unpriced_requests, 1);
        assert!((up.priced_usd - expect_up_priced).abs() < 1e-12);

        let wh = &s.turns_by_trigger["wake_up_hook"];
        assert_eq!(wh.turns, 2);
        assert_eq!(wh.requests, 1);
        assert_eq!(wh.tokens.input, 800);
        assert_eq!(wh.tokens.cache_read, 14000);
        assert_eq!(wh.tokens.output, 200);
        assert!(wh.usd.unwrap() > 0.0);

        let bg = &s.turns_by_trigger["background_task"];
        assert_eq!(bg.turns, 1);
        assert_eq!(bg.requests, 1);
        assert_eq!(bg.tokens.input, 1500);
        assert_eq!(bg.tokens.cache_read, 15000);
        assert_eq!(bg.tokens.output, 250);
        assert!(bg.usd.unwrap() > 0.0);

        let mon = &s.turns_by_trigger["monitor_event"];
        assert_eq!(mon.turns, 1);
        assert_eq!(mon.requests, 1);
        assert_eq!(mon.tokens.input, 600);
        assert_eq!(mon.tokens.cache_read, 16000);
        assert_eq!(mon.tokens.output, 150);
        assert!(mon.usd.unwrap() > 0.0);

        // Exact partition invariants against session totals and cost.
        let trig_turns: u64 = s.turns_by_trigger.values().map(|v| v.turns).sum();
        let trig_reqs: u64 = s.turns_by_trigger.values().map(|v| v.requests).sum();
        let trig_input: u64 = s.turns_by_trigger.values().map(|v| v.tokens.input).sum();
        let trig_cw: u64 = s
            .turns_by_trigger
            .values()
            .map(|v| v.tokens.cache_write_unknown)
            .sum();
        let trig_cr: u64 = s
            .turns_by_trigger
            .values()
            .map(|v| v.tokens.cache_read)
            .sum();
        let trig_output: u64 = s.turns_by_trigger.values().map(|v| v.tokens.output).sum();
        let trig_reasoning: u64 = s
            .turns_by_trigger
            .values()
            .map(|v| v.tokens.reasoning)
            .sum();
        let trig_usd: f64 = s.turns_by_trigger.values().map(|v| v.priced_usd).sum();
        let trig_unpriced: u64 = s
            .turns_by_trigger
            .values()
            .map(|v| v.unpriced_requests)
            .sum();
        assert_eq!(trig_turns, s.turns.unwrap());
        assert_eq!(trig_reqs, total.requests);
        assert_eq!(trig_input, total.tokens.input);
        assert_eq!(trig_cw, total.tokens.cache_write_unknown);
        assert_eq!(trig_cr, total.tokens.cache_read);
        assert_eq!(trig_output, total.tokens.output);
        assert_eq!(trig_reasoning, total.tokens.reasoning);
        assert!((trig_usd - s.cost.priced_usd).abs() < 1e-12);
        assert_eq!(trig_unpriced, s.cost.unpriced_requests);
    }
}
