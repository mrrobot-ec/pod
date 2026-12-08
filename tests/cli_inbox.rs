//! What `inbox` and `check` put on stdout: a cut body says it was cut, open
//! questions can be listed, and mail a closed pipe never took stays unread.

mod support;

use std::process::Stdio;

use chrono::{Duration, Utc};
use serde_json::Value;
use support::{TestEnv, fake_caller_env};

const RUN: &str = "run_000000000001";
const TASK: &str = "task_000000000001";
const DISPATCH: &str = "ctx_000000000001";
const LONG: &str = "msg_000000000001";
const SHORT: &str = "msg_000000000002";
const ASKED: &str = "msg_000000000003";
const ANSWERED: &str = "msg_000000000004";

fn long_body() -> String {
    // Multi-byte characters: the cut and the counts are in characters.
    format!("{}{}", "é".repeat(200), "z".repeat(300))
}

/// A worker `worker-a` with two unread follow-ups, and two questions of its
/// own in the Run mailbox, one still pending.
fn seed(env: &TestEnv) {
    let now = Utc::now();
    let asked = (now - Duration::seconds(120)).to_rfc3339();
    let now = now.to_rfc3339();
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "INSERT INTO runs (id, objective, coordinator_terminal_id, coordinator_handle, consumer_generation, home_cwd, depth, created_at, updated_at) VALUES (?1, 'test', 'term-coordinator', 'coordinator', 1, '/tmp', 0, ?2, ?2)",
                (RUN, &now),
            )?;
            tx.0.execute(
                "INSERT INTO tasks (id, run_id, spec, status, deps, created_by_terminal_id, created_at) VALUES (?1, ?2, 'spec', 'dispatched', '[]', 'term-coordinator', ?3)",
                (TASK, RUN, &now),
            )?;
            tx.0.execute(
                "INSERT INTO dispatches (id, run_id, task_id, status, failure_count, depth, assignee_handle, assignee_terminal_id, assignee_pid, agent_kind, created_at) VALUES (?1, ?2, ?3, 'dispatched', 0, 1, 'worker-a', 'term-worker', ?4, 'codex', ?5)",
                (DISPATCH, RUN, TASK, std::process::id(), &now),
            )?;
            tx.0.execute(
                "INSERT INTO workers (dispatch_id, state, terminal_id, terminal_state, owns_pane, created_at, updated_at) VALUES (?1, 'ready', 'term-worker', 'active', 1, ?2, ?2)",
                (DISPATCH, &now),
            )?;
            let message = "INSERT INTO messages (id,run_id,mailbox,from_handle,subject,body,type,priority,read,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,'normal',0,?8)";
            let worker = format!("dispatch:{DISPATCH}");
            let run = format!("run:{RUN}");
            for (id, mailbox, from, body, kind, at) in [
                (LONG, &worker, "coordinator", long_body(), "status", &now),
                (SHORT, &worker, "coordinator", "short".into(), "status", &now),
                (ASKED, &run, "worker-a", "v1 or v2?".into(), "question", &asked),
                (ANSWERED, &run, "worker-a", "old one".into(), "question", &asked),
            ] {
                tx.0.execute(
                    message,
                    (id, RUN, mailbox, from, "subject", body, kind, at),
                )?;
            }
            for (id, status) in [(ASKED, "pending"), (ANSWERED, "answered")] {
                tx.0.execute(
                    "INSERT INTO questions (message_id, run_id, dispatch_id, asker_handle, status, created_at) VALUES (?1, ?2, ?3, 'worker-a', ?4, ?5)",
                    (id, RUN, DISPATCH, status, &asked),
                )?;
            }
            Ok(())
        })
        .unwrap();
}

fn json(env: &TestEnv, args: &[&str]) -> Value {
    let output = env.pod(None).args(args).arg("--json").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn message<'a>(value: &'a Value, id: &str) -> &'a Value {
    value["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("{id} not in {value}"))
}

#[test]
fn inbox_json_flags_a_cut_body_and_leaves_others_alone() {
    let env = TestEnv::new();
    seed(&env);
    let value = json(&env, &["inbox", "--terminal", "worker-a", "--run", RUN]);

    let cut = message(&value, LONG);
    assert_eq!(cut["body"], "é".repeat(200));
    assert_eq!(cut["bodyTruncated"], true);
    assert_eq!(cut["bodyChars"], 500);
    let whole = message(&value, SHORT);
    assert_eq!(whole["body"], "short");
    assert!(whole.get("bodyTruncated").is_none(), "{whole}");
    assert!(whole.get("bodyChars").is_none(), "{whole}");
}

#[test]
fn inbox_for_a_person_ends_a_cut_body_with_the_command_that_prints_it() {
    let env = TestEnv::new();
    seed(&env);
    let output = env
        .pod(None)
        .args(["inbox", "--terminal", "worker-a", "--run", RUN])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();

    assert_eq!(
        message(&value, LONG)["body"],
        format!(
            "{}... (+300 chars; full text: pod inbox --id {LONG})",
            "é".repeat(200)
        )
    );
}

#[test]
fn inbox_full_and_inbox_id_print_the_whole_body() {
    let env = TestEnv::new();
    seed(&env);
    let full = json(
        &env,
        &["inbox", "--terminal", "worker-a", "--run", RUN, "--full"],
    );
    assert_eq!(message(&full, LONG)["body"], long_body());
    assert!(message(&full, LONG).get("bodyTruncated").is_none());

    let one = json(&env, &["inbox", "--id", LONG]);
    assert_eq!(one["count"], 1);
    assert_eq!(one["mailbox"], format!("dispatch:{DISPATCH}"));
    assert_eq!(message(&one, LONG)["body"], long_body());
    assert_eq!(message(&one, LONG)["read"], false, "reading marks nothing");
}

#[test]
fn inbox_id_that_does_not_exist_says_how_to_find_one() {
    let env = TestEnv::new();
    seed(&env);
    let output = env
        .pod(None)
        .args(["inbox", "--id", "msg_ffffffffffff", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown message msg_ffffffffffff"),
        "{stderr}"
    );
    assert!(stderr.contains("pod inbox --run <run_id>"), "{stderr}");
}

#[test]
fn inbox_questions_lists_only_the_pending_ones() {
    let env = TestEnv::new();
    seed(&env);
    let value = json(&env, &["inbox", "--questions", "--run", RUN]);

    assert_eq!(value["mailbox"], format!("run:{RUN}"));
    assert_eq!(value["count"], 1, "{value}");
    let question = &value["questions"][0];
    assert_eq!(question["messageId"], ASKED);
    assert_eq!(question["askerHandle"], "worker-a");
    assert_eq!(question["dispatchId"], DISPATCH);
    assert_eq!(question["body"], "v1 or v2?");
    assert!(
        question["ageSeconds"].as_i64().unwrap() >= 120,
        "{question}"
    );
}

#[test]
fn inbox_questions_is_for_a_run_not_one_worker_or_message() {
    let env = TestEnv::new();
    seed(&env);
    for extra in [["--terminal", "worker-a"], ["--id", LONG]] {
        env.pod(None)
            .args(["inbox", "--questions", "--run", RUN])
            .args(extra)
            .assert()
            .code(2);
    }
}

fn unread(env: &TestEnv) -> i64 {
    env.engine
        .store
        .read(|tx| {
            Ok(tx.0.query_row(
                "SELECT COUNT(*) FROM messages WHERE mailbox = ?1 AND read = 0",
                [format!("dispatch:{DISPATCH}")],
                |row| row.get(0),
            )?)
        })
        .unwrap()
}

/// `check --terminal` with a stdout whose reader is already gone.
fn check_into_a_closed_pipe(env: &TestEnv) -> std::process::Output {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    std::process::Command::new(env!("CARGO_BIN_EXE_pod"))
        .args(["check", "--terminal", "worker-a", "--json"])
        .env_clear()
        .env("HOME", env.tmp.path())
        .env("POD_STATE_DIR", env.tmp.path().join("state"))
        .env("HERDR_SOCKET_PATH", "/tmp/herdr/test.sock")
        .env("POD_FAKE_HERDR", "1")
        .envs(fake_caller_env("term-worker"))
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

#[test]
fn check_keeps_messages_unread_when_stdout_is_closed() {
    let env = TestEnv::new();
    seed(&env);

    let output = check_into_a_closed_pipe(&env);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("stay unread"), "{stderr}");
    assert!(stderr.contains("pod check --terminal worker-a"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(unread(&env), 2);
    // The next check, read in full, gets them and marks them.
    env.pod(Some("term-worker"))
        .args(["check", "--terminal", "worker-a", "--json"])
        .assert()
        .success()
        .stdout(predicates::str::contains(LONG));
    assert_eq!(unread(&env), 0);
}
