//! What kind of silence a dispatched worker is in. One rule used to call
//! four situations "stalled"; each now gets its own `escalation` from pod:
//!
//! - **not started**: `start_grace_minutes` after dispatch there is no
//!   transcript and no message, or the brief was never confirmed submitted;
//! - **idle**: at its prompt with an open Dispatch for `stall_minutes`;
//! - **long command**: working, with one tool command running for
//!   `long_command_minutes` (a running command is progress until then);
//! - **hung**: working, no tool command, and no transcript write for
//!   `stall_minutes` (a model request that never returns);
//! - **stalled**: no progress, and herdr cannot say which of these it is.
//!
//! Progress is a transcript write or a message from the worker other than a
//! heartbeat. Silences are reported once per episode. A worker that is gone
//! or exited is [`liveness`](super::liveness)'s, never reported here, and
//! neither is one whose latest message pod refused (see
//! [`observe::last_message_refused`](super::observe) for what is passed over).

use std::cell::OnceCell;

use chrono::{DateTime, Duration, SecondsFormat, SubsecRound, Utc};

use crate::engine::observe::{self, screen_tail};
use crate::engine::processes::{self, ProcessEntry, ToolCommand};
use crate::engine::{Engine, lifecycle, liveness, transcripts};
use crate::error::Result;
use crate::herdr::{AgentInfo, AgentStatus};
use crate::ids::{DispatchId, MessageId, RunId};
use crate::store::Tx;
use crate::store::rows::{dispatches, events, messages, worker_archives, workers};
use crate::transcript::reader_for;

/// A `dispatched` worker, as the store knows it.
struct Candidate {
    row: dispatches::DispatchRow,
    worker: workers::WorkerRow,
    handle: String,
    activity: String,
    /// Dispatch time, or the newest message that counts as progress.
    message_at: DateTime<Utc>,
    working_at: Option<DateTime<Utc>>,
    /// Whether the worker said anything at all since it was dispatched.
    spoke: bool,
    report: Option<observe::Report>,
    released: bool,
}

/// What the sweep reads once for all candidates.
struct Sweep<'a> {
    engine: &'a Engine,
    run: &'a RunId,
    now: DateTime<Utc>,
    agents: Option<&'a [AgentInfo]>,
    /// The process table, read only when a working worker needs it.
    table: OnceCell<Option<Vec<ProcessEntry>>>,
}

/// One escalation about to be stored.
struct Finding {
    reason: &'static str,
    subject: String,
    priority: &'static str,
    body: Vec<String>,
    recommendation: String,
    /// What makes this episode this episode, beside the reason.
    key: Key,
    extra: serde_json::Value,
}

enum Key {
    /// Once per Dispatch.
    Dispatch,
    /// Once per stretch without progress since this moment.
    Since(String),
    /// Once per tool command.
    Command { pid: u32, command: String },
}

/// Stores the escalations that are due for `run` and returns their IDs.
pub fn sweep(engine: &Engine, run: &RunId) -> Result<Vec<MessageId>> {
    let agents = liveness::agents(engine);
    sweep_with(engine, run, agents.as_deref())
}

/// `sweep` with herdr's agents already read (`None`: herdr did not answer).
/// Cheap by construction (the tab bar runs it every 30 seconds under a
/// 5-second budget): one store read for the Run, a transcript `metadata()`
/// only for a worker already quiet, at most one process listing, and a pane
/// read only for an escalation about to be stored.
pub fn sweep_with(
    engine: &Engine,
    run: &RunId,
    agents: Option<&[AgentInfo]>,
) -> Result<Vec<MessageId>> {
    let defaults = &engine.config.defaults;
    if defaults.stall_minutes == 0 && defaults.start_grace_minutes == 0 {
        return Ok(Vec::new());
    }
    let sweep = Sweep {
        engine,
        run,
        now: engine.clock.now(),
        agents,
        table: OnceCell::new(),
    };
    let candidates = engine.store.read(|tx| candidates(tx, run, sweep.now))?;
    let mut stored = Vec::new();
    for candidate in candidates {
        let finding = match sweep.not_started(&candidate)? {
            Some(finding) => Some(finding),
            None => sweep.silence(&candidate)?,
        };
        if let Some(finding) = finding
            && let Some(id) = sweep.store(&candidate, finding)?
        {
            stored.push(id);
        }
    }
    if !stored.is_empty() {
        // The sweep runs at the start of a tick, before its own wake pass,
        // so the commit hook cannot re-enter it (`after_commit` makes
        // ladder attempts and never ticks).
        engine.after_commit(run, &[format!("run:{run}")])?;
    }
    Ok(stored)
}

fn candidates(tx: &Tx<'_>, run: &RunId, now: DateTime<Utc>) -> Result<Vec<Candidate>> {
    let mut found = Vec::new();
    for row in dispatches::list_by_run(tx, run)? {
        if row.status != "dispatched" {
            continue;
        }
        let Some(worker) = workers::get(tx, &row.id)? else {
            continue;
        };
        let projection = observe::project(tx, now, &row.id)?;
        if projection.outcome != "active"
            || projection.liveness == "exited"
            || projection.needs_input.count > 0
            || observe::last_message_refused(tx, &row)?
        {
            continue;
        }
        found.push(Candidate {
            handle: row
                .assignee_handle
                .clone()
                .unwrap_or_else(|| row.id.to_string()),
            activity: projection.activity,
            message_at: observe::message_progress_at(tx, &row)?,
            working_at: observe::working_seen_at(tx, &row.id)?,
            spoke: observe::spoke_since_dispatch(tx, &row)?,
            report: observe::open_report(tx, &row)?,
            released: worker_archives::get(tx, &row.id, "final_screen")?.is_some(),
            row,
            worker,
        });
    }
    Ok(found)
}

impl Sweep<'_> {
    fn agent(&self, candidate: &Candidate) -> Option<&AgentInfo> {
        let pane = candidate.worker.pane_id.as_deref()?;
        self.agents?.iter().find(|agent| agent.pane_id == pane)
    }

    /// herdr lists no agent for the worker and either the pane is gone or
    /// its shell is back in front.
    fn dead(&self, candidate: &Candidate) -> bool {
        let (Some(_), Some(pane)) = (self.agents, candidate.worker.pane_id.as_deref()) else {
            return false;
        };
        if self.agent(candidate).is_some() {
            return false;
        }
        match self.engine.herdr.pane_get(pane) {
            Ok(None) => true,
            Ok(Some(_)) => self
                .engine
                .herdr
                .pane_process_info(pane)
                .is_ok_and(|info| info.shell_pid != 0 && info.foreground_pid == info.shell_pid),
            Err(_) => false,
        }
    }

    fn transcript_at(&self, candidate: &Candidate) -> Option<DateTime<Utc>> {
        transcripts::modified_at(
            self.engine,
            &candidate.row.id,
            candidate.row.agent_kind.as_deref(),
            candidate.released,
            self.agents.unwrap_or_default(),
        )
    }

    fn not_started(&self, candidate: &Candidate) -> Result<Option<Finding>> {
        let grace = self.engine.config.defaults.start_grace_minutes;
        if grace == 0 || candidate.spoke || candidate.working_at.is_some() {
            return Ok(None);
        }
        let row = &candidate.row;
        let elapsed = self
            .now
            .signed_duration_since(row.dispatched_at.unwrap_or(row.created_at));
        let input = candidate.worker.preamble_input.as_deref();
        let bad_brief = matches!(input, Some("rendered_unconfirmed" | "failed"));
        let overdue = elapsed >= minutes(grace);
        if !(bad_brief || overdue) || self.reported(&row.id, "not_started", &Key::Dispatch)? {
            return Ok(None);
        }
        let kind = row.agent_kind.as_deref();
        let reason = if bad_brief {
            let brief = lifecycle::brief_path(&self.engine.paths, self.run, &row.id);
            let read = transcripts::shows_user_text(
                self.engine,
                &row.id,
                kind,
                &brief.display().to_string(),
                self.agents.unwrap_or_default(),
            );
            if read {
                return Ok(None);
            }
            if input == Some("failed") {
                "brief input failed".to_owned()
            } else {
                "brief pasted, never confirmed as submitted".to_owned()
            }
        } else {
            // Without a reader there is no transcript to miss, and a turn
            // in progress is a start herdr can see.
            let working = self
                .agent(candidate)
                .is_some_and(|agent| agent.status == AgentStatus::Working);
            if kind.and_then(reader_for).is_none()
                || working
                || self.transcript_at(candidate).is_some()
            {
                return Ok(None);
            }
            format!("no transcript after {} min", elapsed.num_minutes())
        };
        if self.dead(candidate) {
            return Ok(None);
        }
        let id = &row.id;
        Ok(Some(Finding {
            reason: "not_started",
            subject: format!("Not started: {} ({reason})", candidate.handle),
            priority: "high",
            body: vec![format!(
                "Dispatched {} min ago and the worker has sent nothing.",
                elapsed.num_minutes()
            )],
            recommendation: format!(
                "Run pod worker-restart --dispatch {id} to start the task again; pod worker-read --dispatch {id} --source screen shows the pane first."
            ),
            key: Key::Dispatch,
            extra: serde_json::json!({"minutes": elapsed.num_minutes()}),
        }))
    }

    /// The stall classification of a worker that did start.
    fn silence(&self, candidate: &Candidate) -> Result<Option<Finding>> {
        let stall = self.engine.config.defaults.stall_minutes;
        if stall == 0 {
            return Ok(None);
        }
        let threshold = minutes(stall);
        let report = candidate.report.as_ref();
        if report.is_none() && self.now.signed_duration_since(candidate.message_at) < threshold {
            return Ok(None);
        }
        let transcript_at = self.transcript_at(candidate);
        if let Some(report) = report {
            if transcript_at.is_some_and(|at| at > report.at) {
                self.resumed(candidate)?;
            } else if report.reason == "not_started" {
                return Ok(None);
            }
        }
        if self.now.signed_duration_since(candidate.message_at) < threshold || self.dead(candidate)
        {
            return Ok(None);
        }
        let written = transcript_at.map_or(candidate.message_at, |at| at.max(candidate.message_at));
        let seen_working = candidate.working_at.map_or(written, |at| at.max(written));
        let status = self.agent(candidate).map(|agent| agent.status.clone());
        let evidence = Evidence {
            transcript_at,
            threshold,
        };
        Ok(match status {
            Some(AgentStatus::Idle | AgentStatus::Done) => {
                self.quiet(candidate, &evidence, Silence::Idle, seen_working)
            }
            Some(AgentStatus::Working) => match self.tool_command(candidate) {
                Some(Some(command)) => self.long_command(candidate, command),
                // A working agent with no transcript evidence is left alone:
                // a long turn looks exactly like a hang from the store.
                Some(None) if transcript_at.is_some() => {
                    self.quiet(candidate, &evidence, Silence::Hung, written)
                }
                None if transcript_at.is_some() => {
                    self.quiet(candidate, &evidence, Silence::Stalled, written)
                }
                _ => None,
            },
            _ if candidate.activity == "working" && transcript_at.is_none() => None,
            _ => self.quiet(candidate, &evidence, Silence::Stalled, seen_working),
        })
    }

    /// The tool command a working agent runs: `None` when the pane's
    /// processes cannot be read, `Some(None)` when it runs none.
    fn tool_command(&self, candidate: &Candidate) -> Option<Option<ToolCommand>> {
        let agent = self.agent(candidate)?;
        let pane = self.engine.herdr.pane_process_info(&agent.pane_id).ok()?;
        let table = self
            .table
            .get_or_init(|| self.engine.processes.list().ok())
            .as_ref()?;
        Some(processes::tool_command(table, &pane, agent.pid))
    }

    fn long_command(&self, candidate: &Candidate, tool: ToolCommand) -> Option<Finding> {
        let limit = self.engine.config.defaults.long_command_minutes;
        if limit == 0 || tool.age_seconds < limit.saturating_mul(60) {
            return None;
        }
        let running = tool.age_seconds / 60;
        let id = &candidate.row.id;
        Some(Finding {
            reason: "long_command",
            subject: format!(
                "Long command: {} ({}, running {running} min)",
                candidate.handle, tool.command
            ),
            priority: "normal",
            body: vec![format!("Process {}: {}", tool.pid, tool.command)],
            recommendation: format!(
                "No action is needed while the command is expected to take this long. Run pod worker-read --dispatch {id} to look; if it is stuck, pod worker-restart --dispatch {id}."
            ),
            key: Key::Command {
                pid: tool.pid,
                command: tool.command.clone(),
            },
            extra: serde_json::json!({
                "pid": tool.pid,
                "command": tool.command,
                "minutes": running,
            }),
        })
    }

    /// An idle, hung, or stalled finding once the silence since `since`
    /// passes the threshold.
    fn quiet(
        &self,
        candidate: &Candidate,
        evidence: &Evidence,
        silence: Silence,
        since: DateTime<Utc>,
    ) -> Option<Finding> {
        let since = since.trunc_subsecs(0);
        let silent = self.now.signed_duration_since(since);
        if silent < evidence.threshold {
            return None;
        }
        let minutes = silent.num_minutes();
        let (id, handle) = (&candidate.row.id, &candidate.handle);
        let heartbeat_at = candidate.row.last_heartbeat_at;
        let ago = |at: DateTime<Utc>| self.now.signed_duration_since(at).num_minutes();
        let (reason, subject, recommendation) = match silence {
            Silence::Idle => (
                "idle",
                format!("Idle: {handle} ({minutes} min at its prompt, dispatch open)"),
                format!(
                    "Run pod worker-read --dispatch {id}. If it waits for something that will not wake it, nudge it with pod send --to {handle} ...; to start over, pod worker-restart --dispatch {id}."
                ),
            ),
            Silence::Hung => (
                "hung",
                format!("Hung: {handle} ({minutes} min in one model request, no output)"),
                format!(
                    "Run pod worker-restart --dispatch {id}; pod worker-read --dispatch {id} shows what it last wrote."
                ),
            ),
            Silence::Stalled => (
                "stalled",
                format!("Stalled: {handle} ({minutes} min without progress)"),
                format!(
                    "Run pod worker-read --dispatch {id}. If it is waiting on a hung command, pod worker-restart --dispatch {id}; if it just stopped reporting, nudge it with pod send --to {handle} ..."
                ),
            ),
        };
        let body = vec![
            match evidence.transcript_at {
                Some(at) => format!("Last transcript write: {} min ago", ago(at)),
                None => "Last transcript write: no transcript located".to_owned(),
            },
            format!("Activity: {}", candidate.activity),
            match heartbeat_at {
                Some(at) => format!("Last heartbeat: {} min ago", ago(at)),
                None => "Last heartbeat: none".to_owned(),
            },
        ];
        let since = since.to_rfc3339_opts(SecondsFormat::Secs, true);
        Some(Finding {
            reason,
            subject,
            priority: "high",
            body,
            recommendation,
            extra: serde_json::json!({
                "since": since,
                "minutes": minutes,
                "transcript_at": evidence.transcript_at.map(|at| at.to_rfc3339()),
                "heartbeat_at": heartbeat_at.map(|at| at.to_rfc3339()),
            }),
            key: Key::Since(since),
        })
    }

    fn reported(&self, dispatch: &DispatchId, reason: &str, key: &Key) -> Result<bool> {
        self.engine
            .store
            .read(|tx| reported_in(tx, self.run, dispatch, reason, key))
    }

    /// Records that a reported worker wrote again, so the report no longer
    /// asks for anything.
    fn resumed(&self, candidate: &Candidate) -> Result<()> {
        self.engine.store.tx(|tx| {
            events::append(
                tx,
                &events::EventRow {
                    sequence: None,
                    run_id: self.run.clone(),
                    at: self.now,
                    r#type: observe::PROGRESS_RESUMED.into(),
                    task_id: Some(candidate.row.task_id.clone()),
                    dispatch_id: Some(candidate.row.id.clone()),
                    actor: "pod".into(),
                    detail: Some(serde_json::json!({})),
                },
            )
        })
    }

    fn store(&self, candidate: &Candidate, finding: Finding) -> Result<Option<MessageId>> {
        let dispatch = &candidate.row.id;
        if self.reported(dispatch, finding.reason, &finding.key)? {
            return Ok(None);
        }
        let pane = candidate.worker.pane_id.as_deref();
        let screen = pane
            .and_then(|pane| self.engine.herdr.pane_read(pane, 2000).ok())
            .map(|screen| screen_tail(&screen))
            .unwrap_or_default();
        let mut body = finding.body;
        if let Some(line) = screen.lines().rev().find(|line| is_shell_footer(line)) {
            body.push(format!("Footer: {}", line.trim()));
        }
        body.push("Last screen lines:".to_owned());
        if !screen.is_empty() {
            body.push(screen);
        }
        let mut payload = finding.extra;
        payload["dispatch_id"] = serde_json::json!(dispatch);
        payload["task_id"] = serde_json::json!(candidate.row.task_id);
        payload["source"] = "pod".into();
        payload["reason"] = finding.reason.into();
        payload["activity"] = candidate.activity.clone().into();
        let mut message =
            observe::pod_escalation(self.now, self.run, finding.subject, body.join("\n"));
        message.priority = finding.priority.into();
        message.payload = Some(payload);
        message.evidence = Some(format!("pane:{}", pane.unwrap_or("unknown")));
        message.recommendation = Some(finding.recommendation);
        // Checked again inside the write transaction: a tab bar tick and a
        // waiting coordinator can sweep at the same moment.
        let stored = self.engine.store.tx(|tx| {
            if reported_in(tx, self.run, dispatch, finding.reason, &finding.key)? {
                return Ok(false);
            }
            messages::insert(tx, &message)?;
            Ok(true)
        })?;
        Ok(stored.then_some(message.id))
    }
}

#[derive(Clone, Copy)]
enum Silence {
    Idle,
    Hung,
    Stalled,
}

struct Evidence {
    transcript_at: Option<DateTime<Utc>>,
    threshold: Duration,
}

fn minutes(count: u64) -> Duration {
    Duration::try_minutes(i64::try_from(count).unwrap_or(i64::MAX)).unwrap_or(Duration::MAX)
}

/// Whether pod already stored this episode. `idle`, `hung`, and `stalled`
/// share one: they name the same stretch without progress.
fn reported_in(
    tx: &Tx<'_>,
    run: &RunId,
    dispatch: &DispatchId,
    reason: &str,
    key: &Key,
) -> Result<bool> {
    let mailbox = format!("run:{run}");
    let base = "SELECT EXISTS(SELECT 1 FROM messages
         WHERE mailbox = ?1 AND type = 'escalation' AND from_handle = 'pod'
           AND json_extract(payload, '$.dispatch_id') = ?2";
    let found = match key {
        Key::Dispatch => tx.0.query_row(
            &format!("{base} AND json_extract(payload, '$.reason') = ?3)"),
            (&mailbox, dispatch.as_str(), reason),
            |row| row.get::<_, bool>(0),
        )?,
        Key::Since(since) => tx.0.query_row(
            &format!(
                "{base} AND json_extract(payload, '$.reason') IN ('idle','hung','stalled')
                   AND json_extract(payload, '$.since') = ?3)"
            ),
            (&mailbox, dispatch.as_str(), since),
            |row| row.get::<_, bool>(0),
        )?,
        Key::Command { pid, command } => tx.0.query_row(
            &format!(
                "{base} AND json_extract(payload, '$.reason') = ?3
                   AND json_extract(payload, '$.pid') = ?4
                   AND json_extract(payload, '$.command') = ?5)"
            ),
            (&mailbox, dispatch.as_str(), reason, pid, command),
            |row| row.get::<_, bool>(0),
        )?,
    };
    Ok(found)
}

/// The agent footer about background shells, such as `2 shells still
/// running`.
fn is_shell_footer(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    line.contains("shell") && line.contains("running")
}
