//! T3 Code orchestrator: the `orchestration_v2_projection_*` tables of
//! `statev2.sqlite`. T3 records runs and their status but no tokens; tokens
//! come from the native Claude, Codex or Antigravity session a thread links to.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;

use crate::session::{Session, Spawn, T3Info};
use crate::util::{is_uuid_like, parse_ts, tilde};

/// A reference from a T3 thread to a native session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Link {
    /// Native thread or session id (strong reference).
    Thread { source: String, id: String },
    /// Native turn id (Codex turn id or Claude record uuid; weak).
    Turn { source: String, id: String },
    /// Claude subagent id, from a provider-native subagent thread id.
    ClaudeAgent { id: String },
    /// Antigravity subagent conversation UUID, from a subagent thread's turn items.
    AntigravityAgent {
        id: String,
        parent_id: Option<String>,
    },
}

pub struct T3Thread {
    pub session: Session,
    pub links: Vec<Link>,
    /// Run intervals (startedAt, completedAt) in Unix milliseconds.
    pub intervals: Vec<(i64, i64)>,
    /// Absolute working directory (un-tilded) for native session path resolution.
    pub raw_cwd: Option<String>,
    /// True when `orchestration_v2_projection_turn_items` has rows for this thread.
    pub has_turn_items: bool,
}

/// One row from `orchestration_v2_projection_turn_items`, used as a fallback
/// when an Antigravity `transcript.jsonl` file has been rotated.
#[derive(Debug, Clone)]
pub struct TurnItem {
    pub ordinal: i64,
    pub kind: String,
    pub status: String,
    pub updated_at: String,
    pub payload_json: String,
}

pub struct T3Data {
    pub project_id: String,
    pub workspace_root: Option<String>,
    pub threads: Vec<T3Thread>,
    /// Direct SQL count of runs by (provider, status), for the cross-check.
    pub sql_runs: BTreeMap<String, BTreeMap<String, u64>>,
}

fn source_of(driver: &str) -> Option<&'static str> {
    match driver {
        "claudeAgent" | "claude" => Some("claude"),
        "codex" => Some("codex"),
        "antigravity" => Some("antigravity"),
        _ => None,
    }
}

/// Extracts `(parent_uuid, child_uuid)` from an Antigravity subagent turn-item
/// id or `nativeItemRef.nativeId`:
/// `turn-item:provider:antigravity:...:<parent_uuid>:call_<digits>:transcript:<child_uuid>:step:...`.
pub fn extract_antigravity_transcript_link(id: &str) -> Option<(Option<String>, String)> {
    let dec = percent_decode(id);
    if !dec.contains("provider:antigravity") {
        return None;
    }
    let (before, after) = dec.split_once(":transcript:")?;
    let child = after.split(':').next()?;
    if !is_uuid_like(child) {
        return None;
    }
    let parent = before
        .rsplit(':')
        .find(|seg| is_uuid_like(seg))
        .map(str::to_string);
    Some((parent, child.to_string()))
}

/// True when `id` explicitly names a provider other than `antigravity`.
fn names_other_provider(id: &str) -> bool {
    let Some((_, rest)) = id.split_once(":provider:") else {
        return false;
    };
    let driver = rest.split(':').next().unwrap_or("");
    !driver.is_empty() && driver != "antigravity"
}

/// Extracts the Antigravity conversation UUID from a turn item's
/// `provider_turn_id` or `turn_item_id`, if one is encoded there.
fn antigravity_uuid_in_item(turn_item_id: &str, provider_turn_id: Option<&str>) -> Option<String> {
    if let Some((_, child)) = extract_antigravity_transcript_link(turn_item_id) {
        return Some(child);
    }
    if let Some(pt) = provider_turn_id {
        let dec = percent_decode(pt);
        if dec.contains("provider:antigravity")
            && let Some(u) = dec.split(':').find(|seg| is_uuid_like(seg))
        {
            return Some(u.to_string());
        }
    }
    let dec = percent_decode(turn_item_id);
    if dec.contains("provider:antigravity")
        && let Some(u) = dec.split(':').find(|seg| is_uuid_like(seg))
    {
        return Some(u.to_string());
    }
    None
}

/// Decodes `%XX` escapes once.
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Links encoded in a T3 provider-thread or child-thread id:
/// `...:provider:<driver>:[provider-instance:<x>:]native-thread:<native id>`.
pub fn links_in_id(id: &str) -> Vec<Link> {
    let Some(pos) = id.find("native-thread:") else {
        return Vec::new();
    };
    let head = &id[..pos];
    let driver = head
        .split(":provider:")
        .nth(1)
        .and_then(|r| r.split(':').next())
        .unwrap_or("");
    let Some(source) = source_of(driver) else {
        return Vec::new();
    };
    let native = percent_decode(&id[pos + "native-thread:".len()..]);
    if native.starts_with("pending:") {
        return Vec::new();
    }
    if native.starts_with("provider-thread:") {
        // A provider-native Claude subagent: `<parent provider thread>:<agent id>`.
        if source == "claude"
            && let Some(aid) = native.rsplit(':').next()
            && !aid.is_empty()
            && aid.bytes().all(|c| c.is_ascii_alphanumeric())
        {
            return vec![Link::ClaudeAgent {
                id: aid.to_string(),
            }];
        }
        return Vec::new();
    }
    vec![Link::Thread {
        source: source.to_string(),
        id: native,
    }]
}

/// The link in the `forkedFrom` node of a T3 child thread that a
/// provider-native Claude subagent made:
/// `node:provider:claudeAgent:native-item:task%3A<agent id>`. The thread's
/// own id (`thread:subagent:<hash>`) names no native session, and the thread
/// has no provider thread and no run.
pub fn link_in_fork_node(node: &str) -> Option<Link> {
    let rest = node.strip_prefix("node:provider:")?;
    let (driver, item) = rest.split_once(":native-item:")?;
    if source_of(driver.split(':').next()?) != Some("claude") {
        return None;
    }
    let item = percent_decode(item);
    let aid = item.strip_prefix("task:")?;
    (!aid.is_empty() && aid.bytes().all(|c| c.is_ascii_alphanumeric())).then(|| Link::ClaudeAgent {
        id: aid.to_string(),
    })
}

#[derive(Deserialize, Default)]
struct ThreadPayload {
    lineage: Option<Lineage>,
    /// Untyped: an unexpected shape must not discard the rest of the payload.
    #[serde(rename = "forkedFrom")]
    forked_from: Option<serde_json::Value>,
    #[serde(rename = "creationSource")]
    creation_source: Option<String>,
    #[serde(rename = "activeProviderThreadId")]
    active_provider_thread_id: Option<String>,
    #[serde(rename = "worktreePath")]
    worktree_path: Option<String>,
}

#[derive(Deserialize, Default)]
struct Lineage {
    #[serde(rename = "parentThreadId")]
    parent: Option<String>,
    #[serde(rename = "relationshipToParent")]
    relationship: Option<String>,
}

#[derive(Deserialize, Default)]
struct RunPayload {
    #[serde(rename = "modelSelection")]
    model_selection: Option<ModelSelection>,
    #[serde(rename = "startedAt")]
    started_at: Option<String>,
    #[serde(rename = "completedAt")]
    completed_at: Option<String>,
}

#[derive(Deserialize, Default)]
struct ModelSelection {
    model: Option<String>,
    #[serde(default)]
    options: Vec<OptionKv>,
}

#[derive(Deserialize)]
struct OptionKv {
    id: Option<String>,
    value: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct NativeRef {
    driver: Option<String>,
    #[serde(rename = "nativeId")]
    native_id: Option<String>,
    strength: Option<String>,
}

#[derive(Deserialize)]
struct ProviderThreadPayload {
    #[serde(rename = "nativeThreadRef")]
    native_thread_ref: Option<NativeRef>,
}

#[derive(Deserialize)]
struct ProviderTurnPayload {
    #[serde(rename = "nativeTurnRef")]
    native_turn_ref: Option<NativeRef>,
}

/// Finds the project by id, or by a workspace root equal to `project_root`.
/// `None` when no id was given and no project has that root: T3 simply has
/// no record of this project. An explicit id that does not exist is an error.
fn find_project(
    conn: &Connection,
    id: Option<&str>,
    project_root: &str,
) -> Result<Option<(String, Option<String>)>> {
    if let Some(id) = id {
        let root: Option<Option<String>> = conn
            .query_row(
                "select workspace_root from projection_projects where project_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .with_context(|| format!("looking up T3 project {id}"))?;
        let Some(root) = root else {
            bail!("T3 project {id} not found");
        };
        return Ok(Some((id.to_string(), root)));
    }
    let mut st = conn.prepare(
        "select project_id, workspace_root from projection_projects
         where rtrim(workspace_root, '/') = ?1 and deleted_at is null",
    )?;
    let rows: Vec<(String, Option<String>)> = st
        .query_map([project_root], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    match rows.len() {
        0 => Ok(None),
        1 => Ok(rows.into_iter().next()),
        n => bail!("{n} T3 projects have workspace root {project_root}; pass --t3-project"),
    }
}

pub fn load(
    conn: &Connection,
    project_id: Option<&str>,
    project_root: &str,
    include_titles: bool,
) -> Result<Option<T3Data>> {
    let Some((pid, root)) = find_project(conn, project_id, project_root)? else {
        return Ok(None);
    };

    let mut st = conn.prepare(
        "select thread_id, title, default_provider, created_at, updated_at, archived_at, deleted_at, payload_json
         from orchestration_v2_projection_threads where project_id = ?1 order by thread_id",
    )?;
    struct Row {
        id: String,
        title: Option<String>,
        provider: Option<String>,
        created: Option<String>,
        archived: bool,
        deleted: bool,
        payload: ThreadPayload,
    }
    let rows: Vec<Row> = st
        .query_map([&pid], |r| {
            let payload: Option<String> = r.get(7)?;
            Ok(Row {
                id: r.get(0)?,
                title: r.get(1)?,
                provider: r.get(2)?,
                created: r.get(3)?,
                archived: r.get::<_, Option<String>>(5)?.is_some(),
                deleted: r.get::<_, Option<String>>(6)?.is_some(),
                payload: payload
                    .and_then(|p| serde_json::from_str(&p).ok())
                    .unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<_>>()
        .context("reading T3 threads")?;

    let mut runs_st = conn.prepare(
        "select status, payload_json, provider from orchestration_v2_projection_runs where thread_id = ?1 order by ordinal",
    )?;
    let mut pt_st = conn.prepare(
        "select provider_thread_id, payload_json from orchestration_v2_projection_provider_threads where thread_id = ?1",
    )?;
    let mut turn_st = conn.prepare(
        "select payload_json from orchestration_v2_projection_provider_turns where thread_id = ?1",
    )?;
    let mut ti_threads: HashSet<String> = HashSet::new();
    let mut ag_sub_links: HashMap<String, Vec<(Option<String>, String)>> = HashMap::new();
    if table_exists(conn, "orchestration_v2_projection_turn_items")? {
        let mut st = conn.prepare(
            "select distinct ti.thread_id
             from orchestration_v2_projection_turn_items ti
             join orchestration_v2_projection_threads t on t.thread_id = ti.thread_id
             where t.project_id = ?1",
        )?;
        for r in st.query_map([&pid], |r| r.get::<_, String>(0))? {
            ti_threads.insert(r?);
        }
        let mut st = conn.prepare(
            "select ti.thread_id, ti.turn_item_id
             from orchestration_v2_projection_turn_items ti
             join orchestration_v2_projection_threads t on t.thread_id = ti.thread_id
             where t.project_id = ?1 and ti.turn_item_id like '%provider:antigravity%transcript%'",
        )?;
        for r in st.query_map([&pid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (tid, tiid) = r?;
            if let Some(link) = extract_antigravity_transcript_link(&tiid) {
                let entry = ag_sub_links.entry(tid).or_default();
                if !entry.iter().any(|(_, c)| c == &link.1) {
                    entry.push(link);
                }
            }
        }
    }

    let mut threads = Vec::new();
    for row in rows {
        let mut s = Session::new("t3", &row.id);
        let provider = row.provider.clone().unwrap_or_else(|| "unknown".into());
        if let Some(l) = &row.payload.lineage
            && l.relationship.as_deref() == Some("subagent")
        {
            s.role = "subagent".into();
            s.parent_id = l.parent.clone();
            s.spawn = Some(Spawn {
                mechanism: match row.payload.creation_source.as_deref() {
                    Some("provider") => "provider-native".into(),
                    _ => "t3-delegate".into(),
                },
                agent_type: row.payload.creation_source.clone(),
                depth: None,
            });
        }
        s.match_basis = "t3-project".into();
        s.client = Some("t3-code".into());
        let raw_cwd = row.payload.worktree_path.clone().or_else(|| root.clone());
        s.cwd = raw_cwd.as_deref().map(tilde);
        if include_titles {
            s.title = row.title.clone();
        }

        let mut info = T3Info {
            project_id: pid.clone(),
            provider: provider.clone(),
            archived: row.archived,
            deleted: row.deleted,
            ..T3Info::default()
        };
        let mut start: Option<i64> = None;
        let mut end: Option<i64> = None;
        let mut active = 0i64;
        let mut timed = 0u64;
        let mut intervals = Vec::new();
        let mut runs = 0u64;
        let run_rows: Vec<(String, Option<String>, Option<String>)> = runs_st
            .query_map([&row.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut bad_run_payloads = 0u64;
        for (status, payload, run_provider) in run_rows {
            runs += 1;
            *info.runs_by_status.entry(status.clone()).or_default() += 1;
            *info
                .runs_by_provider
                .entry(run_provider.unwrap_or_else(|| "unknown".into()))
                .or_default()
                .entry(status.clone())
                .or_default() += 1;
            let p: RunPayload = match payload.as_deref() {
                None | Some("") => RunPayload::default(),
                Some(raw) => match serde_json::from_str(raw) {
                    Ok(parsed) => parsed,
                    Err(_) => {
                        bad_run_payloads += 1;
                        RunPayload::default()
                    }
                },
            };
            let model = p
                .model_selection
                .as_ref()
                .and_then(|m| m.model.clone())
                .unwrap_or_else(|| "unknown".into());
            *info.runs_by_model.entry(model).or_default() += 1;
            let effort = p
                .model_selection
                .as_ref()
                .and_then(|m| {
                    m.options
                        .iter()
                        .find(|o| matches!(o.id.as_deref(), Some("effort" | "thought_level")))
                })
                .and_then(|o| o.value.as_ref())
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            *info.runs_by_effort.entry(effort).or_default() += 1;
            let st = p.started_at.as_deref().and_then(parse_ts);
            let en = p.completed_at.as_deref().and_then(parse_ts);
            if let Some(t) = st {
                start = Some(start.map_or(t, |s| s.min(t)));
            }
            if let Some(t) = en {
                end = Some(end.map_or(t, |e| e.max(t)));
            }
            if let (Some(a), Some(b)) = (st, en) {
                active += (b - a).max(0);
                timed += 1;
                intervals.push((a, b));
            }
            if matches!(status.as_str(), "interrupted" | "cancelled") {
                s.aborts += 1;
            }
        }
        s.turns = (runs > 0).then_some(runs);
        s.open_turns = info.runs_by_status.get("running").copied().unwrap_or(0);
        if runs > 0 {
            s.active_ms = (timed > 0).then_some(active);
            if timed < runs {
                s.notes.push(format!(
                    "{} run(s) lack a start or completion time",
                    runs - timed
                ));
            }
            if bad_run_payloads > 0 {
                s.notes.push(format!(
                    "{bad_run_payloads} malformed T3 run payload(s) defaulted to unknown"
                ));
            }
        }
        s.active_basis = "t3: sum over runs of completedAt - startedAt".into();
        s.token_basis =
            "t3: no token data; tokens are counted in the linked native sessions".into();
        // The thread's updated_at moves on any metadata change, so only run
        // times establish a span. A thread without runs (a mirror of a
        // native subagent) has its creation time as start and no end.
        if runs > 0 {
            s.set_span(start, end);
        } else {
            s.set_span(row.created.as_deref().and_then(parse_ts), None);
            s.notes.push("no runs; wall time unknown".into());
        }

        // Links.
        let mut links = Vec::new();
        let mut strong = false;
        links.extend(links_in_id(&row.id));
        if let Some(a) = &row.payload.active_provider_thread_id {
            links.extend(links_in_id(a));
        }
        // Only a subagent child: a user's fork of a thread at a subagent's
        // node did not drive that subagent.
        let is_subagent = row
            .payload
            .lineage
            .as_ref()
            .is_some_and(|l| l.relationship.as_deref() == Some("subagent"));
        if is_subagent
            && let Some(n) = row
                .payload
                .forked_from
                .as_ref()
                .and_then(|f| f.get("nodeId")?.as_str())
        {
            links.extend(link_in_fork_node(n));
        }
        let pts: Vec<(String, Option<String>)> = pt_st
            .query_map([&row.id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (ptid, payload) in pts {
            links.extend(links_in_id(&ptid));
            let p: Option<ProviderThreadPayload> =
                payload.and_then(|p| serde_json::from_str(&p).ok());
            if let Some(NativeRef {
                driver: Some(d),
                native_id: Some(n),
                strength,
            }) = p.and_then(|p| p.native_thread_ref)
                && !n.starts_with("pending")
                && let Some(src) = source_of(&d)
            {
                strong |= strength.as_deref() == Some("strong");
                links.push(Link::Thread {
                    source: src.into(),
                    id: n,
                });
            }
        }
        let turns: Vec<Option<String>> = turn_st
            .query_map([&row.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for payload in turns.into_iter().flatten() {
            if let Ok(ProviderTurnPayload {
                native_turn_ref:
                    Some(NativeRef {
                        driver: Some(d),
                        native_id: Some(n),
                        ..
                    }),
            }) = serde_json::from_str(&payload)
                && let Some(src) = source_of(&d)
                && !n.starts_with("pending")
                && !n.starts_with("turn:")
            {
                if src == "antigravity"
                    && let Some((head, _)) = n.split_once(":turn:")
                    && is_uuid_like(head)
                {
                    links.push(Link::Thread {
                        source: src.into(),
                        id: head.to_string(),
                    });
                } else {
                    links.push(Link::Turn {
                        source: src.into(),
                        id: n,
                    });
                }
            }
        }
        if is_subagent && let Some(sub_links) = ag_sub_links.get(&row.id) {
            for (parent_id, id) in sub_links {
                links.push(Link::AntigravityAgent {
                    id: id.clone(),
                    parent_id: parent_id.clone(),
                });
            }
        }
        links.sort();
        links.dedup();
        if !strong && links.iter().any(|l| matches!(l, Link::Thread { .. })) {
            s.notes
                .push("native thread id taken from the T3 thread or provider-thread id".into());
        }
        s.t3 = Some(info);
        let has_turn_items = ti_threads.contains(&row.id);
        threads.push(T3Thread {
            session: s,
            links,
            intervals,
            raw_cwd,
            has_turn_items,
        });
    }

    // Direct count for the cross-check.
    let mut sql_runs: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut st = conn.prepare(
        "select r.provider, r.status, count(*) from orchestration_v2_projection_runs r
         join orchestration_v2_projection_threads t on t.thread_id = r.thread_id
         where t.project_id = ?1 group by 1, 2",
    )?;
    for row in st.query_map(params![pid], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?
                .unwrap_or_else(|| "unknown".into()),
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (p, s, n) = row?;
        sql_runs.entry(p).or_default().insert(s, n as u64);
    }

    Ok(Some(T3Data {
        project_id: pid,
        workspace_root: root,
        threads,
        sql_runs,
    }))
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let found: Option<String> = conn
        .query_row(
            "select name from sqlite_master where type = 'table' and name = ?1",
            [name],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Loads `orchestration_v2_projection_turn_items` rows for one Antigravity
/// conversation (`native_uuid`) on `thread_id`, ordered by `ordinal`.
///
/// Items naming another provider or another Antigravity conversation UUID are
/// excluded. Unscoped items (e.g. `user_message` without a `provider_turn_id`)
/// are included only when `exclusive` is true (this thread links to no other
/// native session or provider), preventing double counting across multi-session
/// or multi-provider T3 threads. Returns an empty vector when the table does
/// not exist.
pub fn load_turn_items(
    conn: &Connection,
    thread_id: &str,
    native_uuid: &str,
    exclusive: bool,
) -> Result<Vec<TurnItem>> {
    if !table_exists(conn, "orchestration_v2_projection_turn_items")? {
        return Ok(Vec::new());
    }
    let mut st = conn.prepare(
        "select turn_item_id, provider_thread_id, provider_turn_id, ordinal, type, status, updated_at, payload_json
         from orchestration_v2_projection_turn_items
         where thread_id = ?1
         order by ordinal",
    )?;
    let mut out = Vec::new();
    let rows = st.query_map([thread_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            TurnItem {
                ordinal: r.get(3)?,
                kind: r.get(4)?,
                status: r.get(5)?,
                updated_at: r.get(6)?,
                payload_json: r.get(7)?,
            },
        ))
    })?;
    for row in rows {
        let (tiid, ptid, pturn, item) =
            row.with_context(|| format!("reading turn items for T3 thread {thread_id}"))?;
        if names_other_provider(&tiid)
            || ptid.as_deref().is_some_and(names_other_provider)
            || pturn.as_deref().is_some_and(names_other_provider)
        {
            continue;
        }
        match antigravity_uuid_in_item(&tiid, pturn.as_deref()) {
            Some(u) if u == native_uuid => out.push(item),
            Some(_) => {}
            None if exclusive => out.push(item),
            None => {}
        }
    }
    Ok(out)
}

pub fn open(path: &Path) -> Result<(Connection, &'static str)> {
    crate::codex::open_ro(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_decode_to_links() {
        assert_eq!(
            links_in_id("thread:provider:codex:native-thread:01a1-x"),
            vec![Link::Thread {
                source: "codex".into(),
                id: "01a1-x".into()
            }]
        );
        assert_eq!(
            links_in_id(
                "provider-thread:provider:claudeAgent:provider-instance:claudeAgent:native-thread:0ea8"
            ),
            vec![Link::Thread {
                source: "claude".into(),
                id: "0ea8".into()
            }]
        );
        assert!(
            links_in_id("provider-thread:provider:codex:native-thread:pending%3Arun%3Ax")
                .is_empty()
        );
        assert_eq!(
            links_in_id(
                "thread:provider:claudeAgent:native-thread:provider-thread%3Aprovider%3AclaudeAgent%3Anative-thread%3Apending%253Arun%3Aaf6bb09e"
            ),
            vec![Link::ClaudeAgent {
                id: "af6bb09e".into()
            }]
        );
        assert_eq!(
            links_in_id(
                "provider-thread:provider:antigravity:native-thread:6c42bb94-2de1-46ea-9da3-35d317eb8592"
            ),
            vec![Link::Thread {
                source: "antigravity".into(),
                id: "6c42bb94-2de1-46ea-9da3-35d317eb8592".into()
            }]
        );
        assert!(
            links_in_id("provider-thread:provider:antigravity:native-thread:pending%3Arun%3Ax")
                .is_empty()
        );
    }

    #[test]
    fn antigravity_subagent_turn_item_id_decodes_parent_and_child() {
        assert_eq!(
            extract_antigravity_transcript_link(
                "turn-item:provider:antigravity:native-item:provider-instance%3Aantigravity%3A89b23c15-2a05-4784-8f94-0f1796965e37%3Acall_7058121623730193212%3Atranscript%3A423f7d7e-1b14-43bd-8325-2f32c29c342b%3Astep%3A2%3Atool%3A1"
            ),
            Some((
                Some("89b23c15-2a05-4784-8f94-0f1796965e37".into()),
                "423f7d7e-1b14-43bd-8325-2f32c29c342b".into()
            ))
        );
        assert_eq!(
            extract_antigravity_transcript_link("turn-item:no-transcript-here"),
            None
        );
        assert_eq!(
            extract_antigravity_transcript_link("turn-item:x:transcript:../bad:step:1"),
            None
        );
        // Non-antigravity provider or non-UUID child id must be rejected.
        assert_eq!(
            extract_antigravity_transcript_link(
                "turn-item:provider:claudeAgent:native-item:transcript%3A423f7d7e-1b14-43bd-8325-2f32c29c342b"
            ),
            None
        );
        assert_eq!(
            extract_antigravity_transcript_link(
                "turn-item:provider:antigravity:native-item:x%3Atranscript%3Anot-a-uuid"
            ),
            None
        );
    }

    #[test]
    fn fork_node_of_a_native_subagent_decodes_to_its_agent() {
        assert_eq!(
            link_in_fork_node("node:provider:claudeAgent:native-item:task%3Aa6af417d60c562365"),
            Some(Link::ClaudeAgent {
                id: "a6af417d60c562365".into()
            })
        );
        // Another driver, another item kind, or an id that is no agent id.
        for n in [
            "node:provider:codex:native-item:task%3Aa6af",
            "node:provider:claudeAgent:native-item:tool%3Aa6af",
            "node:provider:claudeAgent:native-item:task%3A",
            "node:provider:claudeAgent:native-item:task%3A..%2Fx",
            "node:run:r1",
        ] {
            assert_eq!(link_in_fork_node(n), None, "{n}");
        }
    }

    #[test]
    fn malformed_run_payload_records_session_note() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "create table projection_projects (
                project_id text, workspace_root text, deleted_at text
            );
            create table orchestration_v2_projection_threads (
                thread_id text, project_id text, title text, default_provider text,
                created_at text, updated_at text, archived_at text, deleted_at text,
                payload_json text
            );
            create table orchestration_v2_projection_runs (
                thread_id text, ordinal integer, status text, payload_json text, provider text
            );
            create table orchestration_v2_projection_provider_threads (
                thread_id text, provider_thread_id text, payload_json text
            );
            create table orchestration_v2_projection_provider_turns (
                thread_id text, payload_json text
            );
            insert into projection_projects values ('p1', '/work/proj', null);
            insert into orchestration_v2_projection_threads values (
                't1', 'p1', 'Test', 'claudeAgent', '2026-01-01T00:00:00Z',
                '2026-01-01T00:01:00Z', null, null, '{}'
            );
            insert into orchestration_v2_projection_runs values (
                't1', 1, 'completed', '{malformed json', 'claudeAgent'
            );",
        )
        .unwrap();
        let out = load(&conn, None, "/work/proj", false).unwrap().unwrap();
        assert_eq!(out.threads.len(), 1);
        assert!(
            out.threads[0]
                .session
                .notes
                .iter()
                .any(|n| n.contains("1 malformed T3 run payload(s) defaulted to unknown")),
            "{:?}",
            out.threads[0].session.notes
        );
    }
}
