//! The workers of every Run together: how many still hold a pane (54 agents
//! on one laptop, seen live 2026-11-11), and the agent sessions herdr
//! restored after a crash for workers pod had already ended (2026-11-14).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::engine::{Engine, observe};
use crate::error::Result;
use crate::herdr::AgentInfo;
use crate::ids::{DispatchId, MessageId, RunId};
use crate::store::rows::{events, messages};
use crate::store::{Store, Tx};

/// The file in the state directory that says the current crossing of
/// `live_workers_warn` was already reported.
const WARNED: &str = "live-workers.warned";

/// The terminal states of a worker that holds a pane.
const LIVE: &str =
    "w.terminal_state IN ('active','retained','reclaimable') AND w.pane_id IS NOT NULL";

/// Pod workers that still hold a pane.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct LiveWorkers {
    pub total: u64,
    pub active: u64,
    pub retained: u64,
    pub reclaimable: u64,
}

impl LiveWorkers {
    fn add(&mut self, state: &str, count: u64) {
        self.total += count;
        match state {
            "retained" => self.retained += count,
            "reclaimable" => self.reclaimable += count,
            _ => self.active += count,
        }
    }
}

fn live_by_run(tx: &Tx<'_>) -> Result<BTreeMap<String, LiveWorkers>> {
    let mut statement = tx.0.prepare(&format!(
        "SELECT d.run_id, w.terminal_state, COUNT(*) FROM workers w
         JOIN dispatches d ON d.id = w.dispatch_id
         WHERE {LIVE} GROUP BY d.run_id, w.terminal_state"
    ))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut runs: BTreeMap<String, LiveWorkers> = BTreeMap::new();
    for (run, state, count) in rows {
        runs.entry(run)
            .or_default()
            .add(&state, count.unsigned_abs());
    }
    Ok(runs)
}

pub fn live_workers(tx: &Tx<'_>) -> Result<LiveWorkers> {
    let mut total = LiveWorkers::default();
    for run in live_by_run(tx)?.values() {
        total.total += run.total;
        total.active += run.active;
        total.retained += run.retained;
        total.reclaimable += run.reclaimable;
    }
    Ok(total)
}

/// The Run whose coordinator the tab bar's warning goes to: the one that
/// started the newest worker still holding a pane.
pub fn latest_live_run(engine: &Engine) -> Result<Option<RunId>> {
    let run: Option<String> = engine.store.read(|tx| {
        let mut statement = tx.0.prepare(&format!(
            "SELECT d.run_id FROM workers w JOIN dispatches d ON d.id = w.dispatch_id
             WHERE {LIVE} ORDER BY d.created_at DESC, d.rowid DESC LIMIT 1"
        ))?;
        let mut rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.next().transpose()?)
    })?;
    run.map(|run| run.parse()).transpose()
}

/// Stores one `escalation` in `run`'s mailbox each time the number of live
/// workers passes `live_workers_warn`; falling back to it ends the crossing.
pub fn warn_live_workers(engine: &Engine, run: &RunId) -> Result<Option<MessageId>> {
    let limit = engine.config.defaults.live_workers_warn;
    if limit == 0 {
        return Ok(None);
    }
    let (counts, runs) = engine
        .store
        .read(|tx| Ok((live_workers(tx)?, live_by_run(tx)?)))?;
    let marker = engine.paths.state_dir.join(WARNED);
    if counts.total <= limit {
        let _ = std::fs::remove_file(marker);
        return Ok(None);
    }
    // Creating the file claims the crossing: a bar tick and a waiting
    // coordinator may both be here.
    // A marker that cannot be written costs the warning, never the tick.
    if std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&marker)
        .is_err()
    {
        return Ok(None);
    }
    let LiveWorkers {
        total,
        active,
        retained,
        reclaimable,
    } = counts;
    let mut body = vec![format!(
        "{total} pod workers hold a pane ({active} active, {retained} retained, {reclaimable} reclaimable); the threshold is live_workers_warn = {limit}."
    )];
    body.extend(runs.iter().map(|(run, counts)| {
        format!(
            "{run}: {} active, {} retained, {} reclaimable",
            counts.active, counts.retained, counts.reclaimable
        )
    }));
    let mut message = observe::pod_escalation(
        engine.clock.now(),
        run,
        format!("Many live workers: {total} ({retained} retained, {reclaimable} reclaimable)"),
        body.join("\n"),
    );
    message.priority = "normal".into();
    message.payload = Some(json!({
        "source": "pod",
        "reason": "many_live_workers",
        "total": total,
        "retained": retained,
        "reclaimable": reclaimable,
    }));
    message.evidence = Some("pod status --json".into());
    message.recommendation = Some(
        "Run pod worker-gc to release finished workers, or pod worker-gc --include-retained to release retained ones too; add --run <id> for another Run."
            .into(),
    );
    if let Err(error) = engine.store.tx(|tx| messages::insert(tx, &message)) {
        let _ = std::fs::remove_file(marker);
        return Err(error);
    }
    engine.after_commit(run, &[format!("run:{run}")])?;
    Ok(Some(message.id))
}

/// An agent running a session of an ended worker outside that worker's pane.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredOrphan {
    pub pane_id: String,
    pub session_id: String,
    pub handle: String,
    pub dispatch_id: DispatchId,
    pub run_id: RunId,
}

/// One worker row that recorded a session.
struct Holder {
    dispatch: String,
    run: String,
    handle: String,
    /// Whether this row alone says the agent is where it belongs.
    claimed: bool,
    /// The pane the worker still holds, unless released.
    pane: Option<String>,
}

fn holders(tx: &Tx<'_>, session: &str) -> Result<Vec<Holder>> {
    let mut statement = tx.0.prepare(
        "SELECT w.dispatch_id, d.run_id, COALESCE(d.assignee_handle, w.dispatch_id),
                d.status IN ('pending','dispatched')
                  OR w.owns_pane = 0
                  OR (w.user_owned = 1
                      AND w.user_owned_reason IS NOT 'pane_closed_outside_pod'
                      AND (w.retained_reason IS NULL
                           OR w.user_owned_reason IS NOT w.retained_reason)),
                CASE WHEN w.terminal_state != 'released' THEN w.pane_id END
         FROM workers w JOIN dispatches d ON d.id = w.dispatch_id
         WHERE w.session_id = ?1 ORDER BY d.created_at DESC, d.rowid DESC",
    )?;
    Ok(statement
        .query_map([session], |row| {
            Ok(Holder {
                dispatch: row.get(0)?,
                run: row.get(1)?,
                handle: row.get(2)?,
                claimed: row.get(3)?,
                pane: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Agents herdr runs with the session of a pod worker whose Dispatch ended,
/// outside the pane that worker still holds. A session pod has an active
/// Dispatch for, a pane pod did not create, and a pane a person took over
/// are never orphans.
pub fn restored_orphans(store: &Store, agents: &[AgentInfo]) -> Result<Vec<RestoredOrphan>> {
    store.read(|tx| {
        let mut orphans = Vec::new();
        for agent in agents {
            let Some(session) = &agent.session_id else {
                continue;
            };
            let holders = holders(tx, session)?;
            let belongs = holders.iter().any(|holder| {
                holder.claimed || holder.pane.as_deref() == Some(agent.pane_id.as_str())
            });
            let Some(latest) = holders.first().filter(|_| !belongs) else {
                continue;
            };
            orphans.push(RestoredOrphan {
                pane_id: agent.pane_id.clone(),
                session_id: session.clone(),
                handle: latest.handle.clone(),
                dispatch_id: latest.dispatch.parse()?,
                run_id: latest.run.parse()?,
            });
        }
        Ok(orphans)
    })
}

/// `worker-gc --include-restored`: closes the panes of the Run's restored
/// orphans, never the caller's own.
pub fn close_restored(engine: &Engine, run: &RunId) -> Result<Vec<RestoredOrphan>> {
    let agents = engine.herdr.agent_list()?;
    let own = engine
        .caller
        .as_ref()
        .and_then(|caller| caller.pane_id.as_deref());
    let mut closed = Vec::new();
    for orphan in restored_orphans(&engine.store, &agents)? {
        if orphan.run_id != *run || Some(orphan.pane_id.as_str()) == own {
            continue;
        }
        engine.herdr.pane_close(&orphan.pane_id)?;
        engine.store.tx(|tx| {
            events::append(
                tx,
                &events::EventRow {
                    sequence: None,
                    run_id: orphan.run_id.clone(),
                    at: engine.clock.now(),
                    r#type: "worker.restored_closed".into(),
                    task_id: None,
                    dispatch_id: Some(orphan.dispatch_id.clone()),
                    actor: "pod".into(),
                    detail: Some(json!({"pane_id": orphan.pane_id})),
                },
            )
        })?;
        closed.push(orphan);
    }
    Ok(closed)
}
