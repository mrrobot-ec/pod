//! Too many live workers (ticket 11-11 item 8), and agent sessions herdr
//! restored for workers pod had ended (ticket 11-14 item 2).

#[path = "support/fleet.rs"]
mod fleet;
mod support;

use chrono::Utc;
use fleet::*;
use pod::engine::fleet::{close_restored, live_workers, restored_orphans};
use pod::engine::wake::{self, Trigger};
use pod::herdr::{AgentInfo, AgentStatus};
use support::TestEnv;

/// Settles a seeded worker, leaving its pane open in `terminal_state`.
fn finish(env: &TestEnv, worker: &Seeded, terminal_state: &str) {
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE dispatches SET status = 'completed' WHERE id = ?1",
                [worker.dispatch.as_str()],
            )?;
            tx.0.execute(
                "UPDATE workers SET state = 'succeeded', terminal_state = ?1 WHERE dispatch_id = ?2",
                (terminal_state, worker.dispatch.as_str()),
            )?;
            Ok(())
        })
        .unwrap();
}

fn warnings(env: &TestEnv) -> Vec<String> {
    subjects(env)
        .into_iter()
        .filter(|subject| subject.starts_with("Many live workers"))
        .collect()
}

#[test]
fn passing_the_live_worker_threshold_warns_once_per_crossing() {
    let mut env = TestEnv::new();
    env.engine.config.defaults.live_workers_warn = 2;
    seed_run(&mut env);
    let active = seed_worker(&env, 1);
    let retained = seed_worker(&env, 2);
    finish(&env, &retained, "retained");
    tick(&env);
    assert!(warnings(&env).is_empty());

    let reclaimable = seed_worker(&env, 3);
    finish(&env, &reclaimable, "reclaimable");
    tick(&env);
    tick(&env);
    assert_eq!(
        warnings(&env),
        ["Many live workers: 3 (1 retained, 1 reclaimable)"]
    );
    let message = pod_escalations(&env)
        .into_iter()
        .find(|row| row.subject.starts_with("Many"))
        .unwrap();
    assert_eq!(
        message.payload.as_ref().unwrap()["reason"],
        "many_live_workers"
    );
    assert_eq!(message.priority, "normal");
    let recommendation = message.recommendation.as_deref().unwrap();
    assert!(recommendation.contains("pod worker-gc"), "{recommendation}");
    assert!(
        recommendation.contains("pod worker-gc --include-retained"),
        "{recommendation}"
    );
    let counts = env.engine.store.read(live_workers).unwrap();
    assert_eq!(
        (
            counts.total,
            counts.active,
            counts.retained,
            counts.reclaimable
        ),
        (3, 1, 1, 1)
    );

    // Back under the threshold, then over it again.
    close_pane(&env, &reclaimable);
    tick(&env);
    assert_eq!(warnings(&env).len(), 1);
    let another = seed_worker(&env, 4);
    tick(&env);
    assert_eq!(warnings(&env).len(), 2);
    let _ = (active, another);
}

#[test]
fn the_bar_warns_even_when_nothing_is_dispatched() {
    let mut env = TestEnv::new();
    env.engine.config.defaults.live_workers_warn = 1;
    seed_run(&mut env);
    for number in 1..=2 {
        let worker = seed_worker(&env, number);
        finish(&env, &worker, "retained");
    }
    wake::tick_all(&env.engine, Trigger::BarTick).unwrap();
    assert_eq!(
        warnings(&env),
        ["Many live workers: 2 (2 retained, 0 reclaimable)"]
    );
}

#[test]
fn zero_turns_the_live_worker_warning_off() {
    let mut env = TestEnv::new();
    env.engine.config.defaults.live_workers_warn = 0;
    seed_run(&mut env);
    seed_worker(&env, 1);
    tick(&env);
    assert!(warnings(&env).is_empty());
}

fn set_session(env: &TestEnv, worker: &Seeded, session: &str) {
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE workers SET session_id = ?1 WHERE dispatch_id = ?2",
                (session, worker.dispatch.as_str()),
            )?;
            Ok(())
        })
        .unwrap();
}

/// herdr runs an agent with `session` in `pane`.
fn resumed(env: &TestEnv, name: &str, pane: &str, session: &str) {
    env.herdr.add_pane(pane, &format!("term-{pane}"), "ws_fake");
    env.herdr.set_agent(
        name,
        AgentInfo {
            name: name.into(),
            kind: "claude".into(),
            pane_id: pane.into(),
            pid: 77,
            status: AgentStatus::Idle,
            session_id: Some(session.into()),
            session_path: None,
            needs_input: Vec::new(),
            observed_at: Utc::now(),
        },
    );
}

#[test]
fn restored_sessions_of_ended_workers_are_found_and_closed() {
    let mut env = TestEnv::new();
    seed_run(&mut env);
    // Ended and released: herdr resumed its session in a new pane.
    let ended = seed_worker(&env, 1);
    set_session(&env, &ended, "sess-ended");
    finish(&env, &ended, "released");
    close_pane(&env, &ended);
    resumed(&env, "ghost", "pane-ghost", "sess-ended");
    // Ended, still in its own pane: retained, not restored.
    let retained = seed_worker(&env, 2);
    finish(&env, &retained, "retained");
    set_session(&env, &retained, "sess-retained");
    resumed(&env, &retained.handle, &retained.pane, "sess-retained");
    // Still working elsewhere, and a session pod never saw.
    let active = seed_worker(&env, 3);
    set_session(&env, &active, "sess-active");
    resumed(&env, "moved", "pane-moved", "sess-active");
    resumed(&env, "person", "pane-person", "sess-person");
    // A person's own agent that pod once dispatched to.
    let adopted = seed_worker(&env, 4);
    set_session(&env, &adopted, "sess-adopted");
    finish(&env, &adopted, "released");
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE workers SET owns_pane = 0 WHERE dispatch_id = ?1",
                [adopted.dispatch.as_str()],
            )?;
            Ok(())
        })
        .unwrap();
    resumed(&env, "theirs", "pane-theirs", "sess-adopted");
    // A pane a person took over, with no reason recorded.
    let taken = seed_worker(&env, 5);
    set_session(&env, &taken, "sess-taken");
    finish(&env, &taken, "released");
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE workers SET user_owned = 1, user_owned_reason = NULL WHERE dispatch_id = ?1",
                [taken.dispatch.as_str()],
            )?;
            Ok(())
        })
        .unwrap();
    resumed(&env, "taken", "pane-taken", "sess-taken");

    let agents = pod::engine::liveness::agents(&env.engine).unwrap();
    let orphans = restored_orphans(&env.engine.store, &agents).unwrap();
    assert_eq!(orphans.len(), 1, "{orphans:?}");
    assert_eq!(orphans[0].pane_id, "pane-ghost");
    assert_eq!(orphans[0].session_id, "sess-ended");
    assert_eq!(orphans[0].handle, "w1");
    assert_eq!(orphans[0].dispatch_id, ended.dispatch);

    let closed = close_restored(&env.engine, &run_id()).unwrap();
    assert_eq!(closed.len(), 1);
    assert!(!pane_exists(&env, "pane-ghost"));
    for pane in ["pane-w2", "pane-moved", "pane-person", "pane-theirs"] {
        assert!(pane_exists(&env, pane), "{pane}");
    }
}
