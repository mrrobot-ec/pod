use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::engine::{Engine, groups, notices, questions, receipts, runs as engine_runs, tasks};
use crate::error::{ErrorCode, PodError, Result};
use crate::identity::Caller;
use crate::ids::{DispatchId, MessageId, RequestId, RunId, TaskId, new_id};
use crate::store::Tx;
use crate::store::rows::{dispatches, messages, runs, tasks as task_rows, workers};

pub use crate::engine::tasks::Settlement;
pub use crate::store::rows::dispatches::DispatchRow;
pub use crate::store::rows::messages::MessageRow;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SendInput {
    pub to: Option<String>,
    pub subject: String,
    pub body: Option<String>,
    pub r#type: String,
    pub priority: String,
    pub thread_id: Option<String>,
    pub payload: Option<Value>,
    pub task_id: Option<TaskId>,
    pub dispatch_id: Option<DispatchId>,
    pub outcome: Option<String>,
    pub reason: Option<String>,
    pub reason_target: Option<String>,
    pub files_modified: Vec<String>,
    pub report_path: Option<String>,
    pub phase: Option<String>,
    pub evidence: Option<String>,
    pub recommendation: Option<String>,
    pub from: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SendReceipt {
    pub message_ids: Vec<MessageId>,
    pub mailbox: String,
    pub settled: Option<Settlement>,
    pub duplicate: bool,
    pub warnings: Vec<String>,
    pub rejected_reason: Option<String>,
}

/// What one `send` transaction committed: a receipt, or a refusal whose
/// rewritten status message (for lifecycle types) was stored anyway. A replay
/// of the request returns the same refusal without storing a second message.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SendOutcome {
    Stored(SendReceipt),
    Rejected(Rejection),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Rejection {
    pub code: ErrorCode,
    pub message: String,
    pub next_steps: Vec<String>,
    pub data: Map<String, Value>,
    /// The high-priority `status` a refused lifecycle message was stored as
    /// for the coordinator (8.1): mail like any other, so the commit hook
    /// runs for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<StoredRefusal>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StoredRefusal {
    pub run_id: RunId,
    pub mailbox: String,
    pub message_id: MessageId,
}

impl From<PodError> for Rejection {
    fn from(error: PodError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            next_steps: error.next_steps,
            data: error.data,
            stored: None,
        }
    }
}

impl From<Rejection> for PodError {
    fn from(rejection: Rejection) -> Self {
        let mut data = rejection.data;
        if let Some(stored) = rejection.stored {
            data.insert(
                "stored".into(),
                serde_json::json!({"messageId": stored.message_id, "mailbox": stored.mailbox}),
            );
        }
        PodError {
            code: rejection.code,
            message: rejection.message,
            next_steps: rejection.next_steps,
            data,
        }
    }
}

impl SendOutcome {
    pub fn into_result(self) -> Result<SendReceipt> {
        match self {
            Self::Stored(receipt) => Ok(receipt),
            Self::Rejected(rejection) => Err(rejection.into()),
        }
    }
}

pub fn send(engine: &Engine, input: SendInput) -> Result<SendReceipt> {
    send_with_receipt(engine, input, None).map(|(receipt, _)| receipt)
}

/// `send` under an optional `--retry-request` receipt, and whether the
/// receipt was replayed; runs the commit hook for the Run the message reached.
pub fn send_with_receipt(
    engine: &Engine,
    input: SendInput,
    request: Option<&RequestId>,
) -> Result<(SendReceipt, bool)> {
    validate_input(&input)?;
    let caller = engine.caller.as_ref().ok_or_else(not_in_herdr)?;
    let hash = receipts::payload_hash(&serde_json::to_value(&input).unwrap_or_default());
    let now = engine.clock.now();
    let (outcome, replayed) =
        receipts::with_receipt_replay(engine, request, "send", &hash, |tx| {
            send_in(engine, tx, now, caller, &input)
        })?;
    match &outcome {
        SendOutcome::Stored(receipt) => {
            let rows = engine
                .store
                .read(|tx| messages::get_many(tx, &receipt.message_ids))?;
            if let Some(row) = rows.first() {
                let mut mailboxes = rows
                    .iter()
                    .map(|row| row.mailbox.clone())
                    .collect::<Vec<_>>();
                mailboxes.sort();
                mailboxes.dedup();
                engine.after_commit(&row.run_id, &mailboxes)?;
            }
        }
        // A refused lifecycle message was stored for the coordinator as a
        // high-priority status: mail like any other, so the board, the
        // sidebar, and the nudge follow it too (seen live 2026-10-15, when
        // refused heartbeats sat unannounced).
        SendOutcome::Rejected(rejection) => {
            if let Some(stored) = &rejection.stored {
                engine.after_commit(&stored.run_id, std::slice::from_ref(&stored.mailbox))?;
            }
        }
    }
    outcome.into_result().map(|receipt| (receipt, replayed))
}

pub fn mailbox_for(engine: &Engine, to: Option<&str>) -> Result<String> {
    let caller = engine.caller.as_ref();
    engine.store.read(|tx| {
        let context = sender_context(tx, caller.map(|caller| caller.terminal_id.as_str()))?;
        if to.is_none() && context.is_none() {
            let Some(caller) = caller else {
                return Err(PodError::usage(
                    "outside herdr there is no caller Run; pass --run <id>",
                ));
            };
            if let Some(ended) = ended_dispatch(tx, &caller.terminal_id)? {
                return Err(settled_sender(ErrorCode::InvalidRecipient, &ended));
            }
            return Err(engine_runs::with_rebind_steps(
                tx,
                &caller.terminal_id,
                PodError::usage("this terminal is bound to no Run; pass --run <id>"),
            )?);
        }
        resolve_mailbox(tx, context.as_ref(), to).map(|(mailbox, _)| mailbox)
    })
}

/// The handle of the worker whose active Dispatch belongs to the caller's
/// terminal, if any.
pub fn caller_worker_handle(engine: &Engine) -> Result<Option<String>> {
    let Some(caller) = engine.caller.as_ref() else {
        return Ok(None);
    };
    engine.store.read(|tx| {
        Ok(dispatches::active_for_terminal(tx, &caller.terminal_id)?
            .filter(|dispatch| dispatch.status == "dispatched")
            .and_then(|dispatch| dispatch.assignee_handle))
    })
}

/// The sender's Run and handle: an active worker's, else the Run its
/// terminal coordinates.
#[derive(Clone)]
struct SenderContext {
    run_id: RunId,
    handle: String,
}

fn sender_context(tx: &Tx<'_>, terminal: Option<&str>) -> Result<Option<SenderContext>> {
    let Some(terminal) = terminal else {
        return Ok(None);
    };
    if let Some(dispatch) = dispatches::active_for_terminal(tx, terminal)?
        .filter(|dispatch| dispatch.status == "dispatched")
    {
        return Ok(Some(SenderContext {
            run_id: dispatch.run_id,
            handle: dispatch
                .assignee_handle
                .unwrap_or_else(|| terminal.to_owned()),
        }));
    }
    Ok(
        runs::bound_to_terminal(tx, terminal)?.map(|run| SenderContext {
            run_id: run.id,
            handle: run.coordinator_handle,
        }),
    )
}

/// A sender bound to no Run may still address `run:<id>` or `dispatch:<id>`.
fn explicit_sender_context(
    tx: &Tx<'_>,
    recipient: Option<&str>,
    handle: &str,
) -> Result<Option<SenderContext>> {
    let Some(recipient) = recipient else {
        return Ok(None);
    };
    let run = if let Some(run) = recipient.strip_prefix("run:") {
        match run.parse::<RunId>() {
            Ok(run) => runs::get(tx, &run)?.map(|row| row.id),
            Err(_) => None,
        }
    } else if let Some(dispatch) = recipient.strip_prefix("dispatch:") {
        match dispatch.parse::<DispatchId>() {
            Ok(dispatch) => dispatches::get(tx, &dispatch)?.map(|row| row.run_id),
            Err(_) => None,
        }
    } else {
        None
    };
    Ok(run.map(|run_id| SenderContext {
        run_id,
        handle: handle.to_owned(),
    }))
}

/// The whole `send` inside one transaction.
pub fn send_in(
    engine: &Engine,
    tx: &Tx<'_>,
    now: DateTime<Utc>,
    caller: &Caller,
    input: &SendInput,
) -> Result<SendOutcome> {
    let lifecycle = is_lifecycle(&input.r#type);
    let worker_done = input.r#type == "worker_done";
    let context = match sender_context(tx, Some(&caller.terminal_id))? {
        Some(context) => Some(context),
        None => explicit_sender_context(
            tx,
            input.to.as_deref(),
            input.from.as_deref().unwrap_or(&caller.terminal_id),
        )?,
    };
    let sender = context.as_ref().map_or_else(
        || caller.terminal_id.clone(),
        |context| context.handle.clone(),
    );
    // A refused lifecycle message is still stored for the coordinator,
    // rewritten as a high-priority status (8.1). Other refusals store nothing.
    let refuse = |run: Option<&RunId>,
                  from: &str,
                  dispatch: Option<&DispatchRow>,
                  error: PodError|
     -> Result<SendOutcome> {
        let stored = match (lifecycle, run) {
            (true, Some(run)) => {
                let reason = error_code(&error.code);
                let mut row = message_row(
                    run,
                    format!("run:{run}"),
                    from,
                    Some(&caller.terminal_id),
                    input,
                    input.thread_id.as_deref(),
                    input.dispatch_id.as_ref(),
                    now,
                );
                row.r#type = "status".to_owned();
                row.priority = "high".to_owned();
                row.rejected_reason = Some(reason);
                messages::insert(tx, &row)?;
                report_refusal(tx, now, run, from, dispatch, &error, &row, worker_done)?;
                Some(StoredRefusal {
                    run_id: run.clone(),
                    mailbox: row.mailbox.clone(),
                    message_id: row.id.clone(),
                })
            }
            _ => None,
        };
        let mut rejection: Rejection = error.into();
        rejection.stored = stored;
        Ok(SendOutcome::Rejected(rejection))
    };
    let context_run = context.as_ref().map(|context| context.run_id.clone());

    if let (Some(requested), Some(context)) = (&input.from, &context)
        && requested != &context.handle
    {
        return refuse(
            Some(&context.run_id),
            &sender,
            None,
            PodError::new(
                ErrorCode::CallerMismatch,
                "--from does not match the resolved caller",
                &["Leave out --from, or pass your own handle."],
            ),
        );
    }

    if let Some(group) = input.to.as_deref().filter(|to| to.starts_with('@')) {
        if lifecycle {
            return refuse(
                context_run.as_ref(),
                &sender,
                None,
                invalid_recipient("lifecycle messages cannot target groups"),
            );
        }
        let Some(context) = context else {
            return Err(unbound_caller(tx, &caller.terminal_id)?);
        };
        let targets = groups::resolve_group(tx, &context.run_id, group, &caller.terminal_id)?;
        let thread = input.thread_id.clone().unwrap_or_else(|| new_id("thread_"));
        let mut ids = Vec::with_capacity(targets.len());
        for target in targets {
            let row = message_row(
                &context.run_id,
                format!("dispatch:{target}"),
                &context.handle,
                Some(&caller.terminal_id),
                input,
                Some(&thread),
                None,
                now,
            );
            messages::insert(tx, &row)?;
            ids.push(row.id);
        }
        return Ok(SendOutcome::Stored(SendReceipt {
            message_ids: ids,
            mailbox: format!("group:{group}"),
            settled: None,
            duplicate: false,
            warnings: Vec::new(),
            rejected_reason: None,
        }));
    }

    if !lifecycle {
        let Some(context) = context else {
            return Err(unbound_caller(tx, &caller.terminal_id)?);
        };
        refuse_settled(tx, &context.run_id, input.to.as_deref())?;
        let (mailbox, run) = resolve_mailbox(tx, Some(&context), input.to.as_deref())?;
        let row = message_row(
            &run,
            mailbox.clone(),
            &context.handle,
            Some(&caller.terminal_id),
            input,
            input.thread_id.as_deref(),
            None,
            now,
        );
        messages::insert(tx, &row)?;
        return Ok(SendOutcome::Stored(SendReceipt {
            message_ids: vec![row.id],
            mailbox,
            settled: None,
            duplicate: false,
            warnings: Vec::new(),
            rejected_reason: None,
        }));
    }

    let dispatch = match input.dispatch_id.as_ref() {
        Some(id) => dispatches::get(tx, id)?,
        None => dispatches::latest_for_terminal(tx, &caller.terminal_id)?,
    };
    let Some(dispatch) = dispatch else {
        let error = if worker_done {
            inactive_dispatch()
        } else {
            caller_fenced("the lifecycle message does not name an active Dispatch")
        };
        return refuse(context_run.as_ref(), &sender, None, error);
    };
    // Identity first (3.4): only the Dispatch's own terminal may report on it,
    // whether the Dispatch is active, settled, or fenced.
    let owner = dispatch.assignee_terminal_id.as_deref() == Some(caller.terminal_id.as_str());
    let handle = dispatch.assignee_handle.clone().unwrap_or_default();
    let from = if owner { handle.clone() } else { sender };
    let refuse_here =
        |error: PodError| refuse(Some(&dispatch.run_id), &from, Some(&dispatch), error);
    if !owner {
        return refuse_here(caller_fenced(
            "the caller terminal does not own this Dispatch",
        ));
    }
    if dispatch.status != "dispatched" {
        if worker_done {
            let first = messages::first_worker_done(tx, dispatch.id.as_str())?;
            let previous = first.as_ref().and_then(|row| {
                row.payload
                    .as_ref()
                    .and_then(|payload| payload.get("outcome"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            if let Some(first) = first.as_ref()
                && previous.as_deref() == input.outcome.as_deref()
            {
                // The same report again is a re-send by a worker that lost
                // its receipt. A different one is new work reported against
                // a Dispatch that already ended: the worker was briefed
                // outside pod (seen live 2026-10-15, a brief typed by hand
                // into a retained pane), and its verdict must not vanish as
                // `duplicate`. Refusing stores it for the coordinator, and
                // the error says why.
                if first.subject == input.subject && first.body == input.body {
                    return Ok(SendOutcome::Stored(SendReceipt {
                        message_ids: Vec::new(),
                        mailbox: format!("run:{}", dispatch.run_id),
                        settled: Some(tasks::settlement_of(tx, &dispatch.id)?),
                        duplicate: true,
                        warnings: vec![format!(
                            "a re-send of worker_done {} for Dispatch {}, which it settled at {}; nothing new was stored",
                            first.id,
                            dispatch.id,
                            first.created_at.to_rfc3339()
                        )],
                        rejected_reason: None,
                    }));
                }
                return refuse_here(settled_dispatch_report(&dispatch.id, first));
            }
            return refuse_here(inactive_dispatch());
        }
        return refuse_here(settled_sender(ErrorCode::CallerFenced, &dispatch));
    }
    let warning = match process_identity(engine, tx, &dispatch, caller.pid)? {
        Identity::Verified => None,
        Identity::Fallback(warning) => Some(warning),
        Identity::Mismatch => {
            // The refusal keeps a stranger from settling the Dispatch. It
            // does not idle the worker: a mistaken one cost 25 minutes of a
            // review (2026-12-08).
            return refuse_here(PodError::new(
                ErrorCode::WorkerIdentityChanged,
                "the recorded agent process is not an ancestor of this pod process",
                &[
                    "The message was stored and the coordinator was alerted. Do not send it again.",
                    &format!(
                        "Carry on with your task unless the coordinator says otherwise: pod check --terminal {handle} --json"
                    ),
                ],
            ));
        }
    };
    accept_lifecycle(tx, input, &dispatch, &handle, warning, now, &refuse_here)
}

/// Validates and applies an accepted lifecycle message from the Dispatch's
/// owner. `worker_done` settles through `tasks::settle_dispatch`, the only
/// place a worker report changes Task status.
fn accept_lifecycle(
    tx: &Tx<'_>,
    input: &SendInput,
    dispatch: &DispatchRow,
    handle: &str,
    warning: Option<String>,
    now: DateTime<Utc>,
    refuse: &dyn Fn(PodError) -> Result<SendOutcome>,
) -> Result<SendOutcome> {
    let rejection = |code: ErrorCode, message: &str| {
        refuse(PodError::new(
            code,
            message,
            &[
                "Correct the message and send it again; it was stored for the coordinator as a rejected status.",
            ],
        ))
    };
    if input.r#type == "escalation" && (input.evidence.is_none() || input.recommendation.is_none())
    {
        return rejection(
            ErrorCode::EscalationEvidenceRequired,
            "escalation requires evidence and a recommendation",
        );
    }
    let mut warnings = warning.into_iter().collect::<Vec<_>>();
    let mut settled = None;
    if input.r#type == "worker_done" {
        let outcome = tasks::Outcome::parse(
            input
                .outcome
                .as_deref()
                .ok_or_else(|| PodError::usage("worker_done requires --outcome"))?,
        )?;
        let reason = match (&input.reason, outcome) {
            (Some(reason), _) => reason.as_str(),
            (None, tasks::Outcome::Succeeded) => "no_follow_on",
            (None, tasks::Outcome::Failed) => {
                return rejection(
                    ErrorCode::ClosureReasonRequired,
                    "--outcome failed needs --reason",
                );
            }
        };
        if !matches!(
            reason,
            "no_follow_on"
                | "handed_off"
                | "blocked_on"
                | "denied"
                | "canceled"
                | "escalated"
                | "superseded"
        ) {
            return Err(PodError::usage("invalid closure reason"));
        }
        if matches!(reason, "handed_off" | "blocked_on" | "superseded")
            && input.reason_target.is_none()
        {
            return rejection(
                ErrorCode::ClosureTargetRequired,
                "this closure reason needs --reason-target",
            );
        }
        if let Some(target) = input.reason_target.as_deref()
            && !target_exists(tx, &dispatch.run_id, target)?
        {
            warnings.push(format!("reason target {target} was not found in this Run"));
        }
        let settlement = tasks::settle_dispatch(
            tx,
            now,
            &dispatch.id,
            outcome,
            reason,
            input.reason_target.as_deref(),
        )?;
        // Pending questions close when their Dispatch fails (8.4).
        if outcome == tasks::Outcome::Failed {
            questions::close_questions_for_dispatch(tx, now, &dispatch.id)?;
        }
        settled = Some(settlement);
    } else if input.r#type == "heartbeat" {
        dispatches::update_last_heartbeat_at(tx, &dispatch.id, Some(now))?;
        dispatches::update_last_phase(tx, &dispatch.id, input.phase.as_deref())?;
    }

    let mailbox = format!("run:{}", dispatch.run_id);
    let mut row = message_row(
        &dispatch.run_id,
        mailbox.clone(),
        handle,
        dispatch.assignee_terminal_id.as_deref(),
        input,
        input.thread_id.as_deref(),
        Some(&dispatch.id),
        now,
    );
    // A heartbeat is evidence, not mail (spec 8.1): its work is the Dispatch
    // update above. It is stored read, for `inbox --full` and the board, so
    // it never lands in a Delivery, ends a wait, or nudges anyone (every
    // batch carried heartbeats the coordinator had to acknowledge by hand).
    if input.r#type == "heartbeat" {
        row.read = true;
        row.delivered_at = Some(now);
    }
    messages::insert(tx, &row)?;
    if settled.is_some() {
        warnings.extend(report_unread_mail(tx, now, dispatch, handle)?);
    }
    Ok(SendOutcome::Stored(SendReceipt {
        message_ids: vec![row.id],
        mailbox,
        settled,
        duplicate: false,
        warnings,
        rejected_reason: None,
    }))
}

#[allow(clippy::too_many_arguments)]
fn message_row(
    run: &RunId,
    mailbox: String,
    from: &str,
    sender_terminal: Option<&str>,
    input: &SendInput,
    thread: Option<&str>,
    stamped_dispatch: Option<&DispatchId>,
    now: DateTime<Utc>,
) -> MessageRow {
    MessageRow {
        sequence: None,
        id: MessageId::new(),
        run_id: run.clone(),
        mailbox,
        from_handle: from.to_owned(),
        subject: input.subject.clone(),
        body: input.body.clone(),
        r#type: input.r#type.clone(),
        priority: input.priority.clone(),
        thread_id: thread.map(str::to_owned),
        payload: payload(input, stamped_dispatch),
        read: false,
        created_at: now,
        delivered_at: None,
        sender_terminal_id: sender_terminal.map(str::to_owned),
        rejected_reason: None,
        evidence: input.evidence.clone(),
        recommendation: input.recommendation.clone(),
    }
}

/// The stored payload: a raw `--payload`, or the typed flags, with the
/// Dispatch stamped in for lifecycle messages.
fn payload(input: &SendInput, stamped_dispatch: Option<&DispatchId>) -> Option<Value> {
    let mut map = match input.payload.clone() {
        Some(Value::Object(map)) => map,
        Some(value) => {
            let mut map = Map::new();
            map.insert("value".into(), value);
            map
        }
        None => Map::new(),
    };
    if let Some(task) = &input.task_id {
        map.insert("task_id".into(), json!(task));
    }
    if let Some(dispatch) = stamped_dispatch.or(input.dispatch_id.as_ref()) {
        map.insert("dispatch_id".into(), json!(dispatch));
    }
    if let Some(outcome) = &input.outcome {
        map.insert("outcome".into(), json!(outcome));
    }
    if let Some(reason) = &input.reason {
        map.insert("reason".into(), json!(reason));
    }
    if let Some(target) = &input.reason_target {
        map.insert("reason_target".into(), json!(target));
    }
    if !input.files_modified.is_empty() {
        map.insert("files_modified".into(), json!(input.files_modified));
    }
    if let Some(path) = &input.report_path {
        map.insert("report_path".into(), json!(path));
    }
    if let Some(phase) = &input.phase {
        map.insert("phase".into(), json!(phase));
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

/// Whether a `--reason-target` names a Task or Dispatch of `run`.
fn target_exists(tx: &Tx<'_>, run: &RunId, target: &str) -> Result<bool> {
    if let Ok(task) = target.parse::<TaskId>() {
        return Ok(task_rows::get(tx, &task)?.is_some_and(|row| row.run_id == *run));
    }
    if let Ok(dispatch) = target.parse::<DispatchId>() {
        return Ok(dispatches::get(tx, &dispatch)?.is_some_and(|row| row.run_id == *run));
    }
    Ok(false)
}

/// Resolves a recipient to its mailbox and the Run that mailbox belongs to.
fn resolve_mailbox(
    tx: &Tx<'_>,
    context: Option<&SenderContext>,
    to: Option<&str>,
) -> Result<(String, RunId)> {
    let Some(to) = to else {
        return context
            .map(|context| (format!("run:{}", context.run_id), context.run_id.clone()))
            .ok_or_else(unbound_sender);
    };
    if to.starts_with("task:") {
        return Err(invalid_recipient("task recipients are not supported"));
    }
    if let Some(run) = to.strip_prefix("run:") {
        if let Ok(id) = run.parse::<RunId>()
            && runs::get(tx, &id)?.is_some()
        {
            return Ok((to.to_owned(), id));
        }
        return Err(PodError::usage(format!("unknown Run {run}")));
    }
    if let Some(dispatch) = to.strip_prefix("dispatch:") {
        if let Ok(id) = dispatch.parse::<DispatchId>()
            && let Some(row) = dispatches::get(tx, &id)?
        {
            return Ok((to.to_owned(), row.run_id));
        }
        return Err(PodError::usage(format!("unknown Dispatch {dispatch}")));
    }
    if to.starts_with('@') {
        return Err(invalid_recipient("a group has more than one mailbox"));
    }
    // A bound sender's handles resolve within its Run; read-only callers with
    // no Run (inbox outside herdr) take the handle's active Dispatch anywhere.
    let run = context.map(|context| &context.run_id);
    if let Some(dispatch) = dispatches::dispatched_by_handle(tx, run, to)? {
        return Ok((format!("dispatch:{}", dispatch.id), dispatch.run_id));
    }
    Err(invalid_recipient(
        "recipient is not an active worker in this Run",
    ))
}

fn error_code(code: &ErrorCode) -> String {
    serde_json::to_value(code)
        .expect("serialize error code")
        .as_str()
        .expect("error code is string")
        .to_owned()
}

fn is_lifecycle(message_type: &str) -> bool {
    matches!(
        message_type,
        "worker_done" | "heartbeat" | "escalation" | "decision_gate"
    )
}

fn validate_input(input: &SendInput) -> Result<()> {
    if !matches!(
        input.r#type.as_str(),
        "worker_done"
            | "heartbeat"
            | "escalation"
            | "decision_gate"
            | "status"
            | "merge_ready"
            | "handoff"
            | "dispatch"
    ) {
        return Err(PodError::usage(
            "--type must name a sendable message type; question is created by ask",
        ));
    }
    if !matches!(input.priority.as_str(), "normal" | "high" | "urgent") {
        return Err(PodError::usage(
            "--priority must be normal, high, or urgent",
        ));
    }
    let has_typed_payload = input.task_id.is_some()
        || input.dispatch_id.is_some()
        || input.outcome.is_some()
        || input.reason.is_some()
        || input.reason_target.is_some()
        || !input.files_modified.is_empty()
        || input.report_path.is_some()
        || input.phase.is_some()
        || input.evidence.is_some()
        || input.recommendation.is_some();
    if input.payload.is_some() && has_typed_payload {
        return Err(PodError::usage(
            "--payload cannot be combined with typed message fields",
        ));
    }
    if input.r#type != "worker_done"
        && (input.outcome.is_some() || input.reason.is_some() || input.reason_target.is_some())
    {
        return Err(PodError::usage(
            "--outcome, --reason, and --reason-target are valid only for worker_done",
        ));
    }
    if let Some(outcome) = input.outcome.as_deref() {
        tasks::Outcome::parse(outcome)?;
    }
    Ok(())
}

fn process_identity(
    engine: &Engine,
    tx: &Tx<'_>,
    dispatch: &DispatchRow,
    caller_pid: u32,
) -> Result<Identity> {
    let Some(agent_pid) = dispatch.assignee_pid else {
        return Ok(Identity::Fallback(
            "agent process ID unavailable; terminal identity fallback used".into(),
        ));
    };
    let ancestor = proc_ancestor(agent_pid, caller_pid);
    if ancestor == Some(true) {
        return Ok(Identity::Verified);
    }
    // The recorded process has exited: the system reads the caller's whole
    // chain but not that process. It proves nothing about who calls now.
    if ancestor == Some(false) && parent_pid(agent_pid).is_none() {
        return re_anchor(engine, tx, dispatch, agent_pid, caller_pid);
    }
    Ok(match ancestor {
        Some(true) => Identity::Verified,
        // Not a descendant, but on the agent's terminal: a background job
        // the agent started (`nohup ... &`) that the system reparented when
        // its shell exited. Seen live 2026-10-15: a worker's heartbeat loop
        // was refused every five minutes while its worker_done went through.
        Some(false) if shares_controlling_terminal(agent_pid, caller_pid) => Identity::Fallback(
            "the pod process is not a descendant of the agent process but runs on its \
             terminal (a background job); terminal identity used"
                .into(),
        ),
        Some(false) => Identity::Mismatch,
        // Section 19 item 2: the chain cannot be read (for example inside an
        // agent sandbox). herdr's pane process list may still corroborate it;
        // otherwise the terminal check alone stands, with a warning.
        None => {
            if let Some(pane) = engine
                .caller
                .as_ref()
                .and_then(|caller| caller.pane_id.as_deref())
                && let Ok(info) = engine.herdr.pane_process_info(pane)
                && info.pids.contains(&agent_pid)
                && info.pids.contains(&caller_pid)
            {
                return Ok(Identity::Verified);
            }
            Identity::Fallback(
                "process ancestry unavailable; terminal identity fallback used".into(),
            )
        }
    })
}

/// The recorded agent pid `old` is gone. Often it never was the agent: the
/// pane's foreground job read right after `agent.start` can be a shell
/// start-up process (3,906 refusals seen by 2026-11-15). The caller is
/// accepted when it runs under the shell of the Dispatch's own pane, and the
/// pane's agent process becomes the recorded one. Another agent session in
/// that pane is a real identity change.
fn re_anchor(
    engine: &Engine,
    tx: &Tx<'_>,
    dispatch: &DispatchRow,
    old: u32,
    caller_pid: u32,
) -> Result<Identity> {
    let fallback = |why: &str| {
        Ok(Identity::Fallback(format!(
            "the recorded agent process {old} is gone and {why}; terminal identity used"
        )))
    };
    let worker = workers::get(tx, &dispatch.id)?;
    let Some(pane) = worker.as_ref().and_then(|worker| worker.pane_id.as_deref()) else {
        return fallback("the worker has no recorded pane");
    };
    let Ok(info) = engine.herdr.pane_process_info(pane) else {
        return fallback("the worker's pane cannot be read");
    };
    if let Some(recorded) = worker
        .as_ref()
        .and_then(|worker| worker.session_id.as_deref())
        && let Ok(agents) = engine.herdr.agent_list()
        && agents.iter().any(|agent| {
            agent.pane_id == pane
                && agent
                    .session_id
                    .as_deref()
                    .is_some_and(|session| session != recorded)
        })
    {
        return Ok(Identity::Mismatch);
    }
    // Every process descends from pid 1, so it proves nothing as a shell.
    if info.shell_pid <= 1 {
        return fallback("the pane's shell process is unknown");
    }
    match proc_ancestor(info.shell_pid, caller_pid) {
        Some(true) => {}
        Some(false) if shares_controlling_terminal(info.shell_pid, caller_pid) => {
            return fallback("the pod process runs on the pane's terminal");
        }
        Some(false) => return Ok(Identity::Mismatch),
        None => return fallback("process ancestry cannot be read"),
    }
    let agent = info.foreground_pid;
    if agent != info.shell_pid
        && agent != caller_pid
        && proc_ancestor(agent, caller_pid) == Some(true)
    {
        dispatches::update_assignee_pid(tx, &dispatch.id, Some(agent))?;
    }
    Ok(Identity::Fallback(format!(
        "the recorded agent process {old} is gone; the caller runs in the worker's pane and was accepted"
    )))
}

/// Whether two live processes have the same controlling terminal, as `ps`
/// names it (`ttys012`, `pts/3`). A process without one (`??`) shares none,
/// and a dead or unreadable one neither.
fn shares_controlling_terminal(a: u32, b: u32) -> bool {
    match (controlling_terminal(a), controlling_terminal(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

fn controlling_terminal(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-o", "tty=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let tty = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!tty.is_empty() && !tty.starts_with('?') && tty != "-").then_some(tty)
}

/// Whether `ancestor` is `child` or one of its ancestors; `None` when the
/// parent chain cannot be read.
fn proc_ancestor(ancestor: u32, mut child: u32) -> Option<bool> {
    for _ in 0..128 {
        if child == ancestor {
            return Some(true);
        }
        if child <= 1 {
            return Some(false);
        }
        child = parent_pid(child)?;
    }
    Some(false)
}

#[cfg(target_os = "linux")]
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    stat.get(close + 2..)?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(target_os = "macos")]
fn parent_pid(pid: u32) -> Option<u32> {
    // `struct proc_bsdshortinfo` from <sys/proc_info.h>
    // (PROC_PIDT_SHORTBSDINFO_SIZE = 64). Unlike the full BSD info flavor it
    // is readable for root-owned ancestors such as `login`.
    #[repr(C)]
    struct ProcBsdShortInfo {
        pid: u32,
        ppid: u32,
        pgid: u32,
        status: u32,
        comm: [u8; 16],
        rest: [u32; 8],
    }
    const PROC_PIDT_SHORTBSDINFO: i32 = 13;
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut std::ffi::c_void,
            size: i32,
        ) -> i32;
    }
    let raw_pid = i32::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<ProcBsdShortInfo>::zeroed();
    let size = std::mem::size_of::<ProcBsdShortInfo>() as i32;
    // SAFETY: the buffer is a zeroed, writable `proc_bsdshortinfo` of `size`
    // bytes; libproc writes at most `size` bytes and returns how many it wrote.
    let written = unsafe {
        proc_pidinfo(
            raw_pid,
            PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: every field is plain data and the struct started zeroed.
    let info = unsafe { info.assume_init() };
    (info.pid == pid).then_some(info.ppid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn parent_pid(_pid: u32) -> Option<u32> {
    None
}

/// Tells the coordinator about an identity or fencing refusal: the worker
/// cannot fix it, and a `status` that looks like its last heartbeat is easy to
/// miss (a worker sat idle for 5 hours, 2026-11-15). A refused `worker_done`
/// is carried whole and is never folded into an earlier notice. Refusals the
/// worker can correct and resend are left alone.
#[allow(clippy::too_many_arguments)]
fn report_refusal(
    tx: &Tx<'_>,
    now: DateTime<Utc>,
    run: &RunId,
    from: &str,
    dispatch: Option<&DispatchRow>,
    error: &PodError,
    refused: &MessageRow,
    worker_done: bool,
) -> Result<()> {
    if !matches!(
        error.code,
        ErrorCode::WorkerIdentityChanged | ErrorCode::CallerFenced | ErrorCode::InactiveDispatch
    ) {
        return Ok(());
    }
    let code = error_code(&error.code);
    let about = dispatch.map_or_else(|| from.to_owned(), |row| row.id.to_string());
    let mut body = format!(
        "pod refused a message from {from}: {}.\nRefused subject: {}\nThe message is stored as {} (type status).",
        error.message, refused.subject, refused.id
    );
    if worker_done {
        body.push_str(&report_in_full(refused));
    }
    let recommendation = match dispatch {
        Some(row) if worker_done => record_by_hand(row, refused),
        Some(row) if error.code == ErrorCode::WorkerIdentityChanged => format!(
            "Run pod worker-show --dispatch {id} and pod worker-read --dispatch {id}. The sender was told to carry on. If the agent in the pane is not the one doing this task, run pod worker-restart --dispatch {id}",
            id = row.id
        ),
        Some(row) => format!(
            "Run pod worker-show --dispatch {id} and pod worker-read --dispatch {id}. The sender was told to stop: if it is this Dispatch's worker and the work is unfinished, run pod worker-restart --dispatch {id}",
            id = row.id
        ),
        None => "Run pod worker-list to find the sender and check that it has a current Dispatch."
            .to_owned(),
    };
    let notice = notices::Notice {
        run,
        reason: "refused_report",
        key: format!("{about}:{code}"),
        dispatch: dispatch.map(|row| &row.id),
        task: dispatch.map(|row| &row.task_id),
        subject: format!("Refused report from {from}: {code}"),
        body,
        evidence: refused.id.to_string(),
        recommendation,
    };
    if worker_done {
        notices::store(tx, now, notice)?;
    } else {
        notices::store_hourly(tx, now, notice)?;
    }
    Ok(())
}

/// Every field of a refused `worker_done`, uncut.
fn report_in_full(refused: &MessageRow) -> String {
    let mut text = "\n\nThe refused worker_done, in full:".to_owned();
    if let Some(fields) = refused.payload.as_ref().and_then(Value::as_object) {
        for (name, value) in fields {
            if matches!(name.as_str(), "task_id" | "dispatch_id") {
                continue;
            }
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            text.push_str(&format!("\n{name}: {value}"));
        }
    }
    text.push_str("\nbody:\n");
    text.push_str(refused.body.as_deref().unwrap_or("(none)"));
    text
}

/// pod settles a Dispatch only from a report it accepts, so the coordinator
/// records a refused one on the Task. Each command sits on its own line.
fn record_by_hand(dispatch: &DispatchRow, refused: &MessageRow) -> String {
    let outcome = refused
        .payload
        .as_ref()
        .and_then(|payload| payload.get("outcome"))
        .and_then(Value::as_str)
        .unwrap_or("succeeded");
    let status = if outcome == "failed" {
        "failed"
    } else {
        "completed"
    };
    let result = json!({"outcome": outcome, "refused_report": refused.id});
    let (id, task) = (&dispatch.id, &dispatch.task_id);
    let stop = if is_active(dispatch) {
        format!("pod worker-stop --dispatch {id}\n")
    } else {
        String::new()
    };
    format!(
        "There is no command that settles a Dispatch with a refused report. Check that the report is this task's work, then record it on the Task:\npod worker-read --dispatch {id}\n{stop}pod worker-release --dispatch {id}\npod task-update --id {task} --status {status} --result '{result}'"
    )
}

/// Mail still unread when `worker_done` settles the Dispatch is mail its
/// worker will never act on (a follow-up that crossed the report, 2026-11-11):
/// the coordinator gets one escalation and the worker the same warning.
fn report_unread_mail(
    tx: &Tx<'_>,
    now: DateTime<Utc>,
    dispatch: &DispatchRow,
    handle: &str,
) -> Result<Option<String>> {
    let unread = messages::select(
        tx,
        &format!("dispatch:{}", dispatch.id),
        &[],
        true,
        100,
        false,
    )?;
    if unread.is_empty() {
        return Ok(None);
    }
    let count = unread.len();
    let noun = if count == 1 { "message" } else { "messages" };
    let listed = unread
        .iter()
        .map(|row| format!("{} from {}: {}", row.id, row.from_handle, row.subject))
        .collect::<Vec<_>>()
        .join("\n");
    notices::store(
        tx,
        now,
        notices::Notice {
            run: &dispatch.run_id,
            reason: "unread_at_worker_done",
            key: dispatch.id.to_string(),
            dispatch: Some(&dispatch.id),
            task: Some(&dispatch.task_id),
            subject: format!("Unread mail at worker_done: {handle} ({count} {noun})"),
            body: format!(
                "Worker {handle} sent worker_done without reading this mail, and it will not act on it:\n{listed}"
            ),
            evidence: format!("dispatch:{}", dispatch.id),
            recommendation: format!(
                "Send what still matters as new work. Before you acknowledge the worker_done (that releases the pane): pod worker-start --terminal {handle} --spec \"<follow-up>\". After it: pod worker-restart --dispatch {}.",
                dispatch.id
            ),
        },
    )?;
    let subjects = unread
        .iter()
        .map(|row| row.subject.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    Ok(Some(format!(
        "{count} unread {noun} in your mailbox when worker_done settled the Dispatch: {subjects}. The coordinator was told; do not act on them."
    )))
}

/// Whether a Dispatch still takes mail and reports.
pub(crate) fn is_active(dispatch: &DispatchRow) -> bool {
    matches!(dispatch.status.as_str(), "pending" | "dispatched")
}

fn settled_at(dispatch: &DispatchRow) -> String {
    dispatch
        .completed_at
        .map_or_else(|| "an unknown time".to_owned(), |at| at.to_rfc3339())
}

/// Refuses mail for a Dispatch that has ended.
pub(crate) fn dispatch_settled(dispatch: &DispatchRow) -> PodError {
    let id = &dispatch.id;
    let handle = dispatch.assignee_handle.as_deref().unwrap_or("no handle");
    PodError::new(
        ErrorCode::DispatchSettled,
        format!(
            "Dispatch {id} ({handle}) settled at {}; its worker will not act on new mail",
            settled_at(dispatch)
        ),
        &[
            &format!(
                "If the worker's terminal is still live, run: pod worker-start --terminal {handle} --spec \"<follow-up>\""
            ),
            &format!(
                "Otherwise run: pod worker-restart --dispatch {id}, or pod worker-start --spec \"<follow-up>\" --agent {} (use --task {} in place of --spec if that Task is ready again).",
                dispatch.agent_kind.as_deref().unwrap_or("<kind>"),
                dispatch.task_id
            ),
        ],
    )
}

/// The refusal a finished worker gets for its own later messages.
pub(crate) fn settled_sender(code: ErrorCode, dispatch: &DispatchRow) -> PodError {
    PodError::new(
        code,
        format!(
            "your Dispatch {} settled at {}; the coordinator must start a new dispatch to re-engage you",
            dispatch.id,
            settled_at(dispatch)
        ),
        &[
            "Do not retry. Stop work and go idle. A lifecycle message is stored for the coordinator.",
            &format!(
                "The coordinator re-engages you with: pod worker-start --terminal {} --spec \"<follow-up>\"",
                dispatch.assignee_handle.as_deref().unwrap_or("<handle>")
            ),
        ],
    )
}

/// The ended Dispatch of a terminal that holds no live one.
pub(crate) fn ended_dispatch(tx: &Tx<'_>, terminal: &str) -> Result<Option<DispatchRow>> {
    Ok(dispatches::latest_for_terminal(tx, terminal)?.filter(|row| !is_active(row)))
}

/// A sender with no Run: a finished worker, or a terminal never bound.
fn unbound_caller(tx: &Tx<'_>, terminal: &str) -> Result<PodError> {
    Ok(match ended_dispatch(tx, terminal)? {
        Some(ended) => settled_sender(ErrorCode::InvalidRecipient, &ended),
        None => engine_runs::with_rebind_steps(tx, terminal, unbound_sender())?,
    })
}

/// Refuses `dispatch:<id>` and worker handles that name only ended work.
fn refuse_settled(tx: &Tx<'_>, run: &RunId, to: Option<&str>) -> Result<()> {
    let Some(to) = to else {
        return Ok(());
    };
    let dispatch = if let Some(id) = to.strip_prefix("dispatch:") {
        id.parse::<DispatchId>()
            .ok()
            .map(|id| dispatches::get(tx, &id))
            .transpose()?
            .flatten()
    } else if to.starts_with("run:")
        || to.starts_with("task:")
        || dispatches::dispatched_by_handle(tx, Some(run), to)?.is_some()
    {
        None
    } else {
        dispatches::list_by_run(tx, run)?
            .into_iter()
            .rev()
            .find(|row| row.assignee_handle.as_deref() == Some(to))
    };
    match dispatch {
        Some(dispatch) if !is_active(&dispatch) => Err(dispatch_settled(&dispatch)),
        _ => Ok(()),
    }
}

/// A `worker_done` whose Dispatch already settled on an earlier report that
/// said something else: the worker did work it was never dispatched for.
fn settled_dispatch_report(dispatch: &DispatchId, first: &messages::MessageRow) -> PodError {
    PodError::new(
        ErrorCode::InactiveDispatch,
        format!(
            "worker_done differs from the report that settled Dispatch {dispatch} at {} ({}); this terminal has no active Dispatch, so the brief it worked on was not dispatched through pod",
            first.created_at.to_rfc3339(),
            first.id
        ),
        &[
            "The report was stored for the coordinator as a refused status, so the verdict is not lost.",
            "Tell the coordinator, in your pane, that this work needs a Task dispatched with `pod dispatch --task <id> --to <handle>` before it can be reported, then wait for that brief.",
        ],
    )
}

fn inactive_dispatch() -> PodError {
    PodError::new(
        ErrorCode::InactiveDispatch,
        "worker_done arrived for an inactive Dispatch",
        &[
            "Do not retry or send another lifecycle message from this Dispatch. The report was stored for the coordinator; go idle.",
        ],
    )
}

fn caller_fenced(message: &str) -> PodError {
    PodError::new(
        ErrorCode::CallerFenced,
        message,
        &["Do not retry. The message was stored for the coordinator; stop work and go idle."],
    )
}

fn not_in_herdr() -> PodError {
    PodError::new(
        ErrorCode::NotInHerdr,
        "this mutation requires a caller inside herdr",
        &[
            "Run the command from a pane inside herdr. Read-only commands work outside herdr with --run <id>.",
        ],
    )
}

fn unbound_sender() -> PodError {
    invalid_recipient("this terminal is bound to no Run; address run:<id> or dispatch:<id>")
}

pub(crate) fn invalid_recipient(message: &str) -> PodError {
    PodError::new(
        ErrorCode::InvalidRecipient,
        message,
        &["Address run:<id>, dispatch:<id>, a worker handle, or a group with live workers."],
    )
}

enum Identity {
    Verified,
    Mismatch,
    Fallback(String),
}
