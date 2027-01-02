//! End-to-end: builds synthetic Claude, Codex, T3 and billing inputs, runs
//! `agentprof scan` and `agentprof report`, and checks the outputs.

use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

const SECRET_PROMPT: &str = "SECRET-PROMPT-TEXT";
const SECRET_OUTPUT: &str = "SECRET-TOOL-OUTPUT";
const SECRET_TITLE: &str = "SECRET-THREAD-TITLE";

fn claude_tree(root: &Path) -> PathBuf {
    let projects = root.join("claude/projects");
    let dir = projects.join("-work-proj");
    std::fs::create_dir_all(dir.join("s1/subagents")).unwrap();
    let main = format!(
        r#"{{"type":"user","uuid":"u1","sessionId":"s1","cwd":"/work/proj","entrypoint":"sdk-cli","timestamp":"2026-01-01T00:00:00Z","message":{{"role":"user","content":"{SECRET_PROMPT}"}}}}
{{"type":"assistant","uuid":"a1","requestId":"r1","sessionId":"s1","cwd":"/work/proj/sub","timestamp":"2026-01-01T00:00:02Z","message":{{"id":"m1","model":"claude-opus-5-5","content":[{{"type":"tool_use","id":"tu1","name":"Bash","input":{{"command":"sleep 30"}}}}],"usage":{{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":50,"cache_creation":{{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":0}}}}}}}}
{{"type":"assistant","uuid":"a2","requestId":"r1","sessionId":"s1","cwd":"/work/proj/sub","timestamp":"2026-01-01T00:00:02Z","message":{{"id":"m1","model":"claude-opus-5-5","content":[{{"type":"text","text":"x"}}],"usage":{{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":50,"cache_creation":{{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":0}}}}}}}}
{{"type":"user","uuid":"u2","sessionId":"s1","cwd":"/work/proj/sub","timestamp":"2026-01-01T00:00:40Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"tu1","is_error":true,"content":"{SECRET_OUTPUT}"}}]}}}}
{{"type":"ai-title","aiTitle":"{SECRET_TITLE}","sessionId":"s1"}}
"#
    );
    std::fs::write(dir.join("s1.jsonl"), main).unwrap();
    std::fs::write(
        dir.join("s1/subagents/agent-a7.jsonl"),
        r#"{"type":"assistant","uuid":"b1","requestId":"r9","sessionId":"s1","isSidechain":true,"cwd":"/work/proj","timestamp":"2026-01-01T00:00:05Z","message":{"id":"m9","model":"claude-haiku-5-5","content":[],"usage":{"input_tokens":100,"output_tokens":10}}}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("s1/subagents/agent-a7.meta.json"),
        r#"{"agentType":"Explore","toolUseId":"tu1","spawnDepth":1}"#,
    )
    .unwrap();
    // A session elsewhere that must not be selected.
    let other = projects.join("-elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(
        other.join("s9.jsonl"),
        r#"{"type":"assistant","uuid":"z","requestId":"rz","sessionId":"s9","cwd":"/work/project-two","timestamp":"2026-01-01T00:00:00Z","message":{"id":"mz","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":1,"output_tokens":1}}}
"#,
    )
    .unwrap();
    projects
}

fn token_count(ts: &str, ord: u64, total: (u64, u64), last: (u64, u64)) -> String {
    format!(
        r#"{{"timestamp":"{ts}","type":"event_msg","ordinal":{ord},"payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{},"cached_input_tokens":0,"output_tokens":{},"reasoning_output_tokens":0,"total_tokens":{}}},"last_token_usage":{{"input_tokens":{},"cached_input_tokens":0,"output_tokens":{},"reasoning_output_tokens":0,"total_tokens":{}}},"model_context_window":400000}},"rate_limits":{{"primary":{{"used_percent":12.0}},"secondary":null,"plan_type":"plus","rate_limit_reached_type":null}}}}}}"#,
        total.0,
        total.1,
        total.0 + total.1,
        last.0,
        last.1,
        last.0 + last.1
    )
}

fn codex_tree(root: &Path) -> (PathBuf, PathBuf) {
    let sessions = root.join("codex/sessions");
    let archive = root.join("codex/archived_sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&archive).unwrap();
    let r1 = sessions.join("rollout-t1.jsonl");
    std::fs::write(
        &r1,
        [
            r#"{"timestamp":"2026-01-02T00:00:00Z","type":"session_meta","ordinal":0,"payload":{"id":"t1","originator":"codex_vscode"}}"#.to_string(),
            r#"{"timestamp":"2026-01-02T00:00:00Z","type":"turn_context","ordinal":1,"payload":{"turn_id":"turn-1","model":"gpt-6.1-terra","effort":"medium"}}"#.into(),
            r#"{"timestamp":"2026-01-02T00:00:00Z","type":"event_msg","ordinal":2,"payload":{"type":"task_started","turn_id":"turn-1"}}"#.into(),
            token_count("2026-01-02T00:00:01Z", 3, (1000, 100), (1000, 100)),
            token_count("2026-01-02T00:00:02Z", 4, (3000, 300), (2000, 200)),
            // A 300k-token prompt: over gpt-6.1-terra's 272k long-context threshold.
            token_count("2026-01-02T00:00:03Z", 5, (303_000, 1300), (300_000, 1000)),
            r#"{"timestamp":"2026-01-02T00:01:00Z","type":"event_msg","ordinal":6,"payload":{"type":"task_complete","turn_id":"turn-1","duration_ms":60000}}"#.into(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    // Subagent rollout only as .zst; its first lines copy the parent's history.
    let r2 = sessions.join("rollout-t2.jsonl");
    let body = [
        r#"{"timestamp":"2026-01-02T00:00:10Z","type":"session_meta","ordinal":0,"payload":{"id":"t2","subagent_history_start_ordinal":2}}"#.to_string(),
        token_count("2026-01-02T00:00:01Z", 1, (1000, 100), (1000, 100)),
        token_count("2026-01-02T00:00:11Z", 2, (500, 50), (500, 50)),
    ]
    .join("\n")
        + "\n";
    std::fs::write(
        sessions.join("rollout-t2.jsonl.zst"),
        zstd::encode_all(body.as_bytes(), 3).unwrap(),
    )
    .unwrap();
    // t4 lives outside the project but a T3 thread links to it.
    let r4 = sessions.join("rollout-t4.jsonl");
    std::fs::write(
        &r4,
        token_count("2026-01-03T00:00:01Z", 1, (10, 1), (10, 1)) + "\n",
    )
    .unwrap();

    let db = root.join("codex/state_5.sqlite");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(
        "create table threads (id text primary key, rollout_path text, created_at integer, updated_at integer,
            created_at_ms integer, updated_at_ms integer, source text, cwd text, title text, tokens_used integer,
            archived integer, model text, reasoning_effort text, first_user_message text);",
    )
    .unwrap();
    let ins = |id: &str, path: &Path, source: &str, cwd: &str, tokens: i64| {
        c.execute(
            "insert into threads values (?1, ?2, 1767225600, 1767225700, null, null, ?3, ?4, ?5, ?6, 0, 'gpt-6.1-terra', 'medium', ?7)",
            params![id, path.to_str().unwrap(), source, cwd, SECRET_TITLE, tokens, SECRET_PROMPT],
        )
        .unwrap();
    };
    ins("t1", &r1, "vscode", "/work/proj", 304_300);
    ins(
        "t2",
        &r2,
        r#"{"subagent":{"thread_spawn":{"parent_thread_id":"t1","depth":1,"agent_role":"worker"}}}"#,
        "/elsewhere/worktree",
        550,
    );
    ins(
        "t6",
        &r4,
        r#"{"subagent":{"thread_spawn":{"parent_thread_id":"t2","depth":2}}}"#,
        "/elsewhere/worktree2",
        11,
    );
    ins(
        "t3",
        &sessions.join("rollout-gone.jsonl"),
        "vscode",
        "/work/proj",
        999,
    );
    ins("t4", &r4, "vscode", "/somewhere/else", 11);
    ins("t5", &r4, "vscode", "/work/project-two", 11);
    (db, archive)
}

fn t3_db(root: &Path) -> PathBuf {
    let db = root.join("t3/statev2.sqlite");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let c = Connection::open(&db).unwrap();
    c.execute_batch(
        "create table projection_projects (project_id text, title text, workspace_root text, deleted_at text);
         create table orchestration_v2_projection_threads (thread_id text, project_id text, title text, default_provider text,
            created_at text, updated_at text, archived_at text, deleted_at text, payload_json text);
         create table orchestration_v2_projection_runs (run_id text, thread_id text, ordinal integer, provider text, status text, payload_json text);
         create table orchestration_v2_projection_provider_threads (provider_thread_id text, thread_id text, payload_json text);
         create table orchestration_v2_projection_provider_turns (provider_turn_id text, thread_id text, payload_json text);
         insert into projection_projects values ('p1', 'Proj', '/work/proj', null);
         insert into projection_projects values ('p2', 'Other', '/work/other', null);",
    )
    .unwrap();
    let thread = |id: &str, provider: &str, payload: &str| {
        c.execute(
            "insert into orchestration_v2_projection_threads values (?1, 'p1', ?2, ?3, '2026-01-01T00:00:00Z', '2026-01-01T01:00:00Z', null, null, ?4)",
            params![id, SECRET_TITLE, provider, payload],
        )
        .unwrap();
    };
    let run = |thread: &str, n: i64, provider: &str, status: &str, start: &str, end: &str| {
        let payload = format!(
            r#"{{"modelSelection":{{"model":"m-{provider}","options":[{{"id":"effort","value":"high"}}]}},"startedAt":"{start}","completedAt":"{end}"}}"#
        );
        c.execute(
            "insert into orchestration_v2_projection_runs values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                format!("{thread}:{n}"),
                thread,
                n,
                provider,
                status,
                payload
            ],
        )
        .unwrap();
    };
    let pthread = |thread: &str, driver: &str, native: &str| {
        let payload = format!(
            r#"{{"nativeThreadRef":{{"driver":"{driver}","nativeId":"{native}","strength":"strong"}}}}"#
        );
        c.execute(
            "insert into orchestration_v2_projection_provider_threads values (?1, ?2, ?3)",
            params![
                format!("provider-thread:provider:{driver}:native-thread:pending%3A{thread}"),
                thread,
                payload
            ],
        )
        .unwrap();
    };
    thread("T-a", "claudeAgent", "{}");
    pthread("T-a", "claudeAgent", "s1");
    run(
        "T-a",
        1,
        "claudeAgent",
        "completed",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:40Z",
    );
    // The thread switched provider for its second run.
    run(
        "T-a",
        2,
        "codex",
        "completed",
        "2026-01-01T00:10:00Z",
        "2026-01-01T00:10:30Z",
    );
    thread("T-b", "codex", "{}");
    run(
        "T-b",
        1,
        "codex",
        "completed",
        "2026-01-02T00:00:00Z",
        "2026-01-02T00:01:00Z",
    );
    run(
        "T-b",
        2,
        "codex",
        "interrupted",
        "2026-01-02T00:02:00Z",
        "2026-01-02T00:03:00Z",
    );
    // Linked only through a turn reference.
    c.execute(
        "insert into orchestration_v2_projection_provider_turns values ('pt1', 'T-b', ?1)",
        [r#"{"nativeTurnRef":{"driver":"codex","nativeId":"turn-1","strength":"strong"}}"#],
    )
    .unwrap();
    thread(
        "thread:provider:codex:native-thread:t2",
        "codex",
        r#"{"lineage":{"parentThreadId":"T-b","relationshipToParent":"subagent"},"creationSource":"provider"}"#,
    );
    thread("T-d", "codex", "{}");
    pthread("T-d", "codex", "t4");
    run(
        "T-d",
        1,
        "codex",
        "completed",
        "2026-01-03T00:00:00Z",
        "2026-01-03T00:00:05Z",
    );
    thread("T-e", "claudeAgent", "{}");
    run(
        "T-e",
        1,
        "claudeAgent",
        "failed",
        "2026-01-04T00:00:00Z",
        "2026-01-04T00:00:01Z",
    );
    db
}

fn read_jsonl(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn session<'a>(rows: &'a [Value], key: &str) -> &'a Value {
    rows.iter()
        .find(|s| {
            format!(
                "{}:{}",
                s["source"].as_str().unwrap(),
                s["id"].as_str().unwrap()
            ) == key
        })
        .unwrap_or_else(|| panic!("no session {key}"))
}

#[test]
fn scan_and_report_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let claude = claude_tree(root);
    let (codex_db, archive) = codex_tree(root);
    let t3 = t3_db(root);
    let billing = root.join("decisions.jsonl");
    std::fs::write(
        &billing,
        "{\"at\":\"2025-12-31T23:59:50Z\",\"mode\":\"api\",\"reason\":\"ok\",\"cwd\":\"/work/proj\"}\n",
    )
    .unwrap();
    let out = root.join("out");
    let bin = env!("CARGO_BIN_EXE_agentprof");
    let res = Command::new(bin)
        .current_dir(root)
        .env("HOME", root.join(".fake-home"))
        .env_remove("COCKPIT_PATHS_CONFIG")
        .env_remove("COCKPIT_PATHS_LOCAL")
        .env_remove("BOARD_HOME")
        .env_remove("T3CODE_HOME")
        .args([
            "scan",
            "--project",
            "/work/proj/",
            "--format",
            "jsonl",
            "--timezone",
            "UTC",
        ])
        .arg("--out")
        .arg(&out)
        .arg("--claude-dir")
        .arg(&claude)
        .arg("--codex-db")
        .arg(&codex_db)
        .arg("--codex-archive")
        .arg(&archive)
        .arg("--codex-sessions")
        .arg(root.join("codex/sessions"))
        .arg("--t3-db")
        .arg(&t3)
        .arg("--billing-log")
        .arg(&billing)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert_eq!(res.status.code(), Some(0), "stderr: {stderr}");
    // stdout is rf.finding/1 JSON Lines.
    for line in String::from_utf8(res.stdout).unwrap().lines() {
        let f: Value = serde_json::from_str(line).unwrap();
        assert_eq!(f["schema"], "rf.finding/1");
    }

    let rows = read_jsonl(&out.join("sessions.jsonl"));
    let keys: Vec<String> = rows
        .iter()
        .map(|s| {
            format!(
                "{}:{}",
                s["source"].as_str().unwrap(),
                s["id"].as_str().unwrap()
            )
        })
        .collect();
    assert!(rows.iter().all(|s| s["schema"] == "rf.session/1"));
    assert!(!keys.contains(&"claude:s9".to_string()));
    assert!(!keys.contains(&"codex:t5".to_string()));

    let s1 = session(&rows, "claude:s1");
    assert_eq!(s1["match_basis"], "cwd");
    assert_eq!(s1["total"]["requests"], 1);
    assert_eq!(s1["total"]["tokens"]["output"], 50);
    assert_eq!(s1["billing"]["mode"], "api");
    assert_eq!(s1["t3_thread_id"], "T-a");
    assert_eq!(s1["title"], Value::Null);
    let sub = session(&rows, "claude:s1/agent-a7");
    assert_eq!(sub["role"], "subagent");
    assert_eq!(sub["parent_id"], "s1");
    // A subagent runs under its session's billing route.
    assert_eq!(sub["billing"]["mode"], "api");
    assert!(
        sub["billing"]["basis"]
            .as_str()
            .unwrap()
            .starts_with("inherited from its session claude:s1")
    );

    let t1 = session(&rows, "codex:t1");
    assert_eq!(t1["total"]["tokens"]["input"], 303_000);
    assert_eq!(t1["total"]["tokens"]["output"], 1300);
    // Only the 300k request is at the tier: 300k x ($2 - $1) + 1k x ($7.50 - $5) per million.
    assert_eq!(t1["total"]["long_context_requests"], 1);
    let lc = t1["total"]["long_context_usd"].as_f64().unwrap();
    assert!((lc - 0.3025).abs() < 1e-9, "{lc}");
    assert_eq!(t1["active_ms"], 60000);
    assert_eq!(t1["t3_link"], "turn-ref");
    let t2 = session(&rows, "codex:t2");
    // Linked from T3 directly, so that basis wins over the parent link.
    assert_eq!(t2["match_basis"], "t3-link");
    assert_eq!(session(&rows, "codex:t6")["match_basis"], "parent");
    assert_eq!(t2["transcript"]["status"], "zstd");
    assert_eq!(t2["transcript"]["inherited_lines"], 1);
    assert_eq!(t2["total"]["tokens"]["input"], 500);
    let t3s = session(&rows, "codex:t3");
    assert_eq!(t3s["transcript"]["status"], "missing");
    assert_eq!(t3s["total"], Value::Null);
    assert_eq!(t3s["db_tokens_used"], 999);
    let t4 = session(&rows, "codex:t4");
    assert_eq!(t4["match_basis"], "t3-link");

    let tb = session(&rows, "t3:T-b");
    assert_eq!(tb["t3"]["linked"][0], "codex:t1");
    assert_eq!(tb["active_ms"], 120000);
    assert_eq!(tb["total"], Value::Null);
    let tsub = session(&rows, "t3:thread:provider:codex:native-thread:t2");
    assert_eq!(tsub["role"], "subagent");
    assert_eq!(tsub["t3"]["link_basis"], "thread-ref");
    assert_eq!(tsub["wall_ms"], Value::Null);
    assert_eq!(tb["wall_ms"], 180000);
    let te = session(&rows, "t3:T-e");
    assert_eq!(te["t3"]["link_basis"], "none");

    let findings = read_jsonl(&out.join("findings.jsonl"));
    let has = |rule: &str, subject: &str| {
        findings
            .iter()
            .any(|f| f["rule"] == rule && f["subject"] == subject)
    };
    assert!(has("run-failed", "t3:T-e"));
    assert!(has("t3-unlinked", "t3:T-e"));
    assert!(has("run-interrupted", "t3:T-b"));
    assert!(has("transcript-missing", "codex:t3"));
    assert!(has("long-context-tier", "codex:t1"));
    assert!(!has("long-context-tier", "codex:t2"));

    let scan: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("scan.json")).unwrap()).unwrap();
    let cc = &scan["cross_checks"];
    assert_eq!(cc["t3_runs"]["equal"], true);
    assert_eq!(cc["t3_runs"]["sql"]["codex"]["completed"], 3);
    assert_eq!(cc["claude_dedup"]["naive"]["output"], 110);
    assert_eq!(cc["claude_dedup"]["dedup"]["output"], 60);
    assert_eq!(
        cc["codex_tokens_used"]["tokens_used_equals_last_counter"],
        4
    );
    assert_eq!(scan["coverage"]["t3"]["threads"], 5);
    assert_eq!(scan["coverage"]["t3"]["threads_linked"], 4);
    assert_eq!(scan["coverage"]["codex"]["rollouts"]["missing"], 1);
    assert_eq!(
        scan["coverage"]["codex"]["unselected_threads_with_project_dir_name_in_cwd"],
        0
    );

    // Report.
    let rep = Command::new(bin).arg("report").arg(&out).output().unwrap();
    assert_eq!(
        rep.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rep.stderr)
    );
    let md = String::from_utf8(rep.stdout).unwrap();
    assert!(md.contains("API-equivalent estimate"));
    assert!(md.contains("## Findings by rule"));
    assert!(
        md.contains("| codex / gpt-6.1-terra | 6 | 1 | 16.7% | $0.30 |"),
        "{md}"
    );
    assert!(md.contains("run-failed"));
    // T3 has one thread without runs: its turns and times are unknown, not 0.
    assert!(md.contains("| t3 | 5 | 0 | 6 (1 unknown) |"), "{md}");

    // Privacy: no message text, tool output or titles anywhere in the outputs.
    for name in ["sessions.jsonl", "findings.jsonl", "scan.json"] {
        let text = std::fs::read_to_string(out.join(name)).unwrap();
        for secret in [SECRET_PROMPT, SECRET_OUTPUT, SECRET_TITLE, "sleep 30"] {
            assert!(!text.contains(secret), "{name} leaks {secret}");
        }
    }
    assert!(!md.contains(SECRET_OUTPUT) && !md.contains(SECRET_TITLE));

    // A scan written before agentprof counted long-context requests has no
    // such fields: the report says they were not recorded, not that there
    // were none.
    fn strip(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.remove("long_context_requests");
                m.remove("long_context_usd");
                m.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let path = out.join("sessions.jsonl");
    let mut old = String::new();
    for mut row in read_jsonl(&path) {
        strip(&mut row);
        old.push_str(&serde_json::to_string(&row).unwrap());
        old.push('\n');
    }
    assert!(!old.contains("long_context_"));
    std::fs::write(&path, old).unwrap();
    let rep = Command::new(bin).arg("report").arg(&out).output().unwrap();
    assert_eq!(rep.status.code(), Some(0));
    let md = String::from_utf8(rep.stdout).unwrap();
    let lc = &md[md.find("## Long-context pricing").unwrap()..md.find("## Billing mode").unwrap()];
    assert!(lc.contains("Not recorded"), "{lc}");
    assert!(!lc.contains("| none |") && !lc.contains("| 0 |"), "{lc}");
    // A scan before 0.3.0 has no archive totals: the report says so.
    let mut sj = scan_json(&out);
    sj.as_object_mut().unwrap().remove("archive");
    std::fs::write(out.join("scan.json"), sj.to_string()).unwrap();
    let md = report(&out);
    assert!(
        md.contains("## Archive lookups\n\nNot recorded: this scan predates archive counts"),
        "{md}"
    );
}

#[test]
fn titles_only_with_flag_and_usage_errors_exit_2() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let claude = claude_tree(root);
    let out = root.join("out");
    let bin = env!("CARGO_BIN_EXE_agentprof");
    let res = Command::new(bin)
        .current_dir(root)
        .env("HOME", root.join(".fake-home"))
        .env_remove("COCKPIT_PATHS_CONFIG")
        .env_remove("COCKPIT_PATHS_LOCAL")
        .env_remove("BOARD_HOME")
        .env_remove("T3CODE_HOME")
        .args([
            "scan",
            "--project",
            "/work/proj",
            "--include-titles",
            "--timezone",
            "UTC",
        ])
        .arg("--out")
        .arg(&out)
        .arg("--claude-dir")
        .arg(&claude)
        .args([
            "--codex-db",
            "/nonexistent/a.sqlite",
            "--t3-db",
            "/nonexistent/b.sqlite",
        ])
        .args(["--billing-log", "/nonexistent/c.jsonl"])
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let rows = read_jsonl(&out.join("sessions.jsonl"));
    assert_eq!(session(&rows, "claude:s1")["title"], SECRET_TITLE);
    assert_eq!(session(&rows, "claude:s1")["billing"]["mode"], "unknown");

    let bad = Command::new(bin)
        .current_dir(root)
        .args(["scan", "--bogus"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let missing = Command::new(bin)
        .current_dir(root)
        .args(["report", "/nonexistent/dir"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
}

fn scan(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_agentprof"))
        .current_dir(root)
        .env("HOME", root.join(".fake-home"))
        .env_remove("COCKPIT_PATHS_CONFIG")
        .env_remove("COCKPIT_PATHS_LOCAL")
        .env_remove("BOARD_HOME")
        .env_remove("T3CODE_HOME")
        .arg("scan")
        .args(args)
        .args(["--timezone", "UTC", "--billing-log", "/nonexistent/c.jsonl"])
        .output()
        .unwrap()
}

/// `agentprof report` of a scan directory; it must exit 0.
fn report(out: &Path) -> String {
    let res = Command::new(env!("CARGO_BIN_EXE_agentprof"))
        .arg("report")
        .arg(out)
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    String::from_utf8(res.stdout).unwrap()
}

fn scan_json(out: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(out.join("scan.json")).unwrap()).unwrap()
}

#[test]
fn t3_without_the_project_is_absent_and_a_wrong_t3_project_exits_2() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let claude = claude_tree(root);
    let t3 = t3_db(root);
    let out = root.join("out");
    let common = |extra: &[&str]| {
        let mut v = vec![
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            claude.to_str().unwrap(),
            "--codex-db",
            "/nonexistent/a.sqlite",
            "--t3-db",
            t3.to_str().unwrap(),
        ];
        v.extend_from_slice(extra);
        v.into_iter().map(String::from).collect::<Vec<_>>()
    };
    let a = common(&["--project", "/work/no-t3-project"]);
    let res = scan(root, &a.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(
        res.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let cov = &scan_json(&out)["coverage"]["t3"];
    assert_eq!(cov["present"], false);
    assert!(cov["reason"].as_str().unwrap().contains("no T3 project"));

    let a = common(&["--project", "/work/proj", "--t3-project", "p-typo"]);
    let res = scan(root, &a.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(res.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&res.stderr).contains("T3 project p-typo not found"));
}

#[test]
fn relative_config_and_dotdot_project_resolve_to_the_real_root() {
    let tmp = tempfile::tempdir().unwrap();
    // Canonical, so the recorded cwd matches the process's working directory.
    let base = tmp.path().canonicalize().unwrap();
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::write(repo.join("research.toml"), "[agentprof]\nout = \"out\"\n").unwrap();
    let projects = base.join("claude");
    std::fs::create_dir_all(projects.join("-x")).unwrap();
    std::fs::write(
        projects.join("-x/s1.jsonl"),
        format!(
            r#"{{"type":"assistant","uuid":"a","requestId":"r","sessionId":"s1","cwd":"{}","timestamp":"2026-01-01T00:00:00Z","message":{{"id":"m","model":"claude-haiku-5-5","content":[],"usage":{{"input_tokens":1,"output_tokens":1}}}}}}
"#,
            repo.display()
        ),
    )
    .unwrap();
    let common = [
        "--claude-dir",
        projects.to_str().unwrap(),
        "--codex-db",
        "/nonexistent/a.sqlite",
        "--t3-db",
        "/nonexistent/b.sqlite",
    ];
    let mut a = vec!["--config", "research.toml"];
    a.extend_from_slice(&common);
    let res = scan(&repo, &a);
    assert_eq!(
        res.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let rows = read_jsonl(&repo.join("out/sessions.jsonl"));
    assert_eq!(rows.len(), 1);
    assert_ne!(scan_json(&repo.join("out"))["project"], "/");

    let out2 = base.join("out2");
    let mut a = vec!["--project", "..", "--out", out2.to_str().unwrap()];
    a.extend_from_slice(&common);
    let res = scan(&repo.join("sub"), &a);
    assert_eq!(res.status.code(), Some(0));
    assert_eq!(read_jsonl(&out2.join("sessions.jsonl")).len(), 1);
    assert!(!scan_json(&out2)["project"].as_str().unwrap().contains(".."));
}

/// One Claude tool call and its result, as two transcript lines.
fn tool_lines(n: u32, cwd: &Path, name: &str, input: &str, error: bool, result: &str) -> String {
    let cwd = cwd.display();
    format!(
        r#"{{"type":"assistant","uuid":"a{n}","requestId":"r{n}","sessionId":"s1","cwd":"{cwd}","timestamp":"2026-01-01T00:00:00Z","message":{{"id":"m{n}","model":"claude-haiku-5-5","content":[{{"type":"tool_use","id":"t{n}","name":"{name}","input":{input}}}],"usage":{{"input_tokens":1,"output_tokens":1}}}}}}
{{"type":"user","uuid":"u{n}","sessionId":"s1","cwd":"{cwd}","timestamp":"2026-01-01T00:00:01Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t{n}","is_error":{error},"content":"{result}"}}]}}}}
"#
    )
}

#[test]
fn archive_lookups_are_counted_under_the_configured_root() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let lab_only = "[agentprof]\nout = \"out\"\n\n[lab]\nfindings = \"x\"\n\n[lab.archive]\nstart = \"docs/research/START.md\"\nsealed = [\"docs/research/log-*.md\"]\n";
    std::fs::write(repo.join("research.toml"), lab_only).unwrap();
    let bash = |cmd: &str| format!(r#"{{"command":"{cmd}"}}"#);
    let archive = repo.join("docs/research");
    let transcript = [
        // Searches: one with no hit (exit 1), one behind a pipe, an open, an MCP call.
        tool_lines(
            1,
            &repo,
            "Bash",
            &bash("lab search 'reranker gain'"),
            true,
            "Exit code 1\\nno record matches",
        ),
        tool_lines(
            2,
            &repo,
            "Bash",
            &bash("lab archive find H164 | head -5"),
            false,
            "H164",
        ),
        tool_lines(3, &repo, "Bash", &bash("lab open DR041"), false, "text"),
        tool_lines(
            4,
            &repo,
            "mcp__lab__archive_related",
            r#"{"id":"DR041"}"#,
            false,
            "[]",
        ),
        // A failed search that is not a no-hit stays an error.
        tool_lines(
            5,
            &repo,
            "Bash",
            &bash("lab search"),
            true,
            "Exit code 2\\nusage",
        ),
        // Archive greps: a path under the root, the working directory, the Grep tool.
        tool_lines(
            6,
            &repo,
            "Bash",
            &bash("grep -rn 'gain' docs/research/followups | head"),
            false,
            "x",
        ),
        tool_lines(
            7,
            &archive,
            "Bash",
            &bash("rg -n gain; git grep gain -- history"),
            false,
            "x",
        ),
        tool_lines(
            8,
            &repo,
            "Grep",
            r#"{"pattern":"gain","path":"docs/research"}"#,
            false,
            "x",
        ),
        // Greps outside the root.
        tool_lines(
            9,
            &repo,
            "Bash",
            &bash("grep -rn gain src docs/other; rg docs/research/x.md src"),
            false,
            "x",
        ),
        tool_lines(
            10,
            &repo,
            "Grep",
            r#"{"pattern":"docs/research"}"#,
            false,
            "x",
        ),
        // Reads: two in the archive (a Read and a shell read), one outside.
        tool_lines(
            11,
            &repo,
            "Read",
            &format!(r#"{{"file_path":"{}/START.md"}}"#, archive.display()),
            false,
            "x",
        ),
        tool_lines(
            12,
            &repo,
            "Bash",
            &bash("cat docs/research/START.md"),
            false,
            "x",
        ),
        tool_lines(
            13,
            &repo,
            "Read",
            &format!(r#"{{"file_path":"{}/README.md"}}"#, repo.display()),
            false,
            "x",
        ),
    ]
    .concat();
    let projects = base.join("claude");
    std::fs::create_dir_all(projects.join("-x")).unwrap();
    std::fs::write(projects.join("-x/s1.jsonl"), transcript).unwrap();
    let common = [
        "--claude-dir",
        projects.to_str().unwrap(),
        "--codex-db",
        "/nonexistent/a.sqlite",
        "--t3-db",
        "/nonexistent/b.sqlite",
    ];
    let run = |extra: &[&str]| {
        let mut a = extra.to_vec();
        a.extend_from_slice(&common);
        let res = scan(&repo, &a);
        assert_eq!(
            res.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&res.stderr)
        );
        let rows = read_jsonl(&repo.join("out/sessions.jsonl"));
        assert_eq!(rows.len(), 1);
        (rows[0].clone(), scan_json(&repo.join("out")))
    };

    // The root is the directory of lab's archive start page.
    let (s, sj) = run(&[]);
    let a = &s["archive"];
    assert_eq!(a["searches"], 5);
    assert_eq!(
        (&a["opens"], &a["related"]),
        (&Value::from(1), &Value::from(1))
    );
    assert_eq!(a["no_hit_searches"], 1);
    assert_eq!(a["greps"], 4);
    assert_eq!(a["reads"], 2);
    assert_eq!(a["search_share"], 5.0 / 9.0);
    assert_eq!(a["grep_share"], 4.0 / 9.0);
    // The no-hit search is not a tool error; the usage error is.
    assert_eq!(s["tools"]["Bash"]["errors"], 1);
    assert_eq!(sj["archive"]["roots"], serde_json::json!(["docs/research"]));
    assert_eq!(
        sj["archive"]["roots_basis"],
        "directory of [lab.archive] start"
    );
    assert_eq!(sj["archive"]["greps"], 4);
    assert_eq!(sj["archive"]["searches"], 5);
    // The report shows the roots, the totals with both shares, and the
    // sessions with the most archive greps.
    let md = report(&repo.join("out"));
    assert!(
        md.contains(
            "## Archive lookups\n\nArchive roots: `docs/research` (from directory of [lab.archive] start)."
        ),
        "{md}"
    );
    assert!(md.contains(
        "| Sessions | searches | opens | related | no_hit_searches | greps | reads | search_share | grep_share |"
    ));
    assert!(
        md.contains("| 1 | 5 | 1 | 1 | 1 | 4 | 2 | 55.6% | 44.4% |"),
        "{md}"
    );
    assert!(md.contains("Top 10 sessions by archive greps:"), "{md}");
    assert!(
        md.contains("| `claude:s1` | main | 5 | 4 | 2 | 44.4% |"),
        "{md}"
    );

    // `[agentprof] archive_roots` replaces it; the flag replaces both.
    std::fs::write(
        repo.join("research.toml"),
        format!("{lab_only}\n[project]\n").replace(
            "out = \"out\"",
            "out = \"out\"\narchive_roots = [\"docs/other\", \"src/\"]",
        ),
    )
    .unwrap();
    let (s, sj) = run(&[]);
    assert_eq!(s["archive"]["greps"], 2);
    assert_eq!(s["archive"]["reads"], 0);
    assert_eq!(
        sj["archive"]["roots"],
        serde_json::json!(["docs/other", "src"])
    );
    let abs = archive.join("followups");
    let (s, sj) = run(&["--archive-root", abs.to_str().unwrap()]);
    assert_eq!(s["archive"]["greps"], 1);
    assert_eq!(sj["archive"]["roots_basis"], "--archive-root");

    // A root that no session grepped: the totals, and no top table.
    let empty = base.join("empty-archive");
    let (s, _) = run(&["--archive-root", empty.to_str().unwrap()]);
    assert_eq!(s["archive"]["greps"], 0);
    let md = report(&repo.join("out"));
    assert!(
        md.contains(
            "| 1 | 5 | 1 | 1 | 1 | 0 | 0 | 100.0% | 0.0% |\n\nNo session grepped the archive.\n"
        ),
        "{md}"
    );
    assert!(!md.contains("sessions by archive greps"), "{md}");

    // A start page in the project root makes the project the root; an
    // absolute root is written with the home directory hidden.
    std::fs::write(
        repo.join("research.toml"),
        "[agentprof]\nout = \"out\"\n[lab.archive]\nstart = \"START.md\"\n",
    )
    .unwrap();
    let (s, sj) = run(&[]);
    assert_eq!(sj["archive"]["roots"], serde_json::json!(["."]));
    assert_eq!(s["archive"]["reads"], 3);

    // Without a root the searches are counted and the rest is unknown.
    std::fs::write(repo.join("research.toml"), "[agentprof]\nout = \"out\"\n").unwrap();
    let (s, sj) = run(&[]);
    assert_eq!(s["archive"]["searches"], 5);
    assert!(s["archive"]["greps"].is_null());
    assert!(s["archive"]["reads"].is_null());
    assert!(s["archive"]["search_share"].is_null());
    assert!(sj["archive"]["greps"].is_null());
    assert_eq!(sj["archive"]["roots_basis"], "none");
    // The report then shows the searches only and says that no root is set.
    let md = report(&repo.join("out"));
    let section = md
        .split("## Archive lookups\n\n")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    assert!(section.starts_with("No archive root is set,"), "{section}");
    assert!(
        section.contains(
            "| Sessions | searches | opens | related | no_hit_searches |\n|---:|---:|---:|---:|---:|\n| 1 | 5 | 1 | 1 | 1 |\n"
        ),
        "{section}"
    );
    assert!(
        !section.contains("greps |") && !section.contains("Top "),
        "{section}"
    );
}

/// A Codex rollout file name in the session directories' scheme.
fn rollout_file(dir: &Path, day: &str, thread: &str, seg: Option<&str>) -> PathBuf {
    let name = match seg {
        Some(s) => format!("rollout-{day}T00-00-00-{thread}_{s}.jsonl"),
        None => format!("rollout-{day}T00-00-00-{thread}.jsonl"),
    };
    dir.join(name)
}

fn meta_line(id: &str, extra: &str) -> String {
    format!(
        r#"{{"timestamp":"2026-01-02T00:00:00Z","type":"session_meta","ordinal":0,"payload":{{"id":"{id}"{extra}}}}}"#
    )
}

#[test]
fn damaged_inputs_segments_forks_and_nested_subagents() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Claude: one transcript with an invalid UTF-8 line, a nested subagent
    // (started by another subagent), and an unreadable transcript.
    let projects = root.join("claude");
    let dir = projects.join("-work-proj");
    std::fs::create_dir_all(dir.join("s1/subagents")).unwrap();
    let mut main = br#"{"type":"user","uuid":"u1","sessionId":"s1","cwd":"/work/proj","timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"go"}}
{"type":"assistant","uuid":"a1","requestId":"r1","sessionId":"s1","cwd":"/work/proj","timestamp":"2026-01-01T00:00:02Z","message":{"id":"m1","model":"claude-haiku-5-5","content":[{"type":"tool_use","id":"tu1","name":"Agent","input":{}}],"usage":{"input_tokens":1,"output_tokens":1}}}
"#
    .to_vec();
    main.extend_from_slice(b"{\"type\":\"user\",\"x\":\"\xff\"}\n");
    std::fs::write(dir.join("s1.jsonl"), main).unwrap();
    std::fs::write(
        dir.join("s1/subagents/agent-a1.jsonl"),
        r#"{"type":"assistant","uuid":"b1","requestId":"r2","sessionId":"s1","isSidechain":true,"cwd":"/work/proj","timestamp":"2026-01-01T00:00:03Z","message":{"id":"m2","model":"claude-haiku-5-5","content":[{"type":"tool_use","id":"tu2","name":"Agent","input":{}}],"usage":{"input_tokens":1,"output_tokens":1}}}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("s1/subagents/agent-a1.meta.json"),
        r#"{"agentType":"x","toolUseId":"tu1"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("s1/subagents/agent-a2.jsonl"),
        r#"{"type":"assistant","uuid":"c1","requestId":"r3","sessionId":"s1","isSidechain":true,"cwd":"/work/proj","timestamp":"2026-01-01T00:00:04Z","message":{"id":"m3","model":"claude-haiku-5-5","content":[],"usage":{"input_tokens":1,"output_tokens":1}}}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("s1/subagents/agent-a2.meta.json"),
        r#"{"agentType":"x","toolUseId":"tu2"}"#,
    )
    .unwrap();
    let locked = dir.join("s7.jsonl");
    std::fs::write(&locked, "{}\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    let locked_unreadable = std::fs::read(&locked).is_err();

    // Codex: a thread in two segments, a truncated rollout, and forks.
    let sessions = root.join("codex/sessions/2026/01/02");
    std::fs::create_dir_all(&sessions).unwrap();
    let archive = root.join("codex/archived");
    std::fs::create_dir_all(&archive).unwrap();
    let seg1 = rollout_file(&sessions, "2026-01-01", "tS", None);
    let seg2 = rollout_file(&sessions, "2026-01-02", "tS", Some("sB"));
    std::fs::write(
        &seg1,
        [
            meta_line("tS", ""),
            token_count("2026-01-01T00:00:01Z", 1, (1000, 100), (1000, 100)),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    std::fs::write(
        &seg2,
        [
            meta_line("tS", ""),
            token_count("2026-01-02T00:00:01Z", 1, (1500, 150), (500, 50)),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    let damaged = rollout_file(&sessions, "2026-01-02", "tD", None);
    let body: String = (1..300u64)
        .map(|i| token_count("2026-01-02T00:00:01Z", i, (100 * i, 10 * i), (100, 10)) + "\n")
        .collect();
    let z = zstd::encode_all(body.as_bytes(), 3).unwrap();
    let damaged_zst = PathBuf::from(format!("{}.zst", damaged.display()));
    std::fs::write(&damaged_zst, &z[..z.len() / 2]).unwrap();
    // Forks of tS: one whose start is tS's first counter (verified), one
    // whose first snapshot replays tS's last counter.
    let fv = rollout_file(&sessions, "2026-01-02", "tFv", None);
    std::fs::write(
        &fv,
        [
            meta_line("tFv", r#","forked_from_id":"tS""#),
            token_count("2026-01-02T00:00:05Z", 1, (1200, 110), (200, 10)),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    let fr = rollout_file(&sessions, "2026-01-02", "tFr", None);
    std::fs::write(
        &fr,
        [
            meta_line("tFr", r#","forked_from_id":"tS""#),
            token_count("2026-01-02T00:00:05Z", 1, (1500, 150), (500, 50)),
            token_count("2026-01-02T00:00:06Z", 2, (1600, 160), (100, 10)),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    let db = root.join("codex/state_5.sqlite");
    let c = Connection::open(&db).unwrap();
    c.execute_batch(
        "create table threads (id text primary key, rollout_path text, created_at integer, updated_at integer,
            created_at_ms integer, updated_at_ms integer, source text, cwd text, title text, tokens_used integer,
            archived integer, model text, reasoning_effort text);",
    )
    .unwrap();
    for (id, path, tokens) in [
        ("tS", &seg2, 1650),
        ("tD", &damaged, 32_890),
        ("tFv", &fv, 1310),
        ("tFr", &fr, 1760),
    ] {
        c.execute(
            "insert into threads values (?1, ?2, 1767225600, 1767225700, null, null, 'vscode', '/work/proj', null, ?3, 0, 'gpt-6.1-terra', 'medium')",
            params![id, path.to_str().unwrap(), tokens],
        )
        .unwrap();
    }
    drop(c);

    let out = root.join("out");
    let res = scan(
        root,
        &[
            "--project",
            "/work/proj",
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            projects.to_str().unwrap(),
            "--codex-db",
            db.to_str().unwrap(),
            "--codex-sessions",
            root.join("codex/sessions").to_str().unwrap(),
            "--codex-archive",
            archive.to_str().unwrap(),
            "--t3-db",
            "/nonexistent/b.sqlite",
        ],
    );
    // The replayed fork is an error finding: exit 1, outputs written.
    assert_eq!(
        res.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let rows = read_jsonl(&out.join("sessions.jsonl"));
    let scan = scan_json(&out);
    let cc = &scan["coverage"]["claude"];
    assert_eq!(cc["invalid_utf8_lines"], 1);
    if locked_unreadable {
        assert_eq!(cc["unreadable_files"], 1);
    }
    assert_eq!(cc["subagent_parent_nested"], 1);
    assert_eq!(cc["subagent_parent_mismatch"], 0);
    assert_eq!(session(&rows, "claude:s1")["transcript"]["bad_lines"], 1);
    assert_eq!(
        session(&rows, "claude:s1/agent-a2")["parent_id"],
        "s1/agent-a1"
    );

    let ts = session(&rows, "codex:tS");
    assert_eq!(ts["total"]["tokens"]["input"], 1500);
    assert_eq!(ts["untracked_tokens"], 0);
    assert_eq!(ts["transcript"]["segments"].as_array().unwrap().len(), 2);
    let td = session(&rows, "codex:tD");
    assert_eq!(td["transcript"]["status"], "damaged");
    assert_eq!(td["total"], Value::Null);
    let cx = &scan["coverage"]["codex"];
    assert_eq!(cx["threads_with_several_segments"], 1);
    assert_eq!(cx["fork_baselines"]["verified"], 1);
    assert_eq!(cx["fork_baselines"]["replayed"], 1);
    assert_eq!(cx["rollouts"]["damaged"], 1);
    let chk = &scan["cross_checks"]["codex_tokens_used"];
    assert_eq!(chk["threads_compared"], 3);
    assert_eq!(chk["tokens_used_equals_last_counter"], 3);
    assert_eq!(
        chk["own_plus_inherited_plus_untracked_minus_rewound_equals_last"],
        true
    );

    let findings = read_jsonl(&out.join("findings.jsonl"));
    let rule = |r: &str, subj: &str| {
        findings
            .iter()
            .find(|f| f["rule"] == r && f["subject"] == subj)
            .cloned()
    };
    assert!(rule("transcript-damaged", "codex:tD").is_some());
    assert_eq!(
        rule("fork-baseline", "codex:tFr").unwrap()["severity"],
        "error"
    );
    assert!(rule("fork-baseline", "codex:tFv").is_none());
    // Evidence names the segment holding the line, relative to that file.
    for f in &findings {
        for e in f["evidence"].as_array().unwrap() {
            assert!(!e["path"].as_str().unwrap().is_empty());
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn report_rejects_other_schema_majors_and_survives_a_closed_pipe() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let claude = claude_tree(root);
    let out = root.join("out");
    let res = scan(
        root,
        &[
            "--project",
            "/work/proj",
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            claude.to_str().unwrap(),
            "--codex-db",
            "/nonexistent/a.sqlite",
            "--t3-db",
            "/nonexistent/b.sqlite",
        ],
    );
    assert_eq!(res.status.code(), Some(0));
    let bin = env!("CARGO_BIN_EXE_agentprof");

    // stdout whose reader is already gone.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let st = Command::new(bin)
        .arg("report")
        .arg(&out)
        .stdout(writer)
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(st.status.code(), Some(0));
    assert!(
        st.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );

    // A later minor version is read; another major is refused.
    let path = out.join("sessions.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replacen("rf.session/1", "rf.session/1.1", 1)).unwrap();
    let ok = Command::new(bin).arg("report").arg(&out).output().unwrap();
    assert_eq!(ok.status.code(), Some(0));
    std::fs::write(&path, text.replacen("rf.session/1", "rf.session/2", 1)).unwrap();
    let bad = Command::new(bin).arg("report").arg(&out).output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        err.contains("sessions.jsonl:1") && err.contains("rf.session/2"),
        "{err}"
    );

    // Files from different scans (here: one session fewer) are refused.
    let first = text.lines().next().unwrap();
    std::fs::write(&path, format!("{first}\n")).unwrap();
    let mixed = Command::new(bin).arg("report").arg(&out).output().unwrap();
    assert_eq!(mixed.status.code(), Some(2));
    let err = String::from_utf8_lossy(&mixed.stderr);
    assert!(err.contains("different scans"), "{err}");
}

/// A `thread:subagent:<hash>` child thread names its native subagent only in
/// its `forkedFrom` node; a model without a price row is counted as unpriced.
#[test]
fn native_subagent_thread_links_by_its_fork_node_and_unpriced_requests_are_counted() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let claude = claude_tree(root);
    std::fs::write(
        claude.join("-work-proj/s2.jsonl"),
        r#"{"type":"assistant","uuid":"c1","requestId":"q1","sessionId":"s2","cwd":"/work/proj","timestamp":"2026-01-05T00:00:00Z","message":{"id":"n1","model":"claude-nonesuch-9","content":[],"usage":{"input_tokens":5,"output_tokens":1}}}
{"type":"assistant","uuid":"c2","requestId":"q2","sessionId":"s2","cwd":"/work/proj","timestamp":"2026-01-05T00:00:01Z","message":{"id":"n2","model":"claude-fable-5-2","content":[],"usage":{"input_tokens":1000000,"output_tokens":0}}}
"#,
    )
    .unwrap();
    let t3 = t3_db(root);
    let c = Connection::open(&t3).unwrap();
    let child = |id: &str, agent: &str| {
        let payload = format!(
            r#"{{"lineage":{{"parentThreadId":"T-a","relationshipToParent":"subagent"}},"forkedFrom":{{"type":"node","nodeId":"node:provider:claudeAgent:native-item:task%3A{agent}"}}}}"#
        );
        c.execute(
            "insert into orchestration_v2_projection_threads values (?1, 'p1', 't', 'claudeAgent', '2026-01-01T00:00:05Z', '2026-01-01T00:00:06Z', null, null, ?2)",
            params![id, payload],
        )
        .unwrap();
    };
    child("thread:subagent:0123456789abcdef", "a7");
    child("thread:subagent:fedcba9876543210", "gone1");
    // A user's fork at the same node, and payloads of an unexpected shape:
    // none links, and the lineage of the last one is still read.
    for (id, payload) in [
        (
            "T-fork",
            r#"{"lineage":{"parentThreadId":"T-a","relationshipToParent":"fork"},"forkedFrom":{"type":"node","nodeId":"node:provider:claudeAgent:native-item:task%3Aa7"}}"#,
        ),
        (
            "T-odd",
            r#"{"lineage":{"parentThreadId":"T-a","relationshipToParent":"subagent"},"forkedFrom":"T-a"}"#,
        ),
    ] {
        c.execute(
            "insert into orchestration_v2_projection_threads values (?1, 'p1', 't', 'claudeAgent', '2026-01-01T00:00:05Z', '2026-01-01T00:00:06Z', null, null, ?2)",
            params![id, payload],
        )
        .unwrap();
    }
    drop(c);
    let out = root.join("out");
    let res = scan(
        root,
        &[
            "--project",
            "/work/proj",
            "--claude-dir",
            claude.to_str().unwrap(),
            "--codex-db",
            "/nonexistent/state.sqlite",
            "--t3-db",
            t3.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert_eq!(
        res.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    let rows = read_jsonl(&out.join("sessions.jsonl"));
    let linked = session(&rows, "t3:thread:subagent:0123456789abcdef");
    assert_eq!(linked["t3"]["link_basis"], "agent-ref");
    assert_eq!(linked["t3"]["linked"], json!(["claude:s1/agent-a7"]));
    let lost = session(&rows, "t3:thread:subagent:fedcba9876543210");
    assert_eq!(lost["t3"]["link_basis"], "none");
    assert_eq!(
        lost["t3"]["unresolved_links"],
        json!(["claude:agent-gone1"])
    );

    let findings = read_jsonl(&out.join("findings.jsonl"));
    let unlinked = |subject: &str| {
        findings
            .iter()
            .find(|f| f["rule"] == "t3-unlinked" && f["subject"] == subject)
            .cloned()
    };
    assert!(unlinked("t3:thread:subagent:0123456789abcdef").is_none());
    let f = unlinked("t3:thread:subagent:fedcba9876543210").unwrap();
    assert_eq!(f["data"]["cause"], "native-session-not-found");
    assert!(
        f["message"]
            .as_str()
            .unwrap()
            .contains("claude:agent-gone1")
    );
    assert_eq!(unlinked("t3:T-e").unwrap()["data"]["cause"], "no-reference");
    for t in ["t3:T-fork", "t3:T-odd"] {
        assert_eq!(
            unlinked(t).unwrap()["data"]["cause"],
            "no-runs-no-reference",
            "{t}"
        );
    }
    assert_eq!(session(&rows, "t3:T-odd")["role"], "subagent");

    // One request of s2 has no price row; the other is priced from the
    // claude-fable-5-2 row: 1M input tokens at 8 USD.
    let s2 = session(&rows, "claude:s2");
    assert_eq!(s2["cost"]["usd"], Value::Null);
    assert_eq!(s2["cost"]["priced_usd"], 8.0);
    assert_eq!(s2["cost"]["unpriced_models"], json!(["claude-nonesuch-9"]));
    let cost = &scan_json(&out)["cost"];
    assert_eq!(cost["unpriced_requests"], 1);
    assert_eq!(cost["unpriced_sessions"], 1);
    assert_eq!(
        cost["unpriced_requests_by_model"],
        json!({"claude-nonesuch-9": 1})
    );
    let text = String::from_utf8(res.stdout).unwrap();
    let requests = cost["requests"].as_u64().unwrap();
    assert!(
        text.contains(&format!(
            "  unpriced: 1 of {requests} request(s) in 1 session(s) have no cost (claude-nonesuch-9 1)"
        )),
        "{text}"
    );
}

#[test]
fn antigravity_transcripts_child_subagents_and_rotated_turn_items_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ag_dir = root.join("antigravity");
    let brain = ag_dir.join("deadbeef/antigravity-acp/brain");
    let write_tr = |uuid: &str, body: &str| {
        let p = brain
            .join(uuid)
            .join(".system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    };

    let u_main = "11111111-1111-1111-1111-111111111111";
    let u_child = "ffffffff-2222-2222-2222-222222222222";
    let u_orphan = "33333333-3333-3333-3333-333333333333";
    // Sorts lexicographically BEFORE u_child to verify parent-before-child ordering.
    let u_grand = "00000000-4444-4444-4444-444444444444";
    let u_rot = "55555555-5555-5555-5555-555555555555";
    let u_sub_rot = "66666666-6666-6666-6666-666666666666";
    let u_gone = "77777777-7777-7777-7777-777777777777";
    let u_multi_rot = "88888888-8888-8888-8888-888888888888";

    // Main transcript with tokens, checkpoint, archive lookup, error, and two child subagents.
    let main_tr = [
        format!(
            r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-30T09:00:00Z","content":"{SECRET_PROMPT}"}}"#
        ),
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-30T09:00:02Z","model":"gemini-4-neon-high","input_tokens":2000,"cache_read_tokens":10000,"output_tokens":300,"tool_calls":[{"name":"read_file","args":{"Path":"\"/work/proj/docs/research/START.md\"","StartLine":"1","EndLine":"20"}},{"name":"run_command","args":{"CommandLine":"\"lab search nothing\""}},{"name":"invoke_subagent","args":{"TypeName":"\"self\"","Role":"\"Diff Reviewer\""}},{"name":"invoke_subagent","args":{"TypeName":"\"research\"","Role":"\"Scout\""}}]}"#.to_string(),
        format!(
            r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:03Z","content":"Created At: 2026-11-30T09:00:02Z\nCompleted At: 2026-11-30T09:00:03Z\n{SECRET_OUTPUT}"}}"#
        ),
        r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:04Z","content":"Created At: 2026-11-30T09:00:03Z\nCompleted At: 2026-11-30T09:00:04Z\nCommand exited with code 1.\n\nno match"}"#.to_string(),
        format!(
            r#"{{"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:05Z","content":"Created At: 2026-11-30T09:00:04Z\nCompleted At: 2026-11-30T09:00:05Z\nCreated the following subagent:\n{{\n  \"conversationId\": \"{u_child}\"\n}}\n"}}"#
        ),
        format!(
            r#"{{"step_index":5,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:06Z","content":"Created At: 2026-11-30T09:00:05Z\nCompleted At: 2026-11-30T09:00:06Z\nCreated the following subagent:\n{{\n  \"conversationId\": \"{u_orphan}\"\n}}\n"}}"#
        ),
        r##"{"step_index":6,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-11-30T09:00:10Z","input_tokens":500,"cache_read_tokens":15000,"output_tokens":100,"content":"# Resuming"}"##.to_string(),
        r#"{"step_index":7,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","created_at":"2026-11-30T09:00:11Z","error":"API error (attempt 1): transport error (Unavailable, HTTP 503): No capacity"}"#.to_string(),
    ]
    .join("\n")
        + "\n";
    write_tr(u_main, &main_tr);

    // Child 1 (also mirrored in T3 thread:subagent:agsub1) spawns grandchild u_grand.
    let child_tr = [
        r#"{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-30T09:00:05Z","content":"review diff"}"#.to_string(),
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-30T09:00:07Z","model":"gemini-4-neon-high","input_tokens":500,"cache_read_tokens":1000,"output_tokens":50,"tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"\"self\"","Role":"\"Nested\""}}]}"#.to_string(),
        format!(
            r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-30T09:00:08Z","content":"Created At: 2026-11-30T09:00:07Z\nCompleted At: 2026-11-30T09:00:08Z\nCreated the following subagent:\n{{\n  \"conversationId\": \"{u_grand}\"\n}}\n"}}"#
        ),
    ]
    .join("\n")
        + "\n";
    write_tr(u_child, &child_tr);

    // Orphan child (not mirrored in T3) and grandchild.
    let small_tr = r#"{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-30T09:00:06Z","content":"work"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-30T09:00:09Z","model":"gemini-4-neon-high","input_tokens":300,"cache_read_tokens":0,"output_tokens":20,"tool_calls":[]}
"#;
    write_tr(u_orphan, small_tr);
    write_tr(u_grand, small_tr);

    // Build T3 SQLite DB including orchestration_v2_projection_turn_items.
    let db = root.join("t3/statev2.sqlite");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let c = Connection::open(&db).unwrap();
    c.execute_batch(
        "create table projection_projects (project_id text, title text, workspace_root text, deleted_at text);
         create table orchestration_v2_projection_threads (thread_id text, project_id text, title text, default_provider text,
            created_at text, updated_at text, archived_at text, deleted_at text, payload_json text);
         create table orchestration_v2_projection_runs (run_id text, thread_id text, ordinal integer, provider text, status text, payload_json text);
         create table orchestration_v2_projection_provider_threads (provider_thread_id text, thread_id text, payload_json text);
         create table orchestration_v2_projection_provider_turns (provider_turn_id text, thread_id text, payload_json text);
         create table orchestration_v2_projection_turn_items (turn_item_id text primary key, thread_id text not null, run_id text, node_id text,
            provider_thread_id text, provider_turn_id text, parent_item_id text, ordinal integer not null, type text not null,
            status text not null, updated_at text not null, payload_json text not null);
         insert into projection_projects values ('p1', 'Proj', '/work/proj', null);",
    )
    .unwrap();

    let ins_thread = |id: &str, payload: &str| {
        c.execute(
            "insert into orchestration_v2_projection_threads values (?1, 'p1', ?2, 'antigravity', '2026-11-30T09:00:00Z', '2026-11-30T09:10:00Z', null, null, ?3)",
            params![id, SECRET_TITLE, payload],
        )
        .unwrap();
    };
    let ins_run = |thread: &str, start: &str, end: &str| {
        let payload = format!(
            r#"{{"modelSelection":{{"model":"gemini-4-neon","options":[{{"id":"thought_level","value":"high"}}]}},"startedAt":"{start}","completedAt":"{end}"}}"#
        );
        c.execute(
            "insert into orchestration_v2_projection_runs values (?1, ?2, 1, 'antigravity', 'completed', ?3)",
            params![format!("run:{thread}:1"), thread, payload],
        )
        .unwrap();
    };
    let ins_pt = |thread: &str, native: &str| {
        let payload = format!(
            r#"{{"nativeThreadRef":{{"driver":"antigravity","nativeId":"{native}","strength":"strong"}}}}"#
        );
        c.execute(
            "insert into orchestration_v2_projection_provider_threads values (?1, ?2, ?3)",
            params![
                format!("provider-thread:provider:antigravity:native-thread:pending%3A{thread}"),
                thread,
                payload
            ],
        )
        .unwrap();
    };
    let ins_ti = |tiid: &str,
                  thread: &str,
                  ord: i64,
                  kind: &str,
                  status: &str,
                  ts: &str,
                  payload: &str| {
        c.execute(
            "insert into orchestration_v2_projection_turn_items values (?1, ?2, null, null, null, null, null, ?3, ?4, ?5, ?6, ?7)",
            params![tiid, thread, ord, kind, status, ts, payload],
        )
        .unwrap();
    };

    // 1. Live main thread.
    ins_thread("T-ag-live", "{}");
    ins_pt("T-ag-live", u_main);
    ins_run("T-ag-live", "2026-11-30T09:00:00Z", "2026-11-30T09:00:15Z");

    // 2. Live subagent mirror thread (linked via :transcript:<u_child> in turn_items),
    //    plus a T3 mirror for grandchild u_grand whose UUID sorts before u_child.
    ins_thread(
        "thread:subagent:agsub1",
        r#"{"lineage":{"parentThreadId":"T-ag-live","relationshipToParent":"subagent"},"creationSource":"provider"}"#,
    );
    ins_ti(
        &format!(
            "turn-item:provider:antigravity:native-item:provider-instance%3Aantigravity%3A{u_main}%3Acall_1%3Atranscript%3A{u_child}%3Astep%3A1%3Atool%3A0"
        ),
        "thread:subagent:agsub1",
        1,
        "dynamic_tool",
        "completed",
        "2026-11-30T09:00:07Z",
        r#"{"startedAt":"2026-11-30T09:00:06Z","completedAt":"2026-11-30T09:00:07Z","toolName":"Read","input":{"Path":"/work/proj/README.md"},"output":"ok"}"#,
    );
    ins_thread(
        "thread:subagent:aggrand",
        r#"{"lineage":{"parentThreadId":"thread:subagent:agsub1","relationshipToParent":"subagent"},"creationSource":"provider"}"#,
    );
    ins_ti(
        &format!(
            "turn-item:provider:antigravity:native-item:provider-instance%3Aantigravity%3A{u_child}%3Acall_9%3Atranscript%3A{u_grand}%3Astep%3A1%3Atool%3A0"
        ),
        "thread:subagent:aggrand",
        1,
        "dynamic_tool",
        "completed",
        "2026-11-30T09:00:09Z",
        r#"{"startedAt":"2026-11-30T09:00:08Z","completedAt":"2026-11-30T09:00:09Z","toolName":"Read","input":{"Path":"/work/proj/README.md"},"output":"ok"}"#,
    );

    // Multi-session T3 thread: one live session (u_main) + one rotated session (u_multi_rot).
    // The rotated session's fallback must load only items scoped to u_multi_rot, never u_main's.
    ins_pt("T-ag-live", u_multi_rot);
    c.execute(
        "insert into orchestration_v2_projection_turn_items values (?1, 'T-ag-live', null, null, null, ?2, null, 1, 'command_execution', 'completed', '2026-11-30T09:00:03Z', ?3)",
        params![
            format!("turn-item:provider:antigravity:native-item:provider-instance%3Aantigravity%3A{u_main}%3Atool%3Ac1"),
            format!("provider-turn:provider:antigravity:native-turn:provider-instance%3Aantigravity%3A{u_main}%3Aturn%3A1"),
            r#"{"startedAt":"2026-11-30T09:00:02Z","completedAt":"2026-11-30T09:00:03Z","input":"echo live","output":"Command exited with code 0.\nlive"}"#,
        ],
    )
    .unwrap();
    c.execute(
        "insert into orchestration_v2_projection_turn_items values (?1, 'T-ag-live', null, null, null, ?2, null, 2, 'command_execution', 'completed', '2026-11-29T09:00:03Z', ?3)",
        params![
            format!("turn-item:provider:antigravity:native-item:provider-instance%3Aantigravity%3A{u_multi_rot}%3Atool%3Ac2"),
            format!("provider-turn:provider:antigravity:native-turn:provider-instance%3Aantigravity%3A{u_multi_rot}%3Aturn%3A1"),
            r#"{"startedAt":"2026-11-29T09:00:02Z","completedAt":"2026-11-29T09:00:03Z","input":"echo rotated","output":"Command exited with code 0.\nrotated"}"#,
        ],
    )
    .unwrap();

    // 3. Rotated main thread (no transcript.jsonl on disk; reconstructed from turn_items).
    ins_thread("T-ag-rot", "{}");
    ins_pt("T-ag-rot", u_rot);
    ins_run("T-ag-rot", "2026-11-28T10:00:00Z", "2026-11-28T10:01:00Z");
    ins_ti(
        "ti-rot-1",
        "T-ag-rot",
        1,
        "user_message",
        "completed",
        "2026-11-28T10:00:00Z",
        &format!(
            r#"{{"startedAt":"2026-11-28T10:00:00Z","completedAt":"2026-11-28T10:00:00Z","text":"{SECRET_PROMPT}"}}"#
        ),
    );
    ins_ti(
        "ti-rot-2",
        "T-ag-rot",
        2,
        "dynamic_tool",
        "completed",
        "2026-11-28T10:00:02Z",
        &format!(
            r#"{{"startedAt":"2026-11-28T10:00:01Z","completedAt":"2026-11-28T10:00:02Z","toolName":"Read","input":{{"Path":"/work/proj/docs/research/START.md"}},"output":"{SECRET_OUTPUT}"}}"#
        ),
    );
    // 4 identical commands -> repeated-command finding citing the SQLite turn item.
    for k in 0..4 {
        ins_ti(
            &format!("ti-rot-cmd-{k}"),
            "T-ag-rot",
            10 + k,
            "command_execution",
            "completed",
            "2026-11-28T10:00:10Z",
            r#"{"startedAt":"2026-11-28T10:00:09Z","completedAt":"2026-11-28T10:00:10Z","input":"cargo check","output":"Command exited with code 0.\nok"}"#,
        );
    }
    ins_ti(
        "ti-rot-comp",
        "T-ag-rot",
        20,
        "compaction",
        "completed",
        "2026-11-28T10:00:20Z",
        r#"{"startedAt":"2026-11-28T10:00:19Z","completedAt":"2026-11-28T10:00:20Z"}"#,
    );

    // 4. Rotated subagent thread (no transcript.jsonl on disk; reconstructed from turn_items).
    ins_thread(
        "thread:subagent:agsub-rot",
        r#"{"lineage":{"parentThreadId":"T-ag-rot","relationshipToParent":"subagent"},"creationSource":"provider"}"#,
    );
    ins_ti(
        &format!(
            "turn-item:provider:antigravity:native-item:provider-instance%3Aantigravity%3A{u_rot}%3Acall_2%3Atranscript%3A{u_sub_rot}%3Astep%3A1%3Atool%3A0"
        ),
        "thread:subagent:agsub-rot",
        1,
        "command_execution",
        "failed",
        "2026-11-28T10:00:30Z",
        r#"{"startedAt":"2026-11-28T10:00:25Z","completedAt":"2026-11-28T10:00:30Z","input":"cargo test","output":"Command exited with code 101.\nfailed"}"#,
    );

    // 5. Missing thread with NO transcript.jsonl and NO turn_items -> stays t3-unlinked.
    ins_thread("T-ag-gone", "{}");
    ins_pt("T-ag-gone", u_gone);
    ins_run("T-ag-gone", "2026-11-27T10:00:00Z", "2026-11-27T10:00:05Z");
    drop(c);

    let out = root.join("out");
    let res = scan(
        root,
        &[
            "--project",
            "/work/proj",
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--t3-db",
            db.to_str().unwrap(),
            "--antigravity-dir",
            ag_dir.to_str().unwrap(),
            "--archive-root",
            "docs/research",
        ],
    );
    assert_eq!(
        res.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );

    let rows = read_jsonl(&out.join("sessions.jsonl"));
    // Verify live Antigravity sessions (main + 3 subagents: child1, orphan, grandchild).
    let s_main = session(&rows, &format!("antigravity:{u_main}"));
    assert_eq!(s_main["role"], "main");
    assert_eq!(s_main["match_basis"], "t3-link");
    assert_eq!(s_main["t3_thread_id"], "T-ag-live");
    assert_eq!(s_main["t3_link"], "thread-ref");
    assert_eq!(s_main["total"]["requests"], 2);
    assert_eq!(s_main["total"]["tokens"]["input"], 2500);
    assert_eq!(s_main["total"]["tokens"]["cache_read"], 25_000);
    assert_eq!(s_main["total"]["tokens"]["output"], 400);
    assert_eq!(s_main["compactions"]["count"], 1);
    assert_eq!(s_main["api_errors"]["http_503"], 1);
    assert_eq!(s_main["tools"]["run_command"]["errors"], 0);
    assert_eq!(s_main["archive"]["no_hit_searches"], 1);
    assert_eq!(s_main["archive"]["reads"], 1);

    // Child 1 is linked from T3 AND enriched by parent invoke_subagent, emitted once.
    let child_count = rows
        .iter()
        .filter(|s| s["source"] == "antigravity" && s["id"] == u_child)
        .count();
    assert_eq!(child_count, 1);
    let s_child = session(&rows, &format!("antigravity:{u_child}"));
    assert_eq!(s_child["role"], "subagent");
    assert_eq!(s_child["parent_id"], u_main);
    assert_eq!(s_child["spawn"]["mechanism"], "antigravity-subagent");
    assert_eq!(s_child["spawn"]["agent_type"], "self");
    assert_eq!(s_child["spawn"]["depth"], 1);
    assert_eq!(s_child["t3_thread_id"], "thread:subagent:agsub1");
    assert_eq!(s_child["t3_link"], "agent-ref");

    // Orphan child and grandchild discovered via parent invoke_subagent recursion.
    let s_orphan = session(&rows, &format!("antigravity:{u_orphan}"));
    assert_eq!(s_orphan["match_basis"], "parent");
    assert_eq!(s_orphan["role"], "subagent");
    assert_eq!(s_orphan["parent_id"], u_main);
    assert_eq!(s_orphan["spawn"]["agent_type"], "research");
    assert_eq!(s_orphan["spawn"]["depth"], 1);

    let s_grand = session(&rows, &format!("antigravity:{u_grand}"));
    // T3-seeded grandchild whose UUID sorts before its parent still gets depth 2 and agent_type.
    assert_eq!(s_grand["match_basis"], "t3-link");
    assert_eq!(s_grand["role"], "subagent");
    assert_eq!(s_grand["parent_id"], u_child);
    assert_eq!(s_grand["spawn"]["agent_type"], "self");
    assert_eq!(s_grand["spawn"]["depth"], 2);

    // Multi-session rotated fallback counts only its own scoped turn item (1 command, not 2).
    let s_multi_rot = session(&rows, &format!("antigravity:{u_multi_rot}"));
    assert_eq!(s_multi_rot["transcript"]["status"], "turn-items");
    assert_eq!(s_multi_rot["tools"]["run_command"]["calls"], 1);

    // Rotated main and subagent sessions reconstructed from turn_items.
    let s_rot = session(&rows, &format!("antigravity:{u_rot}"));
    assert_eq!(s_rot["transcript"]["status"], "turn-items");
    assert_eq!(s_rot["total"], Value::Null);
    assert_eq!(s_rot["t3_thread_id"], "T-ag-rot");
    assert_eq!(s_rot["t3_link"], "turn-items");
    assert_eq!(s_rot["tools"]["run_command"]["calls"], 4);
    assert_eq!(s_rot["compactions"]["count"], 1);
    assert_eq!(s_rot["archive"]["reads"], 1);

    let s_sub_rot = session(&rows, &format!("antigravity:{u_sub_rot}"));
    assert_eq!(s_sub_rot["transcript"]["status"], "turn-items");
    assert_eq!(s_sub_rot["role"], "subagent");
    assert_eq!(s_sub_rot["parent_id"], u_rot);
    assert_eq!(s_sub_rot["t3_thread_id"], "thread:subagent:agsub-rot");
    assert_eq!(s_sub_rot["t3_link"], "turn-items");
    assert_eq!(s_sub_rot["tools"]["run_command"]["errors"], 1);

    // T3 thread linkage and effort (thought_level).
    let t_live = session(&rows, "t3:T-ag-live");
    assert_eq!(t_live["t3"]["link_basis"], "thread-ref");
    assert_eq!(
        t_live["t3"]["linked"],
        json!([
            format!("antigravity:{u_main}"),
            format!("antigravity:{u_multi_rot}")
        ])
    );
    assert_eq!(t_live["t3"]["runs_by_effort"]["high"], 1);
    assert_eq!(
        session(&rows, "t3:thread:subagent:agsub1")["t3"]["link_basis"],
        "agent-ref"
    );
    assert_eq!(
        session(&rows, "t3:thread:subagent:aggrand")["t3"]["link_basis"],
        "agent-ref"
    );
    assert_eq!(
        session(&rows, "t3:T-ag-rot")["t3"]["link_basis"],
        "turn-items"
    );
    assert_eq!(
        session(&rows, "t3:thread:subagent:agsub-rot")["t3"]["link_basis"],
        "turn-items"
    );
    assert_eq!(session(&rows, "t3:T-ag-gone")["t3"]["link_basis"], "none");

    // Findings: only T-ag-gone is t3-unlinked; repeated-command fires on rotated T-ag-rot.
    let findings = read_jsonl(&out.join("findings.jsonl"));
    let unlinked: Vec<&str> = findings
        .iter()
        .filter(|f| f["rule"] == "t3-unlinked")
        .map(|f| f["subject"].as_str().unwrap())
        .collect();
    assert_eq!(unlinked, vec!["t3:T-ag-gone"]);
    let rep_cmd = findings
        .iter()
        .find(|f| f["rule"] == "repeated-command" && f["subject"] == format!("antigravity:{u_rot}"))
        .expect("repeated-command on rotated session");
    assert!(
        rep_cmd["evidence"][0]["locator"]
            .as_str()
            .unwrap()
            .starts_with("thread:T-ag-rot ordinal ")
    );

    // Coverage and active_union_ms in scan.json.
    let sj = scan_json(&out);
    assert_eq!(sj["coverage"]["t3"]["threads"], 6);
    assert_eq!(sj["coverage"]["t3"]["threads_linked"], 5);
    assert_eq!(sj["coverage"]["antigravity"]["present"], true);
    assert_eq!(sj["coverage"]["antigravity"]["transcripts"]["present"], 4);
    assert_eq!(
        sj["coverage"]["antigravity"]["transcripts"]["turn-items"],
        3
    );
    // Antigravity-only scan must keep claude_and_codex at 0 while populating native_sources.
    assert_eq!(sj["active_union_ms"]["claude_and_codex"], 0);
    assert!(sj["active_union_ms"]["native_sources"].as_i64().unwrap() > 0);

    // Report renders cleanly and obeys privacy rules.
    let md = report(&out);
    assert!(md.contains("| antigravity |"), "{md}");
    assert!(md.contains("| **all native** |"), "{md}");
    for name in ["sessions.jsonl", "findings.jsonl", "scan.json"] {
        let text = std::fs::read_to_string(out.join(name)).unwrap();
        for secret in [SECRET_PROMPT, SECRET_OUTPUT, SECRET_TITLE] {
            assert!(!text.contains(secret), "{name} leaks {secret}");
        }
    }
    assert!(
        !md.contains(SECRET_PROMPT) && !md.contains(SECRET_OUTPUT) && !md.contains(SECRET_TITLE)
    );
}

#[test]
fn antigravity_run_workflow_children_discovered_and_linked() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ag_dir = root.join("antigravity");
    let brain = ag_dir.join("deadbeef/antigravity-acp/brain");
    let write_file = |rel: &str, body: &str| {
        let p = brain.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    };

    let u_main = "a9c2b776-74ff-45e4-b646-84ae2648c45a";
    let u_killed = "e1ec2574-e7ce-4a20-872e-6a0f35032f3c";
    let u_scout = "6e775c14-f86c-4718-a787-d4330a204e73";
    let u_referee = "f2e5c2da-1858-4044-b413-c4987bae91a1";
    let u_inline = "12345678-1234-1234-1234-1234567890ab";
    let u_nested = "99999999-8888-7777-6666-555555555555";
    let u_fake_output = "aaaaaaaa-0000-0000-0000-000000000001";
    let u_unrelated = "bbbbbbbb-0000-0000-0000-000000000002";

    // Parent transcript:
    // - background run_workflow task-102 (failed/killed scout in task-102.log)
    // - background run_workflow task-146 (task-146.log has scout, steps/146/output.txt has multi-turn referee)
    // - inline synchronous run_workflow (Logs: has u_inline; Output: has bogus line for u_fake_output)
    // - read_file mentioning u_unrelated (must NOT inject a child)
    let main_tr = [
        format!(
            r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-18T19:20:00Z","content":"{SECRET_PROMPT}"}}"#
        ),
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T19:22:00Z","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":5000,"output_tokens":100,"tool_calls":[{"name":"run_workflow","args":{"Cwd":"\"/work/proj\"","Description":"\"Attempt 1\""}},{"name":"read_file","args":{"Path":"\"/work/proj/notes.txt\""}}]}"#.to_string(),
        format!(
            r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-18T19:22:03Z","content":"Created At: 2026-12-18T19:22:03Z\nTool is running as a background task with task id: {u_main}/task-102\nTask Description: Attempt 1\nTask logs are available at: file:///ignored/brain/{u_main}/.system_generated/tasks/task-102.log"}}"#
        ),
        format!(
            r#"{{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-18T19:22:04Z","content":"Created At: 2026-12-18T19:22:03Z\nCompleted At: 2026-12-18T19:22:04Z\n- [agent:self] Unrelated: done ({u_unrelated}): {SECRET_OUTPUT}"}}"#
        ),
        r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T19:31:50Z","model":"gemini-4-neon-high","input_tokens":1200,"cache_read_tokens":6000,"output_tokens":120,"tool_calls":[{"name":"run_workflow","args":{"Cwd":"\"/work/proj\"","Description":"\"Attempt 2\""}}]}"#.to_string(),
        format!(
            r#"{{"step_index":5,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-18T19:31:54Z","content":"Created At: 2026-12-18T19:31:54Z\nTool is running as a background task with task id: {u_main}/task-146\nTask Description: Attempt 2\nTask logs are available at: file:///ignored/brain/{u_main}/.system_generated/tasks/task-146.log"}}"#
        ),
        format!(
            r#"{{"step_index":6,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-18T19:43:56Z","content":"[Message] timestamp=2026-12-18T19:43:56Z sender={u_main}/task-146 priority=MESSAGE_PRIORITY_HIGH content=Task id \"{u_main}/task-146\" finished with result:\nThe tool's output was truncated due to being too long. You can find the full output in a file at file:///ignored/brain/{u_main}/.system_generated/steps/146/output.txt."}}"#
        ),
        r#"{"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T19:44:00Z","model":"gemini-4-neon-high","input_tokens":500,"cache_read_tokens":7000,"output_tokens":80,"tool_calls":[{"name":"run_workflow","args":{"Description":"\"Quick inline\""}}]}"#.to_string(),
        format!(
            r#"{{"step_index":8,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-18T19:44:05Z","content":"Created At: 2026-12-18T19:44:00Z\nCompleted At: 2026-12-18T19:44:05Z\nDuration: 5s\nWorkflow \"Quick inline\" completed.\nLogs:\n- [agent:research] Quick check (SMH): done ({u_inline}): ok\nOutput:\n- [agent:self] Fake in output: done ({u_fake_output}): nope\n"}}"#
        ),
    ]
    .join("\n")
        + "\n";
    write_file(
        &format!("{u_main}/.system_generated/logs/transcript.jsonl"),
        &main_tr,
    );

    // task-102.log: killed attempt-1 scout.
    write_file(
        &format!("{u_main}/.system_generated/tasks/task-102.log"),
        &format!(
            "- [phase] Flagged Scouts\n- [agent:self] ETF Scout SMH->MU: error ({u_killed}): agent \"{u_killed}\": the agent's trajectory was not found\n"
        ),
    );
    // task-146.log has the scout; steps/146/output.txt also includes the multi-turn referee.
    write_file(
        &format!("{u_main}/.system_generated/tasks/task-146.log"),
        &format!(
            "- [phase] Flagged Scouts\n- [agent:self] ETF Scout SMH->NVDA: done ({u_scout}): {{\"ok\":true}}\n"
        ),
    );
    write_file(
        &format!("{u_main}/.system_generated/steps/146/output.txt"),
        &format!(
            "Duration: 12m1s\nWorkflow \"Attempt 2\" completed.\nLogs:\n- [agent:self] ETF Scout SMH->NVDA: done ({u_scout}): {{\"ok\":true}}\n- [agent:self] ETF Blind Referee SMH: done, turn 2 ({u_referee}): {{\"verdict\":\"REVISE\"}}\nOutput:\n- [agent:self] Printed fake: done ({u_fake_output}): nope\n"
        ),
    );

    // Child transcripts (workflow agents begin with USER_INPUT).
    let killed_tr = [
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-18T19:22:04Z","content":"scout MU"}"#,
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T19:22:10Z","model":"gemini-4-neon-high","input_tokens":4000,"cache_read_tokens":20000,"output_tokens":500,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"false\""}}]}"#,
        r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-18T19:22:11Z","content":"Created At: 2026-12-18T19:22:10Z\nCompleted At: 2026-12-18T19:22:11Z\nCommand exited with code 1.\n\nerr"}"#,
    ]
    .join("\n")
        + "\n";
    write_file(
        &format!("{u_killed}/.system_generated/logs/transcript.jsonl"),
        &killed_tr,
    );

    // Scout child also spawns a nested invoke_subagent grandchild (depth 2).
    let scout_tr = [
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-18T19:31:55Z","content":"scout NVDA"}"#.to_string(),
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T19:32:05Z","model":"gemini-4-neon-high","input_tokens":5000,"cache_read_tokens":30000,"output_tokens":700,"tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"\"self\"","Role":"\"Nested Helper\""}}]}"#.to_string(),
        format!(
            r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-18T19:32:06Z","content":"Created At: 2026-12-18T19:32:05Z\nCompleted At: 2026-12-18T19:32:06Z\nCreated the following subagent:\n{{\"conversationId\": \"{u_nested}\"}}\n"}}"#
        ),
    ]
    .join("\n")
        + "\n";
    write_file(
        &format!("{u_scout}/.system_generated/logs/transcript.jsonl"),
        &scout_tr,
    );

    let simple_child = |start: &str, end: &str, inp: u64, cr: u64, out_t: u64| {
        format!(
            "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"{start}\",\"content\":\"{SECRET_PROMPT}\"}}\n\
             {{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{end}\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":{inp},\"cache_read_tokens\":{cr},\"output_tokens\":{out_t},\"tool_calls\":[]}}\n"
        )
    };
    write_file(
        &format!("{u_referee}/.system_generated/logs/transcript.jsonl"),
        &simple_child(
            "2026-12-18T19:41:00Z",
            "2026-12-18T19:43:55Z",
            9000,
            0,
            1500,
        ),
    );
    write_file(
        &format!("{u_inline}/.system_generated/logs/transcript.jsonl"),
        &simple_child(
            "2026-12-18T19:44:01Z",
            "2026-12-18T19:44:04Z",
            800,
            1000,
            90,
        ),
    );
    write_file(
        &format!("{u_nested}/.system_generated/logs/transcript.jsonl"),
        &simple_child("2026-12-18T19:32:06Z", "2026-12-18T19:32:20Z", 600, 500, 60),
    );
    // Unrelated / fake-output transcripts exist on disk in the same brain dir; neither may be emitted.
    write_file(
        &format!("{u_fake_output}/.system_generated/logs/transcript.jsonl"),
        &simple_child("2026-12-18T19:00:00Z", "2026-12-18T19:00:10Z", 100, 0, 10),
    );
    write_file(
        &format!("{u_unrelated}/.system_generated/logs/transcript.jsonl"),
        &simple_child("2026-12-18T19:00:00Z", "2026-12-18T19:00:10Z", 100, 0, 10),
    );

    // T3 DB seeds only the parent thread T-main -> u_main.
    let db = root.join("t3/statev2.sqlite");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let c = Connection::open(&db).unwrap();
    c.execute_batch(
        "create table projection_projects (project_id text, title text, workspace_root text, deleted_at text);
         create table orchestration_v2_projection_threads (thread_id text, project_id text, title text, default_provider text,
            created_at text, updated_at text, archived_at text, deleted_at text, payload_json text);
         create table orchestration_v2_projection_runs (run_id text, thread_id text, ordinal integer, provider text, status text, payload_json text);
         create table orchestration_v2_projection_provider_threads (provider_thread_id text, thread_id text, payload_json text);
         create table orchestration_v2_projection_provider_turns (provider_turn_id text, thread_id text, payload_json text);
         create table orchestration_v2_projection_turn_items (turn_item_id text primary key, thread_id text not null, run_id text, node_id text,
            provider_thread_id text, provider_turn_id text, parent_item_id text, ordinal integer not null, type text not null,
            status text not null, updated_at text not null, payload_json text not null);
         insert into projection_projects values ('p1', 'Proj', '/work/proj', null);",
    )
    .unwrap();
    c.execute(
        "insert into orchestration_v2_projection_threads values ('T-main', 'p1', ?1, 'antigravity', '2026-12-18T19:20:00Z', '2026-12-18T19:45:00Z', null, null, '{}')",
        params![SECRET_TITLE],
    )
    .unwrap();
    c.execute(
        "insert into orchestration_v2_projection_provider_threads values ('pt-1', 'T-main', ?1)",
        params![format!(
            r#"{{"nativeThreadRef":{{"driver":"antigravity","nativeId":"{u_main}","strength":"strong"}}}}"#
        )],
    )
    .unwrap();
    c.execute(
        "insert into orchestration_v2_projection_runs values ('run:T-main:1', 'T-main', 1, 'antigravity', 'completed', ?1)",
        params![r#"{"modelSelection":{"model":"gemini-4-neon"},"startedAt":"2026-12-18T19:20:00Z","completedAt":"2026-12-18T19:45:00Z"}"#],
    )
    .unwrap();
    drop(c);

    let out = root.join("out");
    let res = scan(
        root,
        &[
            "--project",
            "/work/proj",
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--t3-db",
            db.to_str().unwrap(),
            "--antigravity-dir",
            ag_dir.to_str().unwrap(),
        ],
    );
    assert_eq!(
        res.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );

    let rows = read_jsonl(&out.join("sessions.jsonl"));
    let ag_ids: Vec<&str> = rows
        .iter()
        .filter(|s| s["source"] == "antigravity")
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ag_ids.len(),
        6,
        "unexpected antigravity sessions: {ag_ids:?}"
    );
    assert!(!ag_ids.contains(&u_fake_output));
    assert!(!ag_ids.contains(&u_unrelated));

    // Killed attempt-1 scout: tokens, tool error, role, parent_id, mechanism.
    let s_killed = session(&rows, &format!("antigravity:{u_killed}"));
    assert_eq!(s_killed["role"], "subagent");
    assert_eq!(s_killed["parent_id"], u_main);
    assert_eq!(s_killed["match_basis"], "parent");
    assert_eq!(s_killed["cwd"], "/work/proj");
    assert_eq!(s_killed["spawn"]["mechanism"], "antigravity-workflow");
    assert_eq!(s_killed["spawn"]["agent_type"], "self");
    assert_eq!(s_killed["spawn"]["depth"], 1);
    assert_eq!(s_killed["total"]["requests"], 1);
    assert_eq!(s_killed["total"]["tokens"]["input"], 4000);
    assert_eq!(s_killed["total"]["tokens"]["cache_read"], 20_000);
    assert_eq!(s_killed["total"]["tokens"]["output"], 500);
    assert_eq!(s_killed["tools"]["run_command"]["calls"], 1);
    assert_eq!(s_killed["tools"]["run_command"]["errors"], 1);

    // Succeeded scout + its nested invoke_subagent grandchild.
    let s_scout = session(&rows, &format!("antigravity:{u_scout}"));
    assert_eq!(s_scout["role"], "subagent");
    assert_eq!(s_scout["parent_id"], u_main);
    assert_eq!(s_scout["spawn"]["mechanism"], "antigravity-workflow");
    assert_eq!(s_scout["spawn"]["depth"], 1);
    assert_eq!(s_scout["total"]["tokens"]["input"], 5000);

    let s_nested = session(&rows, &format!("antigravity:{u_nested}"));
    assert_eq!(s_nested["role"], "subagent");
    assert_eq!(s_nested["parent_id"], u_scout);
    assert_eq!(s_nested["spawn"]["mechanism"], "antigravity-subagent");
    assert_eq!(s_nested["spawn"]["agent_type"], "self");
    assert_eq!(s_nested["spawn"]["depth"], 2);

    // Multi-turn referee discovered from steps/146/output.txt via SYSTEM_MESSAGE completion.
    let s_ref = session(&rows, &format!("antigravity:{u_referee}"));
    assert_eq!(s_ref["role"], "subagent");
    assert_eq!(s_ref["parent_id"], u_main);
    assert_eq!(s_ref["spawn"]["mechanism"], "antigravity-workflow");
    assert_eq!(s_ref["spawn"]["agent_type"], "self");
    assert_eq!(s_ref["total"]["tokens"]["input"], 9000);
    assert_eq!(s_ref["total"]["tokens"]["output"], 1500);

    // Inline synchronous run_workflow child.
    let s_inline = session(&rows, &format!("antigravity:{u_inline}"));
    assert_eq!(s_inline["role"], "subagent");
    assert_eq!(s_inline["parent_id"], u_main);
    assert_eq!(s_inline["spawn"]["mechanism"], "antigravity-workflow");
    assert_eq!(s_inline["spawn"]["agent_type"], "research");
    assert_eq!(s_inline["cwd"], "/work/proj");
    assert_eq!(s_inline["total"]["tokens"]["input"], 800);

    // Coverage and privacy.
    let sj = scan_json(&out);
    assert_eq!(sj["coverage"]["antigravity"]["main_sessions"], 1);
    assert_eq!(sj["coverage"]["antigravity"]["subagent_sessions"], 5);
    for name in ["sessions.jsonl", "findings.jsonl", "scan.json"] {
        let text = std::fs::read_to_string(out.join(name)).unwrap();
        for secret in [SECRET_PROMPT, SECRET_OUTPUT, SECRET_TITLE] {
            assert!(!text.contains(secret), "{name} leaks {secret}");
        }
    }
}

fn write_summaries_db(db_path: &Path, rows: &[(&str, &str, &str, &str, i64)]) {
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let c = Connection::open(db_path).unwrap();
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            workspace_uris TEXT,
            parent_conversation_id TEXT,
            nesting_depth INTEGER
        );",
    )
    .unwrap();
    for (id, title, uris, parent, depth) in rows {
        c.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, title, uris, parent, depth],
        )
        .unwrap();
    }
}

fn minimal_ag_tr(start: &str, end: &str, inp: u64, out: u64, prompt: &str) -> String {
    format!(
        "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"{start}\",\"content\":\"{prompt}\"}}\n\
         {{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{end}\",\"model\":\"gemini-4-neon-high\",\"input_tokens\":{inp},\"cache_read_tokens\":0,\"output_tokens\":{out},\"tool_calls\":[]}}\n"
    )
}

fn minimal_acp_tr(run_id: &str, sid: &str, cwd: &str, inp: u64, out: u64) -> String {
    [
        format!(
            r#"{{"at":"2026-12-25T10:00:00Z","dir":"client","payload":{{"id":1,"jsonrpc":"2.0","method":"initialize","params":{{}}}},"run_id":"{run_id}","session_id":null}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:00:01Z","dir":"client","payload":{{"id":2,"jsonrpc":"2.0","method":"session/new","params":{{"cwd":"{cwd}","model":"gemini-4-neon","options":{{"thought_level":"low"}}}}}},"run_id":"{run_id}","session_id":null}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:00:02Z","dir":"agent","payload":{{"id":2,"jsonrpc":"2.0","result":{{"sessionId":"{sid}"}}}},"run_id":"{run_id}","session_id":null}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:00:03Z","dir":"client","payload":{{"id":3,"jsonrpc":"2.0","method":"session/prompt","params":{{"prompt":[{{"text":"{SECRET_PROMPT}","type":"text"}}],"sessionId":"{sid}"}}}},"run_id":"{run_id}","session_id":"{sid}"}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:00:04Z","dir":"agent","payload":{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"session_info_update","title":"{SECRET_TITLE}"}}}}}},"run_id":"{run_id}","session_id":"{sid}"}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:00:05Z","dir":"agent","payload":{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"tool_call","toolCallId":"c1","name":"run_command","args":{{"CommandLine":"echo ok"}}}}}}}},"run_id":"{run_id}","session_id":"{sid}"}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:00:06Z","dir":"agent","payload":{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"tool_call_update","toolCallId":"c1","name":"run_command","status":"completed","content":[{{"content":{{"text":"Command exited with code 0.\n{SECRET_OUTPUT}"}}}}]}}}}}},"run_id":"{run_id}","session_id":"{sid}"}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:00:10Z","dir":"agent","payload":{{"id":3,"jsonrpc":"2.0","result":{{"stopReason":"end_turn","usage":{{"cachedReadTokens":500,"cachedWriteTokens":0,"inputTokens":{inp},"outputTokens":{out},"thoughtTokens":10,"totalTokens":{}}}}}}},"run_id":"{run_id}","session_id":"{sid}"}}"#,
            inp + out + 500
        ),
    ]
    .join("\n")
        + "\n"
}

#[test]
fn cockpit_paths_discovers_core_acp_orca_and_future_cockpits_without_t3() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let board_home = home.join("custom-board");

    // Create a main git repository so agent-board worktree slug matching is also exercised.
    let proj = home.join("repo");
    std::fs::create_dir_all(proj.join(".git")).unwrap();
    std::fs::write(
        proj.join(".git/config"),
        "[remote \"origin\"]\n\turl = git@github.com:syz51/sovereign-demo.git\n",
    )
    .unwrap();
    let proj_str = proj.to_string_lossy().to_string();

    let u_cli = "11111111-aaaa-1111-1111-111111111111";
    let u_dedup = "22222222-bbbb-2222-2222-222222222222";
    let u_acp_only = "33333333-cccc-3333-3333-333333333333";
    let u_orca = "44444444-dddd-4444-4444-444444444444";
    let u_herdr = "55555555-eeee-5555-5555-555555555555";
    let u_disabled = "66666666-ffff-6666-6666-666666666666";
    let u_other = "77777777-0000-7777-7777-777777777777";

    // 1. Standalone ~/.gemini/antigravity-cli/brain (with conversation_summaries.db).
    let cli_brain = home.join(".gemini/antigravity-cli/brain");
    for (id, inp, out) in [
        (u_cli, 1000, 100),
        (u_dedup, 2500, 250),
        (u_other, 9999, 999),
    ] {
        let p = cli_brain.join(format!("{id}/.system_generated/logs/transcript.jsonl"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            &p,
            minimal_ag_tr(
                "2026-12-25T09:00:00Z",
                "2026-12-25T09:00:10Z",
                inp,
                out,
                SECRET_PROMPT,
            ),
        )
        .unwrap();
    }
    write_summaries_db(
        &home.join(".gemini/antigravity-cli/conversation_summaries.db"),
        &[
            (
                u_cli,
                SECRET_TITLE,
                &format!(r#"["file://{proj_str}"]"#),
                "",
                0,
            ),
            (
                u_dedup,
                SECRET_TITLE,
                &format!(
                    r#"["file://{}/worktrees/github.com-syz51-sovereign-demo/run-dedup"]"#,
                    board_home.display()
                ),
                "",
                0,
            ),
            (u_other, "Other", r#"["file:///work/unrelated"]"#, "", 0),
        ],
    );

    // 2. Headless agent-board ACP transcripts under $BOARD_HOME/state/transcripts:
    //    - run-dedup links to u_dedup (already on disk in cli_brain -> must NOT double count;
    //      uses native transcript tokens 2500 instead of ACP tokens 9999).
    //    - run-acp-only links to u_acp_only (NOT in cli_brain -> parsed directly via ACP parser;
    //      matched via deleted worktree slug github.com-syz51-sovereign-demo).
    let ab_dir = board_home.join("state/transcripts");
    std::fs::create_dir_all(&ab_dir).unwrap();
    let wt_cwd_1 = format!(
        "{}/worktrees/github.com-syz51-sovereign-demo/run-dedup",
        board_home.display()
    );
    let wt_cwd_2 = format!(
        "{}/worktrees/github.com-syz51-sovereign-demo/run-acp-only",
        board_home.display()
    );
    std::fs::write(
        ab_dir.join("run-dedup.jsonl"),
        minimal_acp_tr("run-dedup", u_dedup, &wt_cwd_1, 9999, 999),
    )
    .unwrap();
    std::fs::write(
        ab_dir.join("run-acp-only.jsonl"),
        minimal_acp_tr("run-acp-only", u_acp_only, &wt_cwd_2, 4000, 400),
    )
    .unwrap();

    // 3. Orca agy-sessions layout under ~/Library/Application Support/orca/agy-sessions/<hash>/brain.
    let orca_hash = home.join("Library/Application Support/orca/agy-sessions/deadbeef");
    let orca_tr = orca_hash.join(format!(
        "brain/{u_orca}/.system_generated/logs/transcript.jsonl"
    ));
    std::fs::create_dir_all(orca_tr.parent().unwrap()).unwrap();
    std::fs::write(
        &orca_tr,
        minimal_ag_tr(
            "2026-12-25T11:00:00Z",
            "2026-12-25T11:00:05Z",
            3000,
            300,
            SECRET_PROMPT,
        ),
    )
    .unwrap();
    write_summaries_db(
        &orca_hash.join("conversation_summaries.db"),
        &[(
            u_orca,
            SECRET_TITLE,
            &format!(r#"["file://{proj_str}","file:///tmp/orca-scratch"]"#),
            "",
            0,
        )],
    );

    // 4. Future Layer-3 cockpit ("herdr") enabled in cockpit-paths.toml (no summaries DB; uses
    //    prompt `Command Working Directory:` header).
    let herdr_tr = home.join(format!(
        ".herdr/sessions/abc/brain/{u_herdr}/.system_generated/logs/transcript.jsonl"
    ));
    std::fs::create_dir_all(herdr_tr.parent().unwrap()).unwrap();
    std::fs::write(
        &herdr_tr,
        minimal_ag_tr(
            "2026-12-25T12:00:00Z",
            "2026-12-25T12:00:05Z",
            5000,
            500,
            &format!("Command Working Directory: {proj_str}\\n{SECRET_PROMPT}"),
        ),
    )
    .unwrap();

    // 5. Disabled cockpit ("offboard") whose transcript must NOT be discovered.
    let dis_tr = home.join(format!(
        ".offboard/brain/{u_disabled}/.system_generated/logs/transcript.jsonl"
    ));
    std::fs::create_dir_all(dis_tr.parent().unwrap()).unwrap();
    std::fs::write(
        &dis_tr,
        minimal_ag_tr(
            "2026-12-25T12:30:00Z",
            "2026-12-25T12:30:05Z",
            6000,
            600,
            &format!("Command Working Directory: {proj_str}"),
        ),
    )
    .unwrap();

    // 6. Decoy T3 DB on disk — t3 is disabled in cockpit-paths.toml so it must NOT be opened.
    let decoy_t3 = home.join(".t3/userdata/statev2.sqlite");
    std::fs::create_dir_all(decoy_t3.parent().unwrap()).unwrap();
    std::fs::write(&decoy_t3, "not-a-valid-sqlite-db").unwrap();

    // Write cockpit-paths.toml + host-local overlay (overlay enables orca & disables t3).
    let cfg = home.join(".config/agents/cockpit-paths.toml");
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(
        &cfg,
        r#"
schema_version = 1

[core]
transcript_globs = [
  "~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl",
  "~/.local/share/agent-board/state/transcripts/**/*.jsonl",
]
worktree_roots = [
  "~/.local/share/agent-board/worktrees",
]
exclude_paths = [
  "~/.local/state/agent-board/secrets",
]

[[cockpits]]
id = "t3"
enabled = true
entrypoint = "t3-code"
transcript_globs = [
  "~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain/*/.system_generated/logs/transcript.jsonl",
]
[cockpits.profiler]
sqlite_db = "~/.t3/userdata/statev2.sqlite"

[[cockpits]]
id = "orca"
enabled = false
entrypoint = "orca"
transcript_globs = [
  "~/.orca/sessions/**/*.jsonl",
]

[[cockpits]]
id = "herdr"
enabled = true
entrypoint = "herdr"
transcript_globs = [
  "~/.herdr/sessions/*/brain/*/.system_generated/logs/transcript.jsonl",
]

[[cockpits]]
id = "offboard"
enabled = false
entrypoint = "offboard"
transcript_globs = [
  "~/.offboard/brain/*/.system_generated/logs/transcript.jsonl",
]
"#,
    )
    .unwrap();

    let overlay = home.join(".local/state/agents/cockpit-paths.local.toml");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(
        &overlay,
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

    let out = home.join("out");
    let res = Command::new(env!("CARGO_BIN_EXE_agentprof"))
        .current_dir(home)
        .env("HOME", home)
        .env("BOARD_HOME", &board_home)
        .env_remove("COCKPIT_PATHS_CONFIG")
        .env_remove("COCKPIT_PATHS_LOCAL")
        .args([
            "scan",
            "--project",
            &proj_str,
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--billing-log",
            "/nonexistent/billing.jsonl",
            "--timezone",
            "UTC",
        ])
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );

    let rows = read_jsonl(&out.join("sessions.jsonl"));
    let ids: Vec<&str> = rows
        .iter()
        .filter(|s| s["source"] == "antigravity")
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 5, "unexpected sessions: {ids:?}");
    assert!(!ids.contains(&u_disabled));
    assert!(!ids.contains(&u_other));

    let s_cli = session(&rows, &format!("antigravity:{u_cli}"));
    assert_eq!(s_cli["client"], "antigravity-cli");
    assert_eq!(s_cli["match_basis"], "cwd");
    assert_eq!(s_cli["total"]["tokens"]["input"], 1000);

    // Deduplicated: emitted once, uses richer native transcript.jsonl (2500 input tokens, not ACP 9999).
    let s_dedup = session(&rows, &format!("antigravity:{u_dedup}"));
    assert_eq!(s_dedup["client"], "agent-board");
    assert_eq!(s_dedup["match_basis"], "cwd");
    assert_eq!(s_dedup["total"]["tokens"]["input"], 2500);

    // ACP-only session (no native brain transcript) parsed via parse_acp_transcript.
    let s_acp = session(&rows, &format!("antigravity:{u_acp_only}"));
    assert_eq!(s_acp["client"], "agent-board");
    assert_eq!(s_acp["match_basis"], "cwd");
    assert_eq!(s_acp["total"]["tokens"]["input"], 4000);
    assert_eq!(s_acp["total"]["tokens"]["cache_read"], 500);
    assert_eq!(s_acp["total"]["tokens"]["output"], 400);
    assert_eq!(s_acp["total"]["tokens"]["reasoning"], 10);
    assert_eq!(s_acp["tools"]["run_command"]["calls"], 1);
    assert_eq!(s_acp["tools"]["run_command"]["errors"], 0);

    let s_orca = session(&rows, &format!("antigravity:{u_orca}"));
    assert_eq!(s_orca["client"], "orca");
    assert_eq!(s_orca["match_basis"], "cwd");
    assert_eq!(s_orca["total"]["tokens"]["input"], 3000);

    let s_herdr = session(&rows, &format!("antigravity:{u_herdr}"));
    assert_eq!(s_herdr["client"], "herdr");
    assert_eq!(s_herdr["match_basis"], "cwd");
    assert_eq!(s_herdr["total"]["tokens"]["input"], 5000);

    let sj = scan_json(&out);
    assert_eq!(sj["inputs"]["cockpit_paths"]["source"], "file");
    assert_eq!(
        sj["inputs"]["cockpit_paths"]["enabled_cockpits"],
        json!(["orca", "herdr"])
    );
    assert_eq!(sj["inputs"]["t3_db"]["open"], "disabled");
    assert_eq!(sj["coverage"]["t3"]["present"], false);
    assert_eq!(sj["coverage"]["antigravity"]["present"], true);
    assert_eq!(sj["coverage"]["antigravity"]["acp_files_indexed"], 2);

    // Report works and privacy holds across all files.
    let md = report(&out);
    assert!(md.contains("| antigravity |"), "{md}");
    for name in ["sessions.jsonl", "findings.jsonl", "scan.json"] {
        let text = std::fs::read_to_string(out.join(name)).unwrap();
        for secret in [SECRET_PROMPT, SECRET_OUTPUT, SECRET_TITLE] {
            assert!(!text.contains(secret), "{name} leaks {secret}");
        }
    }
    assert!(
        !md.contains(SECRET_PROMPT) && !md.contains(SECRET_OUTPUT) && !md.contains(SECRET_TITLE)
    );
}

#[test]
fn fallback_without_cockpit_paths_and_overrides_work_with_zero_t3() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let board_home = home.join("my-board");
    let proj = "/work/standalone-proj";

    // No cockpit-paths.toml and no ~/.t3 directory at all!
    let u_cli = "aaaaaaaa-1111-1111-1111-111111111111";
    let u_ab = "bbbbbbbb-2222-2222-2222-222222222222";
    let u_orca = "cccccccc-3333-3333-3333-333333333333";

    let cli_tr = home.join(format!(
        ".gemini/antigravity-cli/brain/{u_cli}/.system_generated/logs/transcript.jsonl"
    ));
    std::fs::create_dir_all(cli_tr.parent().unwrap()).unwrap();
    std::fs::write(
        &cli_tr,
        minimal_ag_tr(
            "2026-12-25T08:00:00Z",
            "2026-12-25T08:00:10Z",
            700,
            70,
            &format!("Command Working Directory: {proj}"),
        ),
    )
    .unwrap();

    let ab_tr = board_home.join("state/transcripts/run-fallback.jsonl");
    std::fs::create_dir_all(ab_tr.parent().unwrap()).unwrap();
    std::fs::write(&ab_tr, minimal_acp_tr("run-fallback", u_ab, proj, 800, 80)).unwrap();

    let orca_tr = home.join(format!(
        "Library/Application Support/orca/agy-sessions/h1/brain/{u_orca}/.system_generated/logs/transcript.jsonl"
    ));
    std::fs::create_dir_all(orca_tr.parent().unwrap()).unwrap();
    std::fs::write(
        &orca_tr,
        minimal_ag_tr(
            "2026-12-25T08:10:00Z",
            "2026-12-25T08:10:10Z",
            900,
            90,
            &format!("Command Working Directory: {proj}"),
        ),
    )
    .unwrap();

    let out = home.join("out-fallback");
    let res = Command::new(env!("CARGO_BIN_EXE_agentprof"))
        .current_dir(home)
        .env("HOME", home)
        .env("BOARD_HOME", &board_home)
        .env_remove("COCKPIT_PATHS_CONFIG")
        .env_remove("COCKPIT_PATHS_LOCAL")
        .args([
            "scan",
            "--project",
            proj,
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--billing-log",
            "/nonexistent/billing.jsonl",
            "--timezone",
            "UTC",
        ])
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let rows = read_jsonl(&out.join("sessions.jsonl"));
    let ids: Vec<&str> = rows
        .iter()
        .filter(|s| s["source"] == "antigravity")
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3, "fallback sessions: {ids:?}");
    assert_eq!(
        session(&rows, &format!("antigravity:{u_cli}"))["client"],
        "antigravity-cli"
    );
    assert_eq!(
        session(&rows, &format!("antigravity:{u_ab}"))["client"],
        "agent-board"
    );
    assert_eq!(
        session(&rows, &format!("antigravity:{u_orca}"))["client"],
        "orca"
    );
    let sj = scan_json(&out);
    assert_eq!(sj["inputs"]["cockpit_paths"]["source"], "fallback");
    assert_eq!(sj["inputs"]["t3_db"]["open"], "absent");
    assert_eq!(sj["coverage"]["t3"]["present"], false);

    // Explicit --antigravity-dir override isolates discovery to that directory only.
    let override_dir = home.join("override-ag");
    let u_ov = "dddddddd-4444-4444-4444-444444444444";
    let ov_tr = override_dir.join(format!("{u_ov}/.system_generated/logs/transcript.jsonl"));
    std::fs::create_dir_all(ov_tr.parent().unwrap()).unwrap();
    std::fs::write(
        &ov_tr,
        minimal_ag_tr(
            "2026-12-25T09:00:00Z",
            "2026-12-25T09:00:05Z",
            123,
            12,
            &format!("Command Working Directory: {proj}"),
        ),
    )
    .unwrap();
    let out_ov = home.join("out-override");
    let res = Command::new(env!("CARGO_BIN_EXE_agentprof"))
        .current_dir(home)
        .env("HOME", home)
        .env("BOARD_HOME", &board_home)
        .env_remove("COCKPIT_PATHS_CONFIG")
        .env_remove("COCKPIT_PATHS_LOCAL")
        .args([
            "scan",
            "--project",
            proj,
            "--out",
            out_ov.to_str().unwrap(),
            "--antigravity-dir",
            override_dir.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--billing-log",
            "/nonexistent/billing.jsonl",
            "--timezone",
            "UTC",
        ])
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let ov_rows = read_jsonl(&out_ov.join("sessions.jsonl"));
    assert_eq!(ov_rows.len(), 1);
    assert_eq!(ov_rows[0]["id"], u_ov);
    assert_eq!(
        scan_json(&out_ov)["inputs"]["antigravity_dir"]["override"],
        true
    );
}

#[test]
fn eager_cwd_seeded_child_links_to_parent_and_resumed_acp_segments_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let board_home = home.join("board");
    let proj = "/work/sub-and-resume";

    // Child UUID sorts lexicographically BEFORE parent UUID, and BOTH transcripts
    // carry `Command Working Directory:` (and empty workspace_uris in summaries DB)
    // so the child is eagerly seeded as `main` before the parent is processed.
    let u_child = "00000000-1111-1111-1111-111111111111";
    let u_parent = "ffffffff-2222-2222-2222-222222222222";
    let u_resumed = "99999999-3333-3333-3333-333333333333";

    let brain = home.join(".gemini/antigravity-cli/brain");
    let parent_tr = [
        format!(
            r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-25T10:00:00Z","content":"Command Working Directory: {proj}\nwork"}}"#
        ),
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-25T10:00:02Z","model":"gemini-4-neon-high","input_tokens":500,"cache_read_tokens":0,"output_tokens":50,"tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"\"self\""}}]}"#.to_string(),
        format!(
            r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-25T10:00:04Z","content":"Created At: 2026-12-25T10:00:02Z\nCompleted At: 2026-12-25T10:00:04Z\nCreated the following subagent:\n{{\"conversationId\": \"{u_child}\"}}\n"}}"#
        ),
    ]
    .join("\n")
        + "\n";
    let p_parent = brain.join(format!(
        "{u_parent}/.system_generated/logs/transcript.jsonl"
    ));
    std::fs::create_dir_all(p_parent.parent().unwrap()).unwrap();
    std::fs::write(&p_parent, parent_tr).unwrap();

    let p_child = brain.join(format!("{u_child}/.system_generated/logs/transcript.jsonl"));
    std::fs::create_dir_all(p_child.parent().unwrap()).unwrap();
    std::fs::write(
        &p_child,
        minimal_ag_tr(
            "2026-12-25T10:00:03Z",
            "2026-12-25T10:00:05Z",
            200,
            20,
            &format!("Command Working Directory: {proj}\\nsub work"),
        ),
    )
    .unwrap();

    // Summary DB has empty `workspace_uris = "[]"` for both -> must fall back to transcript cwd!
    write_summaries_db(
        &home.join(".gemini/antigravity-cli/conversation_summaries.db"),
        &[
            (u_parent, "Parent", "[]", "", 0),
            (u_child, "Child", "[]", "", 0),
        ],
    );

    // Two ACP transcript files sharing the same session_id: first via session/new,
    // second resumed via session/load. Both turns & tokens must be merged.
    let ab_dir = board_home.join("state/transcripts");
    std::fs::create_dir_all(&ab_dir).unwrap();
    std::fs::write(
        ab_dir.join("run-1.jsonl"),
        minimal_acp_tr("run-1", u_resumed, proj, 1000, 100),
    )
    .unwrap();
    let resumed_tr = [
        format!(
            r#"{{"at":"2026-12-25T10:05:00Z","dir":"client","payload":{{"id":1,"jsonrpc":"2.0","method":"session/load","params":{{"cwd":"{proj}","sessionId":"{u_resumed}","model":"gemini-4-neon"}}}},"run_id":"run-2","session_id":"{u_resumed}"}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:05:01Z","dir":"client","payload":{{"id":2,"jsonrpc":"2.0","method":"session/prompt","params":{{"prompt":[{{"text":"continue","type":"text"}}],"sessionId":"{u_resumed}"}}}},"run_id":"run-2","session_id":"{u_resumed}"}}"#
        ),
        format!(
            r#"{{"at":"2026-12-25T10:05:06Z","dir":"agent","payload":{{"id":2,"jsonrpc":"2.0","result":{{"stopReason":"end_turn","usage":{{"cachedReadTokens":200,"cachedWriteTokens":0,"inputTokens":600,"outputTokens":60,"thoughtTokens":5,"totalTokens":860}}}}}},"run_id":"run-2","session_id":"{u_resumed}"}}"#
        ),
    ]
    .join("\n")
        + "\n";
    std::fs::write(ab_dir.join("run-2.jsonl"), resumed_tr).unwrap();

    let out = home.join("out");
    let res = Command::new(env!("CARGO_BIN_EXE_agentprof"))
        .current_dir(home)
        .env("HOME", home)
        .env("BOARD_HOME", &board_home)
        .env_remove("COCKPIT_PATHS_CONFIG")
        .env_remove("COCKPIT_PATHS_LOCAL")
        .args([
            "scan",
            "--project",
            proj,
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--billing-log",
            "/nonexistent/billing.jsonl",
            "--timezone",
            "UTC",
        ])
        .output()
        .unwrap();
    assert_eq!(
        res.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let rows = read_jsonl(&out.join("sessions.jsonl"));
    let sc = session(&rows, &format!("antigravity:{u_child}"));
    assert_eq!(sc["role"], "subagent");
    assert_eq!(sc["parent_id"], u_parent);
    assert_eq!(sc["spawn"]["mechanism"], "antigravity-subagent");
    assert_eq!(sc["spawn"]["agent_type"], "self");
    assert_eq!(sc["spawn"]["depth"], 1);

    let sr = session(&rows, &format!("antigravity:{u_resumed}"));
    assert_eq!(sr["turns"], 2);
    assert_eq!(sr["total"]["requests"], 2);
    assert_eq!(sr["total"]["tokens"]["input"], 1600);
    assert_eq!(sr["total"]["tokens"]["output"], 160);
    assert_eq!(sr["transcript"]["segments"].as_array().unwrap().len(), 2);

    let sj = scan_json(&out);
    assert_eq!(sj["coverage"]["antigravity"]["main_sessions"], 2);
    assert_eq!(sj["coverage"]["antigravity"]["subagent_sessions"], 1);
}

#[test]
fn gemini_antigravity_pricing_and_subscription_billing_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let proj = root.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let proj_str = proj.to_string_lossy().to_string();

    let ag_dir = root.join("ag");
    let u_priced = "11111111-aaaa-bbbb-cccc-000000000001";
    let u_unlisted = "11111111-aaaa-bbbb-cccc-000000000002";

    let write_tr = |uuid: &str, body: &str| {
        let p = ag_dir.join(format!("{uuid}/.system_generated/logs/transcript.jsonl"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };

    // Active Gemini 4 models (neon-xhigh, helium-low, hydrogen-high, carbon-medium) are all priced.
    write_tr(
        u_priced,
        &[
            format!(
                r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-27T01:00:00Z","content":"Command Working Directory: {proj_str}\nhello"}}"#
            ),
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:02Z","model":"gemini-4-neon-xhigh","input_tokens":100000,"cache_read_tokens":200000,"output_tokens":10000,"tool_calls":[]}"#.to_string(),
            r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:04Z","model":"gemini-helium-low","input_tokens":100000,"cache_read_tokens":0,"output_tokens":10000,"tool_calls":[]}"#.to_string(),
            r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:06Z","model":"gemini-4-hydrogen-high","input_tokens":100000,"cache_read_tokens":0,"output_tokens":10000,"tool_calls":[]}"#.to_string(),
            r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T01:00:08Z","model":"gemini-4-carbon-medium","input_tokens":100000,"cache_read_tokens":0,"output_tokens":10000,"tool_calls":[]}"#.to_string(),
        ]
        .join("\n"),
    );

    // Unlisted model remains unknown/unpriced ("unknown stays unknown").
    write_tr(
        u_unlisted,
        &[
            format!(
                r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-27T02:00:00Z","content":"Command Working Directory: {proj_str}\nhi"}}"#
            ),
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-27T02:00:02Z","model":"gemini-4-nonesuch-high","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100,"tool_calls":[]}"#.to_string(),
        ]
        .join("\n"),
    );

    // 1. CLI flags: --antigravity-billing subscription --antigravity-plan google-ai-ultra
    let out_cli = root.join("out-cli");
    let res = scan(
        root,
        &[
            "--project",
            &proj_str,
            "--out",
            out_cli.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--t3-db",
            "/nonexistent/t3.sqlite",
            "--antigravity-dir",
            ag_dir.to_str().unwrap(),
            "--antigravity-billing",
            "subscription",
            "--antigravity-plan",
            "google-ai-ultra",
        ],
    );
    assert_eq!(
        res.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );

    let rows = read_jsonl(&out_cli.join("sessions.jsonl"));
    let sp = session(&rows, &format!("antigravity:{u_priced}"));
    let expect_usd = (100_000.0 * 3.00 + 200_000.0 * 0.15 + 10_000.0 * 15.00) / 1e6
        + (100_000.0 * 1.50 + 10_000.0 * 7.50) / 1e6
        + (100_000.0 * 1.50 + 10_000.0 * 7.50) / 1e6
        + (100_000.0 * 4.00 + 10_000.0 * 20.00) / 1e6;
    assert_eq!(sp["cost"]["unpriced_requests"], 0);
    assert_eq!(sp["cost"]["unpriced_models"], json!([]));
    assert!((sp["cost"]["usd"].as_f64().unwrap() - expect_usd).abs() < 1e-12);
    assert_eq!(sp["context_window"], 1_048_576);
    assert_eq!(sp["billing"]["mode"], "subscription");
    assert_eq!(sp["billing"]["plan_type"], "google-ai-ultra");
    assert_eq!(
        sp["billing"]["basis"],
        "configured via --antigravity-billing and --antigravity-plan"
    );

    let su = session(&rows, &format!("antigravity:{u_unlisted}"));
    assert_eq!(su["cost"]["usd"], Value::Null);
    assert_eq!(su["cost"]["unpriced_requests"], 1);
    assert_eq!(su["cost"]["unpriced_models"], json!(["gemini-4-nonesuch"]));
    assert_eq!(su["billing"]["mode"], "subscription");

    let sj = scan_json(&out_cli);
    assert!(
        sj["pricing"]["google_basis"]
            .as_str()
            .unwrap()
            .contains("google standard service tier")
    );
    assert_eq!(sj["cost"]["requests"], 5);
    assert_eq!(sj["cost"]["unpriced_requests"], 1);
    assert_eq!(sj["cost"]["unpriced_sessions"], 1);
    assert_eq!(
        sj["cost"]["unpriced_requests_by_model"],
        json!({"gemini-4-nonesuch": 1})
    );
    assert_eq!(
        sj["coverage"]["billing"]["antigravity"]["mode"],
        "subscription"
    );
    assert_eq!(
        sj["coverage"]["billing"]["antigravity"]["plan_type"],
        "google-ai-ultra"
    );
    assert_eq!(sj["coverage"]["billing"]["antigravity"]["sessions"], 2);

    let md = report(&out_cli);
    assert!(md.contains("- Google: API-equivalent estimate:"), "{md}");
    assert!(
        md.contains("| antigravity / subscription (google-ai-ultra), 2 sessions |"),
        "{md}"
    );
    assert!(md.contains("| antigravity / gemini-4-neon |"), "{md}");
    assert!(md.contains("| antigravity / gemini-helium |"), "{md}");

    // 2. research.toml configuration + CLI override.
    let cfg = proj.join("research.toml");
    std::fs::write(
        &cfg,
        format!(
            "[agentprof]\nout = \"out-cfg\"\nantigravity_dir = \"{}\"\nantigravity_billing = \"subscription\"\nantigravity_plan = \"google-ai-pro\"\n",
            ag_dir.display()
        ),
    )
    .unwrap();
    let res_cfg = scan(
        &proj,
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--t3-db",
            "/nonexistent/t3.sqlite",
        ],
    );
    assert_eq!(
        res_cfg.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res_cfg.stderr)
    );
    let cfg_rows = read_jsonl(&proj.join("out-cfg/sessions.jsonl"));
    let sp_cfg = session(&cfg_rows, &format!("antigravity:{u_priced}"));
    assert_eq!(sp_cfg["billing"]["mode"], "subscription");
    assert_eq!(sp_cfg["billing"]["plan_type"], "google-ai-pro");
    assert_eq!(
        sp_cfg["billing"]["basis"],
        "configured via [agentprof] antigravity_billing and [agentprof] antigravity_plan"
    );

    // 2b. CLI --antigravity-billing api overrides research.toml subscription + plan cleanly.
    let out_ov = root.join("out-ov");
    let res_ov = scan(
        &proj,
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--out",
            out_ov.to_str().unwrap(),
            "--claude-dir",
            "/nonexistent/claude",
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--t3-db",
            "/nonexistent/t3.sqlite",
            "--antigravity-billing",
            "api",
        ],
    );
    assert_eq!(
        res_ov.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res_ov.stderr)
    );
    let ov_rows = read_jsonl(&out_ov.join("sessions.jsonl"));
    let sp_ov = session(&ov_rows, &format!("antigravity:{u_priced}"));
    assert_eq!(sp_ov["billing"]["mode"], "api");
    assert_eq!(sp_ov["billing"]["plan_type"], Value::Null);
    assert_eq!(
        sp_ov["billing"]["basis"],
        "configured via --antigravity-billing"
    );

    // 3. Invalid --antigravity-plan without subscription mode exits with code 2.
    let bad = scan(
        root,
        &[
            "--project",
            &proj_str,
            "--out",
            root.join("out-bad").to_str().unwrap(),
            "--antigravity-plan",
            "google-ai-ultra",
        ],
    );
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad.stderr)
            .contains("requires --antigravity-billing subscription")
    );
}

#[test]
fn scan_emits_step_kinds_compaction_details_turn_triggers_and_antigravity_cache_busts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let proj = root.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let proj_str = proj.to_string_lossy().into_owned();

    // Claude session with step kinds, compaction pre/post + next cache write, and all 5 triggers.
    let claude_dir = root.join("claude/projects");
    let cproj = claude_dir.join("-proj");
    std::fs::create_dir_all(&cproj).unwrap();
    let claude_tr = [
        format!(
            r#"{{"type":"user","uuid":"u1","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:00:00Z","message":{{"role":"user","content":"start"}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","uuid":"a1","requestId":"rq1","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:00:02Z","message":{{"id":"m1","model":"claude-opus-5-5","content":[{{"type":"tool_use","id":"tu1","name":"Read","input":{{"file_path":"{proj_str}/a.rs"}}}}],"usage":{{"input_tokens":10,"cache_creation_input_tokens":1000,"cache_read_input_tokens":0,"output_tokens":20,"cache_creation":{{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1000}}}}}}}}"#
        ),
        format!(
            r#"{{"type":"user","uuid":"u2","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:00:03Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"tu1","content":"ok"}}]}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","uuid":"a2","requestId":"rq2","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:00:04Z","message":{{"id":"m2","model":"claude-opus-5-5","content":[{{"type":"text","text":"reply"}}],"usage":{{"input_tokens":5,"cache_creation_input_tokens":1200,"cache_read_input_tokens":1000,"output_tokens":15,"cache_creation":{{"ephemeral_5m_input_tokens":1200,"ephemeral_1h_input_tokens":0}}}}}}}}"#
        ),
        format!(
            r#"{{"type":"system","subtype":"compact_boundary","uuid":"cb1","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:00:05Z","compactMetadata":{{"trigger":"auto","preTokens":168000,"postTokens":17000}}}}"#
        ),
        format!(
            r#"{{"type":"user","uuid":"u3","sessionId":"sc1","cwd":{proj_str:?},"isCompactSummary":true,"timestamp":"2026-12-26T00:00:05Z","message":{{"role":"user","content":"summary"}}}}"#
        ),
        format!(
            r#"{{"type":"user","uuid":"u4","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:01:00Z","message":{{"role":"user","content":"<task-notification><summary>Monitor event tick</summary></task-notification>"}}}}"#
        ),
        format!(
            r#"{{"type":"assistant","uuid":"a3","requestId":"rq3","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:01:02Z","message":{{"id":"m3","model":"claude-opus-5-5","content":[{{"type":"text","text":"checked"}}],"usage":{{"input_tokens":5,"cache_creation_input_tokens":38000,"cache_read_input_tokens":0,"output_tokens":10,"cache_creation":{{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":38000}}}}}}}}"#
        ),
        format!(
            r#"{{"type":"user","uuid":"u5","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:02:00Z","message":{{"role":"user","content":"<task-notification><summary>bg done</summary></task-notification>"}}}}"#
        ),
        format!(
            r#"{{"type":"user","uuid":"u6","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:03:00Z","message":{{"role":"user","content":"Stop hook feedback:\n[open-items]: check"}}}}"#
        ),
        format!(
            r#"{{"type":"user","uuid":"u7","sessionId":"sc1","cwd":{proj_str:?},"timestamp":"2026-12-26T00:04:00Z","message":{{"role":"user","content":"looks good"}}}}"#
        ),
    ]
    .join("\n");
    std::fs::write(cproj.join("sc1.jsonl"), claude_tr + "\n").unwrap();

    // Antigravity native session with step kinds, single-tool ratio, and cache busts (>20k & >=90s).
    let ag_dir = root.join("ag");
    let ag_uuid = "71400000-1111-2222-3333-444444444444";
    let ag_logs = ag_dir
        .join("brain")
        .join(ag_uuid)
        .join(".system_generated/logs");
    std::fs::create_dir_all(&ag_logs).unwrap();
    let ag_tr = [
        format!(
            r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-26T01:00:00Z","content":"Command Working Directory:\n{proj_str}\ngo"}}"#
        ),
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-26T01:00:05Z","model":"gemini-4-neon-high","input_tokens":30000,"cache_read_tokens":0,"output_tokens":400,"tool_calls":[{"name":"read_file","args":{"Path":"\"a.rs\""}}]}"#.to_string(),
        r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-26T01:01:40Z","model":"gemini-4-neon-high","input_tokens":28000,"cache_read_tokens":0,"output_tokens":300,"tool_calls":[{"name":"read_file","args":{"Path":"\"b.rs\""}},{"name":"edit_file","args":{"Path":"\"b.rs\""}}]}"#.to_string(),
    ]
    .join("\n");
    std::fs::write(ag_logs.join("transcript.jsonl"), ag_tr + "\n").unwrap();

    let out = root.join("out");
    let res = scan(
        root,
        &[
            "--project",
            &proj_str,
            "--out",
            out.to_str().unwrap(),
            "--claude-dir",
            claude_dir.to_str().unwrap(),
            "--antigravity-dir",
            ag_dir.to_str().unwrap(),
            "--codex-db",
            "/nonexistent/codex.sqlite",
            "--t3-db",
            "/nonexistent/t3.sqlite",
        ],
    );
    assert_eq!(
        res.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );

    let rows = read_jsonl(&out.join("sessions.jsonl"));
    let sc = session(&rows, "claude:sc1");
    assert_eq!(sc["by_step"]["Read"]["requests"], 1);
    assert_eq!(sc["by_step"]["Read"]["caused_cache_write_tokens"], 1200);
    assert_eq!(sc["by_step"]["(no-tool)"]["requests"], 2);
    assert_eq!(sc["by_step"]["(no-tool)"]["caused_cache_write_tokens"], 0);
    assert_eq!(sc["compactions"]["events"][0]["pre_tokens"], 168_000);
    assert_eq!(sc["compactions"]["events"][0]["post_tokens"], 17_000);
    assert_eq!(
        sc["compactions"]["events"][0]["next_request_cache_write_tokens"],
        38_000
    );
    assert_eq!(sc["turns_by_trigger"]["first_prompt"]["turns"], 1);
    assert_eq!(sc["turns_by_trigger"]["monitor_event"]["turns"], 1);
    assert_eq!(sc["turns_by_trigger"]["background_task"]["turns"], 1);
    assert_eq!(sc["turns_by_trigger"]["wake_up_hook"]["turns"], 1);
    assert_eq!(sc["turns_by_trigger"]["user_prompt"]["turns"], 1);
    assert!(
        sc["cost"]["basis"]
            .as_str()
            .unwrap()
            .contains("compaction summary calls are not in the transcript and are not counted")
    );

    let sa = session(&rows, &format!("antigravity:{ag_uuid}"));
    assert_eq!(sa["by_step"]["read_file"]["requests"], 2);
    assert_eq!(sa["by_step"]["read_file"]["single_tool_requests"], 1);
    assert_eq!(sa["by_step"]["read_file"]["single_tool_ratio"], 0.5);
    assert_eq!(sa["tool_batching"]["single_tool_ratio"], 0.5);
    assert_eq!(sa["cache_busts"]["spikes"], 1);
    assert_eq!(sa["cache_busts"]["spike_tokens"], 28_000);
    assert_eq!(sa["cache_busts"]["idle_evictions"], 1);
    assert_eq!(sa["cache_busts"]["idle_eviction_tokens"], 28_000);

    let md = report(&out);
    assert!(md.contains("## By step kind"), "{md}");
    assert!(md.contains("## Turns by trigger"), "{md}");
    assert!(
        md.contains("post-compaction next-request cache writes: 38,000 tokens"),
        "{md}"
    );
    assert!(md.contains("Antigravity cache busts"), "{md}");
}

#[test]
fn report_out_writes_atomically_for_absolute_and_bare_relative_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let claude = claude_tree(root);
    let scan_dir = root.join("scan-out");
    let res = scan(
        root,
        &[
            "--project",
            "/work/proj",
            "--out",
            scan_dir.to_str().unwrap(),
            "--claude-dir",
            claude.to_str().unwrap(),
            "--codex-db",
            "/nonexistent/a.sqlite",
            "--t3-db",
            "/nonexistent/b.sqlite",
        ],
    );
    assert_eq!(res.status.code(), Some(0));

    let bin = env!("CARGO_BIN_EXE_agentprof");
    let expected = report(&scan_dir);

    let leftover_temps = |dir: &Path| -> Vec<String> {
        let mut left: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        left.sort();
        left
    };

    // Absolute output path: initial write and atomic overwrite of existing file.
    let abs_dir = root.join("abs");
    std::fs::create_dir(&abs_dir).unwrap();
    let abs_out = abs_dir.join("report.md");
    std::fs::write(&abs_out, "stale report\n").unwrap();
    let st = Command::new(bin)
        .arg("report")
        .arg(&scan_dir)
        .arg("--out")
        .arg(&abs_out)
        .output()
        .unwrap();
    assert_eq!(
        st.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );
    assert!(st.stdout.is_empty());
    assert_eq!(std::fs::read_to_string(&abs_out).unwrap(), expected);
    assert!(leftover_temps(&abs_dir).is_empty());

    // Bare relative output path: parent() is empty ("") and must resolve to ".".
    let rel_dir = root.join("rel");
    std::fs::create_dir(&rel_dir).unwrap();
    let rel_out = rel_dir.join("report.md");
    std::fs::write(&rel_out, "stale relative report\n").unwrap();
    let st = Command::new(bin)
        .current_dir(&rel_dir)
        .arg("report")
        .arg(&scan_dir)
        .args(["--out", "report.md"])
        .output()
        .unwrap();
    assert_eq!(
        st.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );
    assert!(st.stdout.is_empty());
    assert_eq!(std::fs::read_to_string(&rel_out).unwrap(), expected);
    assert!(leftover_temps(&rel_dir).is_empty());

    // Rename failure (destination is an existing directory) fails cleanly with
    // exit code 2 and leaves zero .tmp files behind.
    let occupied = rel_dir.join("occupied");
    std::fs::create_dir(&occupied).unwrap();
    let st = Command::new(bin)
        .current_dir(&rel_dir)
        .arg("report")
        .arg(&scan_dir)
        .args(["--out", "occupied"])
        .output()
        .unwrap();
    assert_eq!(st.status.code(), Some(2));
    assert!(occupied.is_dir());
    assert!(leftover_temps(&rel_dir).is_empty());
}
