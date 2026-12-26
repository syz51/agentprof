//! `agentprof report <dir>`: a Markdown summary of a scan's outputs.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::detect::{Finding, is_blocked_status, is_failed_status};
use crate::session::{Acc, Session, StepStat, ToolBatching, ToolStat, TurnTriggerStat};

/// Checks a record's `schema` against `expected` (`name/major`): the name
/// must match and the major version must be the one this build reads; a
/// later minor version (`name/1.2`) only adds fields and is accepted.
fn check_schema(found: Option<&str>, expected: &str) -> Result<()> {
    let (name, major) = expected.split_once('/').expect("name/major");
    let ok = found
        .and_then(|f| f.split_once('/'))
        .is_some_and(|(n, v)| n == name && v.split('.').next() == Some(major));
    if !ok {
        bail!(
            "schema {} is not supported; this build reads {expected}",
            found.unwrap_or("(none)")
        );
    }
    Ok(())
}

fn read_jsonl<T: DeserializeOwned>(path: &Path, schema: &str) -> Result<Vec<T>> {
    #[derive(serde::Deserialize)]
    struct Head {
        schema: Option<String>,
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| {
            let at = || format!("{}:{}", path.display(), i + 1);
            let head: Head =
                serde_json::from_str(l).with_context(|| format!("{}: invalid record", at()))?;
            check_schema(head.schema.as_deref(), schema).with_context(at)?;
            serde_json::from_str(l).with_context(|| format!("{}: invalid record", at()))
        })
        .collect()
}

/// `1234567` -> `1,234,567`.
pub fn num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn hours(ms: i64) -> String {
    format!("{:.1}", ms as f64 / 3_600_000.0)
}

fn usd_parts(usd_opt: Option<f64>, priced_usd: f64, unpriced_requests: u64) -> String {
    match usd_opt {
        Some(u) => format!("${u:.2}"),
        None if priced_usd > 0.0 => format!(
            "unknown (≥ ${:.2}; {} unpriced)",
            priced_usd,
            num(unpriced_requests)
        ),
        None => format!("unknown ({} unpriced)", num(unpriced_requests)),
    }
}

fn usd(a: &Acc) -> String {
    usd_parts(a.usd(), a.priced_usd, a.unpriced_requests)
}

fn pct(a: u64, b: u64) -> String {
    if b == 0 {
        "–".into()
    } else {
        format!("{:.1}%", a as f64 * 100.0 / b as f64)
    }
}

fn acc_header(out: &mut String, first: &str) {
    let _ = writeln!(
        out,
        "| {first} | Requests | Input (uncached) | Cache write | Cache read | Output | of which reasoning | Total tokens | Cache-read share of prompt | API-equivalent cost |"
    );
    let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
}

fn acc_row(out: &mut String, name: &str, a: &Acc) {
    let t = &a.tokens;
    let _ = writeln!(
        out,
        "| {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
        num(a.requests),
        num(t.input),
        num(t.cache_writes()),
        num(t.cache_read),
        num(t.output),
        num(t.reasoning),
        num(t.total()),
        pct(t.cache_read, t.prompt()),
        usd(a)
    );
}

#[derive(Default)]
struct Group {
    sessions: u64,
    acc: Acc,
    with_tokens: u64,
    wall_ms: i64,
    active_ms: i64,
    turns: u64,
    /// Sessions whose wall time, active time or turns are unknown (null).
    wall_unknown: u64,
    active_unknown: u64,
    turns_unknown: u64,
}

impl Group {
    fn add(&mut self, s: &Session) {
        self.sessions += 1;
        if let Some(t) = &s.total {
            self.acc.merge(t);
            self.with_tokens += 1;
        }
        match s.wall_ms {
            Some(v) => self.wall_ms += v,
            None => self.wall_unknown += 1,
        }
        match s.active_ms {
            Some(v) => self.active_ms += v,
            None => self.active_unknown += 1,
        }
        match s.turns {
            Some(v) => self.turns += v,
            None => self.turns_unknown += 1,
        }
    }
}

/// A sum over known values, noting how many sessions were unknown.
fn known(sum: String, unknown: u64) -> String {
    if unknown == 0 {
        sum
    } else {
        format!("{sum} ({} unknown)", num(unknown))
    }
}

fn session_tokens(s: &Session) -> u64 {
    s.total.as_ref().map_or(0, |a| a.tokens.total())
}

pub fn render(dir: &Path, top: usize) -> Result<String> {
    let sessions: Vec<Session> = read_jsonl(&dir.join("sessions.jsonl"), crate::session::SCHEMA)?;
    let findings: Vec<Finding> =
        read_jsonl(&dir.join("findings.jsonl"), crate::detect::FINDING_SCHEMA)?;
    let scan: Value = {
        let p = dir.join("scan.json");
        let text =
            std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        let v: Value =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", p.display()))?;
        check_schema(v["schema"].as_str(), crate::scan::SCAN_SCHEMA)
            .with_context(|| p.display().to_string())?;
        // The three files must come from one scan. A scan replaces them in
        // a short run of renames, so a stop there could leave a mix.
        for (field, n) in [("sessions", sessions.len()), ("findings", findings.len())] {
            if let Some(want) = v[field].as_u64()
                && want != n as u64
            {
                bail!(
                    "{} lists {want} {field} but {field}.jsonl has {n}: the files are from different scans; run agentprof scan again",
                    p.display()
                );
            }
        }
        v
    };
    let mut o = String::new();
    let g = |path: &[&str]| -> Value {
        let mut v = &scan;
        for k in path {
            v = &v[*k];
        }
        v.clone()
    };
    let s_ = |v: Value| {
        v.as_str()
            .map(str::to_string)
            .unwrap_or_else(|| v.to_string())
    };

    let _ = writeln!(o, "# agentprof report: {}\n", s_(g(&["project"])));
    let _ = writeln!(
        o,
        "Scanned {} with agentprof {}. Days are in {}. {} sessions, {} findings.\n",
        s_(g(&["generated_at"])),
        s_(g(&["version"])),
        s_(g(&["timezone"])),
        sessions.len(),
        findings.len()
    );
    let _ = writeln!(
        o,
        "**Every cost here is an API-equivalent estimate**: the tokens each request used, priced at the provider's list price for the standard service tier from `pricing.toml` (at the long-context rates for prompts over a model's threshold; see Long-context pricing). It is not an invoice, and it ignores subscriptions. A cost reads \"unknown\" when any request in it has no verified price; the figure after \"≥\" covers the priced requests only.\n"
    );
    let _ = writeln!(o, "- Anthropic: {}", s_(g(&["pricing", "anthropic_basis"])));
    let _ = writeln!(o, "- OpenAI: {}", s_(g(&["pricing", "openai_basis"])));
    if let Some(google_basis) = g(&["pricing", "google_basis"]).as_str() {
        let _ = writeln!(o, "- Google: {google_basis}");
    }
    let _ = writeln!(o);

    // ---- Totals by source.
    let mut by_src: BTreeMap<String, Group> = BTreeMap::new();
    let mut by_src_role: BTreeMap<(String, String), Group> = BTreeMap::new();
    for s in &sessions {
        by_src.entry(s.source.clone()).or_default().add(s);
        by_src_role
            .entry((s.source.clone(), s.role.clone()))
            .or_default()
            .add(s);
    }
    let _ = writeln!(o, "## Totals by source\n");
    acc_header(&mut o, "Source");
    let mut native = Acc::default();
    for (src, gr) in &by_src {
        if src == "t3" {
            continue;
        }
        native.merge(&gr.acc);
        acc_row(&mut o, src, &gr.acc);
    }
    let has_ag = by_src.contains_key("antigravity");
    acc_row(
        &mut o,
        if has_ag {
            "**all native**"
        } else {
            "**claude + codex**"
        },
        &native,
    );
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "| Source | Sessions | with token data | Turns or runs | Wall time, sum (h) | Active time, sum (h) | Active time, union (h) |"
    );
    let _ = writeln!(o, "|---|---:|---:|---:|---:|---:|---:|");
    for (src, gr) in &by_src {
        let union = g(&["active_union_ms", "by_source", src]).as_i64();
        let _ = writeln!(
            o,
            "| {src} | {} | {} | {} | {} | {} | {} |",
            num(gr.sessions),
            num(gr.with_tokens),
            known(num(gr.turns), gr.turns_unknown),
            known(hours(gr.wall_ms), gr.wall_unknown),
            known(hours(gr.active_ms), gr.active_unknown),
            union.map(hours).unwrap_or_else(|| "–".into())
        );
    }
    let _ = writeln!(o);
    let native_union = g(&["active_union_ms", "native_sources"])
        .as_i64()
        .or_else(|| g(&["active_union_ms", "claude_and_codex"]).as_i64());
    let native_label = if has_ag {
        "native sources"
    } else {
        "Claude and Codex"
    };
    let _ = writeln!(
        o,
        "Active time, union across {native_label}: {} h; across all sources: {} h. Sums count concurrent sessions (subagents run in parallel with their parent) once each; unions count each moment once. T3 sessions carry no tokens: their tokens are those of the linked native sessions, so T3 never adds to token totals.\n",
        native_union.map(hours).unwrap_or_else(|| "–".into()),
        g(&["active_union_ms", "all_sources"])
            .as_i64()
            .map(hours)
            .unwrap_or_else(|| "–".into()),
    );
    let _ = writeln!(o, "Definitions:");
    let mut bases: BTreeMap<String, (bool, String, String)> = BTreeMap::new();
    for s in &sessions {
        let has_tok = s.total.is_some();
        bases
            .entry(s.source.clone())
            .and_modify(|e| {
                if !e.0 && has_tok {
                    *e = (true, s.active_basis.clone(), s.token_basis.clone());
                }
            })
            .or_insert_with(|| (has_tok, s.active_basis.clone(), s.token_basis.clone()));
    }
    for (src, (_, a, t)) in &bases {
        let _ = writeln!(o, "- {src} active time — {a}");
        let _ = writeln!(o, "- {src} tokens — {t}");
    }
    let _ = writeln!(o);

    // ---- Main vs subagent.
    let _ = writeln!(o, "## Main sessions and subagents\n");
    acc_header(&mut o, "Source / role");
    for ((src, role), gr) in &by_src_role {
        if src == "t3" {
            continue;
        }
        acc_row(
            &mut o,
            &format!("{src} / {role} ({} sessions)", num(gr.sessions)),
            &gr.acc,
        );
    }
    let _ = writeln!(o);

    // ---- By model, effort, day.
    let mut by_model: BTreeMap<(String, String), Acc> = BTreeMap::new();
    for (title, key) in [("By model", 0), ("By reasoning effort", 1), ("By day", 2)] {
        let mut m: BTreeMap<(String, String), Acc> = BTreeMap::new();
        for s in sessions.iter().filter(|s| s.source != "t3") {
            let src = match key {
                0 => &s.by_model,
                1 => &s.by_effort,
                _ => &s.by_day,
            };
            for (k, a) in src {
                m.entry((
                    if key == 2 {
                        String::new()
                    } else {
                        s.source.clone()
                    },
                    k.clone(),
                ))
                .or_default()
                .merge(a);
            }
        }
        let _ = writeln!(o, "## {title}\n");
        acc_header(&mut o, if key == 2 { "Day" } else { "Source / value" });
        for ((src, k), a) in &m {
            let name = if src.is_empty() {
                k.clone()
            } else {
                format!("{src} / {k}")
            };
            acc_row(&mut o, &name, a);
        }
        let _ = writeln!(o);
        if key == 0 {
            by_model = m;
        }
    }

    // ---- Long-context pricing.
    let mut lc_total = Acc::default();
    let _ = writeln!(o, "## Long-context pricing\n");
    let _ = writeln!(
        o,
        "Requests whose prompt exceeded the model's long-context threshold in `pricing.toml` are priced at that tier. The surcharge is the tier's cost minus the same tokens at standard rates; it is included in every cost above.\n"
    );
    let unrecorded = by_model
        .values()
        .any(|a| a.long_context_requests.is_none() || a.long_context_usd.is_none());
    if unrecorded {
        let _ = writeln!(
            o,
            "Not recorded: the agentprof that wrote this scan did not count long-context requests. Rerun `agentprof scan` to see them.\n"
        );
    } else {
        let _ = writeln!(
            o,
            "| Source / model | Priced requests | Over the threshold | Share | Surcharge | Cost of all requests |\n|---|---:|---:|---:|---:|---:|"
        );
        for ((src, model), a) in &by_model {
            let (Some(lc), Some(lc_usd)) = (a.long_context_requests, a.long_context_usd) else {
                continue;
            };
            if lc == 0 {
                continue;
            }
            let priced = a.priced_requests();
            let _ = writeln!(
                o,
                "| {src} / {model} | {} | {} | {} | ${lc_usd:.2} | {} |",
                num(priced),
                num(lc),
                pct(lc, priced),
                usd(a)
            );
            lc_total.merge(a);
        }
        match (lc_total.long_context_requests, lc_total.long_context_usd) {
            (Some(lc), Some(lc_usd)) if lc > 0 => {
                let priced = lc_total.priced_requests();
                let _ = writeln!(
                    o,
                    "| **all models above** | {} | {} | {} | ${lc_usd:.2} | {} |",
                    num(priced),
                    num(lc),
                    pct(lc, priced),
                    usd(&lc_total)
                );
            }
            _ => {
                let _ = writeln!(o, "| none | – | 0 | – | $0.00 | – |");
            }
        }
        let _ = writeln!(o);
    }

    // ---- Billing mode.
    let _ = writeln!(o, "## Billing mode\n");
    let _ = writeln!(
        o,
        "Whether a session ran on a subscription or the API, where the data or configuration says so (Claude: the API-routing log; Codex: a ChatGPT `plan_type` in its rate-limit snapshots; Antigravity: `--antigravity-billing` / `[agentprof] antigravity_billing` when configured).\n"
    );
    let mut bill: BTreeMap<(String, String, String), Group> = BTreeMap::new();
    for s in sessions.iter().filter(|s| s.source != "t3") {
        bill.entry((
            s.source.clone(),
            s.billing.mode.clone(),
            s.billing.plan_type.clone().unwrap_or_default(),
        ))
        .or_default()
        .add(s);
    }
    acc_header(&mut o, "Source / mode (plan)");
    for ((src, mode, plan), gr) in &bill {
        let plan = if plan.is_empty() {
            String::new()
        } else {
            format!(" ({plan})")
        };
        acc_row(
            &mut o,
            &format!("{src} / {mode}{plan}, {} sessions", num(gr.sessions)),
            &gr.acc,
        );
    }
    let _ = writeln!(o);

    // ---- Top sessions.
    let mut by_tok: Vec<&Session> = sessions.iter().filter(|s| s.total.is_some()).collect();
    by_tok.sort_by(|a, b| {
        session_tokens(b)
            .cmp(&session_tokens(a))
            .then(a.id.cmp(&b.id))
    });
    let _ = writeln!(o, "## Top {top} sessions by tokens\n");
    top_table(&mut o, by_tok.iter().take(top).copied());
    let mut by_wall: Vec<&Session> = sessions.iter().filter(|s| s.wall_ms.is_some()).collect();
    by_wall.sort_by(|a, b| b.wall_ms.cmp(&a.wall_ms).then(a.id.cmp(&b.id)));
    let _ = writeln!(o, "## Top {top} sessions by wall time\n");
    top_table(&mut o, by_wall.iter().take(top).copied());

    // ---- Tools.
    let _ = writeln!(o, "## Tool calls\n");
    let _ = writeln!(
        o,
        "Latency is the time from the call record to its result record. Errors follow each source's `error_basis`: Claude's `is_error` flag; Codex tool output that starts with a failure prefix; Antigravity `ERROR`/`INVALID` status, error field, or non-zero command exit code.\n"
    );
    let mut tools: BTreeMap<(String, String), ToolStat> = BTreeMap::new();
    for s in &sessions {
        for (name, t) in &s.tools {
            let e = tools.entry((s.source.clone(), name.clone())).or_default();
            e.calls += t.calls;
            e.results += t.results;
            e.errors += t.errors;
            e.latency_ms_total += t.latency_ms_total;
            e.latency_ms_max = e.latency_ms_max.max(t.latency_ms_max);
            e.result_chars_total += t.result_chars_total;
            e.result_chars_max = e.result_chars_max.max(t.result_chars_max);
        }
    }
    let mut tl: Vec<_> = tools.into_iter().collect();
    tl.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then(a.0.cmp(&b.0)));
    let _ = writeln!(
        o,
        "| Source / tool | Calls | Results | Errors | Error rate | Mean latency (s) | Max latency (s) | Mean result chars | Max result chars |"
    );
    let _ = writeln!(o, "|---|---:|---:|---:|---:|---:|---:|---:|---:|");
    for ((src, name), t) in &tl {
        let mean = |tot: u64| {
            if t.results == 0 {
                "–".to_string()
            } else {
                format!("{:.1}", tot as f64 / t.results as f64)
            }
        };
        let _ = writeln!(
            o,
            "| {src} / {name} | {} | {} | {} | {} | {} | {:.1} | {} | {} |",
            num(t.calls),
            num(t.results),
            num(t.errors),
            pct(t.errors, t.results),
            if t.results == 0 {
                "–".into()
            } else {
                format!(
                    "{:.1}",
                    t.latency_ms_total as f64 / 1000.0 / t.results as f64
                )
            },
            t.latency_ms_max as f64 / 1000.0,
            mean(t.result_chars_total),
            num(t.result_chars_max)
        );
    }
    let _ = writeln!(o);
    let mut ops: BTreeMap<String, (u64, u64, u64, u64)> = BTreeMap::new();
    for s in &sessions {
        for (k, v) in &s.operations {
            let e = ops.entry(format!("{} / {k}", s.source)).or_default();
            e.0 += v.count;
            e.1 += v.failed;
            e.2 += v.duration_ms_total;
            e.3 = e.3.max(v.duration_ms_max);
        }
    }
    if !ops.is_empty() {
        let _ = writeln!(
            o,
            "Codex operations (`item_completed` events inside tool calls):\n"
        );
        let _ = writeln!(
            o,
            "| Operation | Count | Failed | Failure rate | Mean duration (s) | Max duration (s) |"
        );
        let _ = writeln!(o, "|---|---:|---:|---:|---:|---:|");
        for (k, (n, f, d, m)) in &ops {
            let _ = writeln!(
                o,
                "| {k} | {} | {} | {} | {:.1} | {:.1} |",
                num(*n),
                num(*f),
                pct(*f, *n),
                if *n == 0 {
                    0.0
                } else {
                    *d as f64 / 1000.0 / *n as f64
                },
                *m as f64 / 1000.0
            );
        }
        let _ = writeln!(o);
    }

    archive_section(&mut o, &scan["archive"], &sessions, top);

    // ---- By step kind and tool batching.
    let mut steps: BTreeMap<(String, String), StepStat> = BTreeMap::new();
    let mut batching_by_src: BTreeMap<String, ToolBatching> = BTreeMap::new();
    for s in sessions.iter().filter(|s| s.source != "t3") {
        for (kind, st) in &s.by_step {
            steps
                .entry((s.source.clone(), kind.clone()))
                .or_default()
                .merge(st);
        }
        if let Some(b) = &s.tool_batching {
            batching_by_src
                .entry(s.source.clone())
                .or_default()
                .merge(b);
        }
    }
    if !steps.is_empty() {
        let mut sl: Vec<_> = steps.into_iter().collect();
        sl.sort_by(|a, b| b.1.requests.cmp(&a.1.requests).then(a.0.cmp(&b.0)));
        let _ = writeln!(o, "## By step kind\n");
        let _ = writeln!(
            o,
            "| Source / step kind | Requests | Single-tool share | Input (uncached) | Cache write | Cache read | Output | Caused cache writes | API-equivalent cost |"
        );
        let _ = writeln!(o, "|---|---:|---:|---:|---:|---:|---:|---:|---:|");
        for ((src, kind), st) in &sl {
            let t = &st.tokens;
            let _ = writeln!(
                o,
                "| {src} / {kind} | {} | {} | {} | {} | {} | {} | {} | {} |",
                num(st.requests),
                pct(st.single_tool_requests, st.tool_requests),
                num(t.input),
                num(t.cache_writes()),
                num(t.cache_read),
                num(t.output),
                num(st.caused_cache_write_tokens),
                usd_parts(st.usd, st.priced_usd, st.unpriced_requests),
            );
        }
        let _ = writeln!(o);
        if !batching_by_src.is_empty() {
            for (src, b) in &batching_by_src {
                let _ = writeln!(
                    o,
                    "- {src} single-tool-call request ratio: {} ({} / {} tool-calling requests)",
                    pct(b.single_tool_requests, b.tool_requests),
                    num(b.single_tool_requests),
                    num(b.tool_requests),
                );
            }
            let _ = writeln!(o);
        }
    }

    // ---- Turns by trigger.
    let mut triggers: BTreeMap<(String, String), TurnTriggerStat> = BTreeMap::new();
    for s in sessions.iter().filter(|s| s.source != "t3") {
        for (trig, st) in &s.turns_by_trigger {
            triggers
                .entry((s.source.clone(), trig.clone()))
                .or_default()
                .merge(st);
        }
    }
    if !triggers.is_empty() {
        let _ = writeln!(o, "## Turns by trigger\n");
        let _ = writeln!(
            o,
            "| Source / trigger | Turns | Requests | Total tokens | API-equivalent cost |"
        );
        let _ = writeln!(o, "|---|---:|---:|---:|---:|");
        for ((src, trig), st) in &triggers {
            let _ = writeln!(
                o,
                "| {src} / {trig} | {} | {} | {} | {} |",
                num(st.turns),
                num(st.requests),
                num(st.tokens.total()),
                usd_parts(st.usd, st.priced_usd, st.unpriced_requests),
            );
        }
        let _ = writeln!(o);
    }

    // ---- Web requests.
    let _ = writeln!(o, "## Web requests and blocked access\n");
    let _ = writeln!(
        o,
        "Statuses are HTTP codes from the tool result, or a failure class (`dns`, `connect-refused`, `connection-reset`, `timeout`, `tls`, `cloudflare-challenge`, `error-other`). `ok-no-status`: the tool succeeded without reporting a code; `no-status`: the source records no outcome (Codex page opens). Blocked means 403, 418, 429 or a Cloudflare challenge.\n"
    );
    let mut web: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut statuses: BTreeMap<String, u64> = BTreeMap::new();
    for s in &sessions {
        for (host, st) in &s.web {
            for (code, n) in st {
                *web.entry(format!("{} / {host}", s.source))
                    .or_default()
                    .entry(code.clone())
                    .or_default() += n;
                *statuses.entry(code.clone()).or_default() += n;
            }
        }
    }
    let _ = writeln!(o, "| Status | Requests | Blocked |");
    let _ = writeln!(o, "|---|---:|---|");
    for (st, n) in &statuses {
        let _ = writeln!(
            o,
            "| {st} | {} | {} |",
            num(*n),
            if is_blocked_status(st) { "yes" } else { "" }
        );
    }
    let _ = writeln!(o);
    let mut hosts: Vec<(&String, u64, u64, u64, String)> = web
        .iter()
        .map(|(h, st)| {
            let total: u64 = st.values().sum();
            let failed: u64 = st
                .iter()
                .filter(|(k, _)| is_failed_status(k))
                .map(|(_, v)| v)
                .sum();
            let blocked: u64 = st
                .iter()
                .filter(|(k, _)| is_blocked_status(k))
                .map(|(_, v)| v)
                .sum();
            let detail = st
                .iter()
                .filter(|(k, _)| is_failed_status(k))
                .map(|(k, v)| format!("{k}×{v}"))
                .collect::<Vec<_>>()
                .join(", ");
            (h, total, failed, blocked, detail)
        })
        .filter(|h| h.2 > 0)
        .collect();
    hosts.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(b.0)));
    if hosts.is_empty() {
        let _ = writeln!(o, "No failed web requests.\n");
    } else {
        let _ = writeln!(o, "Hosts with failures:\n");
        let _ = writeln!(
            o,
            "| Source / host | Requests | Failed | Blocked | Failures by status |"
        );
        let _ = writeln!(o, "|---|---:|---:|---:|---|");
        for (h, t, f, b, d) in hosts.iter().take(40) {
            let _ = writeln!(o, "| {h} | {} | {} | {} | {d} |", num(*t), num(*f), num(*b));
        }
        if hosts.len() > 40 {
            let _ = writeln!(o, "\n{} more host(s) in sessions.jsonl.", hosts.len() - 40);
        }
        let _ = writeln!(o);
    }

    // ---- API errors and rate limits.
    let _ = writeln!(o, "## API errors, rate limits, compactions, aborts\n");
    let mut api: BTreeMap<String, u64> = BTreeMap::new();
    let mut lim: BTreeMap<String, u64> = BTreeMap::new();
    let (mut sat, mut reached, mut refused, mut maxp) = (0u64, 0u64, 0u64, None::<f64>);
    let (mut comp, mut comp_auto, mut comp_manual, mut aborts) =
        (0u64, 0u64, 0u64, BTreeMap::<String, u64>::new());
    let (mut comp_events, mut comp_cw_tokens) = (0u64, 0u64);
    let (mut cb_sessions, mut cb_spikes, mut cb_spike_tok, mut cb_idle, mut cb_idle_tok) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    for s in &sessions {
        for (k, v) in &s.api_errors {
            *api.entry(format!("{} / {k}", s.source)).or_default() += v;
        }
        for (k, v) in &s.rate_limits.limit_types {
            *lim.entry(format!("{} / {k}", s.source)).or_default() += v;
        }
        sat += s.rate_limits.saturated_observations;
        reached += s.rate_limits.limit_reached_observations;
        refused += s.rate_limits.limit_errors;
        if let Some(p) = s.rate_limits.max_used_percent {
            maxp = Some(maxp.map_or(p, |m: f64| m.max(p)));
        }
        if s.source != "t3" {
            comp += s.compactions.count;
            comp_auto += s.compactions.auto;
            comp_manual += s.compactions.manual;
            for ev in &s.compactions.events {
                comp_events += 1;
                comp_cw_tokens += ev.next_request_cache_write_tokens.unwrap_or(0);
            }
            if let Some(cb) = &s.cache_busts {
                cb_sessions += 1;
                cb_spikes += cb.spikes;
                cb_spike_tok += cb.spike_tokens;
                cb_idle += cb.idle_evictions;
                cb_idle_tok += cb.idle_eviction_tokens;
            }
        }
        *aborts.entry(s.source.clone()).or_default() += s.aborts;
    }
    let refused_label = if has_ag {
        "Claude, Antigravity"
    } else {
        "Claude"
    };
    let _ = writeln!(
        o,
        "- Requests refused at a usage limit ({refused_label}): {}",
        num(refused)
    );
    let _ = writeln!(
        o,
        "- Codex rate-limit snapshots at or above 100%: {}; with a limit-reached type: {}; highest used percent seen: {}",
        num(sat),
        num(reached),
        maxp.map(|p| format!("{p:.0}%"))
            .unwrap_or_else(|| "–".into())
    );
    for (k, v) in &lim {
        let _ = writeln!(o, "  - limit kind {k}: {}", num(*v));
    }
    for (k, v) in &api {
        let _ = writeln!(o, "- API error {k}: {}", num(*v));
    }
    let _ = writeln!(
        o,
        "- Compactions: {} ({} auto, {} manual, the rest of unknown trigger)",
        num(comp),
        num(comp_auto),
        num(comp_manual)
    );
    if comp_events > 0 {
        let _ = writeln!(
            o,
            "  - Recorded compaction events: {}; post-compaction next-request cache writes: {} tokens",
            num(comp_events),
            num(comp_cw_tokens)
        );
    }
    if cb_sessions > 0 {
        let _ = writeln!(
            o,
            "- Antigravity cache busts across {} session(s): {} uncached-input spike(s) >20k ({} tokens); {} idle cache eviction(s) ≥90s ({} tokens)",
            num(cb_sessions),
            num(cb_spikes),
            num(cb_spike_tok),
            num(cb_idle),
            num(cb_idle_tok)
        );
    }
    for (k, v) in &aborts {
        let what = if k == "t3" {
            "runs interrupted or cancelled"
        } else {
            "turns aborted or interrupted"
        };
        let _ = writeln!(o, "- {k}: {} {what}", num(*v));
    }
    let _ = writeln!(o);

    // ---- T3.
    let t3: Vec<&Session> = sessions.iter().filter(|s| s.source == "t3").collect();
    if !t3.is_empty() {
        let _ = writeln!(o, "## T3 runs and linkage\n");
        let mut runs: BTreeMap<(String, String), u64> = BTreeMap::new();
        let mut models: BTreeMap<String, u64> = BTreeMap::new();
        for s in &t3 {
            let i = s.t3.as_ref().expect("t3 session has t3 info");
            for (p, st) in &i.runs_by_provider {
                for (k, v) in st {
                    *runs.entry((p.clone(), k.clone())).or_default() += v;
                }
            }
            for (k, v) in &i.runs_by_model {
                *models.entry(k.clone()).or_default() += v;
            }
        }
        let _ = writeln!(o, "| Provider | Status | Runs |");
        let _ = writeln!(o, "|---|---|---:|");
        for ((p, st), n) in &runs {
            let _ = writeln!(o, "| {p} | {st} | {} |", num(*n));
        }
        let _ = writeln!(o);
        let _ = writeln!(
            o,
            "Runs by requested model: {}\n",
            models
                .iter()
                .map(|(k, v)| format!("{k} {}", num(*v)))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let cov = g(&["coverage", "t3"]);
        let _ = writeln!(
            o,
            "Linkage: {} of {} T3 threads link to a native session in this scan (rate {}). By basis: {}. Native sessions linked from T3: {}.\n",
            cov["threads_linked"],
            cov["threads"],
            cov["thread_link_rate"]
                .as_f64()
                .map(|r| format!("{:.1}%", r * 100.0))
                .unwrap_or_else(|| "–".into()),
            cov["threads_by_link_basis"],
            cov["native_sessions_by_source_linked"],
        );
    }

    // ---- Findings.
    let _ = writeln!(o, "## Findings by rule\n");
    #[derive(Default)]
    struct RuleSum<'a> {
        n: u64,
        severity: BTreeMap<&'a str, u64>,
        examples: Vec<&'a str>,
    }
    let mut rules: BTreeMap<&str, RuleSum> = BTreeMap::new();
    for f in &findings {
        let e = rules.entry(f.rule.as_str()).or_default();
        e.n += 1;
        *e.severity.entry(f.severity.as_str()).or_default() += 1;
        if e.examples.len() < 5 {
            e.examples.push(f.subject.as_str());
        }
    }
    let mut rl: Vec<_> = rules.into_iter().collect();
    rl.sort_by(|a, b| b.1.n.cmp(&a.1.n).then(a.0.cmp(b.0)));
    let _ = writeln!(o, "| Rule | Findings | Severity | Example subjects |");
    let _ = writeln!(o, "|---|---:|---|---|");
    for (
        rule,
        RuleSum {
            n,
            severity,
            examples,
        },
    ) in &rl
    {
        let sev = severity
            .iter()
            .map(|(k, v)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join(", ");
        let ex = examples
            .iter()
            .map(|s| format!("`{s}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(o, "| {rule} | {} | {sev} | {ex} |", num(*n));
    }
    let _ = writeln!(
        o,
        "\nRule definitions and thresholds are in `docs/rules.md`; the thresholds used are in `scan.json`.\n"
    );

    // ---- Coverage and cross-checks.
    let _ = writeln!(o, "## Coverage\n");
    let _ = writeln!(
        o,
        "```json\n{}\n```\n",
        serde_json::to_string_pretty(&g(&["coverage"]))?
    );
    let _ = writeln!(o, "## Cross-checks\n");
    let _ = writeln!(
        o,
        "```json\n{}\n```",
        serde_json::to_string_pretty(&g(&["cross_checks"]))?
    );
    Ok(o)
}

/// A share in `[0, 1]` as a percentage, or `–` when it is unknown.
fn share(v: Option<f64>) -> String {
    v.map_or_else(|| "–".into(), |f| format!("{:.1}%", f * 100.0))
}

/// Archive lookups: the totals in `scan.json`'s `archive` object and the
/// sessions with the most archive greps. Column names are the fields of a
/// session's `archive` object, which lab reads as metric paths.
fn archive_section(o: &mut String, a: &Value, sessions: &[Session], top: usize) {
    let _ = writeln!(o, "## Archive lookups\n");
    if !a.is_object() {
        let _ = writeln!(
            o,
            "Not recorded: this scan predates archive counts (agentprof 0.3.0).\n"
        );
        return;
    }
    let n = |k: &str| a[k].as_u64().map_or_else(|| "–".into(), num);
    let roots: Vec<String> = a["roots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|r| format!("`{r}`"))
        .collect();
    let lookup = "Columns are the session record's `archive` fields; lab reads each as `agentprof:session.archive.<field>`.";
    let mut cols = vec![
        ("Sessions", n("sessions")),
        ("searches", n("searches")),
        ("opens", n("opens")),
        ("related", n("related")),
        ("no_hit_searches", n("no_hit_searches")),
    ];
    if roots.is_empty() {
        let _ = writeln!(
            o,
            "No archive root is set, so `greps`, `reads`, `search_share` and `grep_share` are not counted. Set a root with `--archive-root DIR`, `[agentprof] archive_roots` or `[lab.archive] start` in `research.toml`. {lookup}\n"
        );
    } else {
        let _ = writeln!(
            o,
            "Archive roots: {} (from {}). {lookup} The shares are over `searches + greps`.\n",
            roots.join(", "),
            a["roots_basis"].as_str().unwrap_or("unknown")
        );
        cols.extend([
            ("greps", n("greps")),
            ("reads", n("reads")),
            ("search_share", share(a["search_share"].as_f64())),
            ("grep_share", share(a["grep_share"].as_f64())),
        ]);
    }
    let row = |cells: Vec<&str>| format!("| {} |", cells.join(" | "));
    let _ = writeln!(o, "{}", row(cols.iter().map(|c| c.0).collect()));
    let _ = writeln!(o, "|{}", "---:|".repeat(cols.len()));
    let _ = writeln!(o, "{}\n", row(cols.iter().map(|c| c.1.as_str()).collect()));
    if roots.is_empty() {
        return;
    }
    let mut rows: Vec<_> = sessions
        .iter()
        .filter_map(|s| Some((s, s.archive.as_ref()?)))
        .filter(|(_, x)| x.greps.unwrap_or(0) > 0)
        .collect();
    if rows.is_empty() {
        let _ = writeln!(o, "No session grepped the archive.\n");
        return;
    }
    rows.sort_by(|(s, x), (t, y)| y.greps.cmp(&x.greps).then(s.key().cmp(&t.key())));
    let _ = writeln!(o, "Top {top} sessions by archive greps:\n");
    let _ = writeln!(
        o,
        "| Session | Role | searches | greps | reads | grep_share |"
    );
    let _ = writeln!(o, "|---|---|---:|---:|---:|---:|");
    for (s, x) in rows.into_iter().take(top) {
        let _ = writeln!(
            o,
            "| `{}` | {} | {} | {} | {} | {} |",
            s.key(),
            s.role,
            num(x.searches),
            x.greps.map_or_else(|| "–".into(), num),
            x.reads.map_or_else(|| "–".into(), num),
            share(x.grep_share)
        );
    }
    let _ = writeln!(o);
}

fn top_table<'a>(o: &mut String, rows: impl Iterator<Item = &'a Session>) {
    let _ = writeln!(
        o,
        "| Session | Role | Tokens | Cache-read share | Cost | Wall (h) | Active (h) | Turns | Linked T3 thread |"
    );
    let _ = writeln!(o, "|---|---|---:|---:|---:|---:|---:|---:|---|");
    for s in rows {
        let (tok, share, cost) = match &s.total {
            Some(a) => (
                num(a.tokens.total()),
                pct(a.tokens.cache_read, a.tokens.prompt()),
                usd(a),
            ),
            None => ("–".into(), "–".into(), "–".into()),
        };
        let _ = writeln!(
            o,
            "| `{}` | {} | {tok} | {share} | {cost} | {} | {} | {} | {} |",
            s.key(),
            s.role,
            s.wall_ms.map(hours).unwrap_or_else(|| "–".into()),
            s.active_ms.map(hours).unwrap_or_else(|| "–".into()),
            s.turns.map(num).unwrap_or_else(|| "–".into()),
            s.t3_thread_id.as_deref().unwrap_or("")
        );
    }
    let _ = writeln!(o);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands() {
        assert_eq!(num(0), "0");
        assert_eq!(num(1234), "1,234");
        assert_eq!(num(1234567), "1,234,567");
    }

    #[test]
    fn render_handles_optional_google_pricing_basis_for_backwards_compat() {
        let dir = tempfile::tempdir().unwrap();
        let make_scan = |with_google: bool| {
            let mut pricing = serde_json::json!({
                "file": "built-in",
                "anthropic_basis": "anthropic test basis",
                "openai_basis": "openai test basis",
            });
            if with_google {
                pricing["google_basis"] = serde_json::json!("google test basis");
            }
            serde_json::json!({
                "schema": crate::scan::SCAN_SCHEMA,
                "tool": "agentprof",
                "version": env!("CARGO_PKG_VERSION"),
                "generated_at": "2026-12-27T00:00:00Z",
                "project": "~/proj",
                "timezone": "UTC",
                "pricing": pricing,
                "archive": {"roots": [], "roots_basis": "none", "sessions": 0, "searches": 0, "opens": 0, "related": 0, "no_hit_searches": 0},
                "active_union_ms": {"by_source": {}, "native_sources": 0, "all_sources": 0},
                "coverage": {},
                "cross_checks": {},
                "sessions": 0,
                "findings": 0,
            })
        };
        std::fs::write(dir.path().join("sessions.jsonl"), "").unwrap();
        std::fs::write(dir.path().join("findings.jsonl"), "").unwrap();

        std::fs::write(
            dir.path().join("scan.json"),
            serde_json::to_string(&make_scan(false)).unwrap(),
        )
        .unwrap();
        let old_md = render(dir.path(), 5).unwrap();
        assert!(!old_md.contains("- Google:"));

        std::fs::write(
            dir.path().join("scan.json"),
            serde_json::to_string(&make_scan(true)).unwrap(),
        )
        .unwrap();
        let new_md = render(dir.path(), 5).unwrap();
        assert!(new_md.contains("- Google: google test basis"), "{new_md}");
    }
}
