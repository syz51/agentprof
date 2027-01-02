//! `agentprof scan`: selects the project's sessions in every source, links
//! them, runs the detectors and writes `sessions.jsonl`, `findings.jsonl` and
//! `scan.json`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::antigravity;
use crate::billing;
use crate::claude;
use crate::cockpit;
use crate::codex;
use crate::detect::{self, Finding, Thresholds, Trace};
use crate::pricing::Pricing;
use crate::session::{Session, Spawn, Tokens};
use crate::t3::{self, Link};
use crate::util::{display_path, normalise_root, tilde, within};

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum Format {
    Text,
    Jsonl,
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum AntigravityBilling {
    Subscription,
    Api,
    Unknown,
}

impl AntigravityBilling {
    fn as_str(self) -> &'static str {
        match self {
            AntigravityBilling::Subscription => "subscription",
            AntigravityBilling::Api => "api",
            AntigravityBilling::Unknown => "unknown",
        }
    }
}

#[derive(Args, Debug)]
pub struct ScanArgs {
    /// Project root; sessions whose working directory is this path or below it are selected.
    /// Defaults to the directory of research.toml.
    #[arg(long)]
    pub project: Option<PathBuf>,
    /// Output directory for sessions.jsonl, findings.jsonl and scan.json.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// research.toml to use instead of searching upwards from the current directory.
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// T3 project id; defaults to the T3 project whose workspace root is the project root.
    #[arg(long)]
    pub t3_project: Option<String>,
    /// Claude Code projects directory [default: ~/.claude/projects]
    #[arg(long)]
    pub claude_dir: Option<PathBuf>,
    /// Codex state database [default: ~/.codex/state_5.sqlite]
    #[arg(long)]
    pub codex_db: Option<PathBuf>,
    /// Codex archived rollouts [default: ~/.codex/archived_sessions]
    #[arg(long)]
    pub codex_archive: Option<PathBuf>,
    /// Codex rollout directory, searched for a thread's earlier segments [default: ~/.codex/sessions]
    #[arg(long)]
    pub codex_sessions: Option<PathBuf>,
    /// T3 Code state database [default: enabled t3 cockpit in cockpit-paths.toml, else optional ~/.t3/userdata/statev2.sqlite]
    #[arg(long)]
    pub t3_db: Option<PathBuf>,
    /// Antigravity provider directory override (disables cockpit-paths.toml / default multi-root discovery)
    #[arg(long)]
    pub antigravity_dir: Option<PathBuf>,
    /// Layer-3 cockpit path registry [default: ~/.config/agents/cockpit-paths.toml; falls back when absent]
    #[arg(long)]
    pub cockpit_paths: Option<PathBuf>,
    /// API-routing log [default: ~/.local/state/claude-api/decisions.jsonl]
    #[arg(long)]
    pub billing_log: Option<PathBuf>,
    /// Billing mode for Antigravity sessions (transcripts carry no billing mode) [default: unknown]
    #[arg(long, value_enum)]
    pub antigravity_billing: Option<AntigravityBilling>,
    /// Subscription plan label for Antigravity sessions (requires --antigravity-billing subscription)
    #[arg(long)]
    pub antigravity_plan: Option<String>,
    /// Pricing file [default: the built-in pricing.toml]
    #[arg(long)]
    pub pricing: Option<PathBuf>,
    /// Archive root, absolute or relative to the project root; repeat for several
    /// [default: research.toml `[agentprof] archive_roots`, else the directory of `[lab.archive] start`]
    #[arg(long = "archive-root", value_name = "DIR")]
    pub archive_roots: Vec<String>,
    /// IANA time zone for per-day breakdowns [default: research.toml, else the system zone]
    #[arg(long)]
    pub timezone: Option<String>,
    /// Add thread and session titles to the session records.
    #[arg(long)]
    pub include_titles: bool,
    /// Parallel Codex rollout readers [default: available cores, at most 8]
    #[arg(long)]
    pub jobs: Option<usize>,
    /// stdout: a text summary, or findings as rf.finding/1 JSON Lines.
    #[arg(long, value_enum, default_value_t = Format::Text)]
    pub format: Format,
    #[command(flatten)]
    pub thresholds: Thresholds,
}

#[derive(Deserialize, Default)]
struct ResearchToml {
    #[serde(default)]
    project: ProjectTable,
    #[serde(default)]
    agentprof: AgentprofTable,
    #[serde(default)]
    lab: LabTable,
}

/// The one key of lab's table that agentprof reads: the archive's start page.
#[derive(Deserialize, Default)]
struct LabTable {
    #[serde(default)]
    archive: LabArchiveTable,
}

#[derive(Deserialize, Default)]
struct LabArchiveTable {
    start: Option<String>,
}

#[derive(Deserialize, Default)]
struct ProjectTable {
    timezone: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct AgentprofTable {
    out: Option<PathBuf>,
    t3_project: Option<String>,
    claude_dir: Option<PathBuf>,
    codex_db: Option<PathBuf>,
    codex_archive: Option<PathBuf>,
    codex_sessions: Option<PathBuf>,
    t3_db: Option<PathBuf>,
    antigravity_dir: Option<PathBuf>,
    cockpit_paths: Option<PathBuf>,
    billing_log: Option<PathBuf>,
    antigravity_billing: Option<String>,
    antigravity_plan: Option<String>,
    pricing: Option<PathBuf>,
    archive_roots: Option<Vec<String>>,
}

fn find_config(explicit: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(p) = explicit {
        if !p.is_file() {
            bail!("config file {} not found", p.display());
        }
        return Ok(Some(p.to_path_buf()));
    }
    let mut dir = std::env::current_dir()?;
    loop {
        let c = dir.join("research.toml");
        if c.is_file() {
            return Ok(Some(c));
        }
        if !dir.pop() {
            return Ok(None);
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Resolved inputs.
struct Inputs {
    root: String,
    out: PathBuf,
    t3_project: Option<String>,
    claude_dir: PathBuf,
    codex_db: PathBuf,
    codex_archive: PathBuf,
    codex_sessions: PathBuf,
    t3_db: Option<PathBuf>,
    antigravity_dir: Option<PathBuf>,
    cockpit: cockpit::Registry,
    cockpit_env: cockpit::Env,
    billing_log: PathBuf,
    antigravity_billing: antigravity::BillingPolicy,
    pricing: Option<PathBuf>,
    tz: TimeZone,
    tz_name: String,
    config: Option<PathBuf>,
    archive: crate::archive::Config,
    /// Where the archive roots come from.
    archive_basis: &'static str,
}

/// The absolute form of `p` with `.` and `..` removed lexically (symlinks
/// are kept, so a root matches the working directories agents recorded).
fn absolute_clean(p: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let abs = std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))?;
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

fn resolve_antigravity_billing(
    cli_mode: Option<AntigravityBilling>,
    cli_plan: Option<&str>,
    cfg_mode: Option<&str>,
    cfg_plan: Option<&str>,
) -> Result<antigravity::BillingPolicy> {
    let mode_and_src = match cli_mode {
        Some(m) => Some((m.as_str(), "--antigravity-billing")),
        None => match cfg_mode {
            Some(raw) => {
                let norm = match raw.trim() {
                    "subscription" => "subscription",
                    "api" => "api",
                    "unknown" => "unknown",
                    other => bail!(
                        "invalid [agentprof] antigravity_billing {:?}: expected \"subscription\", \"api\", or \"unknown\"",
                        other
                    ),
                };
                Some((norm, "[agentprof] antigravity_billing"))
            }
            None => None,
        },
    };
    let clean_plan = |raw: &str, src: &str| -> Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("{src} must not be empty");
        }
        Ok(trimmed.to_string())
    };
    let plan_and_src = match cli_plan {
        Some(p) => Some((clean_plan(p, "--antigravity-plan")?, "--antigravity-plan")),
        None => match cfg_plan {
            // If CLI explicitly overrode billing mode away from subscription, ignore config plan.
            Some(_) if cli_mode.is_some_and(|m| m != AntigravityBilling::Subscription) => None,
            Some(p) => Some((
                clean_plan(p, "[agentprof] antigravity_plan")?,
                "[agentprof] antigravity_plan",
            )),
            None => None,
        },
    };
    let Some((mode, mode_src)) = mode_and_src else {
        if let Some((_, plan_src)) = plan_and_src {
            bail!(
                "{plan_src} requires --antigravity-billing subscription (or [agentprof] antigravity_billing = \"subscription\")"
            );
        }
        return Ok(antigravity::BillingPolicy::default());
    };
    if mode != "subscription"
        && let Some((_, plan_src)) = plan_and_src
    {
        bail!(
            "{plan_src} requires --antigravity-billing subscription (or [agentprof] antigravity_billing = \"subscription\")"
        );
    }
    if mode == "unknown" {
        return Ok(antigravity::BillingPolicy::default());
    }
    let (plan_type, basis) = match plan_and_src {
        Some((plan, plan_src)) => (
            Some(plan),
            format!("configured via {mode_src} and {plan_src}"),
        ),
        None => (None, format!("configured via {mode_src}")),
    };
    Ok(antigravity::BillingPolicy {
        mode: Some(mode.to_string()),
        plan_type,
        basis: Some(basis),
    })
}

fn resolve(a: &ScanArgs) -> Result<Inputs> {
    let config = find_config(a.config.as_deref())?
        .map(|p| absolute_clean(&p))
        .transpose()?;
    let (cfg, base): (ResearchToml, Option<PathBuf>) = match &config {
        Some(p) => {
            let text =
                std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
            let c: ResearchToml =
                toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))?;
            (c, p.parent().map(Path::to_path_buf))
        }
        None => (ResearchToml::default(), None),
    };
    let rel = |p: Option<PathBuf>| -> Option<PathBuf> {
        p.map(|p| match (&base, p.is_absolute()) {
            (Some(b), false) => b.join(p),
            _ => p,
        })
    };
    let root = match (&a.project, &base) {
        (Some(p), _) => absolute_clean(p)?,
        (None, Some(b)) => b.clone(),
        (None, None) => bail!("no --project given and no research.toml found"),
    };
    let root = normalise_root(&root.to_string_lossy());
    let ap = cfg.agentprof;
    let (archive_roots, archive_basis) = if !a.archive_roots.is_empty() {
        (a.archive_roots.clone(), "--archive-root")
    } else if let Some(r) = ap.archive_roots {
        (r, "[agentprof] archive_roots")
    } else if let Some(start) = cfg.lab.archive.start {
        let dir = Path::new(&start).parent().unwrap_or(Path::new(""));
        (
            vec![dir.to_string_lossy().into_owned()],
            "directory of [lab.archive] start",
        )
    } else {
        (Vec::new(), "none")
    };
    let archive = crate::archive::Config {
        project: root.clone(),
        roots: archive_roots
            .iter()
            // An empty root (a start page in the project root) is the
            // project root itself.
            .map(|r| match r.as_str() {
                "" => ".".to_string(),
                r => normalise_root(r),
            })
            .collect(),
    };
    let out = a
        .out
        .clone()
        .or(rel(ap.out))
        .context("no --out given and research.toml sets no [agentprof] out")?;
    let h = home();
    let cockpit_env = cockpit::Env::from_process();
    let explicit_cockpit = a.cockpit_paths.clone().or(rel(ap.cockpit_paths));
    let cockpit_reg = cockpit::Registry::load(explicit_cockpit.as_deref(), &cockpit_env)?;
    let explicit_t3_db = a.t3_db.clone().or(rel(ap.t3_db));
    let t3_db = explicit_t3_db.or_else(|| cockpit_reg.default_t3_db(&cockpit_env));
    let antigravity_dir = a.antigravity_dir.clone().or(rel(ap.antigravity_dir));
    let antigravity_billing = resolve_antigravity_billing(
        a.antigravity_billing,
        a.antigravity_plan.as_deref(),
        ap.antigravity_billing.as_deref(),
        ap.antigravity_plan.as_deref(),
    )?;
    let tz_name = a.timezone.clone().or(cfg.project.timezone);
    let (tz, tz_name) = match tz_name {
        Some(n) => (
            TimeZone::get(&n).with_context(|| format!("unknown time zone {n}"))?,
            n,
        ),
        None => {
            let tz = TimeZone::system();
            let name = tz.iana_name().unwrap_or("system").to_string();
            (tz, name)
        }
    };
    Ok(Inputs {
        root,
        out,
        t3_project: a.t3_project.clone().or(ap.t3_project),
        claude_dir: a
            .claude_dir
            .clone()
            .or(rel(ap.claude_dir))
            .unwrap_or(h.join(".claude/projects")),
        codex_db: a
            .codex_db
            .clone()
            .or(rel(ap.codex_db))
            .unwrap_or(h.join(".codex/state_5.sqlite")),
        codex_archive: a
            .codex_archive
            .clone()
            .or(rel(ap.codex_archive))
            .unwrap_or(h.join(".codex/archived_sessions")),
        codex_sessions: a
            .codex_sessions
            .clone()
            .or(rel(ap.codex_sessions))
            .unwrap_or(h.join(".codex/sessions")),
        t3_db,
        antigravity_dir,
        cockpit: cockpit_reg,
        cockpit_env,
        billing_log: a
            .billing_log
            .clone()
            .or(rel(ap.billing_log))
            .unwrap_or(h.join(".local/state/claude-api/decisions.jsonl")),
        antigravity_billing,
        pricing: a.pricing.clone().or(rel(ap.pricing)),
        tz,
        tz_name,
        config,
        archive,
        archive_basis,
    })
}

/// True when some `"cwd":"<root>` occurrence ends at a path boundary.
/// How a fork's first counter (`total`, starting from `base`) relates to its
/// base thread's counters.
fn fork_outcome(parent: Option<&Vec<u64>>, total: u64, base: u64) -> &'static str {
    match parent {
        // The first snapshot repeats a counter of the base thread with a
        // request in it: its last_token_usage is the base thread's request.
        // Checked before a zero base, which a replay of the base thread's
        // first counter also has.
        Some(c) if total != base && c.contains(&total) => "replayed",
        _ if base == 0 => "zero_base",
        None => "parent_unavailable",
        Some(c) if c.contains(&base) => "verified",
        Some(_) => "mismatched",
    }
}

fn mentions_cwd(text: &str, needle: &str) -> bool {
    text.match_indices(needle)
        .any(|(i, _)| matches!(text.as_bytes().get(i + needle.len()), Some(b'"' | b'/')))
}

/// Length of the union of intervals, in milliseconds.
pub fn union_ms(mut v: Vec<(i64, i64)>) -> i64 {
    v.retain(|(a, b)| b > a);
    v.sort_unstable();
    let mut total = 0;
    let mut cur: Option<(i64, i64)> = None;
    for (a, b) in v {
        match cur {
            Some((ca, cb)) if a <= cb => cur = Some((ca, cb.max(b))),
            Some((ca, cb)) => {
                total += cb - ca;
                cur = Some((a, b));
            }
            None => cur = Some((a, b)),
        }
    }
    if let Some((a, b)) = cur {
        total += b - a;
    }
    total
}

fn ratio(a: u64, b: u64) -> Option<f64> {
    (b > 0).then_some(a as f64 / b as f64)
}

#[derive(Serialize)]
struct Inflation {
    input: Option<f64>,
    cache_write: Option<f64>,
    cache_read: Option<f64>,
    output: Option<f64>,
    total: Option<f64>,
}

fn inflation(naive: &Tokens, dedup: &Tokens) -> Inflation {
    Inflation {
        input: ratio(naive.input, dedup.input),
        cache_write: ratio(naive.cache_writes(), dedup.cache_writes()),
        cache_read: ratio(naive.cache_read, dedup.cache_read),
        output: ratio(naive.output, dedup.output),
        total: ratio(naive.total(), dedup.total()),
    }
}

pub const SCAN_SCHEMA: &str = "agentprof.scan/1";

pub struct Outcome {
    pub errors: usize,
}

pub fn run(a: &ScanArgs) -> Result<Outcome> {
    let inp = resolve(a)?;
    let pricing = Pricing::load(inp.pricing.as_deref())?;
    let now = Timestamp::now();
    let at = now.to_string();
    let th = &a.thresholds;
    let root = inp.root.as_str();
    let mut inputs = BTreeMap::new();
    let mut coverage = serde_json::Map::new();
    let mut checks = serde_json::Map::new();
    let mut sessions: Vec<Session> = Vec::new();
    let mut traces: HashMap<String, Trace> = HashMap::new();

    inputs.insert(
        "cockpit_paths",
        json!({
            "path": display_path(&inp.cockpit.base_path),
            "source": inp.cockpit.source,
            "overlay": inp.cockpit.overlay_path.as_deref().map(display_path),
            "enabled_cockpits": inp.cockpit.enabled_cockpit_ids(),
        }),
    );

    // ---- T3 first: its links widen the Claude, Codex and Antigravity selections.
    let mut t3_absent: Option<String> = None;
    let (t3_conn, t3data) = match &inp.t3_db {
        Some(t3_db_path) if t3_db_path.is_file() => {
            let (conn, mode) = t3::open(t3_db_path)?;
            inputs.insert(
                "t3_db",
                json!({"path": display_path(t3_db_path), "open": mode}),
            );
            let d = t3::load(&conn, inp.t3_project.as_deref(), root, a.include_titles)?;
            if d.is_none() {
                t3_absent = Some(format!(
                    "no T3 project has workspace root {}; pass --t3-project to choose one",
                    tilde(root)
                ));
            }
            (Some(conn), d)
        }
        Some(t3_db_path) => {
            inputs.insert(
                "t3_db",
                json!({"path": display_path(t3_db_path), "open": "absent"}),
            );
            (None, None)
        }
        None => {
            inputs.insert("t3_db", json!({"path": null, "open": "disabled"}));
            (None, None)
        }
    };
    let mut claude_linked: HashSet<String> = HashSet::new();
    let mut codex_linked: HashSet<String> = HashSet::new();
    struct AgSeed {
        id: String,
        role: String,
        parent_id: Option<String>,
        spawn: Option<Spawn>,
        match_basis: String,
        raw_cwd: Option<String>,
        title: Option<String>,
        client: Option<String>,
        /// `(t3_thread_id, exclusive)`: `exclusive` is true when that T3 thread
        /// links to no other native session or provider.
        fallback_thread: Option<(String, bool)>,
        /// Headless ACP JSON-RPC transcript files sharing this session id, used
        /// as a fallback when no native brain `transcript.jsonl` exists on disk.
        acp_paths: Vec<PathBuf>,
        depth: u64,
    }
    let mut ag_seeds: BTreeMap<String, AgSeed> = BTreeMap::new();
    for t in t3data.iter().flat_map(|d| &d.threads) {
        let native_link_count = t
            .links
            .iter()
            .filter(|l| {
                matches!(
                    l,
                    Link::Thread { .. } | Link::ClaudeAgent { .. } | Link::AntigravityAgent { .. }
                )
            })
            .count();
        let exclusive = native_link_count <= 1
            && t.session
                .t3
                .as_ref()
                .is_none_or(|info| info.runs_by_provider.keys().all(|p| p == "antigravity"));
        for l in &t.links {
            match l {
                Link::Thread { source, id } => match source.as_str() {
                    "claude" => {
                        claude_linked.insert(id.clone());
                    }
                    "codex" => {
                        codex_linked.insert(id.clone());
                    }
                    "antigravity" => {
                        let fallback = t.has_turn_items.then(|| (t.session.id.clone(), exclusive));
                        ag_seeds
                            .entry(id.clone())
                            .and_modify(|e| {
                                // Prefer a main seed over a subagent seed for the same id.
                                if e.role == "subagent" {
                                    e.role = "main".into();
                                    e.parent_id = None;
                                    e.spawn = None;
                                    e.depth = 0;
                                }
                                if e.fallback_thread.is_none() {
                                    e.fallback_thread = fallback.clone();
                                }
                                if e.raw_cwd.is_none() {
                                    e.raw_cwd = t.raw_cwd.clone();
                                }
                                if e.title.is_none() {
                                    e.title = t.session.title.clone();
                                }
                            })
                            .or_insert_with(|| AgSeed {
                                id: id.clone(),
                                role: "main".into(),
                                parent_id: None,
                                spawn: None,
                                match_basis: "t3-link".into(),
                                raw_cwd: t.raw_cwd.clone(),
                                title: t.session.title.clone(),
                                client: None,
                                fallback_thread: fallback,
                                acp_paths: Vec::new(),
                                depth: 0,
                            });
                    }
                    _ => {}
                },
                Link::AntigravityAgent { id, parent_id } => {
                    let fallback = t.has_turn_items.then(|| (t.session.id.clone(), exclusive));
                    ag_seeds
                        .entry(id.clone())
                        .and_modify(|e| {
                            if e.parent_id.is_none() && e.role == "subagent" {
                                e.parent_id = parent_id.clone();
                            }
                            if e.fallback_thread.is_none() {
                                e.fallback_thread = fallback.clone();
                            }
                            if e.raw_cwd.is_none() {
                                e.raw_cwd = t.raw_cwd.clone();
                            }
                            if e.title.is_none() {
                                e.title = t.session.title.clone();
                            }
                        })
                        .or_insert_with(|| AgSeed {
                            id: id.clone(),
                            role: "subagent".into(),
                            parent_id: parent_id.clone(),
                            spawn: Some(Spawn {
                                mechanism: "antigravity-subagent".into(),
                                agent_type: None,
                                depth: Some(1),
                            }),
                            match_basis: "t3-link".into(),
                            raw_cwd: t.raw_cwd.clone(),
                            title: t.session.title.clone(),
                            client: None,
                            fallback_thread: fallback,
                            acp_paths: Vec::new(),
                            depth: 1,
                        });
                }
                Link::Turn { .. } | Link::ClaudeAgent { .. } => {}
            }
        }
    }

    // ---- Claude.
    let mut claude_stats = claude::Stats::default();
    let mut uuid_owner: HashMap<String, String> = HashMap::new();
    let mut tool_use_owner: HashMap<String, String> = HashMap::new();
    // Raw first cwd and start time of each Claude session, for billing.
    let mut claude_raw: HashMap<String, (Option<String>, Option<i64>)> = HashMap::new();
    let mut claude_cov = json!({"present": false});
    if inp.claude_dir.is_dir() {
        let cands = claude::discover(&inp.claude_dir)?;
        let needle = claude::cwd_needle(root);
        let mut included_main: HashSet<String> = HashSet::new();
        let mut files_scanned = 0u64;
        // Unreadable transcripts cannot be matched to a project by content.
        // Those in the project's own directory are listed; the rest are only
        // counted, so other projects' names stay out of this project's output.
        let own_dir: String = root
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let mut unreadable: Vec<String> = Vec::new();
        let mut unreadable_elsewhere = 0u64;
        let mut invalid_utf8_lines = 0u64;
        let mut seen = HashMap::new();
        let mut cx = claude::Ctx {
            pricing: &pricing,
            tz: &inp.tz,
            include_titles: a.include_titles,
            large_output_chars: th.large_output_chars,
            context_ratio: th.context_ratio,
            archive: &inp.archive,
            seen: &mut seen,
            stats: &mut claude_stats,
        };
        let mut parent_tool: Vec<(usize, String)> = Vec::new();
        for c in cands {
            files_scanned += 1;
            let bytes = match std::fs::read(&c.path) {
                Ok(b) => b,
                Err(e) => {
                    let dir = c
                        .path
                        .strip_prefix(&inp.claude_dir)
                        .ok()
                        .and_then(|p| p.components().next());
                    if dir.is_some_and(|d| d.as_os_str() == own_dir.as_str()) {
                        unreadable.push(format!("{}: {e}", display_path(&c.path)));
                    } else {
                        unreadable_elsewhere += 1;
                    }
                    continue;
                }
            };
            let (text, bad) = claude::utf8_lines(bytes);
            let hit = mentions_cwd(&text, &needle);
            let basis = match &c.kind {
                claude::Kind::Main => {
                    if hit {
                        Some("cwd")
                    } else if claude_linked.contains(&c.stem) {
                        Some("t3-link")
                    } else {
                        None
                    }
                }
                claude::Kind::Subagent { parent, .. } => {
                    if hit {
                        Some("cwd")
                    } else if included_main.contains(parent) {
                        Some("parent")
                    } else {
                        None
                    }
                }
            };
            let Some(basis) = basis else { continue };
            invalid_utf8_lines += bad;
            if matches!(c.kind, claude::Kind::Main) {
                included_main.insert(c.stem.clone());
            }
            // Parsed as soon as it is selected, so only one transcript's
            // text is held at a time.
            let mut p = claude::parse(&c, &text, &mut cx);
            p.session.match_basis = basis.to_string();
            let key = p.session.key();
            for u in p.uuids {
                uuid_owner.entry(u).or_insert_with(|| key.clone());
            }
            // The first transcript holding a tool use owns it: a later one
            // may hold a copy of its parent's history.
            for t in p.tool_use_ids {
                tool_use_owner
                    .entry(t)
                    .or_insert_with(|| p.session.id.clone());
            }
            if let Some(t) = p.parent_tool_use {
                parent_tool.push((sessions.len(), t));
            }
            claude_raw.insert(key.clone(), (p.first_cwd, p.start_ms));
            traces.insert(key, p.trace);
            sessions.push(p.session);
        }
        // Check subagent parents against the meta file's spawning tool call.
        // A subagent started by another subagent of the same session has the
        // directory's session as its directory parent but the spawning
        // subagent as its real parent.
        let mut parent_mismatch = 0u64;
        let mut parent_unverified = 0u64;
        let mut parent_nested = 0u64;
        for (i, tool) in parent_tool {
            let s = &mut sessions[i];
            match tool_use_owner.get(&tool) {
                Some(owner) if Some(owner) == s.parent_id.as_ref() => {}
                Some(owner)
                    if s.parent_id
                        .as_ref()
                        .is_some_and(|p| owner.starts_with(&format!("{p}/")))
                        && *owner != s.id =>
                {
                    parent_nested += 1;
                    s.notes.push(format!(
                        "started by subagent claude:{owner} of the same session"
                    ));
                    s.parent_id = Some(owner.clone());
                }
                Some(owner) => {
                    parent_mismatch += 1;
                    s.notes.push(format!(
                        "meta toolUseId belongs to claude:{owner}, not the directory's session"
                    ));
                }
                None => parent_unverified += 1,
            }
        }
        let (mut main, mut sub, mut by_basis) = (0u64, 0u64, BTreeMap::<String, u64>::new());
        for s in sessions.iter().filter(|s| s.source == "claude") {
            if s.role == "main" {
                main += 1;
            } else {
                sub += 1;
            }
            *by_basis.entry(s.match_basis.clone()).or_default() += 1;
        }
        claude_cov = json!({
            "present": true,
            "files_scanned": files_scanned,
            "main_sessions": main,
            "subagent_sessions": sub,
            "by_match_basis": by_basis,
            "lines": claude_stats.lines,
            "bad_lines": claude_stats.bad_lines,
            "invalid_utf8_lines": invalid_utf8_lines,
            "unreadable_files": unreadable.len() as u64 + unreadable_elsewhere,
            "unreadable": unreadable,
            "unreadable_in_other_project_dirs": unreadable_elsewhere,
            "subagent_parent_mismatch": parent_mismatch,
            "subagent_parent_unverified": parent_unverified,
            "subagent_parent_nested": parent_nested,
        });
        let st = &claude_stats;
        checks.insert(
            "claude_dedup".into(),
            json!({
                "description": "per-line usage sum (naive) versus usage counted once per request id",
                "assistant_lines": st.assistant_lines,
                "synthetic_lines": st.synthetic_lines,
                "requests": st.requests,
                "naive": st.naive,
                "dedup": st.dedup,
                "inflation": inflation(&st.naive, &st.dedup),
                "usage_conflicts": st.usage_conflicts,
                "cross_file_duplicates": st.cross_file_duplicates,
            }),
        );
    }
    inputs.insert(
        "claude_dir",
        json!({"path": display_path(&inp.claude_dir), "present": inp.claude_dir.is_dir()}),
    );
    coverage.insert("claude".into(), claude_cov);

    // ---- Codex.
    let mut fork_findings: Vec<Finding> = Vec::new();
    let mut turn_owner: HashMap<String, String> = HashMap::new();
    let mut codex_cov = json!({"present": false});
    if inp.codex_db.is_file() {
        let (conn, mode) = codex::open_ro(&inp.codex_db)?;
        inputs.insert(
            "codex_db",
            json!({"path": display_path(&inp.codex_db), "open": mode}),
        );
        let threads = codex::load_threads(&conn)?;
        let mut basis: BTreeMap<String, &'static str> = BTreeMap::new();
        for t in &threads {
            if within(&t.cwd, root) {
                basis.insert(t.id.clone(), "cwd");
            } else if codex_linked.contains(&t.id) {
                basis.insert(t.id.clone(), "t3-link");
            }
        }
        // Children of selected threads, to a fixpoint.
        loop {
            let mut added = false;
            for t in &threads {
                if basis.contains_key(&t.id) {
                    continue;
                }
                if let Some((p, _)) = t.spawn()
                    && basis.contains_key(&p)
                {
                    basis.insert(t.id.clone(), "parent");
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        let name = Path::new(root)
            .file_name()
            .map(|n| n.to_string_lossy().to_string());
        let elsewhere = threads
            .iter()
            .filter(|t| !basis.contains_key(&t.id))
            .filter(|t| {
                name.as_ref().is_some_and(|n| {
                    Path::new(&t.cwd)
                        .components()
                        .any(|c| c.as_os_str().to_string_lossy() == *n)
                })
            })
            .count();
        let selected: Vec<&codex::Thread> = threads
            .iter()
            .filter(|t| basis.contains_key(&t.id))
            .collect();
        let jobs = a
            .jobs
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get().min(8)))
            .max(1);
        let cx = codex::Ctx {
            pricing: &pricing,
            tz: &inp.tz,
            include_titles: a.include_titles,
            large_output_chars: th.large_output_chars,
            context_ratio: th.context_ratio,
            archive: &inp.archive,
        };
        // Earlier segments of resumed threads are not in the database.
        let seg_index = if selected.is_empty() {
            codex::Index::default()
        } else {
            codex::Index::build(&[&inp.codex_sessions, &inp.codex_archive])
        };
        let next = AtomicUsize::new(0);
        let results: Mutex<Vec<(usize, codex::Parsed)>> = Mutex::new(Vec::new());
        std::thread::scope(|sc| {
            for _ in 0..jobs {
                sc.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(t) = selected.get(i) else { break };
                        let r = codex::resolve(&t.rollout_path, Some(&inp.codex_archive));
                        let segs = seg_index.segments(&t.id, r);
                        let p = codex::parse(t, &segs, &cx);
                        results.lock().expect("no poisoned lock").push((i, p));
                    }
                });
            }
        });
        let mut results = results.into_inner().expect("no poisoned lock");
        results.sort_by_key(|(i, _)| *i);
        let mut status = BTreeMap::<String, u64>::new();
        let mut by_basis = BTreeMap::<String, u64>::new();
        let (mut main, mut sub) = (0u64, 0u64);
        let mut no_counters = 0u64;
        let mut fallback_tokens = 0u64;
        let mut inherited_lines = 0u64;
        let mut cmp = json!({});
        let (mut equal, mut differ, mut compared) = (0u64, 0u64, 0u64);
        let (mut sum_db, mut sum_last, mut sum_own, mut sum_inh) = (0u64, 0u64, 0u64, 0u64);
        let (mut sum_untracked, mut sum_rewound) = (0u64, 0u64);
        let (mut rewinds, mut rewinds_unmatched, mut rewound_total) = (0u64, 0u64, 0u64);
        let mut examples = Vec::new();
        let (mut multi_inc, mut multi_tier, mut unparseable) = (0u64, 0u64, 0u64);
        let (mut untracked_threads, mut untracked_total) = (0u64, 0u64);
        let (mut segmented_threads, mut segment_files) = (0u64, 0u64);
        let mut damaged_counted = 0u64;
        // Fork baselines are checked against the base thread's counters.
        let mut counters: HashMap<String, Vec<u64>> = HashMap::new();
        let mut forks: Vec<(String, String, u64, u64)> = Vec::new();
        for (i, mut p) in results {
            let t = selected[i];
            multi_inc += p.check.multi_request_increments;
            multi_tier += p.check.multi_request_tier_differs;
            unparseable += p.check.unparseable_counters;
            rewinds += p.check.rewinds;
            rewinds_unmatched += p.check.rewinds_unmatched;
            rewound_total += p.check.rewound;
            if p.check.untracked > 0 {
                untracked_threads += 1;
                untracked_total += p.check.untracked;
            }
            if let (Some(f), Some((total, base))) = (&p.forked_from, p.first_counter) {
                forks.push((t.id.clone(), f.clone(), total, base));
            }
            counters.insert(t.id.clone(), std::mem::take(&mut p.counter_totals));
            p.session.match_basis = basis[&t.id].to_string();
            let key = p.session.key();
            for tid in p.turn_ids {
                turn_owner
                    .entry(tid)
                    .or_insert_with(|| p.session.id.clone());
            }
            let tr = p
                .session
                .transcript
                .as_ref()
                .expect("codex sets transcript");
            *status.entry(tr.status.clone()).or_default() += 1;
            inherited_lines += tr.inherited_lines;
            if tr.segments.len() > 1 {
                segmented_threads += 1;
                segment_files += tr.segments.len() as u64;
            }
            if matches!(tr.status.as_str(), "damaged" | "incomplete") {
                damaged_counted += p.check.own_total;
            }
            *by_basis.entry(p.session.match_basis.clone()).or_default() += 1;
            if p.session.role == "main" {
                main += 1;
            } else {
                sub += 1;
            }
            if p.session.total.is_none() && p.check.token_events == 0 {
                no_counters += 1;
                fallback_tokens += p.session.db_tokens_used.unwrap_or(0);
            }
            if let (Some(db), Some(last)) = (p.session.db_tokens_used, p.check.last_total) {
                compared += 1;
                sum_db += db;
                sum_last += last;
                sum_own += p.check.own_total;
                sum_inh += p.check.inherited;
                sum_untracked += p.check.untracked;
                sum_rewound += p.check.rewound;
                if db == last {
                    equal += 1;
                } else {
                    differ += 1;
                    if examples.len() < 20 {
                        examples.push(
                            json!({"thread": t.id, "tokens_used": db, "last_counter_total": last}),
                        );
                    }
                }
            }
            traces.insert(key, p.trace);
            sessions.push(p.session);
        }
        if compared > 0 {
            cmp = json!({
                "description": "threads.tokens_used versus the rollout's last cumulative counter, and the thread's own (incremental) total",
                "threads_compared": compared,
                "tokens_used_equals_last_counter": equal,
                "tokens_used_differs": differ,
                "differing_examples": examples,
                "sum_tokens_used": sum_db,
                "sum_last_counter_total": sum_last,
                "sum_inherited_at_start": sum_inh,
                "sum_untracked_at_start": sum_untracked,
                "sum_own_total": sum_own,
                "sum_rewound": sum_rewound,
                "own_plus_inherited_plus_untracked_minus_rewound_equals_last": sum_own + sum_inh + sum_untracked == sum_last + sum_rewound,
                "tokens_used_overcount_factor": ratio(sum_db, sum_own),
            });
        }
        checks.insert("codex_tokens_used".into(), cmp);
        let mut fb = BTreeMap::<&str, u64>::new();
        for (child, parent, total, base) in &forks {
            let outcome = fork_outcome(counters.get(parent), *total, *base);
            *fb.entry(outcome).or_default() += 1;
            if matches!(outcome, "replayed" | "mismatched") {
                let replayed = outcome == "replayed";
                fork_findings.push(detect::Ctx { th, at: &at }.finding(
                    "fork-baseline",
                    if replayed { "error" } else { "warn" },
                    &format!("codex:{child}"),
                    if replayed {
                        format!("the fork's first token counter repeats a counter of its base thread codex:{parent}, so its first request is the base thread's and was counted twice")
                    } else {
                        format!("the fork's starting counter ({base} tokens) matches no counter of its base thread codex:{parent}; the inherited/own split is unverified")
                    },
                    Vec::new(),
                    json!({"base_thread": format!("codex:{parent}"), "first_counter_total": total, "starting_counter": base}),
                ));
            }
        }
        codex_cov = json!({
            "present": true,
            "threads_in_db": threads.len(),
            "threads_selected": selected.len(),
            "main_threads": main,
            "subagent_threads": sub,
            "by_match_basis": by_basis,
            "rollouts": status,
            "threads_without_token_counters": no_counters,
            "db_tokens_used_of_those": fallback_tokens,
            "inherited_history_lines_skipped": inherited_lines,
            "segment_index": {"files": seg_index.files, "unreadable_dirs": seg_index.unreadable_dirs, "unreadable_entries": seg_index.unreadable_entries},
            "threads_with_several_segments": segmented_threads,
            "segment_files_of_those": segment_files,
            "threads_with_untracked_tokens": untracked_threads,
            "untracked_tokens": untracked_total,
            "tokens_counted_before_damage_excluded": damaged_counted,
            "unparseable_token_counters": unparseable,
            "multi_request_increments": multi_inc,
            "multi_request_increments_tier_differs": multi_tier,
            "fork_baselines": fb,
            "segment_rewinds": {"count": rewinds, "starting_counter_unmatched": rewinds_unmatched, "rewound_tokens": rewound_total},
            "unselected_threads_with_project_dir_name_in_cwd": elsewhere,
        });
    } else {
        inputs.insert(
            "codex_db",
            json!({"path": display_path(&inp.codex_db), "open": "absent"}),
        );
    }
    inputs.insert(
        "codex_archive",
        json!({"path": display_path(&inp.codex_archive), "present": inp.codex_archive.is_dir()}),
    );
    inputs.insert(
        "codex_sessions",
        json!({"path": display_path(&inp.codex_sessions), "present": inp.codex_sessions.is_dir()}),
    );
    coverage.insert("codex".into(), codex_cov);

    // ---- Antigravity & headless ACP transcripts.
    let (ag_index, ag_present) = if let Some(ag_dir) = &inp.antigravity_dir {
        let present = ag_dir.is_dir();
        inputs.insert(
            "antigravity_dir",
            json!({"path": display_path(ag_dir), "present": present, "override": true}),
        );
        let idx = if present {
            antigravity::Index::build(ag_dir)
        } else {
            antigravity::Index::default()
        };
        (idx, present)
    } else {
        let globs = inp.cockpit.active_transcript_globs(&inp.cockpit_env);
        let excludes = inp.cockpit.exclude_paths(&inp.cockpit_env);
        let idx = antigravity::Index::from_globs(&globs, &excludes);
        let present = !idx.is_empty();
        inputs.insert(
            "antigravity_dir",
            json!({
                "mode": inp.cockpit.source,
                "globs": globs
                    .iter()
                    .map(|g| display_path(Path::new(&g.expanded_pattern)))
                    .collect::<Vec<_>>(),
                "present": present,
            }),
        );
        (idx, present)
    };

    let worktree_roots = inp.cockpit.active_worktree_roots(&inp.cockpit_env);
    let project_matcher = cockpit::ProjectMatcher::new(root, &worktree_roots);
    let mut ag_stats = antigravity::Stats::default();

    // Seed from headless ACP transcripts (e.g. $BOARD_HOME/state/transcripts/run-*.jsonl).
    for af in &ag_index.acp_files {
        let acp_meta = match antigravity::peek_acp_meta_file(&af.path) {
            Ok(m) => m,
            Err(_) => {
                ag_stats.unreadable_files += 1;
                continue;
            }
        };
        if !acp_meta.is_acp {
            continue;
        }
        let Some(cwd) = acp_meta.cwd.as_deref() else {
            continue;
        };
        if !project_matcher.matches(cwd) {
            continue;
        }
        let id = acp_meta
            .session_id
            .or(acp_meta.run_id)
            .or_else(|| {
                af.path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        ag_seeds
            .entry(id.clone())
            .and_modify(|e| {
                if e.raw_cwd.is_none() {
                    e.raw_cwd = Some(cwd.to_string());
                }
                if e.title.is_none() {
                    e.title = acp_meta.title.clone();
                }
                if e.client.is_none() {
                    e.client = Some(af.client.clone());
                }
                if !e.acp_paths.contains(&af.path) {
                    e.acp_paths.push(af.path.clone());
                }
            })
            .or_insert_with(|| AgSeed {
                id,
                role: "main".into(),
                parent_id: None,
                spawn: None,
                match_basis: "cwd".into(),
                raw_cwd: Some(cwd.to_string()),
                title: acp_meta.title,
                client: Some(af.client.clone()),
                fallback_thread: None,
                acp_paths: vec![af.path.clone()],
                depth: 0,
            });
    }

    // Seed standalone / cockpit brain transcripts matching `--project` via
    // sibling `conversation_summaries.db` or explicit cwd metadata in the
    // transcript itself. Existing T3 / ACP seeds keep their match_basis.
    for (conv_id, entry) in &ag_index.transcripts {
        if let Some(existing) = ag_seeds.get_mut(conv_id) {
            if existing.client.is_none() {
                existing.client = entry.client.clone();
            }
            if let Some(sum) = &entry.summary {
                if existing.title.is_none() {
                    existing.title = sum.title.clone();
                }
                if existing.raw_cwd.is_none() {
                    existing.raw_cwd = sum
                        .workspace_paths
                        .iter()
                        .find(|p| project_matcher.matches(p))
                        .or_else(|| sum.workspace_paths.first())
                        .cloned();
                }
            }
            continue;
        }
        let matched_cwd = if let Some(sum) = &entry.summary
            && !sum.workspace_paths.is_empty()
        {
            sum.workspace_paths
                .iter()
                .find(|p| project_matcher.matches(p))
                .cloned()
        } else {
            // No conversation_summaries.db entry (or empty workspace_uris):
            // stream-probe explicit cwd signals in transcript.jsonl.
            antigravity::extract_transcript_cwd_file(&entry.path)
                .filter(|cwd| project_matcher.matches(cwd))
        };
        let Some(matched_cwd) = matched_cwd else {
            continue;
        };
        let (role, parent_id, spawn, depth) =
            match entry.summary.as_ref().and_then(|s| s.parent_id.as_ref()) {
                Some(pid) => {
                    let d = entry
                        .summary
                        .as_ref()
                        .and_then(|s| s.nesting_depth)
                        .unwrap_or(1);
                    (
                        "subagent".to_string(),
                        Some(pid.clone()),
                        Some(Spawn {
                            mechanism: "antigravity-subagent".into(),
                            agent_type: None,
                            depth: Some(d),
                        }),
                        d,
                    )
                }
                None => ("main".to_string(), None, None, 0),
            };
        ag_seeds.insert(
            conv_id.clone(),
            AgSeed {
                id: conv_id.clone(),
                role,
                parent_id,
                spawn,
                match_basis: "cwd".into(),
                raw_cwd: Some(matched_cwd),
                title: entry.summary.as_ref().and_then(|s| s.title.clone()),
                client: entry.client.clone(),
                fallback_thread: None,
                acp_paths: Vec::new(),
                depth,
            },
        );
    }

    let mut ag_cov = json!({"present": false});
    if ag_present || !ag_seeds.is_empty() {
        let ag_cx = antigravity::Ctx {
            pricing: &pricing,
            tz: &inp.tz,
            include_titles: a.include_titles,
            large_output_chars: th.large_output_chars,
            context_ratio: th.context_ratio,
            archive: &inp.archive,
            billing: &inp.antigravity_billing,
        };
        // Process main seeds first (BFS through `invoke_subagent` / `run_workflow`
        // children), holding seeded subagents in `pending_subs` so any child
        // discovered from its parent transcript is always parsed after its parent
        // and gets accurate `agent_type` and nested `depth`. Remaining seeded
        // subagents (whose parent rotated) are then drained in parent-before-child
        // order. If a child was eagerly seeded as `main` (e.g. via cwd header)
        // before its parent was processed, its queued or already-emitted session
        // is retroactively linked to the parent.
        let mut queue: VecDeque<AgSeed> = VecDeque::new();
        let mut pending_subs: BTreeMap<String, AgSeed> = BTreeMap::new();
        let mut emitted: HashSet<String> = HashSet::new();
        let mut emitted_idx: HashMap<String, usize> = HashMap::new();
        for (id, seed) in ag_seeds {
            if seed.role == "main" {
                queue.push_back(seed);
            } else {
                pending_subs.insert(id, seed);
            }
        }
        let mut by_basis = BTreeMap::<String, u64>::new();
        let mut status = BTreeMap::<String, u64>::new();

        loop {
            if queue.is_empty() {
                // Pick the next remaining seeded subagent whose parent is not
                // also still waiting in `pending_subs` (or the first in order on a cycle).
                let next_id = pending_subs
                    .iter()
                    .find(|(_, s)| {
                        s.parent_id
                            .as_deref()
                            .is_none_or(|p| !pending_subs.contains_key(p))
                    })
                    .or_else(|| pending_subs.iter().next())
                    .map(|(k, _)| k.clone());
                let Some(id) = next_id else { break };
                if let Some(seed) = pending_subs.remove(&id) {
                    queue.push_back(seed);
                }
            }
            let Some(seed) = queue.pop_front() else {
                break;
            };
            if !emitted.insert(seed.id.clone()) {
                continue;
            }
            let mut meta = antigravity::Meta {
                raw_cwd: seed.raw_cwd.clone(),
                role: seed.role.clone(),
                parent_id: seed.parent_id.clone(),
                spawn: seed.spawn.clone(),
                match_basis: seed.match_basis.clone(),
                title: seed.title.clone(),
                client: seed.client.clone(),
            };

            let mut parsed: Option<antigravity::Parsed> = None;
            if let Some(entry) = ag_index.transcripts.get(&seed.id) {
                if meta.client.is_none() {
                    meta.client = entry.client.clone();
                }
                if meta.title.is_none() {
                    meta.title = entry.summary.as_ref().and_then(|s| s.title.clone());
                }
                match std::fs::read(&entry.path) {
                    Ok(bytes) => {
                        let (text, bad_utf8) = claude::utf8_lines(bytes);
                        ag_stats.invalid_utf8_lines += bad_utf8;
                        parsed = Some(antigravity::parse_transcript(
                            &seed.id,
                            &entry.path,
                            &text,
                            meta.clone(),
                            &ag_cx,
                            &mut ag_stats,
                        ));
                    }
                    Err(_) => {
                        ag_stats.unreadable_files += 1;
                    }
                }
            }
            if parsed.is_none() && !seed.acp_paths.is_empty() {
                let mut acp_paths = seed.acp_paths.clone();
                acp_paths.sort();
                let mut loaded: Vec<(PathBuf, String)> = Vec::new();
                for p in acp_paths {
                    match std::fs::read(&p) {
                        Ok(bytes) => {
                            let (text, bad_utf8) = claude::utf8_lines(bytes);
                            ag_stats.invalid_utf8_lines += bad_utf8;
                            loaded.push((p, text));
                        }
                        Err(_) => {
                            ag_stats.unreadable_files += 1;
                        }
                    }
                }
                if !loaded.is_empty() {
                    let segs: Vec<(&Path, &str)> = loaded
                        .iter()
                        .map(|(p, t)| (p.as_path(), t.as_str()))
                        .collect();
                    parsed = Some(antigravity::parse_acp_transcripts(
                        &seed.id,
                        &segs,
                        meta.clone(),
                        &ag_cx,
                        &mut ag_stats,
                    ));
                }
            }
            if parsed.is_none()
                && let Some((t3_tid, exclusive)) = &seed.fallback_thread
                && let Some(conn) = &t3_conn
                && let Some(t3_db_path) = &inp.t3_db
            {
                let items = t3::load_turn_items(conn, t3_tid, &seed.id, *exclusive)?;
                if !items.is_empty() {
                    parsed = Some(antigravity::parse_turn_items(
                        &seed.id, t3_tid, t3_db_path, &items, meta, &ag_cx,
                    ));
                }
            }
            let Some(p) = parsed else { continue };
            let session_idx = sessions.len();
            emitted_idx.insert(seed.id.clone(), session_idx);
            *by_basis.entry(p.session.match_basis.clone()).or_default() += 1;
            if let Some(tr) = &p.session.transcript {
                *status.entry(tr.status.clone()).or_default() += 1;
            }
            traces.insert(p.session.key(), p.trace);
            sessions.push(p.session);

            // Re-read this parent's current depth (in case it was itself promoted
            // to a subagent retroactively before its children are linked).
            let parent_depth = sessions[session_idx]
                .spawn
                .as_ref()
                .and_then(|sp| sp.depth)
                .unwrap_or(seed.depth);

            for child in p.children {
                let child_depth = parent_depth + 1;
                let child_client = ag_index
                    .transcripts
                    .get(&child.conversation_id)
                    .and_then(|e| e.client.clone())
                    .or_else(|| seed.client.clone());

                if let Some(&existing_idx) = emitted_idx.get(&child.conversation_id) {
                    // Child was already emitted earlier as an eager cwd-seeded `main`:
                    // retroactively link it to this parent.
                    let cs = &mut sessions[existing_idx];
                    if cs.role == "main" || cs.parent_id.is_none() {
                        cs.role = "subagent".into();
                        cs.parent_id = Some(seed.id.clone());
                        cs.spawn = Some(Spawn {
                            mechanism: child.mechanism,
                            agent_type: child
                                .agent_type
                                .or_else(|| cs.spawn.as_ref().and_then(|sp| sp.agent_type.clone())),
                            depth: Some(child_depth),
                        });
                        if cs.cwd.is_none() {
                            cs.cwd = child
                                .raw_cwd
                                .as_deref()
                                .or(seed.raw_cwd.as_deref())
                                .map(tilde);
                        }
                    }
                    continue;
                }
                if emitted.contains(&child.conversation_id) {
                    continue;
                }
                if let Some(queued) = queue.iter_mut().find(|q| q.id == child.conversation_id) {
                    queued.role = "subagent".into();
                    queued.parent_id = Some(seed.id.clone());
                    queued.depth = child_depth;
                    queued.spawn = Some(Spawn {
                        mechanism: child.mechanism,
                        agent_type: child
                            .agent_type
                            .or_else(|| queued.spawn.as_ref().and_then(|s| s.agent_type.clone())),
                        depth: Some(child_depth),
                    });
                    if queued.raw_cwd.is_none() {
                        queued.raw_cwd = child.raw_cwd.or_else(|| seed.raw_cwd.clone());
                    }
                    if queued.client.is_none() {
                        queued.client = child_client;
                    }
                } else if let Some(mut existing) = pending_subs.remove(&child.conversation_id) {
                    existing.parent_id = Some(seed.id.clone());
                    existing.depth = child_depth;
                    existing.spawn = Some(Spawn {
                        mechanism: child.mechanism,
                        agent_type: child
                            .agent_type
                            .or_else(|| existing.spawn.as_ref().and_then(|s| s.agent_type.clone())),
                        depth: Some(child_depth),
                    });
                    if existing.raw_cwd.is_none() {
                        existing.raw_cwd = child.raw_cwd.or_else(|| seed.raw_cwd.clone());
                    }
                    if existing.client.is_none() {
                        existing.client = child_client;
                    }
                    queue.push_back(existing);
                } else {
                    queue.push_back(AgSeed {
                        id: child.conversation_id,
                        role: "subagent".into(),
                        parent_id: Some(seed.id.clone()),
                        spawn: Some(Spawn {
                            mechanism: child.mechanism,
                            agent_type: child.agent_type,
                            depth: Some(child_depth),
                        }),
                        match_basis: "parent".into(),
                        raw_cwd: child.raw_cwd.or_else(|| seed.raw_cwd.clone()),
                        title: None,
                        client: child_client,
                        fallback_thread: None,
                        acp_paths: Vec::new(),
                        depth: child_depth,
                    });
                }
            }
        }
        let (mut main, mut sub) = (0u64, 0u64);
        for s in sessions.iter().filter(|s| s.source == "antigravity") {
            if s.role == "main" {
                main += 1;
            } else {
                sub += 1;
            }
        }
        ag_cov = json!({
            "present": true,
            "transcript_files_indexed": ag_index.transcripts.len(),
            "acp_files_indexed": ag_index.acp_files.len(),
            "unreadable_dirs": ag_index.unreadable_dirs,
            "main_sessions": main,
            "subagent_sessions": sub,
            "by_match_basis": by_basis,
            "transcripts": status,
            "lines": ag_stats.lines,
            "bad_lines": ag_stats.bad_lines,
            "invalid_utf8_lines": ag_stats.invalid_utf8_lines,
            "unreadable_files": ag_stats.unreadable_files,
        });
    }
    drop(t3_conn);
    coverage.insert("antigravity".into(), ag_cov);

    // ---- Link T3 threads to native sessions.
    let mut t3_cov = match &t3_absent {
        Some(reason) => json!({"present": false, "reason": reason}),
        None => json!({"present": false}),
    };
    if let Some(data) = t3data {
        let index: HashMap<String, usize> = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| (s.key(), i))
            .collect();
        let agent_index: HashMap<String, usize> = sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.source == "claude" && s.role == "subagent")
            .filter_map(|(i, s)| {
                s.id.rsplit_once("/agent-")
                    .map(|(_, aid)| (aid.to_string(), i))
            })
            .collect();
        let mut claimed: HashMap<usize, String> = HashMap::new();
        let mut linked_threads = 0u64;
        let mut by_basis = BTreeMap::<String, u64>::new();
        let mut by_provider = BTreeMap::<String, (u64, u64)>::new();
        let mut multi_claim = 0u64;
        let mut runs_parsed: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
        let mut t3_sessions = Vec::new();
        for mut t in data.threads {
            let mut thread_hits = BTreeSet::new();
            let mut turn_hits = BTreeSet::new();
            let mut agent_hits = BTreeSet::new();
            let mut unresolved = BTreeSet::new();
            for l in &t.links {
                match l {
                    Link::Thread { source, id } => match index.get(&format!("{source}:{id}")) {
                        Some(i) => {
                            thread_hits.insert(*i);
                        }
                        None => {
                            unresolved.insert(format!("{source}:{id}"));
                        }
                    },
                    Link::Turn { source, id } => {
                        let owner = if source == "claude" {
                            uuid_owner.get(id).cloned()
                        } else {
                            turn_owner.get(id).map(|t| format!("codex:{t}"))
                        };
                        if let Some(i) = owner.and_then(|k| index.get(&k)) {
                            turn_hits.insert(*i);
                        }
                    }
                    Link::ClaudeAgent { id } => match agent_index.get(id) {
                        Some(i) => {
                            agent_hits.insert(*i);
                        }
                        None => {
                            unresolved.insert(format!("claude:agent-{id}"));
                        }
                    },
                    Link::AntigravityAgent { id, .. } => {
                        match index.get(&format!("antigravity:{id}")) {
                            Some(i) => {
                                agent_hits.insert(*i);
                            }
                            None => {
                                unresolved.insert(format!("antigravity:{id}"));
                            }
                        }
                    }
                }
            }
            let (hits, mut basis) = if !thread_hits.is_empty() {
                (thread_hits, "thread-ref")
            } else if !agent_hits.is_empty() {
                (agent_hits, "agent-ref")
            } else if !turn_hits.is_empty() {
                (turn_hits, "turn-ref")
            } else {
                (BTreeSet::new(), "none")
            };
            if !hits.is_empty()
                && hits.iter().all(|&i| {
                    sessions[i].source == "antigravity"
                        && sessions[i]
                            .transcript
                            .as_ref()
                            .is_some_and(|tr| tr.status == "turn-items")
                })
            {
                basis = "turn-items";
            }
            let info = t.session.t3.as_mut().expect("t3 sets info");
            for (provider, st) in &info.runs_by_provider {
                for (status, n) in st {
                    *runs_parsed
                        .entry(provider.clone())
                        .or_default()
                        .entry(status.clone())
                        .or_default() += n;
                }
            }
            info.link_basis = basis.into();
            info.unresolved_links = unresolved.into_iter().collect();
            let e = by_provider.entry(info.provider.clone()).or_default();
            e.0 += 1;
            if !hits.is_empty() {
                linked_threads += 1;
                e.1 += 1;
            }
            *by_basis.entry(basis.into()).or_default() += 1;
            for i in hits {
                info.linked.push(sessions[i].key());
                match claimed.get(&i) {
                    Some(other) => {
                        multi_claim += 1;
                        let note = format!("also linked from t3:{}", t.session.id);
                        if !sessions[i].notes.contains(&note) {
                            sessions[i].notes.push(note);
                        }
                        let _ = other;
                    }
                    None => {
                        claimed.insert(i, t.session.id.clone());
                        sessions[i].t3_thread_id = Some(t.session.id.clone());
                        sessions[i].t3_link = Some(basis.into());
                    }
                }
            }
            info.linked.sort();
            t3_sessions.push((t.session, t.intervals));
        }
        let total = t3_sessions.len() as u64;
        let natives_linked = claimed.len();
        let mut native_total = BTreeMap::<String, (u64, u64)>::new();
        for (i, s) in sessions.iter().enumerate() {
            let e = native_total.entry(s.source.clone()).or_default();
            e.0 += 1;
            if claimed.contains_key(&i) {
                e.1 += 1;
            }
        }
        t3_cov = json!({
            "present": true,
            "project_id": data.project_id,
            "workspace_root": data.workspace_root.as_deref().map(tilde),
            "threads": total,
            "threads_linked": linked_threads,
            "thread_link_rate": ratio(linked_threads, total),
            "threads_by_link_basis": by_basis,
            "threads_by_provider_linked": by_provider.iter().map(|(k, (n, l))| (k.clone(), json!({"threads": n, "linked": l, "rate": ratio(*l, *n)}))).collect::<BTreeMap<_, _>>(),
            "native_sessions_linked": natives_linked,
            "native_sessions_by_source_linked": native_total.iter().map(|(k, (n, l))| (k.clone(), json!({"sessions": n, "linked": l, "rate": ratio(*l, *n)}))).collect::<BTreeMap<_, _>>(),
            "extra_links_to_already_linked_sessions": multi_claim,
        });
        checks.insert(
            "t3_runs".into(),
            json!({
                "description": "runs by provider and status: direct SQL count versus the sum over parsed T3 threads",
                "sql": data.sql_runs,
                "parsed": runs_parsed,
                "equal": data.sql_runs == runs_parsed,
            }),
        );
        for (s, iv) in t3_sessions {
            traces.insert(
                s.key(),
                Trace {
                    intervals: iv,
                    ..Trace::default()
                },
            );
            sessions.push(s);
        }
    }
    coverage.insert("t3".into(), t3_cov);

    // ---- Billing (Claude only).
    let mut billing_cov = json!({"present": false});
    if inp.billing_log.is_file() {
        let log = billing::Log::load(&inp.billing_log)?;
        let mut matched = BTreeMap::<String, u64>::new();
        let range = match (log.first, log.last) {
            (Some(f), Some(l)) => {
                format!("{} to {}", crate::util::fmt_ts(f), crate::util::fmt_ts(l))
            }
            _ => "empty".into(),
        };
        // Main sessions first: a subagent runs under its session's billing
        // route, decided when that session started.
        let mut main_billing: HashMap<String, crate::session::Billing> = HashMap::new();
        let mut inherited = 0u64;
        let mut order: Vec<usize> = (0..sessions.len())
            .filter(|i| sessions[*i].source == "claude")
            .collect();
        order.sort_by_key(|i| sessions[*i].role != "main");
        for i in order {
            let s = &mut sessions[i];
            if s.role == "subagent"
                && let Some(main) = s.id.split('/').next()
                && let Some(b) = main_billing.get(main)
            {
                s.billing.mode = b.mode.clone();
                s.billing.basis = format!("inherited from its session claude:{main}: {}", b.basis);
                inherited += 1;
                if b.mode != "unknown" {
                    *matched.entry(b.mode.clone()).or_default() += 1;
                }
                continue;
            }
            let Some((cwd, start)) = claude_raw.get(&s.key()) else {
                continue;
            };
            let hit = match (cwd, start) {
                (Some(c), Some(t)) => log.lookup(c, *t),
                _ => None,
            };
            match hit {
                Some(d) => {
                    s.billing.mode = d.mode.clone();
                    s.billing.basis = format!(
                        "billing log decision at {} for the session's directory, {} s before its first record",
                        crate::util::fmt_ts(d.at),
                        (start.unwrap_or(d.at) - d.at) / 1000
                    );
                    *matched.entry(d.mode.clone()).or_default() += 1;
                }
                None => {
                    s.billing.basis = format!(
                        "no billing log decision for the session's directory within {} s before its first record (log covers {range})",
                        billing::WINDOW_MS / 1000
                    );
                }
            }
            if s.role == "subagent" {
                s.billing
                    .basis
                    .push_str("; its session is not in the scan, so its own first record was used");
            } else {
                main_billing.insert(s.id.clone(), s.billing.clone());
            }
        }
        billing_cov = json!({
            "present": true,
            "decisions": log.decisions.len(),
            "bad_lines": log.bad_lines,
            "other_lines": log.other_lines,
            "range": range,
            "decisions_in_project": log.in_project(root),
            "claude_sessions_matched_by_mode": matched,
            "claude_subagents_inheriting_session_billing": inherited,
        });
        inputs.insert(
            "billing_log",
            json!({"path": display_path(&inp.billing_log), "present": true}),
        );
    } else {
        inputs.insert(
            "billing_log",
            json!({"path": display_path(&inp.billing_log), "present": false}),
        );
        for s in sessions.iter_mut().filter(|s| s.source == "claude") {
            s.billing.basis = "billing log absent".into();
        }
    }
    if let Some(mode) = &inp.antigravity_billing.mode
        && mode != "unknown"
    {
        let ag_sessions = sessions
            .iter()
            .filter(|s| s.source == "antigravity")
            .count();
        if let Some(obj) = billing_cov.as_object_mut() {
            obj.insert(
                "antigravity".into(),
                json!({
                    "mode": mode,
                    "plan_type": inp.antigravity_billing.plan_type,
                    "basis": inp.antigravity_billing.basis,
                    "sessions": ag_sessions,
                }),
            );
        }
    }
    coverage.insert("billing".into(), billing_cov);

    // ---- Detectors.
    sessions.sort_by(|a, b| {
        (a.source.as_str(), a.id.as_str()).cmp(&(b.source.as_str(), b.id.as_str()))
    });
    let dcx = detect::Ctx { th, at: &at };
    let mut findings: Vec<Finding> = Vec::new();
    let mut intervals: BTreeMap<&str, Vec<(i64, i64)>> = BTreeMap::new();
    for s in &sessions {
        let tr = traces.remove(&s.key()).unwrap_or_default();
        findings.extend(detect::per_session(s, &tr, &dcx));
        intervals
            .entry(match s.source.as_str() {
                "claude" => "claude",
                "codex" => "codex",
                "antigravity" => "antigravity",
                _ => "t3",
            })
            .or_default()
            .extend(tr.intervals.iter().copied());
    }
    findings.extend(detect::cross_session(&sessions, &dcx));
    findings.extend(fork_findings);

    // ---- Active time without overlap.
    let mut union = BTreeMap::new();
    let mut all = Vec::new();
    let mut native = Vec::new();
    let mut claude_codex = Vec::new();
    for (src, iv) in intervals {
        if src != "t3" {
            native.extend(iv.iter().copied());
        }
        if matches!(src, "claude" | "codex") {
            claude_codex.extend(iv.iter().copied());
        }
        all.extend(iv.iter().copied());
        union.insert(src, union_ms(iv));
    }
    let union_native = union_ms(native);
    let union_claude_codex = union_ms(claude_codex);
    let mut active_unknown = BTreeMap::<&str, u64>::new();
    for s in sessions.iter().filter(|s| s.active_ms.is_none()) {
        *active_unknown.entry(s.source.as_str()).or_default() += 1;
    }
    let union_all = union_ms(all);

    // ---- Write.
    std::fs::create_dir_all(&inp.out).with_context(|| format!("creating {}", inp.out.display()))?;
    let errors = findings.iter().filter(|f| f.severity == "error").count();
    let archive_totals = {
        let known: Vec<_> = sessions.iter().filter_map(|s| s.archive.as_ref()).collect();
        let searches: u64 = known.iter().map(|a| a.searches).sum();
        let greps = (!inp.archive.roots.is_empty())
            .then(|| known.iter().filter_map(|a| a.greps).sum::<u64>());
        let reads = (!inp.archive.roots.is_empty())
            .then(|| known.iter().filter_map(|a| a.reads).sum::<u64>());
        json!({
            "roots": inp.archive.roots.iter().map(|r| tilde(r)).collect::<Vec<_>>(),
            "roots_basis": inp.archive_basis,
            "sessions": known.len(),
            "searches": searches,
            "opens": known.iter().map(|a| a.opens).sum::<u64>(),
            "related": known.iter().map(|a| a.related).sum::<u64>(),
            "no_hit_searches": known.iter().map(|a| a.no_hit_searches).sum::<u64>(),
            "greps": greps,
            "reads": reads,
            "search_share": greps.and_then(|g| ratio(searches, searches + g)),
            "grep_share": greps.and_then(|g| ratio(g, searches + g)),
        })
    };
    // Requests without a cost, over every session with tokens. A T3 thread
    // has none of its own, so nothing is counted twice.
    let mut requests = 0u64;
    let mut unpriced_requests = 0u64;
    let mut unpriced_sessions = 0u64;
    let mut unpriced_by_model = BTreeMap::<&str, u64>::new();
    for s in &sessions {
        let Some(total) = &s.total else { continue };
        requests += total.requests;
        unpriced_requests += total.unpriced_requests;
        unpriced_sessions += u64::from(total.unpriced_requests > 0);
        for (m, acc) in &s.by_model {
            if acc.unpriced_requests > 0 {
                *unpriced_by_model.entry(m.as_str()).or_default() += acc.unpriced_requests;
            }
        }
    }
    let scan = json!({
        "schema": SCAN_SCHEMA,
        "tool": "agentprof",
        "version": env!("CARGO_PKG_VERSION"),
        "generated_at": at,
        "project": tilde(root),
        "config": inp.config.as_deref().map(display_path),
        "timezone": inp.tz_name,
        "include_titles": a.include_titles,
        "pricing": {
            "file": inp.pricing.as_deref().map(display_path).unwrap_or_else(|| "built-in".into()),
            "anthropic_basis": pricing.basis("anthropic"),
            "openai_basis": pricing.basis("openai"),
            "google_basis": pricing.basis("google"),
            "models": pricing.model.iter().map(|m| json!({"model": m.model, "provider": m.provider, "source": m.source, "checked": m.checked, "notes": m.notes})).collect::<Vec<_>>(),
            "server_tools": pricing.server_tool.iter().map(|t| json!({"provider": t.provider, "name": t.name, "usd_per_1000": t.usd_per_1000, "source": t.source, "checked": t.checked})).collect::<Vec<_>>(),
        },
        "thresholds": th,
        "inputs": inputs,
        "archive": archive_totals,
        "coverage": coverage,
        "cross_checks": checks,
        "active_union_ms": {
            "by_source": union,
            "claude_and_codex": union_claude_codex,
            "native_sources": union_native,
            "all_sources": union_all,
            "basis": "union of the sessions' turn intervals (claude, codex, antigravity) or run intervals (t3), so concurrent sessions are not double counted",
            "sessions_with_unknown_active_time": active_unknown,
        },
        "cost": {
            "requests": requests,
            "unpriced_requests": unpriced_requests,
            "unpriced_sessions": unpriced_sessions,
            "unpriced_requests_by_model": unpriced_by_model,
        },
        "sessions": sessions.len(),
        "findings": findings.len(),
        "error_findings": errors,
    });
    let mut scan_bytes = serde_json::to_vec_pretty(&scan)?;
    scan_bytes.push(b'\n');
    write_outputs(
        &inp.out,
        &[
            ("sessions.jsonl", jsonl_bytes(&sessions)?),
            ("findings.jsonl", jsonl_bytes(&findings)?),
            ("scan.json", scan_bytes),
        ],
    )?;

    // ---- stdout.
    let mut out = std::io::stdout().lock();
    match a.format {
        Format::Jsonl => {
            for fd in &findings {
                serde_json::to_writer(&mut out, fd).map_err(std::io::Error::from)?;
                out.write_all(b"\n")?;
            }
        }
        Format::Text => {
            let mut by_src = BTreeMap::<&str, u64>::new();
            for s in &sessions {
                *by_src.entry(s.source.as_str()).or_default() += 1;
            }
            writeln!(out, "agentprof scan of {}", tilde(root))?;
            for (k, v) in by_src {
                writeln!(out, "  {k}: {v} session(s)")?;
            }
            let mut by_rule = BTreeMap::<&str, u64>::new();
            for fd in &findings {
                *by_rule.entry(fd.rule.as_str()).or_default() += 1;
            }
            if unpriced_requests > 0 {
                let models: Vec<String> = unpriced_by_model
                    .iter()
                    .map(|(m, n)| format!("{m} {n}"))
                    .collect();
                writeln!(
                    out,
                    "  unpriced: {unpriced_requests} of {requests} request(s) in {unpriced_sessions} session(s) have no cost ({}); the cost of those sessions is unknown",
                    models.join(", ")
                )?;
            }
            writeln!(out, "  findings: {} ({} error)", findings.len(), errors)?;
            for (k, v) in by_rule {
                writeln!(out, "    {k}: {v}")?;
            }
            writeln!(out, "  wrote {}", display_path(&inp.out))?;
        }
    }
    Ok(Outcome { errors })
}

fn jsonl_bytes<T: Serialize>(rows: &[T]) -> Result<Vec<u8>> {
    let mut w = Vec::new();
    for r in rows {
        serde_json::to_writer(&mut w, r)?;
        w.push(b'\n');
    }
    Ok(w)
}

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_STAGING_ATTEMPTS: usize = 64;

fn cleanup_staged<'a>(paths: impl IntoIterator<Item = &'a Path>) {
    for path in paths {
        // Best effort: the primary write or rename error is the one to report.
        let _ = std::fs::remove_file(path);
    }
}

fn open_staging_file(
    dir: &Path,
    name: &str,
    pid: u32,
    seq_counter: &AtomicU64,
    preferred_seq: u64,
) -> Result<(PathBuf, std::fs::File)> {
    let mut seq = preferred_seq;
    for attempt in 0..MAX_STAGING_ATTEMPTS {
        let path = dir.join(format!(".{name}.{pid}.{seq}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if attempt + 1 == MAX_STAGING_ATTEMPTS {
                    return Err(err).with_context(|| {
                        format!(
                            "creating unique staging file for {} after {} attempts",
                            dir.join(name).display(),
                            MAX_STAGING_ATTEMPTS
                        )
                    });
                }
                seq = seq_counter.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => {
                return Err(err).with_context(|| format!("creating {}", path.display()));
            }
        }
    }
    unreachable!("MAX_STAGING_ATTEMPTS > 0")
}

/// Splits `path` into the sibling directory for staging and the file name
/// stem used in the temporary filename. Bare relative paths (whose `parent()`
/// is empty) stage in `.`.
fn split_atomic_target(path: &Path) -> Result<(&Path, std::borrow::Cow<'_, str>)> {
    let has_trailing_sep = path
        .as_os_str()
        .as_encoded_bytes()
        .last()
        .is_some_and(|&b| std::path::is_separator(b as char));
    if has_trailing_sep {
        bail!("writing {}: path refers to a directory", path.display());
    }
    let Some(file_name) = path.file_name() else {
        bail!("writing {}: path has no file name", path.display());
    };
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    Ok((dir, file_name.to_string_lossy()))
}

/// Atomically writes `bytes` to `path` by staging into a unique sibling temp
/// file (`create_new`), writing and calling `sync_all()` before closing, and
/// renaming into place. Any write, sync, or rename error removes only the
/// staged temp file created by this call without clobbering or deleting
/// pre-existing colliding `.tmp` files.
pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_file_atomic_with(
        path,
        bytes,
        &STAGING_SEQ,
        |_tmp_path, file, bytes| file.write_all(bytes).and_then(|()| file.sync_all()),
        |from, to| std::fs::rename(from, to),
    )
}

fn write_file_atomic_with<W, R>(
    path: &Path,
    bytes: &[u8],
    seq_counter: &AtomicU64,
    mut write_file: W,
    mut rename_file: R,
) -> Result<()>
where
    W: FnMut(&Path, &mut std::fs::File, &[u8]) -> std::io::Result<()>,
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let (dir, name) = split_atomic_target(path)?;
    let pid = std::process::id();
    let call_seq = seq_counter.fetch_add(1, Ordering::Relaxed);
    let (tmp_path, mut file) = open_staging_file(dir, &name, pid, seq_counter, call_seq)?;
    let write_res = write_file(&tmp_path, &mut file, bytes)
        .with_context(|| format!("writing {}", tmp_path.display()));
    drop(file);
    if let Err(e) = write_res {
        cleanup_staged([tmp_path.as_path()]);
        return Err(e);
    }
    if let Err(e) =
        rename_file(&tmp_path, path).with_context(|| format!("replacing {}", path.display()))
    {
        cleanup_staged([tmp_path.as_path()]);
        return Err(e);
    }
    Ok(())
}

/// Writes one scan's files into `dir` so that a stop never leaves a mix of
/// two scans: every file goes to a unique hidden temporary name first
/// (`create_new`), and the files are renamed into place only after all of
/// them are written and synced, in the given order. Any write or rename error
/// removes all remaining uncommitted temporary files.
fn write_outputs(dir: &Path, files: &[(&str, Vec<u8>)]) -> Result<()> {
    write_outputs_with(dir, files, &STAGING_SEQ, |_name, _path, file, bytes| {
        file.write_all(bytes).and_then(|()| file.sync_all())
    })
}

fn write_outputs_with<W>(
    dir: &Path,
    files: &[(&str, Vec<u8>)],
    seq_counter: &AtomicU64,
    mut write_file: W,
) -> Result<()>
where
    W: FnMut(&str, &Path, &mut std::fs::File, &[u8]) -> std::io::Result<()>,
{
    let pid = std::process::id();
    let call_seq = seq_counter.fetch_add(1, Ordering::Relaxed);
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(files.len());
    for (name, bytes) in files {
        let (path, mut file) = match open_staging_file(dir, name, pid, seq_counter, call_seq) {
            Ok(pair) => pair,
            Err(e) => {
                cleanup_staged(staged.iter().map(|(p, _)| p.as_path()));
                return Err(e);
            }
        };
        let write_res = write_file(name, &path, &mut file, bytes)
            .with_context(|| format!("writing {}", path.display()));
        drop(file);
        staged.push((path, dir.join(name)));
        if let Err(e) = write_res {
            cleanup_staged(staged.iter().map(|(p, _)| p.as_path()));
            return Err(e);
        }
    }
    for (i, (tmp_path, to)) in staged.iter().enumerate() {
        if let Err(e) =
            std::fs::rename(tmp_path, to).with_context(|| format!("replacing {}", to.display()))
        {
            cleanup_staged(staged[i..].iter().map(|(p, _)| p.as_path()));
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outputs(n: &str) -> [(&'static str, Vec<u8>); 3] {
        [
            ("sessions.jsonl", format!("sessions {n}\n").into_bytes()),
            ("findings.jsonl", format!("findings {n}\n").into_bytes()),
            ("scan.json", format!("scan {n}\n").into_bytes()),
        ]
    }

    fn read_outputs(dir: &Path) -> Vec<String> {
        ["sessions.jsonl", "findings.jsonl", "scan.json"]
            .iter()
            .map(|f| std::fs::read_to_string(dir.join(f)).unwrap())
            .collect()
    }

    fn leftover_temps(dir: &Path) -> Vec<String> {
        let mut left: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        left.sort();
        left
    }

    #[test]
    fn a_scan_stopped_between_files_leaves_the_earlier_scan_whole() {
        let dir = tempfile::tempdir().unwrap();
        write_outputs(dir.path(), &outputs("1")).unwrap();
        let seq = AtomicU64::new(0);
        // The second file fails while writing after its unique temp file is
        // created. Both the first and second temp files must be cleaned up,
        // leaving the earlier scan whole.
        let err = write_outputs_with(
            dir.path(),
            &outputs("2"),
            &seq,
            |name, _path, file, bytes| {
                if name == "findings.jsonl" {
                    file.write_all(b"partial")?;
                    return Err(std::io::Error::other("simulated write failure"));
                }
                file.write_all(bytes).and_then(|()| file.sync_all())
            },
        );
        assert!(err.is_err());
        assert_eq!(
            read_outputs(dir.path()),
            ["sessions 1\n", "findings 1\n", "scan 1\n"]
        );
        let left = leftover_temps(dir.path());
        assert!(left.is_empty(), "temporary files left: {left:?}");
        write_outputs(dir.path(), &outputs("3")).unwrap();
        assert_eq!(
            read_outputs(dir.path()),
            ["sessions 3\n", "findings 3\n", "scan 3\n"]
        );
    }

    #[test]
    fn write_outputs_retries_staging_collisions_and_bounds_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let seq = AtomicU64::new(0);

        // Pre-populate the first candidate staging path for findings.jsonl.
        // create_new must skip it without clobbering or deleting it.
        let sentinel = dir.path().join(format!(".findings.jsonl.{pid}.0.tmp"));
        std::fs::write(&sentinel, b"external temp file\n").unwrap();

        let mut seen = Vec::new();
        write_outputs_with(
            dir.path(),
            &outputs("1"),
            &seq,
            |_name, path, file, bytes| {
                seen.push(path.to_path_buf());
                file.write_all(bytes).and_then(|()| file.sync_all())
            },
        )
        .unwrap();

        assert_eq!(
            read_outputs(dir.path()),
            ["sessions 1\n", "findings 1\n", "scan 1\n"]
        );
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "external temp file\n"
        );
        assert_ne!(seen[1], sentinel);
        assert_eq!(
            seen[1],
            dir.path().join(format!(".findings.jsonl.{pid}.1.tmp"))
        );
        std::fs::remove_file(&sentinel).unwrap();
        assert!(leftover_temps(dir.path()).is_empty());

        // Exhausting MAX_STAGING_ATTEMPTS removes earlier staged temps and
        // preserves both the previous scan and the pre-existing colliding files.
        let bounded_seq = AtomicU64::new(100);
        let mut blockers = Vec::new();
        for offset in 0..MAX_STAGING_ATTEMPTS as u64 {
            let p = dir
                .path()
                .join(format!(".findings.jsonl.{pid}.{}.tmp", 100 + offset));
            std::fs::write(&p, b"blocker").unwrap();
            blockers.push(p);
        }
        let err = write_outputs_with(
            dir.path(),
            &outputs("2"),
            &bounded_seq,
            |_name, _path, file, bytes| file.write_all(bytes).and_then(|()| file.sync_all()),
        );
        assert!(err.is_err());
        assert_eq!(
            read_outputs(dir.path()),
            ["sessions 1\n", "findings 1\n", "scan 1\n"]
        );
        for p in &blockers {
            assert_eq!(std::fs::read_to_string(p).unwrap(), "blocker");
            std::fs::remove_file(p).unwrap();
        }
        let left = leftover_temps(dir.path());
        assert!(left.is_empty(), "temporary files left: {left:?}");
    }

    #[test]
    fn write_outputs_removes_remaining_temps_on_rename_failure() {
        // Rename failure on the second file must remove both the failed
        // temp file and the third uncommitted temp file.
        let dir = tempfile::tempdir().unwrap();
        write_outputs(dir.path(), &outputs("1")).unwrap();
        std::fs::remove_file(dir.path().join("findings.jsonl")).unwrap();
        std::fs::create_dir(dir.path().join("findings.jsonl")).unwrap();

        let err = write_outputs(dir.path(), &outputs("2"));
        assert!(err.is_err());
        let left = leftover_temps(dir.path());
        assert!(
            left.is_empty(),
            "temporary files left after rename error: {left:?}"
        );

        // Rename failure on the first file removes all three staged temp files
        // and leaves the remaining targets untouched.
        let dir2 = tempfile::tempdir().unwrap();
        write_outputs(dir2.path(), &outputs("1")).unwrap();
        std::fs::remove_file(dir2.path().join("sessions.jsonl")).unwrap();
        std::fs::create_dir(dir2.path().join("sessions.jsonl")).unwrap();

        let err = write_outputs(dir2.path(), &outputs("2"));
        assert!(err.is_err());
        assert_eq!(
            std::fs::read_to_string(dir2.path().join("findings.jsonl")).unwrap(),
            "findings 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir2.path().join("scan.json")).unwrap(),
            "scan 1\n"
        );
        let left2 = leftover_temps(dir2.path());
        assert!(
            left2.is_empty(),
            "temporary files left after first-file rename error: {left2:?}"
        );
    }

    #[test]
    fn write_outputs_uses_unique_staging_across_repeated_and_concurrent_calls() {
        let dir = tempfile::tempdir().unwrap();
        let seq = AtomicU64::new(0);
        let mut repeated_paths = HashSet::new();
        for i in 0..5 {
            write_outputs_with(
                dir.path(),
                &outputs(&i.to_string()),
                &seq,
                |_name, path, file, bytes| {
                    assert!(
                        repeated_paths.insert(path.to_path_buf()),
                        "duplicate staging path: {}",
                        path.display()
                    );
                    file.write_all(bytes).and_then(|()| file.sync_all())
                },
            )
            .unwrap();
        }
        assert_eq!(repeated_paths.len(), 15);
        assert!(leftover_temps(dir.path()).is_empty());

        // Concurrent threads targeting the same output directory must never
        // collide on temp paths, clobber each other's bytes, or leak .tmp files.
        let threads = 8usize;
        let iters = 10usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let observed = std::sync::Arc::new(Mutex::new(HashSet::<PathBuf>::new()));
        let shared_seq = std::sync::Arc::new(AtomicU64::new(0));
        let expected_sessions: HashSet<String> = (0..threads)
            .flat_map(|t| (0..iters).map(move |i| format!("sessions t{t}-i{i}\n")))
            .collect();
        let expected_findings: HashSet<String> = (0..threads)
            .flat_map(|t| (0..iters).map(move |i| format!("findings t{t}-i{i}\n")))
            .collect();
        let expected_scans: HashSet<String> = (0..threads)
            .flat_map(|t| (0..iters).map(move |i| format!("scan t{t}-i{i}\n")))
            .collect();

        std::thread::scope(|s| {
            for t in 0..threads {
                let dir_path = dir.path();
                let barrier = barrier.clone();
                let observed = observed.clone();
                let shared_seq = shared_seq.clone();
                s.spawn(move || {
                    barrier.wait();
                    for i in 0..iters {
                        let tag = format!("t{t}-i{i}");
                        write_outputs_with(
                            dir_path,
                            &outputs(&tag),
                            &shared_seq,
                            |_name, path, file, bytes| {
                                assert!(
                                    observed.lock().unwrap().insert(path.to_path_buf()),
                                    "concurrent staging path collision: {}",
                                    path.display()
                                );
                                file.write_all(bytes).and_then(|()| file.sync_all())
                            },
                        )
                        .unwrap();
                    }
                });
            }
        });

        assert_eq!(observed.lock().unwrap().len(), threads * iters * 3);
        let final_files = read_outputs(dir.path());
        assert!(expected_sessions.contains(&final_files[0]));
        assert!(expected_findings.contains(&final_files[1]));
        assert!(expected_scans.contains(&final_files[2]));
        assert!(leftover_temps(dir.path()).is_empty());

        // Exercise the public write_outputs entrypoint directly across threads too.
        let barrier2 = std::sync::Arc::new(std::sync::Barrier::new(threads));
        std::thread::scope(|s| {
            for t in 0..threads {
                let dir_path = dir.path();
                let barrier2 = barrier2.clone();
                s.spawn(move || {
                    barrier2.wait();
                    for i in 0..iters {
                        let tag = format!("t{t}-i{i}");
                        write_outputs(dir_path, &outputs(&tag)).unwrap();
                    }
                });
            }
        });
        let final_files2 = read_outputs(dir.path());
        assert!(expected_sessions.contains(&final_files2[0]));
        assert!(expected_findings.contains(&final_files2[1]));
        assert!(expected_scans.contains(&final_files2[2]));
        assert!(leftover_temps(dir.path()).is_empty());
    }

    #[test]
    fn split_atomic_target_resolves_bare_relative_and_rejects_non_files() {
        let (dir, name) = split_atomic_target(Path::new("report.md")).unwrap();
        assert_eq!(dir, Path::new("."));
        assert_eq!(name.as_ref(), "report.md");

        let (dir, name) = split_atomic_target(Path::new("./report.md")).unwrap();
        assert_eq!(dir, Path::new("."));
        assert_eq!(name.as_ref(), "report.md");

        let (dir, name) = split_atomic_target(Path::new("sub/report.md")).unwrap();
        assert_eq!(dir, Path::new("sub"));
        assert_eq!(name.as_ref(), "report.md");

        let (dir, name) = split_atomic_target(Path::new("/work/report.md")).unwrap();
        assert_eq!(dir, Path::new("/work"));
        assert_eq!(name.as_ref(), "report.md");

        for bad in ["", "/", ".", "..", "sub/..", "dir/"] {
            assert!(
                split_atomic_target(Path::new(bad)).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn write_file_atomic_creates_and_overwrites_without_temp_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("report.md");

        write_file_atomic(&target, b"# Report v1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "# Report v1\n");
        assert!(leftover_temps(dir.path()).is_empty());

        write_file_atomic(&target, b"# Report v2\nlonger body\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "# Report v2\nlonger body\n"
        );
        assert!(leftover_temps(dir.path()).is_empty());

        // Concurrent atomic writes to the same file never collide on temp paths,
        // never leave partial bytes, and never leak .tmp files.
        let threads = 8usize;
        let iters = 10usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let expected: HashSet<String> = (0..threads)
            .flat_map(|t| (0..iters).map(move |i| format!("# Report t{t}-i{i}\n")))
            .collect();
        std::thread::scope(|s| {
            for t in 0..threads {
                let target = target.as_path();
                let barrier = barrier.clone();
                s.spawn(move || {
                    barrier.wait();
                    for i in 0..iters {
                        let body = format!("# Report t{t}-i{i}\n");
                        write_file_atomic(target, body.as_bytes()).unwrap();
                    }
                });
            }
        });
        let final_body = std::fs::read_to_string(&target).unwrap();
        assert!(
            expected.contains(&final_body),
            "unexpected body: {final_body:?}"
        );
        assert!(leftover_temps(dir.path()).is_empty());
    }

    #[test]
    fn write_file_atomic_retries_collisions_preserves_sentinel_and_bounds_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("report.md");
        let pid = std::process::id();
        let seq = AtomicU64::new(0);

        // Pre-populate the first candidate staging path. create_new must skip
        // it without clobbering or deleting it.
        let sentinel = dir.path().join(format!(".report.md.{pid}.0.tmp"));
        std::fs::write(&sentinel, b"external temp file\n").unwrap();

        let mut seen = Vec::new();
        write_file_atomic_with(
            &target,
            b"# Report 1\n",
            &seq,
            |tmp_path, file, bytes| {
                seen.push(tmp_path.to_path_buf());
                file.write_all(bytes).and_then(|()| file.sync_all())
            },
            |from, to| std::fs::rename(from, to),
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "# Report 1\n");
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "external temp file\n"
        );
        assert_eq!(seen.len(), 1);
        assert_ne!(seen[0], sentinel);
        assert_eq!(seen[0], dir.path().join(format!(".report.md.{pid}.1.tmp")));
        std::fs::remove_file(&sentinel).unwrap();
        assert!(leftover_temps(dir.path()).is_empty());

        // Exhausting MAX_STAGING_ATTEMPTS preserves the existing target file
        // and all pre-existing colliding temp files, with zero extra leftovers.
        let bounded_seq = AtomicU64::new(200);
        let mut blockers = Vec::new();
        for offset in 0..MAX_STAGING_ATTEMPTS as u64 {
            let p = dir
                .path()
                .join(format!(".report.md.{pid}.{}.tmp", 200 + offset));
            std::fs::write(&p, b"blocker").unwrap();
            blockers.push(p);
        }
        let err = write_file_atomic_with(
            &target,
            b"# Report 2\n",
            &bounded_seq,
            |_tmp_path, file, bytes| file.write_all(bytes).and_then(|()| file.sync_all()),
            |from, to| std::fs::rename(from, to),
        );
        assert!(err.is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "# Report 1\n");
        for p in &blockers {
            assert_eq!(std::fs::read_to_string(p).unwrap(), "blocker");
            std::fs::remove_file(p).unwrap();
        }
        assert!(leftover_temps(dir.path()).is_empty());
    }

    #[test]
    fn write_file_atomic_preserves_existing_file_on_write_and_rename_errors() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("report.md");
        write_file_atomic(&target, b"original report\n").unwrap();

        // A write/sync failure after partial writes must clean up its temp file
        // and leave the existing target untouched.
        let seq = AtomicU64::new(0);
        let err = write_file_atomic_with(
            &target,
            b"new report\n",
            &seq,
            |_tmp_path, file, _bytes| {
                file.write_all(b"partial")?;
                Err(std::io::Error::other("simulated write failure"))
            },
            |from, to| std::fs::rename(from, to),
        );
        assert!(err.is_err());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "original report\n"
        );
        assert!(leftover_temps(dir.path()).is_empty());

        // A rename failure after write+sync must remove the staged temp file
        // and preserve the existing target untouched.
        let err = write_file_atomic_with(
            &target,
            b"new report\n",
            &seq,
            |_tmp_path, file, bytes| file.write_all(bytes).and_then(|()| file.sync_all()),
            |_from, _to| Err(std::io::Error::other("simulated rename failure")),
        );
        assert!(err.is_err());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "original report\n"
        );
        assert!(leftover_temps(dir.path()).is_empty());

        // Real OS rename failure (target is a directory) cleans up its temp
        // file without touching the directory.
        let dir_target = dir.path().join("occupied");
        std::fs::create_dir(&dir_target).unwrap();
        let err = write_file_atomic(&dir_target, b"new report\n");
        assert!(err.is_err());
        assert!(dir_target.is_dir());
        assert!(leftover_temps(dir.path()).is_empty());
    }

    #[test]
    fn union_merges_overlaps() {
        assert_eq!(union_ms(vec![(0, 10), (5, 20), (30, 40), (40, 41)]), 31);
        assert_eq!(union_ms(vec![]), 0);
    }

    #[test]
    fn cwd_mentions_stop_at_path_boundaries() {
        let n = claude::cwd_needle("/p/q");
        assert!(mentions_cwd(r#"{"cwd":"/p/q"}"#, &n));
        assert!(mentions_cwd(r#"{"cwd":"/p/q/r"}"#, &n));
        assert!(!mentions_cwd(r#"{"cwd":"/p/qq"}"#, &n));
    }

    #[test]
    fn fork_outcomes() {
        let parent = vec![5000, 8000];
        assert_eq!(fork_outcome(Some(&parent), 9000, 8000), "verified");
        // A replay of the base thread's first counter has a zero base.
        assert_eq!(fork_outcome(Some(&parent), 5000, 0), "replayed");
        assert_eq!(fork_outcome(Some(&parent), 8000, 5000), "replayed");
        // A first snapshot without a request (last = 0) is not a replay.
        assert_eq!(fork_outcome(Some(&parent), 8000, 8000), "verified");
        assert_eq!(fork_outcome(Some(&parent), 300, 0), "zero_base");
        assert_eq!(fork_outcome(None, 300, 0), "zero_base");
        assert_eq!(fork_outcome(None, 9000, 8000), "parent_unavailable");
        assert_eq!(fork_outcome(Some(&parent), 9000, 7000), "mismatched");
    }

    #[test]
    fn antigravity_billing_resolution_and_validation() {
        let def = resolve_antigravity_billing(None, None, None, None).unwrap();
        assert_eq!(def, antigravity::BillingPolicy::default());

        let sub = resolve_antigravity_billing(
            Some(AntigravityBilling::Subscription),
            Some("google-ai-ultra"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(sub.mode.as_deref(), Some("subscription"));
        assert_eq!(sub.plan_type.as_deref(), Some("google-ai-ultra"));
        assert_eq!(
            sub.basis.as_deref(),
            Some("configured via --antigravity-billing and --antigravity-plan")
        );

        // CLI override to `api` cleanly drops a config-file subscription plan.
        let ov = resolve_antigravity_billing(
            Some(AntigravityBilling::Api),
            None,
            Some("subscription"),
            Some("google-ai-ultra"),
        )
        .unwrap();
        assert_eq!(ov.mode.as_deref(), Some("api"));
        assert_eq!(ov.plan_type, None);

        // Plan without subscription mode is rejected.
        assert!(resolve_antigravity_billing(None, Some("google-ai-ultra"), None, None).is_err());
        assert!(
            resolve_antigravity_billing(
                Some(AntigravityBilling::Api),
                Some("google-ai-ultra"),
                None,
                None,
            )
            .is_err()
        );
        // Empty plan or invalid config mode is rejected.
        assert!(
            resolve_antigravity_billing(
                Some(AntigravityBilling::Subscription),
                Some("   "),
                None,
                None,
            )
            .is_err()
        );
        assert!(resolve_antigravity_billing(None, None, Some("bogus"), None).is_err());
    }
}
