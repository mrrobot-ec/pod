//! Closing what a vanished worker leaves behind. A Dispatch whose pane is
//! gone, or whose agent process ended, can never report, and nothing else
//! ends it: herdr's hook events are lost when herdr or the machine crashes
//! (seen live: Dispatches still `dispatched` five weeks later, escalating
//! all day). The tick ends them with herdr's answer of this moment, never
//! with an old observation. A pane ID herdr no longer has is not enough on
//! its own: a moved or restored pane answers to a new one, so the worker is
//! looked for by name first, and a loss must be seen on two ticks.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::json;

use crate::engine::{Engine, lifecycle, observe, questions, transcripts};
use crate::error::Result;
use crate::herdr::AgentInfo;
use crate::ids::{DispatchId, MessageId, RunId};
use crate::store::Tx;
use crate::store::rows::{dispatches, events, messages, tasks, workers};

/// How long an agent or its pane must stay missing, over two ticks, before it
/// counts: a start or a restart in the pane is not an exit, and a herdr
/// restart or a brief gap is not a closed pane.
const EXIT_CONFIRM: Duration = Duration::seconds(30);
/// Without progress for this long, a dead Dispatch was abandoned long ago:
/// one summary covers all of them.
const ABANDONED_AFTER: Duration = Duration::hours(24);

const AGENT_MISSING: &str = "worker.agent_missing";
const AGENT_SEEN: &str = "worker.agent_seen";

/// herdr's agents, asked once per tick. `None` when herdr cannot answer: no
/// answer proves nothing about any worker.
pub fn agents(engine: &Engine) -> Option<Vec<AgentInfo>> {
    engine.herdr.agent_list().ok()
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Death {
    PaneGone,
    AgentExited,
}

struct Dead {
    row: dispatches::DispatchRow,
    worker: workers::WorkerRow,
    pane: String,
    death: Death,
    last_progress: DateTime<Utc>,
}

/// Ends the Run's `dispatched` Dispatches whose worker is gone or exited and
/// returns the escalations stored about them.
pub fn end_dead(engine: &Engine, run: &RunId, agents: &[AgentInfo]) -> Result<Vec<MessageId>> {
    let (active, mut missing_since) = engine.store.read(|tx| {
        let mut active = Vec::new();
        for row in dispatches::list_by_run(tx, run)? {
            if row.status == "dispatched"
                && let Some(worker) = workers::get(tx, &row.id)?
            {
                active.push((row, worker));
            }
        }
        Ok((active, missing_markers(tx, run)?))
    })?;
    let now = engine.clock.now();
    let mut dead = Vec::new();
    for (row, worker) in active {
        // No recorded pane is no evidence either way.
        let Some(pane) = worker.pane_id.clone() else {
            continue;
        };
        let marker = missing_since.remove(&row.id);
        if follow_moved(engine, &row, &worker, agents)?.is_some()
            || agents.iter().any(|agent| agent.pane_id == pane)
        {
            if marker.is_some() {
                mark(engine, &row, AGENT_SEEN)?;
            }
            continue;
        }
        let death = match engine.herdr.pane_get(&pane) {
            Ok(None) => Death::PaneGone,
            Ok(Some(_)) => {
                if !shell_in_front(engine, &pane) || !proven_present(engine, &row.id)? {
                    if marker.is_some() {
                        mark(engine, &row, AGENT_SEEN)?;
                    }
                    continue;
                }
                Death::AgentExited
            }
            Err(_) => continue,
        };
        match marker {
            Some(since) if now.signed_duration_since(since) >= EXIT_CONFIRM => {}
            Some(_) => continue,
            None => {
                mark(engine, &row, AGENT_MISSING)?;
                continue;
            }
        }
        let last_progress = last_progress(engine, &row)?;
        dead.push(Dead {
            row,
            worker,
            pane,
            death,
            last_progress,
        });
    }
    if dead.is_empty() {
        return Ok(Vec::new());
    }
    let (ended, stored) = engine.store.tx(|tx| end_all(tx, now, run, &dead))?;
    for entry in dead.iter().filter(|entry| entry.death == Death::PaneGone) {
        if ended.contains(&entry.row.id) {
            lifecycle::close_opened_workspaces(
                engine,
                run,
                &entry.worker,
                &entry.row.id,
                &mut Vec::new(),
            );
        }
    }
    if !ended.is_empty() {
        engine.after_commit(run, &[format!("run:{run}")])?;
    }
    Ok(stored)
}

/// herdr pane IDs carry the workspace (`w7:p3R`), so a pane moved to another
/// workspace, or restored after a herdr restart, answers to a new one. A
/// worker's herdr agent name is its handle: an agent of that name in another
/// pane is the same worker. Records where it is now and returns the new pane.
pub(crate) fn follow_moved(
    engine: &Engine,
    row: &dispatches::DispatchRow,
    worker: &workers::WorkerRow,
    agents: &[AgentInfo],
) -> Result<Option<String>> {
    let (Some(handle), Some(old)) = (row.assignee_handle.as_deref(), worker.pane_id.as_deref())
    else {
        return Ok(None);
    };
    let Some(agent) = agents
        .iter()
        .find(|agent| agent.name == handle && agent.pane_id != old)
    else {
        return Ok(None);
    };
    // herdr reads `unknown` for an agent run under a command alias.
    if agent.kind != "unknown"
        && row
            .agent_kind
            .as_deref()
            .is_some_and(|kind| kind != agent.kind)
    {
        return Ok(None);
    }
    let place = engine.herdr.pane_get(&agent.pane_id).ok().flatten();
    let now = engine.clock.now();
    let moved = engine.store.tx(|tx| {
        // A closed worker's name is free again: a newer Dispatch under it,
        // or one working in that pane, owns the agent found there.
        if newer_under_name(tx, row, handle)? || pane_taken(tx, &row.id, &agent.pane_id)? {
            return Ok(false);
        }
        let id = &row.id;
        workers::update_pane_id(tx, id, Some(&agent.pane_id))?;
        // The old tab may now hold someone else's pane: release closes only
        // the worker's pane from here on.
        workers::update_tab_id(tx, id, None)?;
        if let Some(place) = &place {
            workers::update_workspace_id(tx, id, Some(&place.workspace_id))?;
            if dispatches::active_for_terminal(tx, &place.terminal_id)?
                .is_none_or(|holder| holder.id == *id)
            {
                workers::update_terminal_id(tx, id, Some(&place.terminal_id))?;
                dispatches::update_assignee_terminal_id(tx, id, Some(&place.terminal_id))?;
            }
        }
        // A hook that saw the old ID close took it for a person's doing.
        if worker.user_owned_reason.as_deref() == Some("pane_closed_outside_pod") {
            workers::update_user_owned(tx, id, false, None)?;
        }
        workers::update_updated_at(tx, id, now)?;
        events::append(
            tx,
            &events::EventRow {
                sequence: None,
                run_id: row.run_id.clone(),
                at: now,
                r#type: "worker.moved".into(),
                task_id: Some(row.task_id.clone()),
                dispatch_id: Some(id.clone()),
                actor: "pod".into(),
                detail: Some(json!({"from": old, "to": agent.pane_id})),
            },
        )?;
        Ok(true)
    })?;
    Ok(moved.then(|| agent.pane_id.clone()))
}

fn newer_under_name(tx: &Tx<'_>, row: &dispatches::DispatchRow, handle: &str) -> Result<bool> {
    let mut statement =
        tx.0.prepare("SELECT created_at FROM dispatches WHERE assignee_handle = ?1 AND id != ?2")?;
    let created = statement
        .query_map((handle, row.id.as_str()), |found| found.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for at in created {
        if observe::parse_time(&at)? > row.created_at {
            return Ok(true);
        }
    }
    Ok(false)
}

fn pane_taken(tx: &Tx<'_>, dispatch: &DispatchId, pane: &str) -> Result<bool> {
    for worker in workers::list_by_pane(tx, pane)? {
        if worker.dispatch_id != *dispatch
            && dispatches::get(tx, &worker.dispatch_id)?
                .is_some_and(|row| matches!(row.status.as_str(), "pending" | "dispatched"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Releases the settled workers of every Run whose pane no longer exists:
/// there is nothing left to close, and the rows would count as live forever.
pub fn release_vanished(engine: &Engine, agents: &[AgentInfo]) -> Result<usize> {
    let settled: Vec<(String, String, String)> = engine.store.read(|tx| {
        let mut statement = tx.0.prepare(
            "SELECT w.dispatch_id, d.run_id, w.pane_id FROM workers w
             JOIN dispatches d ON d.id = w.dispatch_id
             WHERE w.pane_id IS NOT NULL AND w.state != 'stopping'
               AND w.terminal_state IN ('active','reclaimable','retained','release_unknown')
               AND d.status NOT IN ('pending','dispatched')",
        )?;
        Ok(statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    })?;
    let mut gone = Vec::new();
    for (dispatch, run, pane) in settled {
        if agents.iter().any(|agent| agent.pane_id == pane) {
            continue;
        }
        let dispatch = dispatch.parse::<DispatchId>()?;
        let found = engine.store.read(|tx| {
            Ok((
                dispatches::get(tx, &dispatch)?,
                workers::get(tx, &dispatch)?,
            ))
        })?;
        if let (Some(row), Some(worker)) = found
            && follow_moved(engine, &row, &worker, agents)?.is_some()
        {
            continue;
        }
        if matches!(engine.herdr.pane_get(&pane), Ok(None)) {
            gone.push((dispatch, run.parse::<RunId>()?));
        }
    }
    if gone.is_empty() {
        return Ok(0);
    }
    let now = engine.clock.now();
    let released = engine.store.tx(|tx| {
        let mut released = Vec::new();
        for (dispatch, run) in &gone {
            let (Some(row), Some(worker)) =
                (dispatches::get(tx, dispatch)?, workers::get(tx, dispatch)?)
            else {
                continue;
            };
            if worker.terminal_state == "released" {
                continue;
            }
            lifecycle::pane_gone(tx, now, dispatch)?;
            workers::update_terminal_state(tx, dispatch, "released")?;
            workers::update_updated_at(tx, dispatch, now)?;
            events::append(
                tx,
                &events::EventRow {
                    sequence: None,
                    run_id: run.clone(),
                    at: now,
                    r#type: "worker.released".into(),
                    task_id: Some(row.task_id),
                    dispatch_id: Some(dispatch.clone()),
                    actor: "pod".into(),
                    detail: Some(json!({
                        "terminal_state": "released",
                        "left_alone": ["pane_already_closed"],
                    })),
                },
            )?;
            released.push((worker, run.clone()));
        }
        Ok(released)
    })?;
    let mut runs = Vec::new();
    for (worker, run) in &released {
        lifecycle::close_opened_workspaces(
            engine,
            run,
            worker,
            &worker.dispatch_id,
            &mut Vec::new(),
        );
        if !runs.contains(run) {
            runs.push(run.clone());
        }
    }
    for run in runs {
        engine.after_commit(&run, &[])?;
    }
    Ok(released.len())
}

/// Ends each Dispatch that is still `dispatched` and stores the escalations,
/// all in one transaction: an ending is never left unannounced.
fn end_all(
    tx: &Tx<'_>,
    now: DateTime<Utc>,
    run: &RunId,
    dead: &[Dead],
) -> Result<(Vec<DispatchId>, Vec<MessageId>)> {
    let mut ended = Vec::new();
    let mut stored = Vec::new();
    let mut abandoned = Vec::new();
    for entry in dead {
        let Some(task_status) = end_one(tx, now, entry)? else {
            continue;
        };
        ended.push(entry.row.id.clone());
        if now.signed_duration_since(entry.last_progress) > ABANDONED_AFTER {
            abandoned.push(entry);
        } else {
            let message = ending_message(tx, now, run, entry, task_status)?;
            stored.push(message.id.clone());
            messages::insert(tx, &message)?;
        }
    }
    if !abandoned.is_empty() {
        let message = summary_message(now, run, &abandoned);
        stored.push(message.id.clone());
        messages::insert(tx, &message)?;
    }
    Ok((ended, stored))
}

/// The transitions of a coordinator's stop (D8, T9, T10), with no closure
/// reason: nobody reported one. Returns the Task's new status, or `None`
/// when another process ended the Dispatch first.
fn end_one(tx: &Tx<'_>, now: DateTime<Utc>, entry: &Dead) -> Result<Option<&'static str>> {
    let id = &entry.row.id;
    if dispatches::get(tx, id)?.is_none_or(|row| row.status != "dispatched") {
        return Ok(None);
    }
    let count = dispatches::max_failure_count_for_task(tx, &entry.row.task_id)? + 1;
    let (status, task_status) = if count >= 3 {
        ("circuit_broken", "failed")
    } else {
        ("failed", "ready")
    };
    let failure = match entry.death {
        Death::PaneGone => format!("worker gone: pane {} closed", entry.pane),
        Death::AgentExited => format!("worker exited: agent process in pane {} ended", entry.pane),
    };
    dispatches::update_status(tx, id, status)?;
    dispatches::update_failure_count(tx, id, count)?;
    dispatches::update_last_failure(tx, id, Some(&failure))?;
    dispatches::update_completed_at(tx, id, Some(now))?;
    tasks::update_status(tx, &entry.row.task_id, task_status)?;
    questions::close_questions_for_dispatch(tx, now, id)?;
    workers::update_state(tx, id, "failed")?;
    workers::update_last_error(tx, id, Some(&failure))?;
    match entry.death {
        Death::PaneGone => {
            lifecycle::pane_gone(tx, now, id)?;
            workers::update_terminal_state(tx, id, "released")?;
        }
        // The tab is still there for `worker-release` to close (R2).
        Death::AgentExited => {
            if entry.worker.terminal_state == "active" {
                workers::update_terminal_state(tx, id, "reclaimable")?;
            }
        }
    }
    workers::update_updated_at(tx, id, now)?;
    events::append(
        tx,
        &events::EventRow {
            sequence: None,
            run_id: entry.row.run_id.clone(),
            at: now,
            r#type: "dispatch.failed".into(),
            task_id: Some(entry.row.task_id.clone()),
            dispatch_id: Some(id.clone()),
            actor: "pod".into(),
            detail: Some(json!({
                "failure": failure,
                "dispatch_status": status,
                "task_status": task_status,
            })),
        },
    )?;
    Ok(Some(task_status))
}

fn handle_of(row: &dispatches::DispatchRow) -> String {
    row.assignee_handle
        .clone()
        .unwrap_or_else(|| row.id.to_string())
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn ending_message(
    tx: &Tx<'_>,
    now: DateTime<Utc>,
    run: &RunId,
    entry: &Dead,
    task_status: &str,
) -> Result<messages::MessageRow> {
    let id = &entry.row.id;
    let handle = handle_of(&entry.row);
    let title =
        tasks::get(tx, &entry.row.task_id)?.and_then(|task| task.title.or(task.display_name));
    let task = match title {
        Some(title) => format!("{} ({title})", entry.row.task_id),
        None => entry.row.task_id.to_string(),
    };
    let body = [
        format!(
            "Last progress: {} ({} min ago)",
            stamp(entry.last_progress),
            now.signed_duration_since(entry.last_progress).num_minutes()
        ),
        format!("Task: {task}"),
        if task_status == "ready" {
            "pod ended the Dispatch as failed; the task is ready to start again.".to_owned()
        } else {
            "pod ended the Dispatch as failed; that was the third failure, so the task is failed."
                .to_owned()
        },
    ];
    let restart = format!(
        "Run pod worker-restart --dispatch {id} to start the task again with the same launch options"
    );
    let (subject, reason, recommendation) = match entry.death {
        Death::PaneGone => (
            format!("Worker gone: {handle} (pane closed)"),
            "worker_gone",
            format!("{restart}."),
        ),
        Death::AgentExited => (
            format!("Worker exited: {handle} (agent process ended)"),
            "worker_exited",
            format!("{restart}; pod worker-release --dispatch {id} closes the tab left behind."),
        ),
    };
    let mut message = observe::pod_escalation(now, run, subject, body.join("\n"));
    message.payload = Some(json!({
        "dispatch_id": id,
        "task_id": entry.row.task_id,
        "source": "pod",
        "reason": reason,
    }));
    message.evidence = Some(format!("pane:{}", entry.pane));
    message.recommendation = Some(recommendation);
    Ok(message)
}

fn summary_message(now: DateTime<Utc>, run: &RunId, dead: &[&Dead]) -> messages::MessageRow {
    let handles: Vec<String> = dead.iter().map(|entry| handle_of(&entry.row)).collect();
    let body: Vec<String> = dead
        .iter()
        .map(|entry| {
            format!(
                "{} {} task {}: {}, last progress {}",
                handle_of(&entry.row),
                entry.row.id,
                entry.row.task_id,
                match entry.death {
                    Death::PaneGone => "pane closed",
                    Death::AgentExited => "agent process ended",
                },
                stamp(entry.last_progress)
            )
        })
        .collect();
    let mut message = observe::pod_escalation(
        now,
        run,
        format!(
            "Closed {} abandoned dispatches: {}",
            dead.len(),
            handles.join(", ")
        ),
        body.join("\n"),
    );
    message.priority = "normal".into();
    message.payload = Some(json!({
        "source": "pod",
        "reason": "abandoned",
        "dispatch_ids": dead.iter().map(|entry| entry.row.id.clone()).collect::<Vec<_>>(),
    }));
    message.evidence = Some(format!("run:{run}"));
    message.recommendation = Some(
        "No action is needed for work already redone. For a task still wanted, run pod worker-restart --dispatch <id> with an ID from the list."
            .into(),
    );
    message
}

/// The latest sign the worker did anything: its messages, being seen
/// working, or its transcript.
fn last_progress(engine: &Engine, row: &dispatches::DispatchRow) -> Result<DateTime<Utc>> {
    let mut latest = engine.store.read(|tx| {
        let sent = observe::message_progress_at(tx, row)?;
        Ok(observe::working_seen_at(tx, &row.id)?.map_or(sent, |working| sent.max(working)))
    })?;
    // The stored proof only: herdr has nothing to say about a dead worker.
    if let Some(written) =
        transcripts::modified_at(engine, &row.id, row.agent_kind.as_deref(), true, &[])
    {
        latest = latest.max(written);
    }
    Ok(latest)
}

fn shell_in_front(engine: &Engine, pane: &str) -> bool {
    engine
        .herdr
        .pane_process_info(pane)
        .is_ok_and(|info| info.shell_pid != 0 && info.foreground_pid == info.shell_pid)
}

fn proven_present(engine: &Engine, dispatch: &DispatchId) -> Result<bool> {
    engine.store.read(|tx| {
        Ok(tx.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM observations
             WHERE dispatch_id = ?1 AND presence = 'present')",
            [dispatch.as_str()],
            |row| row.get::<_, bool>(0),
        )?)
    })
}

/// Since when each Dispatch of the Run has had no agent, for those the last
/// tick found without one.
fn missing_markers(tx: &Tx<'_>, run: &RunId) -> Result<BTreeMap<DispatchId, DateTime<Utc>>> {
    let mut statement = tx.0.prepare(
        "SELECT dispatch_id, type, at FROM events
         WHERE run_id = ?1 AND type IN (?2, ?3) ORDER BY sequence",
    )?;
    let rows = statement
        .query_map((run.as_str(), AGENT_MISSING, AGENT_SEEN), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut markers = BTreeMap::new();
    for (dispatch, kind, at) in rows {
        let dispatch: DispatchId = dispatch.parse()?;
        if kind == AGENT_MISSING {
            markers.entry(dispatch).or_insert(observe::parse_time(&at)?);
        } else {
            markers.remove(&dispatch);
        }
    }
    Ok(markers)
}

fn mark(engine: &Engine, row: &dispatches::DispatchRow, kind: &str) -> Result<()> {
    let now = engine.clock.now();
    engine.store.tx(|tx| {
        events::append(
            tx,
            &events::EventRow {
                sequence: None,
                run_id: row.run_id.clone(),
                at: now,
                r#type: kind.into(),
                task_id: Some(row.task_id.clone()),
                dispatch_id: Some(row.id.clone()),
                actor: "pod".into(),
                detail: Some(json!({})),
            },
        )
    })
}
