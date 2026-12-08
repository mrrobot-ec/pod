//! Escalations pod itself stores in a Run mailbox, for things no worker will
//! tell the coordinator: a refused report, mail left unread at `worker_done`,
//! and a worker that sits idle without a Dispatch.

use chrono::{DateTime, Duration, Utc};
use serde_json::json;

use crate::error::Result;
use crate::ids::{DispatchId, MessageId, RunId, TaskId};
use crate::store::Tx;
use crate::store::rows::messages::{self, MessageRow};
use crate::store::rows::runs::timestamp;

pub(crate) struct Notice<'a> {
    pub run: &'a RunId,
    /// `payload.reason`: which kind of notice this is.
    pub reason: &'a str,
    /// `payload.key`: what the notice is about, for [`store_hourly`].
    pub key: String,
    pub dispatch: Option<&'a DispatchId>,
    pub task: Option<&'a TaskId>,
    pub subject: String,
    pub body: String,
    pub evidence: String,
    pub recommendation: String,
}

/// Stores the notice as an unread, high-priority `escalation` from `pod`.
pub(crate) fn store(tx: &Tx<'_>, now: DateTime<Utc>, notice: Notice<'_>) -> Result<MessageId> {
    let id = MessageId::new();
    messages::insert(
        tx,
        &MessageRow {
            sequence: None,
            id: id.clone(),
            run_id: notice.run.clone(),
            mailbox: format!("run:{}", notice.run),
            from_handle: "pod".into(),
            subject: notice.subject,
            body: Some(notice.body),
            r#type: "escalation".into(),
            priority: "high".into(),
            thread_id: None,
            payload: Some(json!({
                "source": "pod",
                "reason": notice.reason,
                "key": notice.key,
                "dispatch_id": notice.dispatch,
                "task_id": notice.task,
            })),
            read: false,
            created_at: now,
            delivered_at: None,
            sender_terminal_id: None,
            rejected_reason: None,
            evidence: Some(notice.evidence),
            recommendation: Some(notice.recommendation),
        },
    )?;
    Ok(id)
}

/// [`store`], unless a notice with the same reason and key was stored in the
/// last hour: the causes repeat every few minutes.
pub(crate) fn store_hourly(
    tx: &Tx<'_>,
    now: DateTime<Utc>,
    notice: Notice<'_>,
) -> Result<Option<MessageId>> {
    let recent: bool = tx.0.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages
         WHERE mailbox = ?1 AND from_handle = 'pod' AND type = 'escalation'
           AND json_extract(payload, '$.reason') = ?2
           AND json_extract(payload, '$.key') = ?3
           AND created_at > ?4)",
        (
            format!("run:{}", notice.run),
            notice.reason,
            &notice.key,
            timestamp(&(now - Duration::hours(1))),
        ),
        |row| row.get(0),
    )?;
    if recent {
        return Ok(None);
    }
    store(tx, now, notice).map(Some)
}
