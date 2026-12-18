//! Antigravity / Gemini 4 Neon transcripts:
//! `<antigravity-dir>/<hash>/antigravity-acp/brain/<uuid>/.system_generated/logs/transcript.jsonl`,
//! child transcripts referenced by `invoke_subagent` `conversationId`s and
//! `run_workflow` task logs / outputs, and rotated-log reconstruction from T3
//! `orchestration_v2_projection_turn_items`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use jiff::tz::TimeZone;
use serde::Deserialize;
use serde_json::Value;

use crate::claude::classify_web_error;
use crate::detect::Trace;
use crate::pricing::Pricing;
use crate::session::{Acc, Reads, Session, Spawn, Tokens, Transcript};
use crate::t3::TurnItem;
use crate::util::{
    day, display_path, host_of, is_uuid_bytes, parse_ts, resolve_path, shell_read, tilde,
};

const TRANSCRIPT_REL: &str = ".system_generated/logs/transcript.jsonl";

/// Index of Antigravity conversation UUIDs to their on-disk `transcript.jsonl`.
#[derive(Default, Debug)]
pub struct Index {
    pub transcripts: BTreeMap<String, PathBuf>,
    pub unreadable_dirs: u64,
}

impl Index {
    /// Scans `root` for Antigravity `transcript.jsonl` files. Supports:
    /// - `<root>/<hash>/antigravity-acp/brain/<uuid>/.system_generated/logs/transcript.jsonl`
    /// - `<root>/antigravity-acp/brain/<uuid>/.system_generated/logs/transcript.jsonl`
    /// - `<root>/<uuid>/.system_generated/logs/transcript.jsonl`
    pub fn build(root: &Path) -> Self {
        let mut idx = Index::default();
        if !root.is_dir() {
            return idx;
        }
        let direct_brain = root.join("antigravity-acp/brain");
        if direct_brain.is_dir() {
            idx.scan_brain(&direct_brain);
        }
        let Ok(rd) = std::fs::read_dir(root) else {
            idx.unreadable_dirs += 1;
            return idx;
        };
        let mut entries: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        entries.sort();
        for dir in entries {
            let brain = dir.join("antigravity-acp/brain");
            if brain.is_dir() {
                idx.scan_brain(&brain);
                continue;
            }
            let direct = dir.join(TRANSCRIPT_REL);
            if direct.is_file()
                && let Some(uuid) = dir.file_name().and_then(|n| n.to_str())
            {
                idx.transcripts.entry(uuid.to_string()).or_insert(direct);
            }
        }
        idx
    }

    fn scan_brain(&mut self, brain: &Path) {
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
                self.transcripts.entry(uuid.to_string()).or_insert(tr);
            }
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub files: u64,
    pub lines: u64,
    pub bad_lines: u64,
    pub invalid_utf8_lines: u64,
    pub unreadable_files: u64,
}

pub struct Ctx<'a> {
    pub pricing: &'a Pricing,
    pub tz: &'a TimeZone,
    pub include_titles: bool,
    pub large_output_chars: u64,
    pub context_ratio: f64,
    pub archive: &'a crate::archive::Config,
}

/// Session-level metadata known from T3 or from a parent's `invoke_subagent`.
#[derive(Debug, Clone)]
pub struct Meta {
    pub raw_cwd: Option<String>,
    pub role: String,
    pub parent_id: Option<String>,
    pub spawn: Option<Spawn>,
    pub match_basis: String,
    pub title: Option<String>,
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
/// `-medium`, `-high`) off an Antigravity model string.
pub fn split_model_effort(model: &str) -> (String, Option<String>) {
    for suffix in ["minimal", "low", "medium", "high"] {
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
    s.client = Some("antigravity-acp".into());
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
    let mut wf_companions = WorkflowCompanions::new(path, id);
    let mut total = Acc::default();
    let mut has_requests = false;
    let mut last_model: Option<String> = None;
    let mut last_effort: Option<String> = None;
    let mut start: Option<i64> = None;
    let mut end: Option<i64> = None;
    let mut turn_start: Option<i64> = None;
    let mut last_ts: Option<i64> = None;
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
                turns += 1;
            }
            "SYSTEM_MESSAGE" => {
                // Subagent transcripts begin with a SYSTEM_MESSAGE prompt rather
                // than USER_INPUT.
                if turn_start.is_none()
                    && let Some(t) = ts
                {
                    turn_start = Some(t);
                    turns += 1;
                }
                if !workflow_tasks.is_empty()
                    && let Some(content) = r.content.as_deref()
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
                    record_request(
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
                    has_requests = true;
                }
                // Any leftover unreturned calls from an earlier response will not
                // match subsequent GENERIC steps after a new PLANNER_RESPONSE.
                pending.clear();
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
                    record_request(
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
        "antigravity: sum over turns of (last PLANNER_RESPONSE/GENERIC/CHECKPOINT - USER_INPUT)"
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
    }
    s.finish_cost(
        "API-equivalent estimate: per-request tokens x pricing.toml (unlisted models stay unknown)",
        0.0,
    );
    s.billing.basis = "antigravity transcripts carry no billing mode".into();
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
) {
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
    s.client = Some("antigravity-acp".into());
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
                if let (Some(st), Some(lt)) = (turn_start, last_ts) {
                    active += (lt - st).max(0);
                    timed += 1;
                    tr.intervals.push((st, lt.max(st)));
                }
                turn_start = item_ts;
                last_ts = None;
                turns += 1;
            }
            "assistant_message" | "reasoning" => {
                if turn_start.is_none()
                    && let Some(t) = item_ts
                {
                    turn_start = Some(t);
                    turns += 1;
                }
                if let Some(t) = en_ts.or(st_ts) {
                    last_ts = Some(last_ts.map_or(t, |c| c.max(t)));
                }
            }
            "command_execution" => {
                if turn_start.is_none()
                    && let Some(t) = item_ts
                {
                    turn_start = Some(t);
                    turns += 1;
                }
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
                if turn_start.is_none()
                    && let Some(t) = item_ts
                {
                    turn_start = Some(t);
                    turns += 1;
                }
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
                if turn_start.is_none()
                    && let Some(t) = item_ts
                {
                    turn_start = Some(t);
                    turns += 1;
                }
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
                if turn_start.is_none()
                    && let Some(t) = item_ts
                {
                    turn_start = Some(t);
                    turns += 1;
                }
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
    s.billing.basis = "antigravity transcripts carry no billing mode".into();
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

    fn test_ctx<'a>(pricing: &'a Pricing, tz: &'a TimeZone) -> Ctx<'a> {
        Ctx {
            pricing,
            tz,
            include_titles: false,
            large_output_chars: 100_000,
            context_ratio: 0.9,
            archive: &crate::archive::TEST,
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
        }
    }

    #[test]
    fn model_and_effort_split() {
        assert_eq!(
            split_model_effort("gemini-4-neon-high"),
            ("gemini-4-neon".into(), Some("high".into()))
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
        assert_eq!(tot.unpriced_requests, 2);
        assert_eq!(p.session.cost.usd, None);
        assert_eq!(p.session.cost.unpriced_models, vec!["gemini-4-neon"]);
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
    fn index_discovers_nested_and_direct_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join(
            "hash1/antigravity-acp/brain/11111111-1111-1111-1111-111111111111/.system_generated/logs/transcript.jsonl",
        );
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::write(&p1, "{}\n").unwrap();
        let idx = Index::build(tmp.path());
        assert_eq!(
            idx.transcripts
                .get("11111111-1111-1111-1111-111111111111")
                .map(PathBuf::as_path),
            Some(p1.as_path())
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
}
