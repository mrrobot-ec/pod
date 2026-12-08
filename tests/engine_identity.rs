//! Worker identity (spec 3.4): a recorded agent pid that has died is
//! re-anchored through the pane, and a refused report reaches the
//! coordinator.

mod support;

use std::process::{Child, Command};
use std::str::FromStr;

use chrono::Duration;
use pod::ErrorCode;
use pod::engine::deliveries;
use pod::engine::messages::{self, SendInput};
use pod::herdr::{AgentInfo, AgentStatus, ProcessInfo};
use pod::ids::{DispatchId, TaskId};
use support::TestEnv;

const RUN: &str = "run_000000000001";
const TASK: &str = "task_000000000001";
const DISPATCH: &str = "ctx_000000000001";
const TERMINAL: &str = "term-worker";
const PANE: &str = "pane-term-worker";
const HANDLE: &str = "worker-a";

fn seed(env: &TestEnv, agent_pid: u32) {
    let now = env.clock.0.lock().unwrap().to_rfc3339();
    env.engine.store.tx(|tx| {
        tx.0.execute("INSERT INTO runs (id, objective, coordinator_terminal_id, coordinator_handle, consumer_generation, home_cwd, depth, created_at, updated_at) VALUES (?1, 'test', 'term-coordinator', 'coordinator', 1, '/tmp', 0, ?2, ?2)", (RUN, &now))?;
        tx.0.execute("INSERT INTO tasks (id, run_id, spec, status, deps, created_by_terminal_id, created_at) VALUES (?1, ?2, 'spec', 'dispatched', '[]', 'term-coordinator', ?3)", (TASK, RUN, &now))?;
        tx.0.execute("INSERT INTO dispatches (id, run_id, task_id, status, failure_count, depth, assignee_handle, assignee_terminal_id, assignee_pid, agent_kind, created_at) VALUES (?1, ?2, ?3, 'dispatched', 0, 1, ?4, ?5, ?6, 'claude', ?7)", (DISPATCH, RUN, TASK, HANDLE, TERMINAL, agent_pid, &now))?;
        tx.0.execute("INSERT INTO workers (dispatch_id, state, pane_id, terminal_id, terminal_state, owns_pane, session_id, created_at, updated_at) VALUES (?1, 'ready', ?2, ?3, 'active', 1, 'session-1', ?4, ?4)", (DISPATCH, PANE, TERMINAL, &now))?;
        Ok(())
    }).unwrap();
}

fn input(message_type: &str, subject: &str) -> SendInput {
    SendInput {
        to: None,
        subject: subject.into(),
        body: None,
        r#type: message_type.into(),
        priority: "normal".into(),
        thread_id: None,
        payload: None,
        task_id: Some(TaskId::from_str(TASK).unwrap()),
        dispatch_id: Some(DispatchId::from_str(DISPATCH).unwrap()),
        outcome: None,
        reason: None,
        reason_target: None,
        files_modified: Vec::new(),
        report_path: None,
        phase: None,
        evidence: None,
        recommendation: None,
        from: None,
    }
}

/// The pid of a process that has already exited.
fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// A live process in its own session: neither an ancestor of this test nor on
/// its terminal.
struct Stranger(Child);

impl Stranger {
    fn spawn() -> Self {
        let mut command = Command::new("sleep");
        command.arg("30");
        // SAFETY: `setsid` is async-signal-safe and touches nothing of the
        // parent's state between fork and exec.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut command, || {
                libc::setsid();
                Ok(())
            });
        }
        Self(command.spawn().unwrap())
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The worker pane as herdr sees it: this test's parent is the shell, this
/// test process the agent, and `caller` a `pod` command the agent runs.
fn pane_around(env: &TestEnv) {
    env.herdr.set_pane_processes(
        PANE,
        ProcessInfo {
            shell_pid: std::os::unix::process::parent_id(),
            foreground_pid: std::process::id(),
            pids: vec![std::os::unix::process::parent_id(), std::process::id()],
        },
    );
}

fn agent_pid(env: &TestEnv) -> Option<u32> {
    env.engine
        .store
        .read(|tx| {
            Ok(
                pod::store::rows::dispatches::get(tx, &DispatchId::from_str(DISPATCH).unwrap())?
                    .unwrap()
                    .assignee_pid,
            )
        })
        .unwrap()
}

#[test]
fn a_dead_agent_pid_is_re_anchored_to_the_pane_the_caller_runs_in() {
    let mut env = TestEnv::new();
    let dead = dead_pid();
    seed(&env, dead);
    pane_around(&env);
    let call = Stranger::spawn();
    // `call` is a child of this process, so it descends from the pane's agent.
    env.as_caller(TERMINAL, call.0.id());
    let receipt = messages::send(&env.engine, input("heartbeat", "alive")).unwrap();
    assert!(
        receipt
            .warnings
            .iter()
            .any(|warning| warning.contains(&dead.to_string())),
        "{:?}",
        receipt.warnings
    );
    assert_eq!(agent_pid(&env), Some(std::process::id()));

    let next = messages::send(&env.engine, input("heartbeat", "alive")).unwrap();
    assert!(next.warnings.is_empty(), "{:?}", next.warnings);
}

#[test]
fn a_dead_agent_pid_with_a_caller_outside_the_pane_is_refused() {
    let mut env = TestEnv::new();
    let dead = dead_pid();
    seed(&env, dead);
    let shell = Stranger::spawn();
    env.herdr.set_pane_processes(
        PANE,
        ProcessInfo {
            shell_pid: shell.0.id(),
            foreground_pid: shell.0.id(),
            pids: vec![shell.0.id()],
        },
    );
    env.as_caller(TERMINAL, std::process::id());
    let error = messages::send(&env.engine, input("heartbeat", "alive")).unwrap_err();
    assert_eq!(error.code, ErrorCode::WorkerIdentityChanged);
    assert_eq!(agent_pid(&env), Some(dead));
}

#[test]
fn a_live_foreign_agent_pid_is_still_refused() {
    let mut env = TestEnv::new();
    let stranger = Stranger::spawn();
    seed(&env, stranger.0.id());
    pane_around(&env);
    env.as_caller(TERMINAL, std::process::id());
    let error = messages::send(&env.engine, input("heartbeat", "alive")).unwrap_err();
    assert_eq!(error.code, ErrorCode::WorkerIdentityChanged);
    assert_eq!(agent_pid(&env), Some(stranger.0.id()));
}

#[test]
fn a_changed_session_id_is_still_refused() {
    let mut env = TestEnv::new();
    seed(&env, dead_pid());
    pane_around(&env);
    env.herdr.set_agent(
        HANDLE,
        AgentInfo {
            name: HANDLE.into(),
            kind: "claude".into(),
            pane_id: PANE.into(),
            pid: std::process::id(),
            status: AgentStatus::Working,
            session_id: Some("session-2".into()),
            session_path: None,
            needs_input: Vec::new(),
            observed_at: chrono::Utc::now(),
        },
    );
    env.as_caller(TERMINAL, std::process::id());
    let error = messages::send(&env.engine, input("heartbeat", "alive")).unwrap_err();
    assert_eq!(error.code, ErrorCode::WorkerIdentityChanged);
}

#[test]
fn an_unreadable_pane_falls_back_to_terminal_identity() {
    let mut env = TestEnv::new();
    let dead = dead_pid();
    seed(&env, dead);
    env.herdr.fail_pane_process_info(PANE, "pane is gone");
    env.as_caller(TERMINAL, std::process::id());
    let receipt = messages::send(&env.engine, input("heartbeat", "alive")).unwrap();
    assert!(
        receipt
            .warnings
            .iter()
            .any(|warning| warning.contains("terminal identity")),
        "{:?}",
        receipt.warnings
    );
    assert_eq!(agent_pid(&env), Some(dead));
}

fn refusal_notices(env: &TestEnv) -> Vec<deliveries::MessageRow> {
    deliveries::check_all(&env.engine, &format!("run:{RUN}"), &["escalation".into()]).unwrap()
}

#[test]
fn a_refused_report_reaches_the_coordinator_once_per_hour() {
    let mut env = TestEnv::new();
    let stranger = Stranger::spawn();
    seed(&env, stranger.0.id());
    env.as_caller(TERMINAL, std::process::id());
    messages::send(&env.engine, input("heartbeat", "first beat")).unwrap_err();
    messages::send(&env.engine, input("heartbeat", "second beat")).unwrap_err();

    env.as_caller("term-coordinator", std::process::id());
    let delivery = deliveries::check_consume(&env.engine, &format!("run:{RUN}")).unwrap();
    let notices: Vec<_> = delivery
        .messages
        .iter()
        .filter(|row| row.r#type == "escalation")
        .collect();
    assert_eq!(notices.len(), 1, "{:?}", delivery.messages);
    assert_eq!(notices[0].from_handle, "pod");
    assert_eq!(
        notices[0].subject,
        format!("Refused report from {HANDLE}: worker_identity_changed")
    );
    assert!(notices[0].body.as_deref().unwrap().contains("first beat"));
    assert!(!notices[0].read);

    *env.clock.0.lock().unwrap() += Duration::minutes(61);
    env.as_caller(TERMINAL, std::process::id());
    messages::send(&env.engine, input("heartbeat", "third beat")).unwrap_err();
    assert_eq!(refusal_notices(&env).len(), 2);
}

#[test]
fn a_correctable_refusal_raises_no_escalation() {
    let mut env = TestEnv::new();
    seed(&env, std::process::id());
    env.as_caller(TERMINAL, std::process::id());
    let mut value = input("worker_done", "no reason");
    value.outcome = Some("failed".into());
    assert_eq!(
        messages::send(&env.engine, value).unwrap_err().code,
        ErrorCode::ClosureReasonRequired
    );
    assert!(refusal_notices(&env).is_empty());
}

/// A worker in a pane whose recorded agent is someone else.
fn refused_env() -> (TestEnv, Stranger) {
    let mut env = TestEnv::new();
    let stranger = Stranger::spawn();
    seed(&env, stranger.0.id());
    env.as_caller(TERMINAL, std::process::id());
    (env, stranger)
}

#[test]
fn an_identity_refusal_tells_the_worker_to_carry_on() {
    let (env, _stranger) = refused_env();
    let error = messages::send(&env.engine, input("heartbeat", "alive")).unwrap_err();
    assert_eq!(error.code, ErrorCode::WorkerIdentityChanged);
    let steps = error.next_steps.join("\n");
    assert!(!steps.contains("go idle"), "{steps}");
    assert!(!steps.contains("stop work"), "{steps}");
    assert!(steps.contains("stored"), "{steps}");
    assert!(steps.contains("Do not send it again"), "{steps}");
    assert!(steps.contains("Carry on with your task"), "{steps}");
    assert!(
        steps.contains(&format!("pod check --terminal {HANDLE} --json")),
        "{steps}"
    );
    let notice = refusal_notices(&env).pop().unwrap();
    let recommendation = notice.recommendation.unwrap();
    assert!(!recommendation.contains("told to stop"), "{recommendation}");
    assert!(
        recommendation.contains(&format!("pod worker-restart --dispatch {DISPATCH}")),
        "{recommendation}"
    );
}

fn long_report() -> SendInput {
    let mut value = input("worker_done", "finished");
    value.body = Some(format!("{}THE-END", "a finding. ".repeat(2000)));
    value.outcome = Some("failed".into());
    value.reason = Some("blocked_on".into());
    value.reason_target = Some("task_00000000000f".into());
    value.files_modified = vec!["src/a.rs".into(), "src/b.rs".into()];
    value.report_path = Some("notes/report.md".into());
    value
}

/// A refused heartbeat in the same hour must not swallow the report's notice.
#[test]
fn a_refused_worker_done_reaches_the_coordinator_whole() {
    let (env, _stranger) = refused_env();
    messages::send(&env.engine, input("heartbeat", "alive")).unwrap_err();
    let report = long_report();
    let body = report.body.clone().unwrap();
    messages::send(&env.engine, report).unwrap_err();
    let notices = refusal_notices(&env);
    assert_eq!(notices.len(), 2, "{notices:?}");
    let notice = notices
        .iter()
        .find(|notice| {
            notice
                .body
                .as_deref()
                .unwrap()
                .contains("Refused subject: finished")
        })
        .expect("the report has its own notice");
    let text = notice.body.clone().unwrap();
    assert!(text.contains(&body), "the body is cut");
    for field in [
        "outcome: failed",
        "reason: blocked_on",
        "reason_target: task_00000000000f",
        "src/a.rs",
        "src/b.rs",
        "report_path: notes/report.md",
    ] {
        assert!(text.contains(field), "{field} missing");
    }
    let recommendation = notice.recommendation.clone().unwrap();
    assert!(
        recommendation.contains("no command that settles"),
        "{recommendation}"
    );
    assert!(
        recommendation.contains(&format!("pod task-update --id {TASK} --status failed")),
        "{recommendation}"
    );
}

/// The commands the recommendation names, run as written, record the result.
#[test]
fn the_recorded_recovery_for_a_refused_report_works() {
    let (env, _stranger) = refused_env();
    let mut report = input("worker_done", "finished");
    report.body = Some("All done.".into());
    report.outcome = Some("succeeded".into());
    messages::send(&env.engine, report).unwrap_err();
    let recommendation = refusal_notices(&env).pop().unwrap().recommendation.unwrap();
    let commands: Vec<Vec<String>> = recommendation
        .lines()
        .filter_map(|line| line.strip_prefix("pod "))
        .map(|line| {
            // The only quoted argument is the JSON given to --result.
            let (head, json) = match line.split_once(" '") {
                Some((head, json)) => (head, Some(json.trim_end_matches('\''))),
                None => (line, None),
            };
            head.split(' ').chain(json).map(str::to_owned).collect()
        })
        .collect();
    assert_eq!(
        commands.iter().map(|c| c[0].as_str()).collect::<Vec<_>>(),
        [
            "worker-read",
            "worker-stop",
            "worker-release",
            "task-update"
        ],
        "{recommendation}"
    );
    for args in &commands[1..] {
        env.pod(Some("term-coordinator"))
            .args(args)
            .assert()
            .success();
    }
    let task = env
        .engine
        .store
        .read(|tx| pod::store::rows::tasks::get(tx, &TaskId::from_str(TASK).unwrap()))
        .unwrap()
        .unwrap();
    assert_eq!(task.status, "completed");
    assert_eq!(task.result.unwrap()["outcome"], "succeeded");
}
