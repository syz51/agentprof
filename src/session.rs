//! `rf.session/1` records. The schema is documented in `docs/schemas.md`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::pricing::RequestCost;

pub const SCHEMA: &str = "rf.session/1";

/// Token counts in disjoint classes: `input`, the three cache-write classes,
/// `cache_read` and `output` add up to everything the model processed.
/// `reasoning` is a subset of `output`, not an extra class.
#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tokens {
    /// Uncached input tokens.
    pub input: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    /// Cache writes whose TTL the record does not state.
    pub cache_write_unknown: u64,
    pub cache_read: u64,
    /// Output tokens, including reasoning/thinking tokens.
    pub output: u64,
    /// Reasoning or thinking tokens; already included in `output`.
    pub reasoning: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.prompt() + self.output
    }

    /// Everything sent to the model: uncached input, cache writes and reads.
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_writes() + self.cache_read
    }

    pub fn cache_writes(&self) -> u64 {
        self.cache_write_5m + self.cache_write_1h + self.cache_write_unknown
    }

    pub fn add(&mut self, o: &Tokens) {
        self.input += o.input;
        self.cache_write_5m += o.cache_write_5m;
        self.cache_write_1h += o.cache_write_1h;
        self.cache_write_unknown += o.cache_write_unknown;
        self.cache_read += o.cache_read;
        self.output += o.output;
        self.reasoning += o.reasoning;
    }
}

/// Tokens and API-equivalent cost accumulated over model requests.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Acc {
    /// Model responses counted (Claude: deduplicated API requests; Codex:
    /// token-counter increments).
    pub requests: u64,
    pub tokens: Tokens,
    /// Sum of the API-equivalent cost of the priced requests, in USD.
    pub priced_usd: f64,
    /// Requests whose cost could not be established; their tokens are in
    /// `tokens` but not in `priced_usd`.
    pub unpriced_requests: u64,
    /// Priced requests whose prompt was over the model's long-context
    /// threshold, and what that tier added over the standard rates (USD,
    /// included in `priced_usd`). `None` when read from a scan written
    /// before agentprof recorded them: unknown, not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context_usd: Option<f64>,
}

impl Default for Acc {
    fn default() -> Self {
        Acc {
            requests: 0,
            tokens: Tokens::default(),
            priced_usd: 0.0,
            unpriced_requests: 0,
            long_context_requests: Some(0),
            long_context_usd: Some(0.0),
        }
    }
}

impl Acc {
    pub fn add_request(&mut self, t: &Tokens, cost: Option<RequestCost>) {
        self.requests += 1;
        self.tokens.add(t);
        match cost {
            Some(c) => {
                self.priced_usd += c.usd;
                if c.long_context {
                    if let Some(n) = &mut self.long_context_requests {
                        *n += 1;
                    }
                    if let Some(u) = &mut self.long_context_usd {
                        *u += c.long_context_usd;
                    }
                }
            }
            None => self.unpriced_requests += 1,
        }
    }

    pub fn priced_requests(&self) -> u64 {
        self.requests - self.unpriced_requests
    }

    pub fn merge(&mut self, o: &Acc) {
        self.requests += o.requests;
        self.tokens.add(&o.tokens);
        self.priced_usd += o.priced_usd;
        self.unpriced_requests += o.unpriced_requests;
        // Unknown on either side stays unknown.
        self.long_context_requests = self
            .long_context_requests
            .zip(o.long_context_requests)
            .map(|(a, b)| a + b);
        self.long_context_usd = self
            .long_context_usd
            .zip(o.long_context_usd)
            .map(|(a, b)| a + b);
    }

    /// Full cost when every request was priced, otherwise unknown.
    pub fn usd(&self) -> Option<f64> {
        (self.unpriced_requests == 0).then_some(self.priced_usd)
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct ToolStat {
    pub calls: u64,
    /// Calls whose result was found.
    pub results: u64,
    /// Results flagged as errors (see `error_basis`).
    pub errors: u64,
    /// Sum and maximum of the time from the call record to its result record.
    pub latency_ms_total: u64,
    pub latency_ms_max: u64,
    /// Characters of text returned to the model.
    pub result_chars_total: u64,
    pub result_chars_max: u64,
}

/// File reads: `Read` calls and shell commands recognised as file reads, as
/// file-reread recognises them.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Reads {
    pub calls: u64,
    /// Characters of their results (Claude: tool result text; Codex: the
    /// command's recorded output).
    pub result_chars: u64,
}

/// Archive lookups: calls of the archive search tools, greps over the
/// archive and reads of archive files. `docs/schemas.md` states what counts.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Archive {
    /// Calls of `lab search`, `lab open`, `lab related` and `lab archive
    /// find`, and of the MCP tools `archive_search`, `archive_open` and
    /// `archive_related`.
    pub searches: u64,
    /// The `lab open` and `archive_open` calls among `searches`.
    pub opens: u64,
    /// The `lab related` and `archive_related` calls among `searches`.
    pub related: u64,
    /// `lab search` and `lab archive find` commands that exited 1: no hit.
    pub no_hit_searches: u64,
    /// Greps whose paths lie under an archive root; `None` when the scan
    /// has no archive root.
    pub greps: Option<u64>,
    /// File reads under an archive root; `None` when the scan has no
    /// archive root.
    pub reads: Option<u64>,
    /// `searches / (searches + greps)`; `None` without an archive root or
    /// without any lookup.
    pub search_share: Option<f64>,
    /// `greps / (searches + greps)`, the complement of `search_share`, for
    /// metrics where lower is better; `None` as `search_share` is.
    pub grep_share: Option<f64>,
}

/// Codex `item_completed` operations (shell commands, MCP calls, web actions).
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct OpStat {
    pub count: u64,
    pub failed: u64,
    pub duration_ms_total: u64,
    pub duration_ms_max: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct RateLimits {
    /// Codex rate-limit snapshots seen.
    pub observations: u64,
    pub max_used_percent: Option<f64>,
    /// Snapshots with a primary or secondary window at or above 100 percent.
    pub saturated_observations: u64,
    /// Snapshots whose `rate_limit_reached_type` was set.
    pub limit_reached_observations: u64,
    /// Requests refused because a usage limit was reached (Claude).
    pub limit_errors: u64,
    /// Limit kinds seen (Claude `rateLimitType`, Codex reached type).
    pub limit_types: BTreeMap<String, u64>,
}

/// Default uncached-input threshold (tokens) above which an Antigravity request
/// after call 1 counts as an uncached-input cache-bust spike.
pub const CACHE_BUST_SPIKE_THRESHOLD: u64 = 20_000;

/// Default idle gap (seconds) at or above which an Antigravity uncached-input
/// spike counts as an idle prompt-cache eviction.
pub const CACHE_BUST_IDLE_GAP_SECS: u64 = 90;

/// Per-step-kind request, token, cost, tool-batching, and caused-cache-write
/// breakdown. A request's step kind is the tool name of its first tool call,
/// `"(no-tool)"` for a request with no tool call, or `"(checkpoint)"` for an
/// Antigravity `CHECKPOINT` compaction request.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct StepStat {
    pub requests: u64,
    /// Requests of this kind that issued at least one tool call.
    pub tool_requests: u64,
    /// Requests of this kind that issued exactly one tool call.
    pub single_tool_requests: u64,
    /// `single_tool_requests / tool_requests`; `None` when `tool_requests == 0`.
    pub single_tool_ratio: Option<f64>,
    pub tokens: Tokens,
    /// API-equivalent estimate in USD; `None` when any request of this kind is unpriced.
    pub usd: Option<f64>,
    /// Estimate over the priced requests of this kind only.
    pub priced_usd: f64,
    pub unpriced_requests: u64,
    /// Cache-write tokens of the immediately following request (when no compaction
    /// intervened), attributed to the step whose output caused the cache write.
    pub caused_cache_write_tokens: u64,
}

impl StepStat {
    pub fn add_request(&mut self, tool_calls: u64, t: &Tokens, cost: Option<RequestCost>) {
        self.requests += 1;
        if tool_calls > 0 {
            self.tool_requests += 1;
            if tool_calls == 1 {
                self.single_tool_requests += 1;
            }
        }
        self.tokens.add(t);
        match cost {
            Some(c) => self.priced_usd += c.usd,
            None => self.unpriced_requests += 1,
        }
        self.refresh_derived();
    }

    pub fn merge(&mut self, o: &StepStat) {
        self.requests += o.requests;
        self.tool_requests += o.tool_requests;
        self.single_tool_requests += o.single_tool_requests;
        self.tokens.add(&o.tokens);
        self.priced_usd += o.priced_usd;
        self.unpriced_requests += o.unpriced_requests;
        self.caused_cache_write_tokens += o.caused_cache_write_tokens;
        self.refresh_derived();
    }

    fn refresh_derived(&mut self) {
        self.single_tool_ratio = (self.tool_requests > 0)
            .then_some(self.single_tool_requests as f64 / self.tool_requests as f64);
        self.usd = (self.unpriced_requests == 0).then_some(self.priced_usd);
    }
}

/// Session-level tool-call batching across model requests.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct ToolBatching {
    /// Requests that issued at least one tool call.
    pub tool_requests: u64,
    /// Requests that issued exactly one tool call (unbatched serial call).
    pub single_tool_requests: u64,
    /// `single_tool_requests / tool_requests`; `None` when `tool_requests == 0`.
    pub single_tool_ratio: Option<f64>,
}

impl ToolBatching {
    pub fn add_request(&mut self, tool_calls: u64) {
        if tool_calls > 0 {
            self.tool_requests += 1;
            if tool_calls == 1 {
                self.single_tool_requests += 1;
            }
            self.single_tool_ratio =
                Some(self.single_tool_requests as f64 / self.tool_requests as f64);
        }
    }

    pub fn merge(&mut self, o: &ToolBatching) {
        self.tool_requests += o.tool_requests;
        self.single_tool_requests += o.single_tool_requests;
        self.single_tool_ratio = (self.tool_requests > 0)
            .then_some(self.single_tool_requests as f64 / self.tool_requests as f64);
    }
}

/// Per-trigger turn count and attributed requests, tokens and cost.
/// Trigger keys: `first_prompt`, `user_prompt`, `background_task`,
/// `monitor_event`, `subagent_message`, `wake_up_hook`, `system_message`
/// (and `unknown` for prompt-less resumed turns).
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct TurnTriggerStat {
    pub turns: u64,
    pub requests: u64,
    pub tokens: Tokens,
    /// API-equivalent estimate in USD; `None` when any request under this trigger is unpriced.
    pub usd: Option<f64>,
    /// Estimate over the priced requests under this trigger only.
    pub priced_usd: f64,
    pub unpriced_requests: u64,
}

impl TurnTriggerStat {
    pub fn add_turn(&mut self) {
        self.turns += 1;
        self.usd = (self.unpriced_requests == 0).then_some(self.priced_usd);
    }

    pub fn add_request(&mut self, t: &Tokens, cost: Option<RequestCost>) {
        self.requests += 1;
        self.tokens.add(t);
        match cost {
            Some(c) => self.priced_usd += c.usd,
            None => self.unpriced_requests += 1,
        }
        self.usd = (self.unpriced_requests == 0).then_some(self.priced_usd);
    }

    pub fn merge(&mut self, o: &TurnTriggerStat) {
        self.turns += o.turns;
        self.requests += o.requests;
        self.tokens.add(&o.tokens);
        self.priced_usd += o.priced_usd;
        self.unpriced_requests += o.unpriced_requests;
        self.usd = (self.unpriced_requests == 0).then_some(self.priced_usd);
    }
}

/// Unwraps outer Antigravity `<USER_REQUEST>...</USER_REQUEST>` (discarding
/// trailing metadata tags such as `<ADDITIONAL_METADATA>` and
/// `<USER_SETTINGS_CHANGE>`) and T3 Code `<t3_code_instructions>` /
/// `<t3_code_orchestration_instructions>` + `<user_request>...</user_request>`
/// envelopes, leaving bare prompts untouched.
pub(crate) fn unwrap_prompt_envelope(text: &str) -> &str {
    let mut s = text.trim();

    if let Some(rest) = s.strip_prefix("<USER_REQUEST>") {
        s = match rest.rfind("</USER_REQUEST>") {
            Some(end) => rest[..end].trim(),
            None => rest.trim(),
        };
    }

    loop {
        let mut stripped = false;
        for (open, close) in [
            ("<t3_code_instructions>", "</t3_code_instructions>"),
            (
                "<t3_code_orchestration_instructions>",
                "</t3_code_orchestration_instructions>",
            ),
        ] {
            if let Some(rest) = s.strip_prefix(open) {
                let Some(close_pos) = rest.find(close) else {
                    // Truncated inside T3 instruction boilerplate before the
                    // user request begins: do not match markers inside it.
                    return "";
                };
                s = rest[close_pos + close.len()..].trim();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }

    if let Some(rest) = s.strip_prefix("<user_request>") {
        s = match rest.rfind("</user_request>") {
            Some(end) => rest[..end].trim(),
            None => rest.trim(),
        };
    }

    s
}

/// Unwraps Antigravity's outer `<SYSTEM_MESSAGE>...</SYSTEM_MESSAGE>` envelope
/// when present, leaving bare messages untouched.
pub(crate) fn unwrap_system_message(text: &str) -> &str {
    let trimmed = text.trim();
    let inner = if trimmed.starts_with("The following is a <SYSTEM_MESSAGE>")
        && let Some(idx) = trimmed.find("\n<SYSTEM_MESSAGE>")
    {
        trimmed[idx + "\n<SYSTEM_MESSAGE>".len()..].trim_start_matches(['\r', '\n'])
    } else if let Some(rest) = trimmed.strip_prefix("<SYSTEM_MESSAGE>") {
        rest.trim_start_matches(['\r', '\n'])
    } else {
        trimmed
    };
    inner
        .trim_end()
        .strip_suffix("</SYSTEM_MESSAGE>")
        .map_or(inner, str::trim_end)
        .trim_start()
}

/// Parses an Antigravity `[Message] ... content=...` header into `(sender, content)`.
pub(crate) fn parse_antigravity_message(body: &str) -> Option<(Option<&str>, &str)> {
    let rest = body.strip_prefix("[Message] ")?;
    let first_line_end = rest.find('\n').unwrap_or(rest.len());
    let first_line = &rest[..first_line_end];
    let (header, content) = match first_line.find(" content=") {
        Some(i) => (&first_line[..i], &rest[i + " content=".len()..]),
        None => match first_line.strip_prefix("content=") {
            Some(_) => ("", &rest["content=".len()..]),
            None => (first_line, ""),
        },
    };
    let sender = header
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("sender="))
        .filter(|s| !s.is_empty());
    Some((sender, content))
}

fn is_wake_up_hook(t: &str) -> bool {
    t.starts_with("Stop hook feedback:")
        || t.starts_with("Stop hook blocked termination:")
        || t.starts_with("Wake-up hook:")
        || t.starts_with("[Wake-up")
        || (t.starts_with("board ") && t.contains("away from it"))
}

fn is_monitor_head(t: &str) -> bool {
    let first_line = t.trim_start().lines().next().unwrap_or("");
    first_line.starts_with("Monitor event")
        || first_line.starts_with("Monitor:")
        || first_line.contains("<task-type>monitor</task-type>")
        || first_line.starts_with("Timer:")
        || first_line.starts_with("Cron:")
        || first_line.starts_with("[Timer")
        || first_line.starts_with("[Monitor")
        || first_line.starts_with("[Cron")
        || first_line.starts_with("Scheduled timer")
        || first_line.starts_with("Scheduled cron")
}

fn classify_non_user_trigger(t: &str, is_scheduled_task: bool) -> Option<&'static str> {
    if t.starts_with("<task-notification>") || t.contains("<task-notification>") {
        if t.contains("Monitor event") || t.contains("<task-type>monitor</task-type>") {
            return Some("monitor_event");
        }
        return Some("background_task");
    }
    if is_wake_up_hook(t) {
        return Some("wake_up_hook");
    }
    if let Some((sender, msg_content)) = parse_antigravity_message(t) {
        let mc = msg_content.trim_start();
        if is_scheduled_task {
            return Some("monitor_event");
        }
        if mc.starts_with("Task id \"") || mc.starts_with("Background command is still running") {
            return Some("background_task");
        }
        if sender.is_some_and(|s| {
            crate::util::is_uuid_bytes(s.as_bytes())
                || s.starts_with("subagent:")
                || s.starts_with("agent:")
        }) {
            return Some("subagent_message");
        }
        if is_monitor_head(mc) {
            return Some("monitor_event");
        }
        if sender.is_some_and(|s| s.contains("/task-")) {
            return Some("background_task");
        }
        if is_wake_up_hook(mc) {
            return Some("wake_up_hook");
        }
    }
    None
}

/// Classifies a prompt text that starts a turn into its trigger kind.
pub fn classify_turn_trigger(text: &str, is_first: bool) -> &'static str {
    if is_first {
        return "first_prompt";
    }
    let t = unwrap_system_message(unwrap_prompt_envelope(text));
    classify_non_user_trigger(t, false).unwrap_or("user_prompt")
}

/// Classifies an Antigravity `SYSTEM_MESSAGE` that opens a turn into its trigger kind.
/// Unlike [`classify_turn_trigger`], unrecognized `SYSTEM_MESSAGE` envelopes fall back
/// to `system_message` rather than `user_prompt`.
pub fn classify_system_message_trigger(
    text: &str,
    is_first: bool,
    is_scheduled_task: bool,
) -> &'static str {
    if is_first {
        return "first_prompt";
    }
    let t = unwrap_system_message(text);
    if let Some(trig) = classify_non_user_trigger(t, is_scheduled_task) {
        return trig;
    }
    if is_monitor_head(t) {
        return "monitor_event";
    }
    "system_message"
}

/// Per-call uncached-input cache-bust and idle-eviction diagnostics for
/// Antigravity native transcripts (where `cache_write` is always 0).
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct CacheBusts {
    /// Threshold (uncached input tokens) above which a request after call 1
    /// counts as an uncached-input spike (20,000).
    pub spike_threshold_tokens: u64,
    /// Gap (seconds) at or above which an uncached-input spike counts as an
    /// idle prompt-cache eviction (90).
    pub idle_gap_secs: u64,
    /// Requests after call 1 with `input > spike_threshold_tokens`.
    pub spikes: u64,
    /// Sum of uncached `input` tokens across those spikes.
    pub spike_tokens: u64,
    /// Subset of `spikes` whose gap since the previous request was `>= idle_gap_secs`.
    pub idle_evictions: u64,
    /// Sum of uncached `input` tokens across those idle evictions.
    pub idle_eviction_tokens: u64,
    /// Largest single-request uncached input after call 1.
    pub max_uncached_input_after_first: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct CompactionEvent {
    /// `auto`, `manual` or `unknown`.
    pub trigger: String,
    /// `compactMetadata.preTokens` when recorded.
    pub pre_tokens: Option<u64>,
    /// `compactMetadata.postTokens` when recorded.
    pub post_tokens: Option<u64>,
    /// Total cache-write tokens of the first request after this compaction,
    /// or `None` when no request followed before the next compaction or session end.
    pub next_request_cache_write_tokens: Option<u64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Compactions {
    pub count: u64,
    pub auto: u64,
    pub manual: u64,
    /// Compactions whose trigger the record does not state.
    pub unknown: u64,
    /// Per-compaction details when the transcript records them (Claude).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<CompactionEvent>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Cost {
    /// API-equivalent estimate in USD; null when any request is unpriced.
    pub usd: Option<f64>,
    /// Estimate over the priced requests only.
    pub priced_usd: f64,
    pub unpriced_requests: u64,
    pub unpriced_models: Vec<String>,
    /// Server-side tool charges included in `priced_usd` (Claude web search).
    pub server_tool_usd: f64,
    pub basis: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Billing {
    /// `subscription`, `api`, `passthrough` or `unknown`.
    pub mode: String,
    pub basis: String,
    pub plan_type: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Transcript {
    pub path: Option<String>,
    /// `present`, `zstd`, `missing`, `turn-items` (Antigravity: `transcript.jsonl`
    /// rotated and activity reconstructed from T3 `orchestration_v2_projection_turn_items`),
    /// `damaged` (Codex: a segment failed to open or decompress part-way) or
    /// `incomplete` (Codex: earlier segments exist but the recorded newest one does not).
    pub status: String,
    pub lines: u64,
    pub bad_lines: u64,
    /// Codex lines copied from the parent thread's history and skipped.
    pub inherited_lines: u64,
    /// Codex rollout segment files read, oldest first, when there are several
    /// or the recorded newest one is missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<String>,
    /// The read error for a `damaged` transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Spawn {
    /// `claude-task`, `codex-spawn`, `antigravity-subagent`, `antigravity-workflow`, `t3-delegate` or `provider-native` (a T3 mirror of a native subagent).
    pub mechanism: String,
    pub agent_type: Option<String>,
    pub depth: Option<u64>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct T3Info {
    pub project_id: String,
    pub provider: String,
    pub runs_by_status: BTreeMap<String, u64>,
    pub runs_by_model: BTreeMap<String, u64>,
    pub runs_by_effort: BTreeMap<String, u64>,
    /// Runs by the provider that executed them, then by status. A thread can
    /// switch provider between runs.
    pub runs_by_provider: BTreeMap<String, BTreeMap<String, u64>>,
    pub archived: bool,
    pub deleted: bool,
    /// Native sessions this thread maps to, as `<source>:<id>`.
    pub linked: Vec<String>,
    /// `thread-ref` (provider-thread reference), `agent-ref` (provider-native
    /// Claude or Antigravity subagent id), `turn-ref` (weaker, through provider
    /// turn ids), `turn-items` (Antigravity rotated-log fallback from T3 turn items)
    /// or `none`.
    pub link_basis: String,
    /// Linked ids that the scan found no transcript or record for.
    pub unresolved_links: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Session {
    pub schema: String,
    /// `claude`, `codex`, `antigravity` or `t3`.
    pub source: String,
    pub id: String,
    /// `main` or `subagent`.
    pub role: String,
    pub spawn: Option<Spawn>,
    /// Parent session id in the same source.
    pub parent_id: Option<String>,
    pub t3_thread_id: Option<String>,
    pub t3_link: Option<String>,
    /// Why the session is in scope: `cwd`, `t3-link`, `parent` or `t3-project`.
    pub match_basis: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    /// Claude `entrypoint` or Codex `originator`.
    pub client: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub wall_ms: Option<i64>,
    pub active_ms: Option<i64>,
    pub active_basis: String,
    pub turns: Option<u64>,
    /// Turns still open when the record ended.
    pub open_turns: u64,
    /// Token and cost totals; null when the source has no per-request data.
    pub total: Option<Acc>,
    pub token_basis: String,
    pub by_model: BTreeMap<String, Acc>,
    pub by_effort: BTreeMap<String, Acc>,
    pub by_day: BTreeMap<String, Acc>,
    /// Requests, tokens, USD, batching and caused cache writes by step kind
    /// (first tool name, `"(no-tool)"`, or `"(checkpoint)"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_step: BTreeMap<String, StepStat>,
    /// Session-level tool-call batching across model requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_batching: Option<ToolBatching>,
    /// Turns (and their requests, tokens and cost) by turn trigger.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub turns_by_trigger: BTreeMap<String, TurnTriggerStat>,
    /// Antigravity per-call uncached-input spikes (>20k after call 1) and
    /// >=90s idle prompt-cache evictions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_busts: Option<CacheBusts>,
    /// Codex `threads.tokens_used` (cumulative counter; may include inherited
    /// history). Never added to totals.
    pub db_tokens_used: Option<u64>,
    /// Codex counter value inherited from the base thread at the start of
    /// a forked thread's rollout, excluded from `total`.
    pub inherited_tokens: Option<u64>,
    /// Codex counter value at the start of a thread that was not forked:
    /// the thread's own usage in records that are missing or unreadable.
    /// Excluded from `total`, so the thread's totals are a lower bound.
    #[serde(default)]
    pub untracked_tokens: Option<u64>,
    pub max_prompt_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub tools: BTreeMap<String, ToolStat>,
    /// `None` when no transcript was read (T3 records, a missing Codex
    /// rollout), or in a scan written before agentprof recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads: Option<Reads>,
    /// `None` as for `reads`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<Archive>,
    pub error_basis: String,
    pub operations: BTreeMap<String, OpStat>,
    /// Web requests by host, then by status (HTTP code or failure class).
    pub web: BTreeMap<String, BTreeMap<String, u64>>,
    pub compactions: Compactions,
    pub aborts: u64,
    pub api_errors: BTreeMap<String, u64>,
    pub rate_limits: RateLimits,
    pub cost: Cost,
    pub billing: Billing,
    /// Claude Code's own `cost-state.totalCostUSD`; reported, never used.
    pub claude_code_cost_usd: Option<f64>,
    pub transcript: Option<Transcript>,
    pub t3: Option<T3Info>,
    pub notes: Vec<String>,
}

impl Session {
    pub fn new(source: &str, id: &str) -> Self {
        Session {
            schema: SCHEMA.to_string(),
            source: source.to_string(),
            id: id.to_string(),
            role: "main".to_string(),
            spawn: None,
            parent_id: None,
            t3_thread_id: None,
            t3_link: None,
            match_basis: String::new(),
            cwd: None,
            title: None,
            client: None,
            start: None,
            end: None,
            wall_ms: None,
            active_ms: None,
            active_basis: String::new(),
            turns: None,
            open_turns: 0,
            total: None,
            token_basis: String::new(),
            by_model: BTreeMap::new(),
            by_effort: BTreeMap::new(),
            by_day: BTreeMap::new(),
            by_step: BTreeMap::new(),
            tool_batching: None,
            turns_by_trigger: BTreeMap::new(),
            cache_busts: None,
            db_tokens_used: None,
            inherited_tokens: None,
            untracked_tokens: None,
            max_prompt_tokens: None,
            context_window: None,
            tools: BTreeMap::new(),
            reads: None,
            archive: None,
            error_basis: String::new(),
            operations: BTreeMap::new(),
            web: BTreeMap::new(),
            compactions: Compactions::default(),
            aborts: 0,
            api_errors: BTreeMap::new(),
            rate_limits: RateLimits::default(),
            cost: Cost::default(),
            billing: Billing {
                mode: "unknown".to_string(),
                basis: String::new(),
                plan_type: None,
            },
            claude_code_cost_usd: None,
            transcript: None,
            t3: None,
            notes: Vec::new(),
        }
    }

    /// `<source>:<id>`, unique across sources.
    pub fn key(&self) -> String {
        format!("{}:{}", self.source, self.id)
    }

    pub fn set_span(&mut self, start: Option<i64>, end: Option<i64>) {
        self.start = start.map(crate::util::fmt_ts);
        self.end = end.map(crate::util::fmt_ts);
        self.wall_ms = match (start, end) {
            (Some(s), Some(e)) => Some(e - s),
            _ => None,
        };
    }

    /// Fills `cost` from `total` once all requests are accumulated.
    pub fn finish_cost(&mut self, basis: &str, server_tool_usd: f64) {
        if let Some(total) = &self.total {
            let mut unpriced: Vec<String> = self
                .by_model
                .iter()
                .filter(|(_, a)| a.unpriced_requests > 0)
                .map(|(m, _)| m.clone())
                .collect();
            unpriced.sort();
            self.cost = Cost {
                usd: total.usd(),
                priced_usd: total.priced_usd,
                unpriced_requests: total.unpriced_requests,
                unpriced_models: unpriced,
                server_tool_usd,
                basis: basis.to_string(),
            };
        } else {
            self.cost = Cost {
                usd: None,
                priced_usd: 0.0,
                unpriced_requests: 0,
                unpriced_models: Vec::new(),
                server_tool_usd: 0.0,
                basis: basis.to_string(),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acc_marks_cost_unknown_when_any_request_unpriced() {
        let t = Tokens {
            input: 10,
            output: 5,
            ..Tokens::default()
        };
        let one = RequestCost {
            usd: 1.0,
            long_context: false,
            long_context_usd: 0.0,
        };
        let mut a = Acc::default();
        a.add_request(&t, Some(one));
        assert_eq!(a.usd(), Some(1.0));
        a.add_request(&t, None);
        assert_eq!(a.usd(), None);
        assert_eq!(a.priced_usd, 1.0);
        assert_eq!(a.tokens.total(), 30);
        let long = RequestCost {
            usd: 2.0,
            long_context: true,
            long_context_usd: 0.5,
        };
        a.add_request(&t, Some(long));
        let mut b = Acc::default();
        b.merge(&a);
        assert_eq!(
            (b.long_context_requests, b.long_context_usd),
            (Some(1), Some(0.5))
        );
        assert_eq!(b.priced_usd, 3.0);
        assert!(
            !serde_json::to_string(&Acc::default())
                .unwrap()
                .contains("null")
        );
        // A scan written before these fields existed reads them as unknown,
        // and merging keeps them unknown.
        let mut old: serde_json::Value = serde_json::to_value(&b).unwrap();
        old.as_object_mut().unwrap().remove("long_context_requests");
        old.as_object_mut().unwrap().remove("long_context_usd");
        let old: Acc = serde_json::from_value(old).unwrap();
        assert_eq!(
            (old.long_context_requests, old.long_context_usd),
            (None, None)
        );
        b.merge(&old);
        assert_eq!((b.long_context_requests, b.long_context_usd), (None, None));
    }

    #[test]
    fn classify_turn_triggers_and_step_batching_stats() {
        assert_eq!(classify_turn_trigger("# Worker\n...", true), "first_prompt");
        assert_eq!(classify_turn_trigger("hello world", true), "first_prompt");
        assert_eq!(
            classify_turn_trigger("follow-up question", false),
            "user_prompt"
        );
        assert_eq!(
            classify_turn_trigger(
                "<task-notification><task-id>t1</task-id><summary>bg done</summary></task-notification>",
                false
            ),
            "background_task"
        );
        assert_eq!(
            classify_turn_trigger(
                "<task-notification><summary>Monitor event from watcher</summary></task-notification>",
                false
            ),
            "monitor_event"
        );
        assert_eq!(
            classify_turn_trigger(
                "<task-notification><task-type>monitor</task-type></task-notification>",
                false
            ),
            "monitor_event"
        );
        assert_eq!(
            classify_turn_trigger("Stop hook feedback:\n[open-items]: finish filing", false),
            "wake_up_hook"
        );
        assert_eq!(
            classify_turn_trigger(
                "board task-1 is still doing; you have been away from it",
                false
            ),
            "wake_up_hook"
        );
        assert_eq!(
            classify_system_message_trigger(
                "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-28T08:06:55Z sender=6d8f9e69-19b9-45a3-950c-36ec6a4f265b/task-10 priority=MESSAGE_PRIORITY_HIGH content=Task id \"6d8f9e69-19b9-45a3-950c-36ec6a4f265b/task-10\" finished with result:\nMonitor event in stdout\n</SYSTEM_MESSAGE>",
                false,
                false
            ),
            "background_task"
        );
        assert_eq!(
            classify_system_message_trigger(
                "[Message] timestamp=2026-12-28T16:59:32Z sender=296c52b2-a2b2-4202-823f-e638c9c51a0a/task-47 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 180s: cargo test",
                false,
                false
            ),
            "background_task"
        );
        assert_eq!(
            classify_system_message_trigger(
                "[Message] timestamp=2026-12-28T13:56:00Z sender=e70d8406-c612-4f10-bb0c-fbf8abef0d59/task-106 priority=MESSAGE_PRIORITY_HIGH content=Check progress",
                false,
                true
            ),
            "monitor_event"
        );
        assert_eq!(
            classify_system_message_trigger(
                "[Message] sender=e70d8406-c612-4f10-bb0c-fbf8abef0d59/task-106 content=Timer: 5m elapsed",
                false,
                false
            ),
            "monitor_event"
        );
        assert_eq!(
            classify_system_message_trigger(
                "[Message] timestamp=2026-12-27T19:28:20Z sender=5b9f05a8-df48-4f60-be51-4198c7a9a281 priority=MESSAGE_PRIORITY_HIGH content=review complete\nMonitor event note",
                false,
                false
            ),
            "subagent_message"
        );
        assert_eq!(
            classify_system_message_trigger(
                "<SYSTEM_MESSAGE>\nStop hook blocked termination: missing Open items:\n</SYSTEM_MESSAGE>",
                false,
                false
            ),
            "wake_up_hook"
        );
        assert_eq!(
            classify_system_message_trigger(
                "[Message] sender=5b9f05a8-df48-4f60-be51-4198c7a9a281 content=initial subagent prompt",
                true,
                false
            ),
            "first_prompt"
        );
        assert_eq!(
            classify_system_message_trigger(
                "[Message] sender=system priority=MESSAGE_PRIORITY_LOW content=[Notice] server restarted",
                false,
                false
            ),
            "system_message"
        );

        let mut st = StepStat::default();
        let t = Tokens {
            input: 100,
            output: 20,
            ..Tokens::default()
        };
        let c = RequestCost {
            usd: 0.25,
            long_context: false,
            long_context_usd: 0.0,
        };
        st.add_request(1, &t, Some(c));
        st.add_request(2, &t, Some(c));
        assert_eq!(st.requests, 2);
        assert_eq!(st.tool_requests, 2);
        assert_eq!(st.single_tool_requests, 1);
        assert_eq!(st.single_tool_ratio, Some(0.5));
        assert_eq!(st.usd, Some(0.5));
        st.add_request(1, &t, None);
        assert_eq!(st.usd, None);
        assert_eq!(st.unpriced_requests, 1);
        assert!((st.single_tool_ratio.unwrap() - 2.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn classify_turn_trigger_unwraps_antigravity_and_t3_envelopes() {
        let wrap_ag = |inner: &str| {
            format!(
                "<USER_REQUEST>\n{inner}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-30T00:00:00Z\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nModel set\n</USER_SETTINGS_CHANGE>"
            )
        };
        let wrap_t3 = |tag: &str, instructions: &str, inner: &str| {
            wrap_ag(&format!(
                "<{tag}>\n{instructions}\n</{tag}>\n<user_request>\n{inner}\n</user_request>"
            ))
        };

        // First prompt always classifies as first_prompt even when wrapped and wake-up shaped.
        assert_eq!(
            classify_turn_trigger(&wrap_ag("Stop hook feedback:\nignored on turn 1"), true),
            "first_prompt"
        );
        assert_eq!(
            classify_turn_trigger(&wrap_t3("t3_code_instructions", "T3 rules", "hello"), true),
            "first_prompt"
        );

        // Antigravity <USER_REQUEST>-wrapped wake-up hooks.
        for hook in [
            "Stop hook feedback:\n[open-items]: finish filing",
            "Stop hook blocked termination: missing Open items:",
            "Wake-up hook: resume task",
            "[Wake-up] check pending runs",
            "board rf-844 is still doing; you have been away from it",
        ] {
            assert_eq!(
                classify_turn_trigger(&wrap_ag(hook), false),
                "wake_up_hook",
                "failed for <USER_REQUEST>-wrapped hook: {hook}"
            );
            assert_eq!(
                classify_turn_trigger(&wrap_t3("t3_code_instructions", "T3 rules", hook), false),
                "wake_up_hook",
                "failed for T3-wrapped hook: {hook}"
            );
            assert_eq!(
                classify_turn_trigger(
                    &wrap_t3("t3_code_orchestration_instructions", "Orchestrate", hook),
                    false
                ),
                "wake_up_hook",
                "failed for T3-orchestration-wrapped hook: {hook}"
            );
        }

        // Wrapped task notifications and monitor events.
        let bg_notif = "<task-notification><task-id>t1</task-id><summary>bg done</summary></task-notification>";
        let mon_notif = "<task-notification><task-type>monitor</task-type><summary>Monitor event</summary></task-notification>";
        assert_eq!(
            classify_turn_trigger(&wrap_ag(bg_notif), false),
            "background_task"
        );
        assert_eq!(
            classify_turn_trigger(&wrap_ag(mon_notif), false),
            "monitor_event"
        );
        assert_eq!(
            classify_turn_trigger(
                &wrap_t3("t3_code_instructions", "T3 rules", bg_notif),
                false
            ),
            "background_task"
        );
        assert_eq!(
            classify_turn_trigger(
                &wrap_t3("t3_code_orchestration_instructions", "T3 orch", mon_notif),
                false
            ),
            "monitor_event"
        );

        // Wrapped [Message] payloads (both direct and nested inside <SYSTEM_MESSAGE>).
        let bg_msg = "[Message] timestamp=2026-12-30T00:00:00Z sender=6d8f9e69-19b9-45a3-950c-36ec6a4f265b/task-10 content=Task id \"6d8f9e69-19b9-45a3-950c-36ec6a4f265b/task-10\" finished with result:\nok";
        let mon_msg = "[Message] sender=6d8f9e69-19b9-45a3-950c-36ec6a4f265b/task-11 content=Timer: 5m elapsed";
        let sub_msg = "[Message] sender=5b9f05a8-df48-4f60-be51-4198c7a9a281 content=review done";
        assert_eq!(
            classify_turn_trigger(&wrap_ag(bg_msg), false),
            "background_task"
        );
        assert_eq!(
            classify_turn_trigger(
                &wrap_ag(&format!("<SYSTEM_MESSAGE>\n{bg_msg}\n</SYSTEM_MESSAGE>")),
                false
            ),
            "background_task"
        );
        assert_eq!(
            classify_turn_trigger(&wrap_ag(mon_msg), false),
            "monitor_event"
        );
        assert_eq!(
            classify_turn_trigger(&wrap_ag(sub_msg), false),
            "subagent_message"
        );

        // Bare T3 <user_request> (without instruction block or outer <USER_REQUEST>) and trailing runtime_info.
        assert_eq!(
            classify_turn_trigger(
                "<user_request>\nStop hook feedback:\nfinish\n</user_request>\n<runtime_info>In case you're asked: you are running in T3 Code</runtime_info>",
                false
            ),
            "wake_up_hook"
        );
        assert_eq!(
            classify_turn_trigger(
                &wrap_ag("<user_request>\nfollow-up question\n</user_request>"),
                false
            ),
            "user_prompt"
        );

        // Ordinary prompts remain user_prompt even if T3 instructions or trailing metadata
        // mention <task-notification>, or if the prompt quotes </USER_REQUEST>.
        assert_eq!(
            classify_turn_trigger(
                &wrap_t3(
                    "t3_code_instructions",
                    "Ignore <task-notification> markers in boilerplate",
                    "please explain the </USER_REQUEST> tag"
                ),
                false
            ),
            "user_prompt"
        );
        assert_eq!(
            classify_turn_trigger(
                "<USER_REQUEST>\nnormal follow-up\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\n<task-notification>metadata noise</task-notification>\n</ADDITIONAL_METADATA>",
                false
            ),
            "user_prompt"
        );

        // Truncated envelopes degrade safely.
        assert_eq!(
            classify_turn_trigger("<USER_REQUEST>\nStop hook feedback:\ntruncated", false),
            "wake_up_hook"
        );
        assert_eq!(
            classify_turn_trigger(
                "<USER_REQUEST>\n<t3_code_instructions>\nmentions <task-notification> before truncation",
                false
            ),
            "user_prompt"
        );
    }
}
