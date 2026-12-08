//! A Dispatch whose worker is gone or whose agent process ended is closed by
//! the tick (tickets 11-19 item 2, 11-12 item 4, 11-14 item 3, 11-11
//! item 12).

#[path = "support/fleet.rs"]
mod fleet;
mod support;

use fleet::*;
use pod::engine::wake::{self, Trigger};
use pod::herdr::{AgentStatus, ProcessInfo};
use support::TestEnv;

#[test]
fn a_closed_pane_fails_the_dispatch_and_frees_the_task() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    advance_minutes(&env, 5);
    message_from(&env, &worker, "status");
    close_pane(&env, &worker);
    advance_minutes(&env, 1);
    tick_to_confirm(&env);

    let dispatch = dispatch_row(&env, &worker);
    assert_eq!(dispatch.status, "failed");
    assert_eq!(dispatch.failure_count, 1);
    assert_eq!(
        dispatch.last_failure.as_deref(),
        Some("worker gone: pane pane-w1 closed")
    );
    assert!(dispatch.completed_at.is_some());
    assert_eq!(task_status(&env, &worker), "ready");
    let row = worker_row(&env, &worker);
    assert_eq!(row.state, "failed");
    assert_eq!(row.terminal_state, "released");

    let escalations = pod_escalations(&env);
    assert_eq!(escalations.len(), 1, "{:?}", subjects(&env));
    let message = &escalations[0];
    assert_eq!(message.subject, "Worker gone: w1 (pane closed)");
    assert_eq!(message.priority, "high");
    let payload = message.payload.as_ref().unwrap();
    assert_eq!(payload["reason"], "worker_gone");
    assert_eq!(payload["dispatch_id"], worker.dispatch.as_str());
    assert_eq!(payload["task_id"], worker.task.as_str());
    let body = message.body.as_deref().unwrap();
    assert!(body.contains("Last progress: "), "{body}");
    assert!(body.contains("(1 min ago)"), "{body}");
    assert!(body.contains(&worker.task), "{body}");
    assert!(body.contains("job 1"), "{body}");
    let recommendation = message.recommendation.as_deref().unwrap();
    assert!(
        recommendation.contains(&format!(
            "pod worker-restart --dispatch {}",
            worker.dispatch
        )),
        "{recommendation}"
    );

    // Once per Dispatch.
    advance_minutes(&env, 30);
    tick(&env);
    assert_eq!(pod_escalations(&env).len(), 1);
}

#[test]
fn an_unreachable_herdr_ends_nothing() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    close_pane(&env, &worker);
    env.herdr.fail_agent_list("herdr is down");
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "dispatched");
    assert!(pod_escalations(&env).is_empty());
}

#[test]
fn the_third_failure_breaks_the_circuit() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute("UPDATE dispatches SET failure_count = 2", [])?;
            Ok(())
        })
        .unwrap();
    close_pane(&env, &worker);
    tick_to_confirm(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "circuit_broken");
    assert_eq!(task_status(&env, &worker), "failed");
}

#[test]
fn an_exited_agent_is_ended_on_the_second_tick_thirty_seconds_later() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    advance_minutes(&env, 1);
    end_agent(&env, &worker);
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "dispatched");
    advance_seconds(&env, 29);
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "dispatched");
    advance_seconds(&env, 1);
    tick(&env);

    let dispatch = dispatch_row(&env, &worker);
    assert_eq!(dispatch.status, "failed");
    assert_eq!(
        dispatch.last_failure.as_deref(),
        Some("worker exited: agent process in pane pane-w1 ended")
    );
    assert_eq!(task_status(&env, &worker), "ready");
    let row = worker_row(&env, &worker);
    assert_eq!(row.state, "failed");
    // The pane is still there, so there is a tab to release.
    assert_eq!(row.terminal_state, "reclaimable");
    assert!(pane_exists(&env, &worker.pane));
    assert_eq!(subjects(&env), ["Worker exited: w1 (agent process ended)"]);
    let message = &pod_escalations(&env)[0];
    assert_eq!(message.payload.as_ref().unwrap()["reason"], "worker_exited");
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
}

#[test]
fn an_agent_that_comes_back_starts_the_count_again() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    end_agent(&env, &worker);
    tick(&env);
    advance_seconds(&env, 40);
    set_status(&env, &worker, AgentStatus::Working);
    tick(&env);
    advance_seconds(&env, 40);
    end_agent(&env, &worker);
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "dispatched");
    advance_seconds(&env, 31);
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "failed");
}

#[test]
fn a_pane_with_another_foreground_process_or_an_unproven_worker_is_left_alone() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    // Something other than the shell is in front: not proof of an exit.
    let busy = seed_worker(&env, 1);
    env.herdr.remove_agent(&busy.handle);
    env.herdr.set_process_info(
        &busy.pane,
        ProcessInfo {
            shell_pid: shell_pid(&busy),
            foreground_pid: agent_pid(&busy),
            pids: vec![shell_pid(&busy), agent_pid(&busy)],
        },
    );
    // Never proven present: a start herdr has not detected yet.
    let unproven = seed_worker(&env, 2);
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "DELETE FROM observations WHERE dispatch_id = ?1",
                [unproven.dispatch.as_str()],
            )?;
            Ok(())
        })
        .unwrap();
    end_agent(&env, &unproven);
    tick(&env);
    advance_seconds(&env, 60);
    tick(&env);
    assert_eq!(dispatch_row(&env, &busy).status, "dispatched");
    assert_eq!(dispatch_row(&env, &unproven).status, "dispatched");
}

#[test]
fn dispatches_abandoned_for_a_day_close_with_one_summary() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let old: Vec<Seeded> = (1..=3).map(|number| seed_worker(&env, number)).collect();
    advance_minutes(&env, 25 * 60);
    let fresh = seed_worker(&env, 4);
    for worker in old.iter().chain([&fresh]) {
        close_pane(&env, worker);
    }
    tick_to_confirm(&env);

    for worker in old.iter().chain([&fresh]) {
        assert_eq!(dispatch_row(&env, worker).status, "failed");
    }
    let mut subjects = subjects(&env);
    subjects.sort();
    assert_eq!(
        subjects,
        [
            "Closed 3 abandoned dispatches: w1, w2, w3",
            "Worker gone: w4 (pane closed)",
        ]
    );
    let summary = pod_escalations(&env)
        .into_iter()
        .find(|row| row.subject.starts_with("Closed"))
        .unwrap();
    assert_eq!(summary.payload.as_ref().unwrap()["reason"], "abandoned");
    let body = summary.body.as_deref().unwrap();
    for worker in &old {
        assert!(body.contains(worker.dispatch.as_str()), "{body}");
        assert!(body.contains(&worker.task), "{body}");
    }
    assert!(
        summary
            .recommendation
            .as_deref()
            .unwrap()
            .contains("pod worker-restart --dispatch <id>")
    );
}

#[test]
fn settled_workers_with_a_closed_pane_need_no_release() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let reclaimable = seed_worker(&env, 1);
    let retained = seed_worker(&env, 2);
    let stopping = seed_worker(&env, 3);
    let live = seed_worker(&env, 4);
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute("UPDATE dispatches SET status = 'completed' WHERE id != ?1", [live.dispatch.as_str()])?;
            tx.0.execute("UPDATE workers SET state = 'succeeded', terminal_state = 'reclaimable' WHERE dispatch_id IN (?1, ?2)", [reclaimable.dispatch.as_str(), live.dispatch.as_str()])?;
            tx.0.execute("UPDATE workers SET state = 'succeeded', terminal_state = 'retained' WHERE dispatch_id = ?1", [retained.dispatch.as_str()])?;
            tx.0.execute("UPDATE workers SET state = 'stopping', terminal_state = 'reclaimable' WHERE dispatch_id = ?1", [stopping.dispatch.as_str()])?;
            Ok(())
        })
        .unwrap();
    for worker in [&reclaimable, &retained, &stopping] {
        close_pane(&env, worker);
    }
    // The bar's pass covers Runs with nothing dispatched too.
    wake::tick_all(&env.engine, Trigger::BarTick).unwrap();
    assert_eq!(worker_row(&env, &reclaimable).terminal_state, "released");
    assert_eq!(worker_row(&env, &retained).terminal_state, "released");
    assert_eq!(worker_row(&env, &stopping).terminal_state, "reclaimable");
    assert_eq!(worker_row(&env, &live).terminal_state, "reclaimable");
    assert!(pod_escalations(&env).is_empty());
}

#[test]
fn fifty_dispatched_workers_fit_the_tab_bar_budget() {
    let mut env = TestEnv::new();
    // Counted here are the sweeps' own herdr calls; the nudge that wakes a
    // coordinator for the live worker warning reads herdr by itself.
    env.engine.config.defaults.live_workers_warn = 0;
    seed_run(&mut env);
    let all: Vec<Seeded> = (1..=50).map(|number| seed_worker(&env, number)).collect();
    advance_minutes(&env, 20);
    for worker in &all {
        give_transcript(&env, worker, 0);
    }
    let before_list = herdr_calls(&env, "agent_list");
    let before_get = herdr_calls(&env, "pane_get");
    let started = std::time::Instant::now();
    tick(&env);
    let quiet = started.elapsed();
    assert!(quiet.as_secs() < 5, "{quiet:?}");
    assert_eq!(herdr_calls(&env, "agent_list") - before_list, 1);
    assert!(herdr_calls(&env, "pane_get") - before_get <= 50);

    // The worst case: all of them found gone at once.
    for worker in &all {
        close_pane(&env, worker);
    }
    tick(&env);
    advance_seconds(&env, 30);
    let started = std::time::Instant::now();
    tick(&env);
    let closing = started.elapsed();
    eprintln!("50 dispatched workers: quiet tick {quiet:?}, closing tick {closing:?}");
    assert!(closing.as_secs() < 5, "{closing:?}");
    for worker in &all {
        assert_eq!(dispatch_row(&env, worker).status, "failed");
    }
}

// A pane herdr no longer lists under its recorded ID is not yet a dead worker.

/// herdr moved the worker's pane to workspace `w7`: new pane ID, same agent
/// name and terminal.
fn move_pane(env: &TestEnv, worker: &Seeded, terminal: &str) -> Seeded {
    let moved = Seeded {
        number: worker.number,
        dispatch: worker.dispatch.clone(),
        task: worker.task.clone(),
        handle: worker.handle.clone(),
        pane: format!("w7:p{}", worker.number),
    };
    close_pane(env, worker);
    env.herdr.add_pane(&moved.pane, terminal, "w7");
    set_status(env, &moved, AgentStatus::Idle);
    moved
}

fn set_tab(env: &TestEnv, worker: &Seeded) {
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE workers SET tab_id = 'w1:t1', terminal_id = ?1, workspace_id = 'ws_fake'
                 WHERE dispatch_id = ?2",
                (format!("term-w{}", worker.number), worker.dispatch.as_str()),
            )?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_moved_pane_keeps_the_dispatch_and_is_followed() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    set_tab(&env, &worker);
    let moved = move_pane(&env, &worker, "term-restored");
    tick(&env);
    advance_seconds(&env, 31);
    tick(&env);

    assert_eq!(dispatch_row(&env, &worker).status, "dispatched");
    assert!(pod_escalations(&env).is_empty(), "{:?}", subjects(&env));
    let row = worker_row(&env, &worker);
    assert_eq!(row.pane_id.as_deref(), Some(moved.pane.as_str()));
    assert_eq!(row.workspace_id.as_deref(), Some("w7"));
    assert_eq!(row.terminal_id.as_deref(), Some("term-restored"));
    // The old tab is not the worker's any more.
    assert_eq!(row.tab_id, None);
    assert_eq!(
        dispatch_row(&env, &worker).assignee_terminal_id.as_deref(),
        Some("term-restored")
    );
}

#[test]
fn a_released_worker_that_moved_loses_only_its_pane() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    set_tab(&env, &worker);
    let moved = move_pane(&env, &worker, "term-w1");
    tick(&env);
    pod::engine::lifecycle::stop(&env.engine, &worker.dispatch).unwrap();
    assert!(!pane_exists(&env, &moved.pane));
    let released = pod::engine::lifecycle::release(&env.engine, &worker.dispatch).unwrap();
    assert!(released.closed_tabs.is_empty(), "{released:?}");
    assert!(
        !env.herdr.calls().iter().any(|c| c.starts_with("tab_close")),
        "{:?}",
        env.herdr.calls()
    );
}

/// A settled worker someone kept for reuse moves too.
#[test]
fn a_moved_pane_of_a_settled_worker_is_not_released() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute("UPDATE dispatches SET status = 'completed'", [])?;
            tx.0.execute(
                "UPDATE workers SET state = 'succeeded', terminal_state = 'retained'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let moved = move_pane(&env, &worker, "term-w1");
    tick(&env);
    let row = worker_row(&env, &worker);
    assert_eq!(row.terminal_state, "retained");
    assert_eq!(row.pane_id.as_deref(), Some(moved.pane.as_str()));
}

#[test]
fn the_herdr_startup_reconcile_follows_a_moved_pane() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    let moved = move_pane(&env, &worker, "term-restored");
    let report = pod::engine::reconcile::startup(&env.engine).unwrap();
    assert_eq!((report.present, report.missing), (1, 0));
    let row = worker_row(&env, &worker);
    assert_eq!(row.pane_id.as_deref(), Some(moved.pane.as_str()));
    assert!(!row.user_owned, "{row:?}");
}

/// A closed worker's name is free, and the next worker may take it.
#[test]
fn a_newer_worker_with_the_same_name_is_not_the_old_one_moved() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let old = seed_worker(&env, 1);
    advance_minutes(&env, 1);
    let new = seed_worker(&env, 2);
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE dispatches SET assignee_handle = 'w1' WHERE id = ?1",
                [new.dispatch.as_str()],
            )?;
            Ok(())
        })
        .unwrap();
    close_pane(&env, &old);
    env.herdr.remove_agent(&new.handle);
    set_status(
        &env,
        &Seeded {
            number: 2,
            dispatch: new.dispatch.clone(),
            task: new.task.clone(),
            handle: "w1".into(),
            pane: new.pane.clone(),
        },
        AgentStatus::Working,
    );
    tick(&env);
    advance_seconds(&env, 31);
    tick(&env);
    assert_eq!(dispatch_row(&env, &old).status, "failed");
    assert_eq!(worker_row(&env, &old).pane_id.as_deref(), Some("pane-w1"));
    assert_eq!(dispatch_row(&env, &new).status, "dispatched");
}

#[test]
fn a_pane_gone_on_one_tick_only_ends_nothing() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    close_pane(&env, &worker);
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "dispatched");
    // herdr finished restoring: the pane is back, and the count starts over.
    advance_seconds(&env, 40);
    env.herdr.add_pane(&worker.pane, "term-w1", "ws_fake");
    set_status(&env, &worker, AgentStatus::Idle);
    tick(&env);
    advance_seconds(&env, 40);
    close_pane(&env, &worker);
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "dispatched");
    assert_eq!(worker_row(&env, &worker).terminal_state, "active");
    assert!(pod_escalations(&env).is_empty(), "{:?}", subjects(&env));
}

#[test]
fn a_pane_gone_on_two_ticks_thirty_seconds_apart_ends_the_dispatch() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    let worker = seed_worker(&env, 1);
    close_pane(&env, &worker);
    tick(&env);
    advance_seconds(&env, 29);
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "dispatched");
    advance_seconds(&env, 1);
    tick(&env);
    assert_eq!(dispatch_row(&env, &worker).status, "failed");
    assert_eq!(subjects(&env), ["Worker gone: w1 (pane closed)"]);
}
