//! A worker that never started, and what kind of silence a started one is in
//! (tickets 11-14 items 7 and 8, 11-11 items 1 to 3, 11-12 item 2, 11-19
//! item 4).

#[path = "support/fleet.rs"]
mod fleet;
mod support;

use fleet::*;
use pod::engine::observe::{self, Projection};
use pod::engine::stall;
use pod::herdr::{AgentStatus, ProcessInfo};
use support::TestEnv;

fn setup() -> (TestEnv, Seeded, FakeProcesses) {
    let mut env = TestEnv::new();
    let processes = FakeProcesses::install(&mut env);
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    processes.add(shell_pid(&worker), 1, 7_200, "-zsh");
    processes.add(agent_pid(&worker), shell_pid(&worker), 3_600, "claude");
    (env, worker, processes)
}

fn sweep(env: &TestEnv) {
    stall::sweep(&env.engine, &run_id()).unwrap();
}

fn project(env: &TestEnv, worker: &Seeded) -> Projection {
    env.engine
        .store
        .read(|tx| observe::project(tx, now(env), &worker.dispatch))
        .unwrap()
}

fn reasons(env: &TestEnv) -> Vec<String> {
    pod_escalations(env)
        .iter()
        .map(|row| {
            row.payload.as_ref().unwrap()["reason"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn set_preamble(env: &TestEnv, value: &str) {
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute("UPDATE workers SET preamble_input = ?1", [value])?;
            Ok(())
        })
        .unwrap();
}

/// The worker is in a turn: herdr says working, and a hook saw it.
fn working(env: &TestEnv, worker: &Seeded) {
    set_status(env, worker, AgentStatus::Working);
    observe_status(env, worker, AgentStatus::Working);
}

// ---- never started ---------------------------------------------------------

#[test]
fn a_worker_with_no_transcript_and_no_message_is_not_started() {
    let (env, worker, _) = setup();
    env.herdr
        .set_screen(&worker.pane, "$ claude --model m --session-id s\n");
    advance_minutes(&env, 2);
    sweep(&env);
    assert!(pod_escalations(&env).is_empty());
    advance_minutes(&env, 1);
    sweep(&env);

    assert_eq!(
        subjects(&env),
        ["Not started: w1 (no transcript after 3 min)"]
    );
    let message = &pod_escalations(&env)[0];
    assert_eq!(message.priority, "high");
    let payload = message.payload.as_ref().unwrap();
    assert_eq!(payload["reason"], "not_started");
    assert_eq!(payload["dispatch_id"], worker.dispatch.as_str());
    let body = message.body.as_deref().unwrap();
    assert!(body.contains("$ claude --model m --session-id s"), "{body}");
    assert!(
        message
            .recommendation
            .as_deref()
            .unwrap()
            .contains(&format!(
                "pod worker-restart --dispatch {}",
                worker.dispatch
            ))
    );
    let projection = project(&env, &worker);
    assert!(projection.attention.categories.contains(&"stalled".into()));
    assert!(projection.attention.requires_action);

    // Once, and no second alarm about the same silence.
    advance_minutes(&env, 30);
    sweep(&env);
    assert_eq!(pod_escalations(&env).len(), 1, "{:?}", subjects(&env));
}

#[test]
fn a_transcript_a_message_or_a_turn_proves_the_start() {
    for proof in ["transcript", "heartbeat", "working"] {
        let (env, worker, _) = setup();
        match proof {
            "transcript" => {
                give_transcript(&env, &worker, 0);
            }
            "heartbeat" => message_from(&env, &worker, "heartbeat"),
            _ => working(&env, &worker),
        }
        advance_minutes(&env, 4);
        sweep(&env);
        assert!(
            pod_escalations(&env).is_empty(),
            "{proof}: {:?}",
            subjects(&env)
        );
    }
}

#[test]
fn zero_grace_turns_the_check_off() {
    let (mut env, _, _) = setup();
    env.engine.config.defaults.start_grace_minutes = 0;
    advance_minutes(&env, 5);
    sweep(&env);
    assert!(pod_escalations(&env).is_empty());
}

#[test]
fn an_unconfirmed_or_failed_brief_is_not_started_at_once() {
    for (input, subject) in [
        (
            "rendered_unconfirmed",
            "Not started: w1 (brief pasted, never confirmed as submitted)",
        ),
        ("failed", "Not started: w1 (brief input failed)"),
    ] {
        let (env, _, _) = setup();
        set_preamble(&env, input);
        sweep(&env);
        sweep(&env);
        assert_eq!(subjects(&env), [subject]);
    }
    // A worker that then spoke had read it.
    let (env, worker, _) = setup();
    set_preamble(&env, "rendered_unconfirmed");
    advance_seconds(&env, 5);
    message_from(&env, &worker, "status");
    sweep(&env);
    assert!(pod_escalations(&env).is_empty());
}

// ---- kinds of silence ------------------------------------------------------

#[test]
fn heartbeats_are_not_progress() {
    let (env, worker, _) = setup();
    give_transcript(&env, &worker, 0);
    for _ in 0..4 {
        advance_minutes(&env, 3);
        message_from(&env, &worker, "heartbeat");
    }
    sweep(&env);
    assert_eq!(
        subjects(&env),
        ["Idle: w1 (12 min at its prompt, dispatch open)"]
    );
    // Nor do they clear what pod reported.
    advance_minutes(&env, 1);
    message_from(&env, &worker, "heartbeat");
    assert!(
        project(&env, &worker)
            .attention
            .categories
            .contains(&"stalled".into())
    );
}

#[test]
fn an_idle_worker_with_a_background_shell_is_idle() {
    let (env, worker, processes) = setup();
    give_transcript(&env, &worker, 0);
    processes.add(555, agent_pid(&worker), 600, "bash tests/run.sh");
    advance_minutes(&env, 9);
    sweep(&env);
    assert_eq!(reasons(&env), ["idle"]);
    assert_eq!(pod_escalations(&env)[0].priority, "high");
}

#[test]
fn a_running_tool_command_is_progress_until_it_is_long() {
    let (env, worker, processes) = setup();
    give_transcript(&env, &worker, 0);
    working(&env, &worker);
    advance_minutes(&env, 20);
    // Claude's shell wrapper, and the command it runs.
    processes.add(
        600,
        agent_pid(&worker),
        20 * 60,
        "/bin/zsh -c source /h/.claude/shell-snapshots/snap.sh && eval 'uv run pytest'",
    );
    processes.add(601, 600, 20 * 60 - 1, "uv run pytest -q");
    sweep(&env);
    assert!(pod_escalations(&env).is_empty(), "{:?}", subjects(&env));

    let mut table = processes.0.lock().unwrap().clone();
    for entry in &mut table {
        entry.age_seconds += 26 * 60;
    }
    processes.set(table);
    advance_minutes(&env, 26);
    sweep(&env);
    sweep(&env);
    assert_eq!(
        subjects(&env),
        ["Long command: w1 (uv run pytest -q, running 46 min)"]
    );
    let message = &pod_escalations(&env)[0];
    assert_eq!(message.priority, "normal");
    let payload = message.payload.as_ref().unwrap();
    assert_eq!(payload["reason"], "long_command");
    assert_eq!(payload["pid"], 600);
    assert!(!project(&env, &worker).attention.requires_action);

    // Another long command is another report.
    processes
        .0
        .lock()
        .unwrap()
        .retain(|entry| entry.pid != 600 && entry.pid != 601);
    processes.add(700, agent_pid(&worker), 50 * 60, "cargo build --release");
    advance_minutes(&env, 50);
    sweep(&env);
    assert_eq!(reasons(&env), ["long_command", "long_command"]);
}

#[test]
fn a_command_herdr_lists_in_the_pane_counts_too() {
    let (env, worker, processes) = setup();
    give_transcript(&env, &worker, 0);
    working(&env, &worker);
    advance_minutes(&env, 9);
    // Reparented, but still in the pane's process group.
    processes.add(800, 1, 300, "gh pr checks --watch");
    env.herdr.set_process_info(
        &worker.pane,
        ProcessInfo {
            shell_pid: shell_pid(&worker),
            foreground_pid: agent_pid(&worker),
            pids: vec![shell_pid(&worker), agent_pid(&worker), 800],
        },
    );
    sweep(&env);
    assert!(pod_escalations(&env).is_empty(), "{:?}", subjects(&env));
}

#[test]
fn working_with_no_command_and_no_output_is_hung() {
    let (env, worker, processes) = setup();
    give_transcript(&env, &worker, 0);
    working(&env, &worker);
    // None of these is a tool command: helpers started with the agent,
    // caffeinate, and a heartbeat loop with its sleep.
    processes.add(900, agent_pid(&worker), 3_595, "node mcp-server.js");
    processes.add(901, agent_pid(&worker), 100, "caffeinate -i -t 300");
    processes.add(
        902,
        agent_pid(&worker),
        2_000,
        "zsh -c while sleep 280; do pod send --type heartbeat; done",
    );
    processes.add(903, 902, 60, "sleep 280");
    advance_minutes(&env, 9);
    // A later observation of it working is not output.
    observe_status(&env, &worker, AgentStatus::Working);
    sweep(&env);

    assert_eq!(
        subjects(&env),
        ["Hung: w1 (9 min in one model request, no output)"]
    );
    let message = &pod_escalations(&env)[0];
    assert_eq!(message.priority, "high");
    assert_eq!(message.payload.as_ref().unwrap()["reason"], "hung");
    assert!(
        message
            .recommendation
            .as_deref()
            .unwrap()
            .contains(&format!(
                "pod worker-restart --dispatch {}",
                worker.dispatch
            ))
    );
    sweep(&env);
    assert_eq!(pod_escalations(&env).len(), 1);
    assert!(
        project(&env, &worker)
            .attention
            .categories
            .contains(&"stalled".into())
    );
}

#[test]
fn a_transcript_write_after_the_report_clears_it() {
    let (env, worker, _) = setup();
    let transcript = give_transcript(&env, &worker, 0);
    working(&env, &worker);
    advance_minutes(&env, 9);
    sweep(&env);
    assert_eq!(reasons(&env), ["hung"]);
    advance_minutes(&env, 1);
    touch(&env, &transcript, 0);
    sweep(&env);
    assert!(
        !project(&env, &worker)
            .attention
            .categories
            .contains(&"stalled".into())
    );
    // A later silence is a new episode.
    advance_minutes(&env, 9);
    sweep(&env);
    assert_eq!(reasons(&env), ["hung", "hung"]);
}

#[test]
fn a_gone_or_exited_worker_is_never_called_stalled() {
    let (env, worker, _) = setup();
    give_transcript(&env, &worker, 0);
    advance_minutes(&env, 20);
    end_agent(&env, &worker);
    sweep(&env);
    close_pane(&env, &worker);
    sweep(&env);
    assert!(pod_escalations(&env).is_empty(), "{:?}", subjects(&env));
}

/// A refused lifecycle message, as pod stores it: a `status` row from the
/// worker with the reason it was refused. A `worker_done` keeps its outcome.
fn refused(env: &TestEnv, worker: &Seeded, code: &str, payload: &str) {
    message_from(env, worker, "status");
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE messages SET rejected_reason = ?1, payload = ?2
                 WHERE sequence = (SELECT MAX(sequence) FROM messages)",
                [code, payload],
            )?;
            Ok(())
        })
        .unwrap();
}

fn refused_report(env: &TestEnv, worker: &Seeded) {
    refused(
        env,
        worker,
        "worker_identity_changed",
        r#"{"outcome":"succeeded"}"#,
    );
}

fn refused_heartbeat(env: &TestEnv, worker: &Seeded) {
    refused(
        env,
        worker,
        "worker_identity_changed",
        r#"{"phase":"implementing"}"#,
    );
}

#[test]
fn a_worker_told_to_carry_on_is_still_watched() {
    // An identity refusal tells the worker to carry on, so it can still hang.
    let (env, worker, _) = setup();
    give_transcript(&env, &worker, 0);
    advance_minutes(&env, 1);
    refused_heartbeat(&env, &worker);
    advance_minutes(&env, 9);
    sweep(&env);
    assert_eq!(reasons(&env), ["idle"]);

    // Its refused report still means it finished, whatever follows.
    let (env, worker, _) = setup();
    give_transcript(&env, &worker, 0);
    advance_minutes(&env, 1);
    refused_report(&env, &worker);
    refused_heartbeat(&env, &worker);
    advance_minutes(&env, 30);
    sweep(&env);
    assert!(pod_escalations(&env).is_empty(), "{:?}", subjects(&env));
}

#[test]
fn a_worker_whose_report_was_refused_raises_no_stall_alarm() {
    // Ticket 2026-12-08 ask 4: a finished worker looked stalled five times.
    let (env, worker, _) = setup();
    give_transcript(&env, &worker, 0);
    advance_minutes(&env, 1);
    refused_report(&env, &worker);
    advance_minutes(&env, 30);
    sweep(&env);
    assert!(pod_escalations(&env).is_empty(), "{:?}", subjects(&env));

    // Nor is it "not started" when the brief was never confirmed.
    let (env, worker, _) = setup();
    set_preamble(&env, "rendered_unconfirmed");
    refused_report(&env, &worker);
    advance_minutes(&env, 30);
    sweep(&env);
    assert!(pod_escalations(&env).is_empty(), "{:?}", subjects(&env));

    // A later accepted message means it is at work again.
    let (env, worker, _) = setup();
    give_transcript(&env, &worker, 0);
    refused_report(&env, &worker);
    advance_minutes(&env, 1);
    message_from(&env, &worker, "status");
    advance_minutes(&env, 9);
    sweep(&env);
    assert_eq!(reasons(&env), ["idle"]);
}

#[test]
fn a_long_command_report_does_not_hide_a_later_prompt() {
    let (env, worker, processes) = setup();
    give_transcript(&env, &worker, 0);
    working(&env, &worker);
    processes.add(600, agent_pid(&worker), 46 * 60, "make soak");
    advance_minutes(&env, 46);
    sweep(&env);
    assert_eq!(reasons(&env), ["long_command"]);
    let stored = env
        .engine
        .store
        .tx(|tx| {
            observe::record_herdr_state(
                tx,
                now(&env),
                &worker.dispatch,
                AgentStatus::Blocked,
                &["approval".into()],
                Some("present"),
                None,
            )
        })
        .unwrap();
    assert!(stored.is_some());
}
