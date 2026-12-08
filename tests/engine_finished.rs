//! Finished workers: mail to them is refused, mail they left unread is
//! reported, `reply` reaches only a live sender, and a fenced `check` tells
//! the coordinator.

mod support;

use std::str::FromStr;

use chrono::Duration;
use pod::ErrorCode;
use pod::engine::deliveries::{self, MessageRow};
use pod::engine::messages::{self, SendInput, SendReceipt};
use pod::engine::{questions, waiting, wake};
use pod::ids::{DispatchId, MessageId, TaskId};
use support::TestEnv;

const RUN: &str = "run_000000000001";
const TASK: &str = "task_000000000001";
const DISPATCH: &str = "ctx_000000000001";
const TERMINAL: &str = "term-worker";
const HANDLE: &str = "worker-a";
const COORDINATOR: &str = "term-coordinator";

fn seeded() -> TestEnv {
    let env = TestEnv::new();
    let now = env.clock.0.lock().unwrap().to_rfc3339();
    env.engine.store.tx(|tx| {
        tx.0.execute("INSERT INTO runs (id, objective, coordinator_terminal_id, coordinator_handle, consumer_generation, home_cwd, depth, created_at, updated_at) VALUES (?1, 'test', 'term-coordinator', 'coordinator', 1, '/tmp', 0, ?2, ?2)", (RUN, &now))?;
        tx.0.execute("INSERT INTO tasks (id, run_id, spec, status, deps, created_by_terminal_id, created_at) VALUES (?1, ?2, 'spec', 'dispatched', '[]', 'term-coordinator', ?3)", (TASK, RUN, &now))?;
        tx.0.execute("INSERT INTO dispatches (id, run_id, task_id, status, failure_count, depth, assignee_handle, assignee_terminal_id, assignee_pid, agent_kind, created_at) VALUES (?1, ?2, ?3, 'dispatched', 0, 1, ?4, ?5, ?6, 'claude', ?7)", (DISPATCH, RUN, TASK, HANDLE, TERMINAL, std::process::id(), &now))?;
        tx.0.execute("INSERT INTO workers (dispatch_id, state, pane_id, terminal_id, terminal_state, owns_pane, created_at, updated_at) VALUES (?1, 'ready', 'pane-term-worker', ?2, 'active', 1, ?3, ?3)", (DISPATCH, TERMINAL, &now))?;
        Ok(())
    }).unwrap();
    env
}

fn input(message_type: &str, subject: &str) -> SendInput {
    SendInput {
        to: None,
        subject: subject.into(),
        body: Some("body".into()),
        r#type: message_type.into(),
        priority: "normal".into(),
        thread_id: None,
        payload: None,
        task_id: None,
        dispatch_id: None,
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

fn to(env: &mut TestEnv, recipient: &str, subject: &str) -> pod::error::Result<SendReceipt> {
    env.as_caller(COORDINATOR, std::process::id());
    let mut value = input("status", subject);
    value.to = Some(recipient.into());
    messages::send(&env.engine, value)
}

fn done(env: &mut TestEnv) -> SendReceipt {
    env.as_caller(TERMINAL, std::process::id());
    let mut value = input("worker_done", "finished");
    value.task_id = Some(TaskId::from_str(TASK).unwrap());
    value.dispatch_id = Some(DispatchId::from_str(DISPATCH).unwrap());
    value.outcome = Some("succeeded".into());
    messages::send(&env.engine, value).unwrap()
}

fn run_mail(env: &TestEnv) -> Vec<MessageRow> {
    deliveries::check_all(&env.engine, &format!("run:{RUN}"), &[]).unwrap()
}

fn notices(env: &TestEnv, subject_prefix: &str) -> Vec<MessageRow> {
    run_mail(env)
        .into_iter()
        .filter(|row| row.from_handle == "pod" && row.subject.starts_with(subject_prefix))
        .collect()
}

fn count(env: &TestEnv, mailbox: &str) -> usize {
    deliveries::check_all(&env.engine, mailbox, &[])
        .unwrap()
        .len()
}

#[test]
fn mail_to_a_settled_dispatch_is_refused_by_id_and_by_handle() {
    let mut env = seeded();
    done(&mut env);
    let settled_at = env.clock.0.lock().unwrap().to_rfc3339();
    for recipient in [format!("dispatch:{DISPATCH}"), HANDLE.to_owned()] {
        let error = to(&mut env, &recipient, "one more thing").unwrap_err();
        assert_eq!(error.code, ErrorCode::DispatchSettled, "{recipient}");
        assert_eq!(
            error.message,
            format!(
                "Dispatch {DISPATCH} ({HANDLE}) settled at {settled_at}; its worker will not act on new mail"
            )
        );
        let steps = error.next_steps.join("\n");
        assert!(
            steps.contains(&format!("pod worker-start --terminal {HANDLE} --spec")),
            "{steps}"
        );
        assert!(
            steps.contains(&format!("pod worker-restart --dispatch {DISPATCH}")),
            "{steps}"
        );
    }
    assert_eq!(count(&env, &format!("dispatch:{DISPATCH}")), 0);
}

#[test]
fn an_unknown_handle_is_still_an_invalid_recipient() {
    let mut env = seeded();
    let error = to(&mut env, "nobody", "hello").unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRecipient);
}

#[test]
fn worker_done_with_unread_mail_warns_both_sides() {
    let mut env = seeded();
    to(&mut env, HANDLE, "rebase first").unwrap();
    to(&mut env, HANDLE, "and bump the version").unwrap();
    let receipt = done(&mut env);
    assert!(
        receipt.warnings.iter().any(
            |warning| warning.contains("2 unread messages") && warning.contains("rebase first")
        ),
        "{:?}",
        receipt.warnings
    );
    let found = notices(&env, "Unread mail at worker_done:");
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].subject,
        format!("Unread mail at worker_done: {HANDLE} (2 messages)")
    );
    assert_eq!(found[0].r#type, "escalation");
    assert!(!found[0].read);
    let body = found[0].body.as_deref().unwrap();
    assert!(
        body.contains("rebase first") && body.contains("and bump the version"),
        "{body}"
    );
    // The finished worker is not nudged about mail it can no longer read.
    let attempt = wake::after_commit_nudge(&env.engine, &format!("dispatch:{DISPATCH}")).unwrap();
    assert!(
        attempt.is_none_or(|row| row.outcome != "delivered"),
        "a settled worker was nudged"
    );
    assert!(env.herdr.submissions().is_empty());
}

#[test]
fn worker_done_with_a_read_mailbox_raises_nothing() {
    let mut env = seeded();
    to(&mut env, HANDLE, "rebase first").unwrap();
    env.as_caller(TERMINAL, std::process::id());
    deliveries::worker_check(&env.engine, HANDLE).unwrap();
    assert!(done(&mut env).warnings.is_empty());
    assert!(notices(&env, "Unread mail").is_empty());
}

#[test]
fn a_finished_workers_own_messages_say_when_its_dispatch_settled() {
    let mut env = seeded();
    done(&mut env);
    let settled_at = env.clock.0.lock().unwrap().to_rfc3339();
    let expected = format!("your Dispatch {DISPATCH} settled at {settled_at}");
    env.as_caller(TERMINAL, std::process::id());

    let mut beat = input("heartbeat", "alive");
    beat.dispatch_id = Some(DispatchId::from_str(DISPATCH).unwrap());
    let beat = messages::send(&env.engine, beat).unwrap_err();
    assert_eq!(beat.code, ErrorCode::CallerFenced);

    let status = messages::send(&env.engine, input("status", "also done")).unwrap_err();
    assert_eq!(status.code, ErrorCode::InvalidRecipient);

    let ask = questions::ask_store(&env.engine, "more?", &[], None).unwrap_err();
    assert_eq!(ask.code, ErrorCode::CallerFenced);

    for error in [beat, status, ask] {
        assert!(error.message.contains(&expected), "{}", error.message);
        assert!(
            error.message.contains("start a new dispatch"),
            "{}",
            error.message
        );
        assert!(
            error.next_steps.join("\n").contains("go idle"),
            "{:?}",
            error.next_steps
        );
    }
}

/// `ask` hands the answer to the worker, so it is not mail left unread.
#[test]
fn an_answer_ask_returned_is_not_unread_mail() {
    let mut env = seeded();
    env.as_caller(TERMINAL, std::process::id());
    let (question, _) = questions::ask_store(&env.engine, "which?", &[], None).unwrap();
    env.as_caller(COORDINATOR, std::process::id());
    questions::reply(&env.engine, &question, "b").unwrap();
    env.as_caller(TERMINAL, std::process::id());
    assert_eq!(
        waiting::ask_wait(&env.engine, &question, 0).unwrap(),
        waiting::AskOutcome::Answered("b".into())
    );
    assert!(done(&mut env).warnings.is_empty());
    assert!(notices(&env, "Unread mail").is_empty());
}

/// A status the worker sends the coordinator, as a decision request.
fn worker_status(env: &mut TestEnv, subject: &str) -> MessageId {
    env.as_caller(TERMINAL, std::process::id());
    messages::send(&env.engine, input("status", subject))
        .unwrap()
        .message_ids
        .remove(0)
}

#[test]
fn reply_to_a_status_reaches_the_senders_mailbox_in_a_thread() {
    let mut env = seeded();
    let asked = worker_status(&mut env, "need a decision");
    env.as_caller(COORDINATOR, std::process::id());
    let reply = questions::reply(&env.engine, &asked, "take option b").unwrap();
    assert!(reply.question.is_none());
    assert_eq!(reply.answer.mailbox, format!("dispatch:{DISPATCH}"));
    assert_eq!(reply.answer.thread_id.as_deref(), Some(asked.as_str()));
    assert_eq!(reply.answer.from_handle, "coordinator");
    assert_eq!(reply.answer.subject, "Re: need a decision");

    env.as_caller(TERMINAL, std::process::id());
    let mail = deliveries::worker_check(&env.engine, HANDLE).unwrap();
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].body.as_deref(), Some("take option b"));
}

#[test]
fn reply_to_a_settled_sender_is_dispatch_settled() {
    let mut env = seeded();
    let asked = worker_status(&mut env, "need a decision");
    done(&mut env);
    env.as_caller(COORDINATOR, std::process::id());
    let error = questions::reply(&env.engine, &asked, "too late").unwrap_err();
    assert_eq!(error.code, ErrorCode::DispatchSettled);
    assert_eq!(count(&env, &format!("dispatch:{DISPATCH}")), 0);
}

#[test]
fn reply_to_a_message_no_worker_sent_names_the_command_to_use() {
    let mut env = seeded();
    to(&mut env, HANDLE, "rebase first").unwrap();
    done(&mut env);
    let notice = notices(&env, "Unread mail").remove(0);
    env.as_caller(COORDINATOR, std::process::id());
    let error = questions::reply(&env.engine, &notice.id, "ok").unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRecipient);
    assert!(error.message.contains("from pod"), "{}", error.message);
    assert!(
        error.next_steps.join("\n").contains("pod send --to"),
        "{:?}",
        error.next_steps
    );
}

fn fenced_check(env: &mut TestEnv) {
    env.as_caller(TERMINAL, std::process::id());
    let error = deliveries::worker_check(&env.engine, HANDLE).unwrap_err();
    assert_eq!(error.code, ErrorCode::ConsumerFenced);
}

#[test]
fn a_fenced_check_from_a_worker_pane_is_reported_once_an_hour() {
    let mut env = seeded();
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE dispatches SET status = 'failed', last_failure = 'preamble injection typed nothing' WHERE id = ?1",
                [DISPATCH],
            )?;
            Ok(())
        })
        .unwrap();
    fenced_check(&mut env);
    fenced_check(&mut env);
    let found = notices(&env, "Worker idle without a dispatch:");
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].subject,
        format!("Worker idle without a dispatch: {HANDLE}")
    );
    assert_eq!(found[0].r#type, "escalation");
    let body = found[0].body.as_deref().unwrap();
    assert!(body.contains("preamble injection typed nothing"), "{body}");
    assert!(
        found[0]
            .recommendation
            .as_deref()
            .unwrap()
            .contains(&format!("pod worker-start --terminal {HANDLE} --spec")),
    );

    *env.clock.0.lock().unwrap() += Duration::minutes(61);
    fenced_check(&mut env);
    assert_eq!(notices(&env, "Worker idle without a dispatch:").len(), 2);
}

#[test]
fn a_fenced_check_from_another_terminal_or_a_starting_worker_is_silent() {
    let mut env = seeded();
    env.as_caller(COORDINATOR, std::process::id());
    deliveries::worker_check(&env.engine, HANDLE).unwrap_err();
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE dispatches SET status = 'pending' WHERE id = ?1",
                [DISPATCH],
            )?;
            Ok(())
        })
        .unwrap();
    fenced_check(&mut env);
    assert!(notices(&env, "Worker idle").is_empty());
}

#[test]
fn the_check_command_reports_a_fenced_worker_too() {
    let mut env = seeded();
    done(&mut env);
    env.pod(Some(TERMINAL))
        .args(["check", "--terminal", HANDLE, "--json"])
        .assert()
        .failure();
    assert_eq!(notices(&env, "Worker idle without a dispatch:").len(), 1);
}
