//! Every hot query on a table that grows with use must search an index.
//! A scan costs seconds once a store holds months of runs, and every `pod`
//! command pays it (seen live 2026-11-14: one tick took 9 s on 125 MB).
//!
//! Each statement below is the text the source runs. `guard` fails when the
//! source no longer holds that text, so the list cannot drift unnoticed.
//! Deliberately absent: `worker-list` with no Run and the generic
//! `rows::*::list`, which return every row by design.

mod support;

use support::TestEnv;

/// Tables that grow with use, and the aliases the queries give them.
const GROWING: &[&str] = &[
    "observations",
    "events",
    "messages",
    "deliveries",
    "wake_attempts",
    "questions",
    "worker_archives",
    "dispatches",
    "workers",
    "d",
    "e",
    "l",
    "m",
    "o",
    "q",
    "r",
    "w",
];

struct Query {
    name: &'static str,
    /// The source file holding the statement; `None` for a statement built
    /// at run time.
    source: Option<&'static str>,
    sql: &'static str,
    /// What `source` must hold: the statement itself, or the pieces the
    /// source formats it from.
    held: Vec<&'static str>,
    /// An index the plan must name, where a mere `SEARCH` would still walk
    /// most of a table.
    index: Option<&'static str>,
}

const OBSERVE: &str = include_str!("../src/engine/observe.rs");
const WAKE: &str = include_str!("../src/engine/wake.rs");
const STALL: &str = include_str!("../src/engine/stall.rs");
const LIMITS: &str = include_str!("../src/engine/limits.rs");
const FLEET: &str = include_str!("../src/engine/fleet.rs");
const LIFECYCLE: &str = include_str!("../src/engine/lifecycle.rs");
const LIVENESS: &str = include_str!("../src/engine/liveness.rs");
const NOTICES: &str = include_str!("../src/engine/notices.rs");
const RUNS: &str = include_str!("../src/engine/runs.rs");
const BOARD: &str = include_str!("../src/board/mod.rs");
const DELIVERIES: &str = include_str!("../src/store/rows/deliveries.rs");
const DISPATCHES: &str = include_str!("../src/store/rows/dispatches.rs");
const MESSAGES: &str = include_str!("../src/store/rows/messages.rs");
const OBSERVATIONS: &str = include_str!("../src/store/rows/observations.rs");
const QUESTIONS: &str = include_str!("../src/store/rows/questions.rs");
const WAKE_ATTEMPTS: &str = include_str!("../src/store/rows/wake_attempts.rs");
const ARCHIVES: &str = include_str!("../src/store/rows/worker_archives.rs");
const WORKERS: &str = include_str!("../src/store/rows/workers.rs");

/// The shared start of `stall::reported_in`'s statements.
const REPORTED_IN: &str = "SELECT EXISTS(SELECT 1 FROM messages
         WHERE mailbox = ?1 AND type = 'escalation' AND from_handle = 'pod'
           AND json_extract(payload, '$.dispatch_id') = ?2";

/// `fleet`'s filter for the workers that hold a pane.
const LIVE: &str =
    "w.terminal_state IN ('active','retained','reclaimable') AND w.pane_id IS NOT NULL";

fn queries() -> Vec<Query> {
    let q = |name, source, sql, index| Query {
        name,
        source: Some(source),
        sql,
        held: vec![sql],
        index,
    };
    let formatted = |name, source, held: &[&'static str], sql, index| Query {
        name,
        source: Some(source),
        sql,
        held: held.to_vec(),
        index,
    };
    let built = |name, sql, index| Query {
        name,
        source: None,
        sql,
        held: Vec::new(),
        index,
    };
    vec![
        q(
            "observe::user_typing",
            OBSERVE,
            "SELECT reason FROM observations
             WHERE dispatch_id = ?1 AND (reason LIKE 'user_typing:%' OR reason = 'input_bare')
             ORDER BY observed_at DESC, rowid DESC LIMIT 1",
            Some("observations_input_by_dispatch"),
        ),
        q(
            "observe::begin_prompt_episode previous",
            OBSERVE,
            "SELECT needs_input FROM observations
             WHERE dispatch_id = ?1 AND evidence_source = 'herdr_state'
             ORDER BY observed_at DESC, rowid DESC LIMIT 1",
            Some("observations_by_dispatch_observed"),
        ),
        q(
            "observe::begin_prompt_episode unread",
            OBSERVE,
            "SELECT COUNT(*) FROM messages
             WHERE mailbox = ?1 AND type = 'escalation' AND from_handle = 'pod' AND read = 0
               AND json_extract(payload, '$.dispatch_id') = ?2
               AND json_extract(payload, '$.reason') IN ('approval','input')",
            None,
        ),
        q(
            "observe::store_progress_at sent",
            OBSERVE,
            "SELECT created_at FROM messages WHERE run_id = ?1 AND from_handle = ?2
             ORDER BY created_at DESC, sequence DESC LIMIT 1",
            Some("messages_by_run_sender"),
        ),
        q(
            "observe::store_progress_at working",
            OBSERVE,
            "SELECT observed_at FROM observations
             WHERE dispatch_id = ?1 AND activity = 'working'
             ORDER BY observed_at DESC, rowid DESC LIMIT 1",
            Some("observations_by_dispatch_observed"),
        ),
        q(
            "observe::message_progress_at",
            OBSERVE,
            "SELECT created_at FROM messages
                 WHERE run_id = ?1 AND from_handle = ?2 AND type != 'heartbeat'
                   AND rejected_reason IS NULL
                 ORDER BY created_at DESC, sequence DESC LIMIT 1",
            Some("messages_by_run_sender"),
        ),
        q(
            "observe::last_message_refused",
            OBSERVE,
            "SELECT created_at, rejected_reason IS NOT NULL FROM messages
             WHERE mailbox = ?1 AND from_handle = ?2
               AND (rejected_reason IS NOT 'worker_identity_changed'
                    OR json_extract(payload, '$.outcome') IS NOT NULL)
             ORDER BY sequence DESC LIMIT 1",
            None,
        ),
        q(
            "observe::open_report",
            OBSERVE,
            "SELECT json_extract(payload, '$.reason'), created_at FROM messages
             WHERE mailbox = ?1 AND type = 'escalation' AND from_handle = 'pod'
               AND json_extract(payload, '$.dispatch_id') = ?2
               AND json_extract(payload, '$.reason')
                   IN ('not_started','idle','long_command','hung','stalled')
             ORDER BY sequence DESC LIMIT 1",
            Some("messages_escalations_by_dispatch"),
        ),
        q(
            "observe::event_at",
            OBSERVE,
            "SELECT at FROM events WHERE run_id = ?1 AND dispatch_id = ?2 AND type = ?3
             ORDER BY sequence DESC LIMIT 1",
            None,
        ),
        q(
            "observe::unanswered questions",
            OBSERVE,
            "SELECT q.message_id, q.created_at FROM questions q
             JOIN messages m ON m.id = q.message_id
             WHERE q.dispatch_id = ?1 AND q.status = 'pending'
               AND NOT EXISTS (SELECT 1 FROM messages r
                               WHERE r.mailbox = ?2 AND r.sequence > m.sequence)
             ORDER BY q.created_at",
            Some("questions_by_dispatch_status"),
        ),
        q(
            "observe::unanswered escalations",
            OBSERVE,
            "SELECT m.created_at FROM messages m
             WHERE m.mailbox = ?1 AND m.type = 'escalation'
               AND json_extract(m.payload, '$.dispatch_id') = ?2
               AND m.from_handle != 'pod'
               AND NOT EXISTS (SELECT 1 FROM messages r
                               WHERE r.mailbox = ?3 AND r.sequence > m.sequence)
             ORDER BY m.sequence",
            Some("messages_escalations_by_dispatch"),
        ),
        q(
            "observe::evidence latest",
            OBSERVE,
            "SELECT activity, presence, needs_input, evidence_source, observed_at
             FROM observations WHERE dispatch_id = ?1
             ORDER BY observed_at DESC, rowid DESC LIMIT 1",
            Some("observations_by_dispatch_observed"),
        ),
        q(
            "observe::evidence latest herdr",
            OBSERVE,
            "SELECT activity, presence, needs_input, evidence_source, observed_at
             FROM observations WHERE dispatch_id = ?1 AND evidence_source = 'herdr_state'
             ORDER BY observed_at DESC, rowid DESC LIMIT 1",
            Some("observations_by_dispatch_observed"),
        ),
        q(
            "wake::tick mailboxes",
            WAKE,
            "SELECT DISTINCT mailbox FROM messages
             WHERE run_id = ?1 AND read = 0 ORDER BY mailbox",
            Some("messages_unread_by_run"),
        ),
        q(
            "wake::tick_all runs",
            WAKE,
            "SELECT DISTINCT run_id FROM dispatches WHERE status = 'dispatched' ORDER BY run_id",
            Some("dispatches_by_status_run"),
        ),
        q(
            "wake::retry_mailboxes",
            WAKE,
            "SELECT DISTINCT m.mailbox FROM messages m
             WHERE m.run_id = ?1 AND m.read = 0 AND NOT EXISTS (
                 SELECT 1 FROM deliveries d
                 WHERE d.mailbox = m.mailbox AND d.status = 'outstanding'
             )
             ORDER BY m.mailbox",
            Some("messages_unread_by_run"),
        ),
        q(
            "wake::ladder_position",
            WAKE,
            "SELECT created_at FROM wake_attempts
             WHERE mailbox = ?1 AND created_at > COALESCE((
                 SELECT at FROM events
                 WHERE type = 'mailbox.consumed' AND json_extract(detail, '$.mailbox') = ?1
                 ORDER BY at DESC, sequence DESC LIMIT 1
             ), '')
             ORDER BY created_at DESC, rowid DESC LIMIT 1",
            Some("events_by_consumed_mailbox"),
        ),
        q(
            "wake::rendered_unconfirmed",
            WAKE,
            "SELECT EXISTS(SELECT 1 FROM wake_attempts
             WHERE mailbox = ?1 AND outcome = 'rendered_unconfirmed'
               AND created_at > COALESCE((SELECT at FROM events
                 WHERE type = 'mailbox.consumed' AND json_extract(detail, '$.mailbox') = ?1
                 ORDER BY at DESC, sequence DESC LIMIT 1), ''))",
            Some("events_by_consumed_mailbox"),
        ),
        formatted(
            "stall::reported_in dispatch",
            STALL,
            &[
                REPORTED_IN,
                "AND json_extract(payload, '$.reason') = ?3)",
            ],
            "SELECT EXISTS(SELECT 1 FROM messages WHERE mailbox = ?1 AND type = 'escalation' AND from_handle = 'pod' AND json_extract(payload, '$.dispatch_id') = ?2 AND json_extract(payload, '$.reason') = ?3)",
            Some("messages_escalations_by_dispatch"),
        ),
        formatted(
            "stall::reported_in since",
            STALL,
            &[
                REPORTED_IN,
                "AND json_extract(payload, '$.reason') IN ('idle','hung','stalled') AND json_extract(payload, '$.since') = ?3)",
            ],
            "SELECT EXISTS(SELECT 1 FROM messages WHERE mailbox = ?1 AND type = 'escalation' AND from_handle = 'pod' AND json_extract(payload, '$.dispatch_id') = ?2 AND json_extract(payload, '$.reason') IN ('idle','hung','stalled') AND json_extract(payload, '$.since') = ?3)",
            Some("messages_escalations_by_dispatch"),
        ),
        formatted(
            "stall::reported_in command",
            STALL,
            &[
                REPORTED_IN,
                "AND json_extract(payload, '$.reason') = ?3 AND json_extract(payload, '$.pid') = ?4 AND json_extract(payload, '$.command') = ?5)",
            ],
            "SELECT EXISTS(SELECT 1 FROM messages WHERE mailbox = ?1 AND type = 'escalation' AND from_handle = 'pod' AND json_extract(payload, '$.dispatch_id') = ?2 AND json_extract(payload, '$.reason') = ?3 AND json_extract(payload, '$.pid') = ?4 AND json_extract(payload, '$.command') = ?5)",
            Some("messages_escalations_by_dispatch"),
        ),
        q(
            "liveness::proven_present",
            LIVENESS,
            "SELECT EXISTS(SELECT 1 FROM observations
             WHERE dispatch_id = ?1 AND presence = 'present')",
            None,
        ),
        q(
            "liveness::missing_markers",
            LIVENESS,
            "SELECT dispatch_id, type, at FROM events
             WHERE run_id = ?1 AND type IN (?2, ?3) ORDER BY sequence",
            None,
        ),
        q(
            "liveness::release_vanished",
            LIVENESS,
            "SELECT w.dispatch_id, d.run_id, w.pane_id FROM workers w
             JOIN dispatches d ON d.id = w.dispatch_id
             WHERE w.pane_id IS NOT NULL AND w.state != 'stopping'
               AND w.terminal_state IN ('active','reclaimable','retained','release_unknown')
               AND d.status NOT IN ('pending','dispatched')",
            Some("workers_by_terminal_state"),
        ),
        q(
            "liveness::newer_under_name",
            LIVENESS,
            "SELECT created_at FROM dispatches WHERE assignee_handle = ?1 AND id != ?2",
            Some("dispatches_by_handle"),
        ),
        formatted(
            "fleet::live_by_run",
            FLEET,
            &[
                LIVE,
                "SELECT d.run_id, w.terminal_state, COUNT(*) FROM workers w
                 JOIN dispatches d ON d.id = w.dispatch_id
                 WHERE {LIVE} GROUP BY d.run_id, w.terminal_state",
            ],
            "SELECT d.run_id, w.terminal_state, COUNT(*) FROM workers w
             JOIN dispatches d ON d.id = w.dispatch_id
             WHERE w.terminal_state IN ('active','retained','reclaimable') AND w.pane_id IS NOT NULL
             GROUP BY d.run_id, w.terminal_state",
            Some("workers_by_terminal_state"),
        ),
        formatted(
            "fleet::latest_live_run",
            FLEET,
            &[
                LIVE,
                "SELECT d.run_id FROM workers w JOIN dispatches d ON d.id = w.dispatch_id
                 WHERE {LIVE} ORDER BY d.created_at DESC, d.rowid DESC LIMIT 1",
            ],
            "SELECT d.run_id FROM workers w JOIN dispatches d ON d.id = w.dispatch_id
             WHERE w.terminal_state IN ('active','retained','reclaimable') AND w.pane_id IS NOT NULL
             ORDER BY d.created_at DESC, d.rowid DESC LIMIT 1",
            Some("workers_by_terminal_state"),
        ),
        q(
            "notices::store_hourly",
            NOTICES,
            "SELECT EXISTS(SELECT 1 FROM messages
             WHERE mailbox = ?1 AND from_handle = 'pod' AND type = 'escalation'
               AND json_extract(payload, '$.reason') = ?2
               AND json_extract(payload, '$.key') = ?3
               AND created_at > ?4)",
            None,
        ),
        q(
            "runs::with_rebind_steps",
            RUNS,
            "SELECT r.id, r.objective, COUNT(*),
                    MAX(r.updated_at, MAX(COALESCE(d.last_heartbeat_at, d.dispatched_at, d.created_at)))
                    AS touched
             FROM runs r JOIN dispatches d ON d.run_id = r.id AND d.status IN ('pending','dispatched')
             GROUP BY r.id ORDER BY touched DESC LIMIT 3",
            None,
        ),
        q(
            "lifecycle::refuse_busy_worktree",
            LIFECYCLE,
            "SELECT dispatches.id, workers.worktree_path FROM dispatches
             JOIN workers ON workers.dispatch_id = dispatches.id
             WHERE dispatches.status IN ('pending', 'dispatched')
               AND workers.worktree_path IS NOT NULL",
            Some("dispatches_by_status_run"),
        ),
        q(
            "limits::active_workers",
            LIMITS,
            "SELECT COUNT(*) FROM workers JOIN dispatches ON dispatches.id = workers.dispatch_id
             WHERE workers.terminal_state = 'active' AND dispatches.status = 'dispatched'
             AND (?1 IS NULL OR dispatches.agent_kind = ?1)
             AND (?2 IS NULL OR dispatches.id <> ?2)",
            None,
        ),
        q(
            "board::tasks",
            BOARD,
            "SELECT t.id, t.parent_id, t.title, t.display_name, t.status, t.deps,
             COALESCE((SELECT MAX(e.at) FROM events e WHERE e.task_id = t.id), t.created_at)
             FROM tasks t WHERE t.run_id = ?1 ORDER BY t.created_at, t.rowid",
            Some("events_by_task_at"),
        ),
        q(
            "board::dispatches",
            BOARD,
            "FROM dispatches d LEFT JOIN workers w ON w.dispatch_id = d.id
             WHERE d.run_id = ?1 ORDER BY d.created_at, d.rowid",
            None,
        ),
        q(
            "board::latest observations",
            BOARD,
            "SELECT o.dispatch_id, o.liveness, o.observed_at FROM dispatches d
             JOIN observations o ON o.rowid = (
                 SELECT l.rowid FROM observations l WHERE l.dispatch_id = d.id
                 ORDER BY l.observed_at DESC, l.rowid DESC LIMIT 1)
             WHERE d.run_id = ?1",
            Some("observations_by_dispatch_observed"),
        ),
        q(
            "board::reported",
            BOARD,
            "SELECT json_extract(payload, '$.dispatch_id') FROM messages
             WHERE run_id = ?1 AND type = 'worker_done' AND rejected_reason IS NULL
             AND json_valid(payload)",
            Some("messages_by_run_type"),
        ),
        q(
            "board::last message",
            BOARD,
            "SELECT json_extract(payload, '$.dispatch_id'), type, subject, created_at FROM messages
             WHERE run_id = ?1 AND rejected_reason IS NULL AND json_valid(payload)
             AND json_extract(payload, '$.dispatch_id') IS NOT NULL ORDER BY sequence",
            None,
        ),
        q(
            "board::questions routed",
            BOARD,
            "SELECT id, thread_id, mailbox FROM messages WHERE run_id = ?1 AND type = 'question'",
            Some("messages_by_run_type"),
        ),
        q(
            "board::pending questions",
            BOARD,
            "SELECT q.message_id, q.dispatch_id FROM questions q
             WHERE q.run_id = ?1 AND q.status = 'pending' AND q.dispatch_id IS NOT NULL
             ORDER BY q.created_at, q.rowid",
            Some("questions_by_run_status"),
        ),
        q(
            "board::events",
            BOARD,
            "SELECT at, type, task_id, dispatch_id, actor, detail FROM events
             WHERE run_id = ?1 ORDER BY sequence",
            None,
        ),
        q(
            "board::sidebar_statuses",
            BOARD,
            "SELECT w.workspace_id, d.status, d.last_phase, t.id, t.title, t.display_name
             FROM workers w
             JOIN dispatches d ON d.id = w.dispatch_id
             JOIN tasks t ON t.id = d.task_id
             WHERE d.run_id = ?1 AND w.workspace_id IS NOT NULL
             ORDER BY d.created_at, d.rowid",
            None,
        ),
        q(
            "deliveries::get",
            DELIVERIES,
            "SELECT {COLUMNS} FROM deliveries WHERE id = ?1",
            None,
        ),
        q(
            "deliveries::outstanding",
            DELIVERIES,
            "SELECT {COLUMNS} FROM deliveries WHERE mailbox = ?1 AND status = 'outstanding'",
            None,
        ),
        q(
            "deliveries::fence_below_generation",
            DELIVERIES,
            "UPDATE deliveries SET status = 'fenced' WHERE run_id = ?1 AND status = 'outstanding' AND consumer_generation < ?2",
            Some("deliveries_outstanding_by_run"),
        ),
        q(
            "dispatches::get",
            DISPATCHES,
            "SELECT {COLUMNS} FROM dispatches WHERE id = ?1",
            None,
        ),
        q(
            "dispatches::active_for_task",
            DISPATCHES,
            "SELECT {COLUMNS} FROM dispatches WHERE task_id = ?1 AND status IN ('pending','dispatched')",
            None,
        ),
        q(
            "dispatches::active_for_terminal",
            DISPATCHES,
            "SELECT {COLUMNS} FROM dispatches WHERE assignee_terminal_id = ?1 AND status IN ('pending','dispatched')",
            None,
        ),
        q(
            "dispatches::list_active",
            DISPATCHES,
            "SELECT {COLUMNS} FROM dispatches WHERE status IN ('pending','dispatched') ORDER BY created_at DESC, rowid DESC",
            Some("dispatches_by_status_run"),
        ),
        q(
            "dispatches::list_by_task",
            DISPATCHES,
            "SELECT {COLUMNS} FROM dispatches WHERE task_id = ?1 ORDER BY created_at ASC, rowid ASC",
            Some("dispatches_by_task_created"),
        ),
        q(
            "dispatches::list_by_run",
            DISPATCHES,
            "SELECT {COLUMNS} FROM dispatches WHERE run_id = ?1 ORDER BY created_at ASC, rowid ASC",
            None,
        ),
        q(
            "dispatches::latest_for_terminal",
            DISPATCHES,
            "SELECT {COLUMNS} FROM dispatches WHERE assignee_terminal_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            Some("dispatches_by_terminal_created"),
        ),
        q(
            "dispatches::dispatched_by_handle",
            DISPATCHES,
            "SELECT {COLUMNS} FROM dispatches WHERE (?1 IS NULL OR run_id = ?1) AND assignee_handle = ?2 AND status = 'dispatched' ORDER BY created_at DESC, rowid DESC LIMIT 1",
            Some("dispatches_by_handle"),
        ),
        q(
            "dispatches::max_failure_count_for_task",
            DISPATCHES,
            "SELECT COALESCE(MAX(failure_count), 0) FROM dispatches WHERE task_id = ?1",
            Some("dispatches_by_task_created"),
        ),
        q(
            "messages::get",
            MESSAGES,
            "SELECT {COLUMNS} FROM messages WHERE id = ?1",
            None,
        ),
        q(
            "messages::unread_for_mailbox",
            MESSAGES,
            "SELECT {COLUMNS} FROM messages WHERE mailbox = ?1 AND read = 0 ORDER BY sequence ASC LIMIT ?2",
            Some("messages_unread_by_mailbox"),
        ),
        q(
            "messages::history",
            MESSAGES,
            "SELECT {COLUMNS} FROM messages WHERE mailbox = ?1 ORDER BY sequence DESC LIMIT ?2",
            None,
        ),
        built(
            "messages::select unread",
            "SELECT {COLUMNS} FROM messages WHERE mailbox = ? AND read = 0 ORDER BY sequence ASC LIMIT ?",
            Some("messages_unread_by_mailbox"),
        ),
        built(
            "messages::select unread by type",
            "SELECT {COLUMNS} FROM messages WHERE mailbox = ? AND read = 0 AND type IN (?,?) ORDER BY sequence ASC LIMIT ?",
            None,
        ),
        built(
            "messages::select all",
            "SELECT {COLUMNS} FROM messages WHERE mailbox = ? ORDER BY sequence DESC LIMIT ?",
            None,
        ),
        built(
            "messages::get_many",
            "SELECT {COLUMNS} FROM messages WHERE id IN (?,?) ORDER BY sequence ASC",
            None,
        ),
        q(
            "messages::mark_read",
            MESSAGES,
            "UPDATE messages SET read = 1, delivered_at = COALESCE(delivered_at, ?2) WHERE id = ?1",
            None,
        ),
        q(
            "messages::first_worker_done",
            MESSAGES,
            "SELECT {COLUMNS} FROM messages WHERE type = 'worker_done' AND rejected_reason IS NULL AND json_extract(payload, '$.dispatch_id') = ?1 ORDER BY sequence ASC LIMIT 1",
            Some("messages_worker_done_by_dispatch"),
        ),
        q(
            "messages::in_thread",
            MESSAGES,
            "SELECT {COLUMNS} FROM messages WHERE thread_id = ?1 ORDER BY sequence ASC",
            Some("messages_by_thread"),
        ),
        q(
            "observations::get",
            OBSERVATIONS,
            "FROM observations WHERE dispatch_id = ?1 ORDER BY observed_at DESC, rowid DESC LIMIT 1",
            Some("observations_by_dispatch_observed"),
        ),
        q(
            "questions::get",
            QUESTIONS,
            "SELECT {COLUMNS} FROM questions WHERE message_id = ?1",
            None,
        ),
        q(
            "questions::close_pending_for_dispatch",
            QUESTIONS,
            "UPDATE questions SET status = 'closed', closed_at = ?2 WHERE dispatch_id = ?1 AND status = 'pending'",
            Some("questions_by_dispatch_status"),
        ),
        q(
            "questions::pending_for_run",
            QUESTIONS,
            "SELECT q.message_id, q.dispatch_id, q.asker_handle, q.created_at, m.body
             FROM questions q JOIN messages m ON m.id = q.message_id
             WHERE q.run_id = ?1 AND q.status = 'pending'
             ORDER BY q.created_at, q.rowid LIMIT ?2",
            Some("questions_by_run_status"),
        ),
        q(
            "messages::mark_unread",
            MESSAGES,
            "UPDATE messages SET read = 0, delivered_at = ?2 WHERE id = ?1",
            None,
        ),
        q(
            "wake_attempts::list_since_last_consume",
            WAKE_ATTEMPTS,
            "SELECT {COLUMNS} FROM wake_attempts
             WHERE mailbox = ?1 AND created_at > COALESCE((
                 SELECT at FROM events
                 WHERE type = 'mailbox.consumed' AND json_extract(detail, '$.mailbox') = ?1
                 ORDER BY at DESC, sequence DESC LIMIT 1
             ), '')
             ORDER BY created_at, rowid",
            Some("events_by_consumed_mailbox"),
        ),
        q(
            "wake_attempts::count_since_last_consume",
            WAKE_ATTEMPTS,
            "SELECT COUNT(*) FROM wake_attempts
             WHERE mailbox = ?1 AND created_at > COALESCE((
                 SELECT at FROM events
                 WHERE type = 'mailbox.consumed' AND json_extract(detail, '$.mailbox') = ?1
                 ORDER BY at DESC, sequence DESC LIMIT 1
             ), '')",
            Some("wake_attempts_by_mailbox_created"),
        ),
        q(
            "worker_archives::get",
            ARCHIVES,
            "FROM worker_archives WHERE dispatch_id = ?1 AND kind = ?2",
            None,
        ),
        q(
            "workers::get",
            WORKERS,
            "SELECT {COLUMNS} FROM workers WHERE dispatch_id = ?1",
            None,
        ),
        q(
            "workers::live_in_workspace",
            WORKERS,
            "SELECT COUNT(*) FROM workers WHERE workspace_id = ?1 AND dispatch_id != ?2 AND terminal_state IN ('active','retained','reclaimable','release_pending','release_unknown')",
            Some("workers_by_workspace"),
        ),
        q(
            "workers::list_by_pane",
            WORKERS,
            "SELECT {COLUMNS} FROM workers WHERE pane_id = ?1 ORDER BY created_at DESC, rowid DESC",
            Some("workers_by_pane"),
        ),
    ]
}

/// Source and statement compared without layout: `\` line continuations and
/// runs of whitespace become one space.
fn flat(text: &str) -> String {
    text.replace("\\\n", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The statement as SQLite sees it: the shorter queries are only the tail of
/// a longer `SELECT`, which any column list completes.
fn runnable(sql: &str) -> String {
    let sql = sql.replace("{COLUMNS}", "*");
    if sql.trim_start().starts_with("FROM ") {
        format!("SELECT 1 {sql}")
    } else {
        sql
    }
}

fn plan(env: &TestEnv, sql: &str) -> Vec<String> {
    env.engine
        .store
        .read(|tx| {
            let mut statement = tx.0.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let values = (0..statement.parameter_count())
                .map(|index| format!("value-{index}"))
                .collect::<Vec<_>>();
            Ok(statement
                .query_map(rusqlite::params_from_iter(values), |row| {
                    row.get::<_, String>(3)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap_or_else(|error| panic!("{sql}: {}", error.message))
}

#[test]
fn guard_every_listed_statement_is_the_one_the_source_runs() {
    let missing: Vec<&str> = queries()
        .iter()
        .filter(|query| {
            query.source.is_some_and(|source| {
                query
                    .held
                    .iter()
                    .any(|held| !flat(source).contains(&flat(held)))
            })
        })
        .map(|query| query.name)
        .collect();
    assert!(
        missing.is_empty(),
        "not found in the source, update this list: {missing:?}"
    );
}

#[test]
fn no_hot_query_scans_a_table_that_grows_with_use() {
    let env = TestEnv::new();
    let mut failures = Vec::new();
    for query in queries() {
        let plan = plan(&env, &runnable(query.sql));
        let scans = plan.iter().any(|line| {
            line.strip_prefix("SCAN ")
                .and_then(|rest| rest.split_whitespace().next())
                .is_some_and(|table| GROWING.contains(&table))
        });
        let unused = query
            .index
            .is_some_and(|index| !plan.iter().any(|line| line.contains(index)));
        if scans || unused {
            failures.push(format!(
                "{} (wants {:?}): {plan:?}",
                query.name, query.index
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// The indexes a version 3 store had.
const VERSION_3_INDEXES: &[&str] = &[
    "dispatches_one_active_per_task",
    "dispatches_one_active_per_terminal",
    "deliveries_one_outstanding_per_mailbox",
    "tasks_by_run_status",
    "dispatches_by_run_created",
    "messages_by_mailbox_sequence",
    "wake_attempts_by_mailbox_attempt",
    "events_by_run_sequence",
];

fn indexes(connection: &rusqlite::Connection) -> Vec<String> {
    connection
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn a_version_3_store_migrates_with_indexes_and_keeps_its_rows() {
    let env = TestEnv::new();
    let connection = rusqlite::Connection::open(&env.engine.paths.db_path).unwrap();
    for name in indexes(&connection) {
        if !VERSION_3_INDEXES.contains(&name.as_str()) {
            connection
                .execute_batch(&format!("DROP INDEX {name}"))
                .unwrap();
        }
    }
    // A hand-made workaround index, as on the store where this was found,
    // must not get in the migration's way.
    connection
        .execute_batch(
            "PRAGMA user_version = 3;
             CREATE INDEX local_events_by_task_at ON events(task_id, at);
             INSERT INTO runs (id, objective, coordinator_terminal_id, coordinator_handle,
               consumer_generation, home_cwd, depth, created_at, updated_at)
             VALUES ('run_000000000001', 'old', 'term-a', 'coord', 1, '/tmp', 0, 't', 't');
             INSERT INTO messages (id, run_id, mailbox, from_handle, subject, type, priority,
               payload, created_at)
             VALUES ('msg_000000000001', 'run_000000000001', 'run:run_000000000001', 'pod',
               'kept', 'escalation', 'high', '{\"dispatch_id\":\"ctx_000000000001\"}', 't');
             INSERT INTO events (run_id, at, type, actor, detail)
             VALUES ('run_000000000001', 't', 'mailbox.consumed', 'pod',
               '{\"mailbox\":\"run:run_000000000001\"}');",
        )
        .unwrap();
    drop(connection);

    let store = pod::Store::open(&env.engine.paths).unwrap();

    assert_eq!(store.user_version().unwrap(), 5);
    let connection = rusqlite::Connection::open(&env.engine.paths.db_path).unwrap();
    let names = indexes(&connection);
    for query in queries() {
        if let Some(index) = query.index {
            assert!(names.iter().any(|name| name == index), "{index}: {names:?}");
        }
    }
    for table in ["runs", "messages", "events"] {
        let count: i64 = connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1, "{table}");
    }
}
