// Seeding for the health sweeps: dispatched workers with panes and agents.
#![allow(dead_code)]

use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use pod::Clock;
use pod::engine::observe;
use pod::engine::processes::{ProcessEntry, ProcessTable};
use pod::engine::wake::{self, Trigger};
use pod::herdr::{AgentInfo, AgentStatus, Herdr, ProcessInfo};
use pod::ids::{DispatchId, RunId};
use pod::store::rows::{dispatches, messages, tasks, workers};

use super::TestEnv;

pub const RUN: &str = "run_000000000a01";

pub fn run_id() -> RunId {
    RunId::from_str(RUN).unwrap()
}

pub fn now(env: &TestEnv) -> DateTime<Utc> {
    Clock::now(env.clock.as_ref())
}

pub fn advance_minutes(env: &TestEnv, minutes: u64) {
    env.clock.advance(Duration::from_secs(minutes * 60));
}

pub fn advance_seconds(env: &TestEnv, seconds: u64) {
    env.clock.advance(Duration::from_secs(seconds));
}

/// The Run every seeded worker belongs to.
pub fn seed_run(env: &mut TestEnv) {
    env.as_caller("term-coordinator", std::process::id());
    let at = now(env).to_rfc3339();
    env.engine.store.tx(|tx| {
        tx.0.execute("INSERT INTO runs (id, objective, coordinator_terminal_id, coordinator_handle, consumer_generation, home_cwd, depth, created_at, updated_at) VALUES (?1, 'health', 'term-coordinator', 'coordinator', 1, '/tmp', 0, ?2, ?2)", (RUN, &at))?;
        Ok(())
    }).unwrap();
}

/// A seeded worker's names.
pub struct Seeded {
    pub number: u32,
    pub dispatch: DispatchId,
    pub task: String,
    pub handle: String,
    pub pane: String,
}

/// Dispatched worker `number`: a Claude agent idle in its own pane,
/// dispatched at the clock's current time and observed present.
pub fn seed_worker(env: &TestEnv, number: u32) -> Seeded {
    let seeded = Seeded {
        number,
        dispatch: DispatchId::from_str(&format!("ctx_{number:012x}")).unwrap(),
        task: format!("task_{number:012x}"),
        handle: format!("w{number}"),
        pane: format!("pane-w{number}"),
    };
    let at = now(env).to_rfc3339();
    env.engine.store.tx(|tx| {
        tx.0.execute("INSERT INTO tasks (id, run_id, title, spec, status, deps, created_by_terminal_id, created_at) VALUES (?1, ?2, ?3, 'spec', 'dispatched', '[]', 'term-coordinator', ?4)", (&seeded.task, RUN, format!("job {number}"), &at))?;
        tx.0.execute("INSERT INTO dispatches (id, run_id, task_id, status, failure_count, depth, assignee_handle, assignee_terminal_id, agent_kind, dispatched_at, created_at) VALUES (?1, ?2, ?3, 'dispatched', 0, 1, ?4, ?5, 'claude', ?6, ?6)", (seeded.dispatch.as_str(), RUN, &seeded.task, &seeded.handle, format!("term-w{number}"), &at))?;
        tx.0.execute("INSERT INTO workers (dispatch_id, state, terminal_state, pane_id, owns_pane, preamble_input, created_at, updated_at) VALUES (?1, 'ready', 'active', ?2, 1, 'delivered', ?3, ?3)", (seeded.dispatch.as_str(), &seeded.pane, &at))?;
        Ok(())
    }).unwrap();
    env.herdr
        .add_pane(&seeded.pane, &format!("term-w{number}"), "ws_fake");
    set_status(env, &seeded, AgentStatus::Idle);
    env.herdr
        .set_screen(&seeded.pane, "claude> the last line\n");
    observe_status(env, &seeded, AgentStatus::Idle);
    seeded
}

/// The pid of the fake agent of a seeded worker.
pub fn agent_pid(worker: &Seeded) -> u32 {
    10_000 + worker.number * 100
}

pub fn shell_pid(worker: &Seeded) -> u32 {
    agent_pid(worker) - 1
}

/// herdr's live report: the agent is in the pane with this status.
pub fn set_status(env: &TestEnv, worker: &Seeded, status: AgentStatus) {
    env.herdr.set_agent(
        &worker.handle,
        AgentInfo {
            name: worker.handle.clone(),
            kind: "claude".into(),
            pane_id: worker.pane.clone(),
            pid: agent_pid(worker),
            status,
            session_id: None,
            session_path: None,
            needs_input: Vec::new(),
            observed_at: Utc::now(),
        },
    );
    env.herdr.set_process_info(
        &worker.pane,
        ProcessInfo {
            shell_pid: shell_pid(worker),
            foreground_pid: agent_pid(worker),
            pids: vec![shell_pid(worker), agent_pid(worker)],
        },
    );
}

/// The agent process ended: herdr lists no agent, the shell is in front.
pub fn end_agent(env: &TestEnv, worker: &Seeded) {
    env.herdr.remove_agent(&worker.handle);
    env.herdr.set_process_info(
        &worker.pane,
        ProcessInfo {
            shell_pid: shell_pid(worker),
            foreground_pid: shell_pid(worker),
            pids: vec![shell_pid(worker)],
        },
    );
}

/// The pane vanished with its agent.
pub fn close_pane(env: &TestEnv, worker: &Seeded) {
    env.herdr.remove_agent(&worker.handle);
    env.herdr.remove_pane(&worker.pane);
}

/// The stored observation a herdr hook would leave.
pub fn observe_status(env: &TestEnv, worker: &Seeded, status: AgentStatus) {
    env.engine
        .store
        .tx(|tx| {
            observe::record_herdr_state(
                tx,
                now(env),
                &worker.dispatch,
                status,
                &[],
                Some("present"),
                None,
            )
        })
        .unwrap();
}

/// A message the worker sent the Run now.
pub fn message_from(env: &TestEnv, worker: &Seeded, kind: &str) {
    let at = now(env);
    env.engine.store.tx(|tx| {
        let count: i64 = tx.0.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;
        tx.0.execute("INSERT INTO messages (id, run_id, mailbox, from_handle, subject, type, priority, read, created_at) VALUES (?1, ?2, ?3, ?4, 'note', ?5, 'normal', 1, ?6)", (format!("msg_{:012x}", 0x5000 + count), RUN, format!("run:{RUN}"), &worker.handle, kind, at.to_rfc3339()))?;
        if kind == "heartbeat" {
            tx.0.execute("UPDATE dispatches SET last_heartbeat_at = ?1 WHERE id = ?2", (at.to_rfc3339(), worker.dispatch.as_str()))?;
        }
        Ok(())
    }).unwrap();
}

/// A transcript for the worker, modified `age_minutes` before the fake now.
pub fn give_transcript(env: &TestEnv, worker: &Seeded, age_minutes: u64) -> std::path::PathBuf {
    let path = env.tmp.path().join(format!("{}.jsonl", worker.handle));
    if !path.exists() {
        std::fs::write(&path, "{}\n").unwrap();
    }
    touch(env, &path, age_minutes);
    env.engine
        .store
        .tx(|tx| {
            tx.0.execute(
                "UPDATE workers SET transcript_proof = 'pod_assigned', session_id = ?1, transcript_path = ?2 WHERE dispatch_id = ?3",
                (format!("sess-{}", worker.number), path.display().to_string(), worker.dispatch.as_str()),
            )?;
            Ok(())
        })
        .unwrap();
    path
}

pub fn touch(env: &TestEnv, path: &std::path::Path, age_minutes: u64) {
    let modified: SystemTime = (now(env) - chrono::Duration::minutes(age_minutes as i64)).into();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

/// A process table the test edits.
#[derive(Clone, Default)]
pub struct FakeProcesses(pub Arc<Mutex<Vec<ProcessEntry>>>);

impl FakeProcesses {
    pub fn install(env: &mut TestEnv) -> Self {
        let table = Self::default();
        env.engine.processes = Box::new(table.clone());
        table
    }

    pub fn add(&self, pid: u32, ppid: u32, age_seconds: u64, command: &str) {
        self.0.lock().unwrap().push(ProcessEntry {
            pid,
            ppid,
            age_seconds,
            command: command.into(),
        });
    }

    pub fn set(&self, entries: Vec<ProcessEntry>) {
        *self.0.lock().unwrap() = entries;
    }
}

impl ProcessTable for FakeProcesses {
    fn list(&self) -> pod::error::Result<Vec<ProcessEntry>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

pub fn tick(env: &TestEnv) {
    wake::tick(&env.engine, &run_id(), Trigger::BarTick).unwrap();
}

/// The two ticks, 30 s apart, that confirm a worker is gone.
pub fn tick_to_confirm(env: &TestEnv) {
    tick(env);
    advance_seconds(env, 30);
    tick(env);
}

/// Every escalation pod stored, oldest first.
pub fn pod_escalations(env: &TestEnv) -> Vec<messages::MessageRow> {
    let mut rows: Vec<messages::MessageRow> = env
        .engine
        .store
        .read(|tx| messages::list(tx, 10_000))
        .unwrap()
        .into_iter()
        .filter(|row| row.r#type == "escalation" && row.from_handle == "pod")
        .collect();
    rows.sort_by_key(|row| row.sequence);
    rows
}

pub fn subjects(env: &TestEnv) -> Vec<String> {
    pod_escalations(env)
        .into_iter()
        .map(|row| row.subject)
        .collect()
}

pub fn dispatch_row(env: &TestEnv, worker: &Seeded) -> dispatches::DispatchRow {
    env.engine
        .store
        .read(|tx| dispatches::get(tx, &worker.dispatch))
        .unwrap()
        .unwrap()
}

pub fn worker_row(env: &TestEnv, worker: &Seeded) -> workers::WorkerRow {
    env.engine
        .store
        .read(|tx| workers::get(tx, &worker.dispatch))
        .unwrap()
        .unwrap()
}

pub fn task_status(env: &TestEnv, worker: &Seeded) -> String {
    let id = pod::ids::TaskId::from_str(&worker.task).unwrap();
    env.engine
        .store
        .read(|tx| tasks::get(tx, &id))
        .unwrap()
        .unwrap()
        .status
}

/// How many herdr calls start with `prefix`.
pub fn herdr_calls(env: &TestEnv, prefix: &str) -> usize {
    env.herdr
        .calls()
        .iter()
        .filter(|call| call.starts_with(prefix))
        .count()
}

/// Uses the `Herdr` trait so callers can assert on the fake pane.
pub fn pane_exists(env: &TestEnv, pane: &str) -> bool {
    env.herdr.pane_get(pane).unwrap().is_some()
}
