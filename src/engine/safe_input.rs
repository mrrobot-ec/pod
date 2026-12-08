use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::engine::transcripts::{self, BriefProof};
use crate::engine::waiting::StateLock;
use crate::engine::{Engine, observe, reconcile};
use crate::error::{ErrorCode, Result};
use crate::herdr::{AgentInfo, AgentStatus, Herdr, PromptOutcome};
use crate::ids::DispatchId;
use crate::store::rows::{dispatches, workers};

const FRESH_SECONDS: i64 = 15;
/// How long the paste fallback waits for a detected agent to draw an empty
/// input line. A Codex that answers a stray startup prompt first takes about
/// 8 seconds to become idle (seen live 2026-10-13).
pub const READY_WAIT_MS: u64 = 20_000;
const PROMPT_WAIT_MS: u64 = 5_000;
const IDLE_POLL: Duration = Duration::from_millis(250);
const MAX_CONFIRMATION_LINES: usize = 2_000;
/// How far apart the two reads that call input a person's typing are.
const TYPING_SETTLE: Duration = Duration::from_millis(300);

/// Result of the paste-confirm-submit safe-input procedure.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputOutcome {
    Delivered,
    RenderedUnconfirmed,
    Skipped(String),
    Failed(String),
}

impl InputOutcome {
    pub(crate) fn stored_name(&self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::RenderedUnconfirmed => "rendered_unconfirmed",
            Self::Skipped(_) => "skipped",
            Self::Failed(_) => "failed",
        }
    }

    pub(crate) fn detail(&self) -> Option<&str> {
        match self {
            Self::Skipped(detail) | Self::Failed(detail) => Some(detail),
            Self::Delivered | Self::RenderedUnconfirmed => None,
        }
    }
}

/// Input-line prompt markers per agent kind (coordinator-confirmed). The
/// input line is the lowest screen line that starts with one of them; TUI
/// borders and footers below it are ignored.
const PROMPTS: &[(&str, &[&str])] = &[
    ("codex", &["›"]),
    ("claude", &["❯", ">"]),
    ("grok", &[">", "❯"]),
    ("cursor", &[">", "❯"]),
    ("pi", &[">", "❯"]),
];

/// Characters that frame an input box rather than hold input.
const FRAME: &[char] = &[
    '│', '┃', '|', '─', '━', '═', '╭', '╮', '╰', '╯', '┌', '┐', '└', '┘',
];

/// Whether `rest` (the input line after its marker) is the agent's own hint
/// text for an empty input. herdr's plain-text read loses the dim styling
/// that marks it, so it is recognised by shape. Observed on herdr 0.9.3 in
/// the T8 review: Claude Code `❯ Try "write a test for <filepath>"`, Codex
/// `› Ask Codex to do anything`.
fn is_placeholder(kind: &str, rest: &str) -> bool {
    match kind {
        "claude" => rest.starts_with("Try \"") && rest.ends_with('"') && rest.len() > 6,
        "codex" => rest == "Ask Codex to do anything",
        _ => false,
    }
}

fn markers(kind: &str) -> &'static [&'static str] {
    PROMPTS
        .iter()
        .find(|(name, _)| *name == kind)
        .map_or(&[], |(_, markers)| markers)
}

/// The pane's screen as text, with an agent's prompt suggestion removed:
/// Claude Code draws it dim (`ESC[2m ... ESC[0m`, seen live 2026-10-14), so
/// dim runs are dropped before every other escape sequence is stripped.
pub fn screen(herdr: &dyn Herdr, pane_id: &str, lines: u32) -> Result<String> {
    herdr
        .pane_read_styled(pane_id, lines)
        .map(|styled| strip_ansi(&drop_dim_runs(&styled)))
}

/// Removes every `ESC[2m` run up to its `ESC[0m` or `ESC[22m` end.
fn drop_dim_runs(styled: &str) -> String {
    let mut out = String::with_capacity(styled.len());
    let mut rest = styled;
    while let Some(start) = rest.find("\x1b[2m") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let end = ["\x1b[0m", "\x1b[22m"]
            .iter()
            .filter_map(|marker| after.find(marker).map(|at| (at, marker.len())))
            .min()
            .map(|(at, len)| at + len);
        rest = match end {
            Some(end) => &after[end..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// Strips CSI (`ESC [ ... final`) and OSC (`ESC ] ... BEL | ESC \`) sequences.
fn strip_ansi(styled: &str) -> String {
    let mut out = String::with_capacity(styled.len());
    let mut chars = styled.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                let mut previous = '\0';
                for next in chars.by_ref() {
                    if next == '\u{7}' || (previous == '\x1b' && next == '\\') {
                        break;
                    }
                    previous = next;
                }
            }
            _ => {}
        }
    }
    out
}

/// A screen line without surrounding whitespace and input-box frame.
fn content(line: &str) -> &str {
    line.trim().trim_matches(FRAME).trim()
}

/// The input line: its index in `lines` and the text after the marker.
fn input_line<'a>(kind: &str, lines: &[&'a str]) -> Option<(usize, &'a str)> {
    let markers = markers(kind);
    lines.iter().enumerate().rev().find_map(|(index, line)| {
        let line = content(line);
        markers.iter().find_map(|marker| {
            let rest = line.strip_prefix(marker)?;
            (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| (index, rest.trim()))
        })
    })
}

/// Text on the input line that pod did not put there: neither empty nor the
/// agent's placeholder. `screen` must come from [`screen`], which drops the
/// dim prompt suggestion an agent draws in an empty composer.
pub fn foreign_input(agent: &AgentInfo, screen: &str) -> Option<String> {
    input_text(agent, screen).flatten()
}

/// The input line's text: `None` when no input line is on the screen,
/// `Some(None)` when it is bare (empty or the placeholder).
fn input_text(agent: &AgentInfo, screen: &str) -> Option<Option<String>> {
    let lines = screen.lines().collect::<Vec<_>>();
    let (_, rest) = input_line(&agent.kind, &lines)?;
    Some(
        (!rest.is_empty() && !is_placeholder(&agent.kind, rest) && !is_animation(rest))
            .then(|| rest.to_owned()),
    )
}

/// Spinner glyphs an agent animates on an idle input line, besides braille.
const SPINNERS: &[char] = &[
    '·', '•', '∙', '●', '○', '◦', '◐', '◓', '◑', '◒', '◴', '◷', '◶', '◵', '✢', '✣', '✤', '✥', '✦',
    '✧', '✱', '✲', '✳', '✴', '✵', '✶', '✷', '✸', '✹', '✺', '✻', '✼', '✽', '∗', '⋅',
];

/// Whether the input line holds only an animation: Codex draws its splash in
/// braille patterns on the input line, which read as typing (seen live
/// 2026-10-28, `person is typing: ⠈     ⠈ ⠂    ⠁`).
fn is_animation(rest: &str) -> bool {
    rest.chars()
        .filter(|c| !c.is_whitespace())
        .all(|c| ('\u{2800}'..='\u{28ff}').contains(&c) || SPINNERS.contains(&c))
}

/// A paste whose rendering could not be confirmed may not be followed by
/// another paste in the same process. Wake attempts also persist this guard
/// through their stored `rendered_unconfirmed` outcome.
fn uncertain_inputs() -> &'static Mutex<HashSet<(u64, String)>> {
    static UNCERTAIN: OnceLock<Mutex<HashSet<(u64, String)>>> = OnceLock::new();
    UNCERTAIN.get_or_init(|| Mutex::new(HashSet::new()))
}

fn pane_key(herdr: &dyn Herdr, pane_id: &str) -> (u64, String) {
    (herdr.instance_id(), pane_id.to_owned())
}

/// Which route delivered a prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InjectPath {
    Prompt,
    Paste,
}

impl InjectPath {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Paste => "paste",
        }
    }
}

/// How long a submission may hold its caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Patience {
    /// A brief for an agent pod just started: herdr may still call it
    /// inactive for a moment, and a fallback paste waits for its prompt
    /// (`ready_wait`, the settle window).
    Launch,
    /// A nudge: herdr waits up to 5 seconds for the turn, pod itself never
    /// sleeps, and a fallback paste needs the prompt ready at once.
    Nudge,
    /// A nudge from the tab bar, whose command has a 5-second timeout: herdr
    /// returns at submission without waiting for the turn.
    Bar,
}

/// herdr's own submission first (text and Enter as one ordered write, even
/// while the agent works); hand paste only when herdr refused the prompt.
/// One screen read before either: text a person typed into the input is left
/// alone and recorded as `user_typing` for `dispatch` (spec 7.4). An
/// unreachable herdr fails the input without a paste: the prompt may have
/// gone in before the connection broke, and a paste would type it twice.
pub fn prompt_or_paste(
    engine: &Engine,
    handle: &str,
    pane_id: &str,
    text: &str,
    dispatch: Option<&DispatchId>,
    patience: Patience,
) -> Result<(InputOutcome, InjectPath)> {
    prompt_or_paste_with_reason(engine, handle, pane_id, text, dispatch, patience)
        .map(|(outcome, path, _)| (outcome, path))
}

/// `prompt_or_paste`, plus herdr's error message when the prompt path
/// failed and the paste fallback ran, so a receipt can say why.
pub fn prompt_or_paste_with_reason(
    engine: &Engine,
    handle: &str,
    pane_id: &str,
    text: &str,
    dispatch: Option<&DispatchId>,
    patience: Patience,
) -> Result<(InputOutcome, InjectPath, Option<String>)> {
    prompt_or_paste_waited(engine, handle, pane_id, text, dispatch, patience)
        .map(|(outcome, path, reason, _)| (outcome, path, reason))
}

/// `prompt_or_paste_with_reason`, plus how long a launch brief waited for the
/// agent to go idle (`None` for any other patience).
fn prompt_or_paste_waited(
    engine: &Engine,
    handle: &str,
    pane_id: &str,
    text: &str,
    dispatch: Option<&DispatchId>,
    patience: Patience,
) -> Result<(InputOutcome, InjectPath, Option<String>, Option<u64>)> {
    let mut launch = (patience == Patience::Launch).then(|| LaunchWait::new(engine));
    let wait_ms = (patience != Patience::Bar).then_some(PROMPT_WAIT_MS);
    loop {
        // A brief typed while the agent is still bringing its TUI up can be
        // dropped, with herdr still answering `agent_prompted` for the turn
        // the agent started on its own (seen live 2026-10-21): wait for idle
        // first.
        if let Some(wait) = launch.as_mut()
            && let Some(detail) = wait.until_idle(engine, handle, pane_id, dispatch)?
        {
            return Ok((
                InputOutcome::Skipped(detail),
                InjectPath::Prompt,
                None,
                Some(wait.waited_ms()),
            ));
        }
        let waited = launch.as_ref().map(LaunchWait::waited_ms);
        let seen = person_typing(engine.herdr.as_ref(), pane_id);
        if let Some(dispatch) = dispatch {
            record_typing(engine, dispatch, seen.as_ref().map(Option::as_deref))?;
        }
        if let Some(Some(typed)) = seen {
            let shown = typed.chars().take(80).collect::<String>();
            return Ok((
                InputOutcome::Skipped(format!("person is typing: {shown}")),
                InjectPath::Prompt,
                None,
                waited,
            ));
        }
        // Right after `agent.start` herdr can still answer "not an active
        // named agent" for a moment (seen live 2026-10-14 on every fresh
        // Claude worker): a race at launch, retried within `ready_wait`, not
        // a refusal.
        let retry_until =
            (patience == Patience::Launch).then(|| Instant::now() + engine.ready_wait);
        let prompted = loop {
            match engine.herdr.agent_prompt(handle, text, wait_ms) {
                Err(error)
                    if error.message.contains("not an active named agent")
                        && retry_until.is_some_and(|deadline| Instant::now() < deadline) =>
                {
                    let left = retry_until
                        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                        .unwrap_or_default();
                    std::thread::sleep(Duration::from_millis(500).min(left));
                }
                other => break other,
            }
        };
        return match prompted {
            Ok(PromptOutcome::Submitted) => {
                Ok((InputOutcome::Delivered, InjectPath::Prompt, None, waited))
            }
            // herdr refused before sending anything: at launch the prompt is
            // waited out and the brief offered again.
            Ok(PromptOutcome::Blocked) => {
                if let Some(wait) = launch.as_mut() {
                    wait.prompt_seen(engine, handle, pane_id, dispatch)?;
                    if !wait.expired() {
                        std::thread::sleep(IDLE_POLL);
                        continue;
                    }
                }
                Ok((
                    InputOutcome::Skipped(BLOCKED_AT_PROMPT.into()),
                    InjectPath::Prompt,
                    None,
                    waited,
                ))
            }
            // The text and Enter went in; no turn was observed. Never type
            // again.
            Ok(PromptOutcome::Stalled) => Ok((
                InputOutcome::RenderedUnconfirmed,
                InjectPath::Prompt,
                None,
                waited,
            )),
            Err(error) if error.code == ErrorCode::HerdrUnreachable => Ok((
                InputOutcome::Failed(error.message),
                InjectPath::Prompt,
                None,
                waited,
            )),
            Err(error) => {
                if patience == Patience::Launch {
                    wait_until_ready(
                        engine.herdr.as_ref(),
                        pane_id,
                        engine.ready_wait,
                        engine.input_settle,
                    );
                }
                Ok((
                    type_and_submit(engine.herdr.as_ref(), pane_id, text)?,
                    InjectPath::Paste,
                    Some(error.message),
                    waited,
                ))
            }
        };
    }
}

/// How a skipped brief says the agent never got past a launch prompt.
pub(crate) const BLOCKED_AT_PROMPT: &str = "agent is blocked at a prompt (agent_blocked)";

/// A launching agent's way to its input box. `unknown` and `working` are
/// waited out for `ready_wait`, after which the brief is offered anyway
/// (herdr queues it behind a running turn). A prompt (`blocked`) is a
/// person's to answer: pod reports it and waits up to
/// `launch_prompt_wait_ms` from the first time it saw one.
struct LaunchWait {
    started: Instant,
    deadline: Instant,
    /// The agent has stopped at a prompt at least once.
    prompted: bool,
    /// The latest look found it still at one.
    blocked: bool,
    /// A prompt was seen and the input box has not been checked since.
    unsettled: bool,
}

impl LaunchWait {
    fn new(engine: &Engine) -> Self {
        let started = Instant::now();
        Self {
            started,
            deadline: started + engine.ready_wait,
            prompted: false,
            blocked: false,
            unsettled: false,
        }
    }

    fn waited_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Reports the first prompt: the escalation with its screen, and a
    /// notification, since the coordinator is still inside `worker-start`.
    fn prompt_seen(
        &mut self,
        engine: &Engine,
        handle: &str,
        pane_id: &str,
        dispatch: Option<&DispatchId>,
    ) -> Result<()> {
        self.unsettled = true;
        if self.prompted {
            return Ok(());
        }
        self.prompted = true;
        let wait = Duration::from_millis(engine.config.defaults.launch_prompt_wait_ms);
        self.deadline = Instant::now() + wait;
        if let Some(dispatch) = dispatch {
            record_status(engine, dispatch, pane_id, AgentStatus::Blocked)?;
        }
        engine.notify(
            &format!("pod: {handle} is waiting at a prompt"),
            &format!(
                "Answer it in pane {pane_id}. pod types the brief afterwards; it waits {} s.",
                wait.as_secs()
            ),
        );
        Ok(())
    }

    /// Waits until the brief may be offered (`None`), or returns why it must
    /// not be typed.
    fn until_idle(
        &mut self,
        engine: &Engine,
        handle: &str,
        pane_id: &str,
        dispatch: Option<&DispatchId>,
    ) -> Result<Option<String>> {
        loop {
            // A Dispatch the coordinator ended while pod waited gets nothing.
            if let Some(dispatch) = dispatch
                && engine
                    .store
                    .read(|tx| dispatches::get(tx, dispatch))?
                    .is_some_and(|row| !matches!(row.status.as_str(), "pending" | "dispatched"))
            {
                return Ok(Some(
                    "the Dispatch ended while pod waited to type the brief".into(),
                ));
            }
            match engine.herdr.agent_get(handle) {
                Ok(Some(agent)) if matches!(agent.status, AgentStatus::Blocked) => {
                    self.blocked = true;
                    self.prompt_seen(engine, handle, pane_id, dispatch)?;
                }
                Ok(Some(agent)) => {
                    // Answered: give the agent time to draw its input box.
                    if self.blocked {
                        self.blocked = false;
                        self.deadline = self.deadline.max(Instant::now() + engine.ready_wait);
                    }
                    if matches!(agent.status, AgentStatus::Idle | AgentStatus::Done) {
                        break;
                    }
                }
                _ if self.prompted && matches!(engine.herdr.pane_get(pane_id), Ok(None)) => {
                    return Ok(Some(
                        "the worker pane closed while pod waited at a prompt".into(),
                    ));
                }
                _ => {}
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if self.blocked {
                    return Ok(Some(format!(
                        "{BLOCKED_AT_PROMPT}; nobody answered it within {} ms",
                        engine.config.defaults.launch_prompt_wait_ms
                    )));
                }
                break;
            }
            std::thread::sleep(IDLE_POLL.min(left));
        }
        // Just past a prompt, an idle report can run ahead of the input box.
        if std::mem::take(&mut self.unsettled) {
            wait_until_ready(
                engine.herdr.as_ref(),
                pane_id,
                engine.ready_wait,
                engine.input_settle,
            );
            if let Some(dispatch) = dispatch {
                record_status(engine, dispatch, pane_id, AgentStatus::Idle)?;
            }
        }
        Ok(None)
    }
}

/// Records what the launch wait saw, which stores the prompt escalation on
/// the first `blocked` of an episode.
fn record_status(
    engine: &Engine,
    dispatch: &DispatchId,
    pane_id: &str,
    status: AgentStatus,
) -> Result<()> {
    let screen = reconcile::blocked_screen(engine, pane_id, &status);
    let escalation = engine.store.tx(|tx| {
        observe::record_herdr_state(
            tx,
            engine.clock.now(),
            dispatch,
            status,
            &[],
            Some("present"),
            screen.as_deref(),
        )
    })?;
    reconcile::announce(engine, escalation)
}

/// What the pane's agent input holds, when it can be read: `Some(Some)` is
/// text a person typed, `Some(None)` a bare input. A pane or agent that
/// cannot be read, or a screen without an input line, proves nothing. Text
/// is typing only when a second read [`TYPING_SETTLE`] later shows the same
/// draft, or that draft grown or cut back by the person; anything else was
/// the agent redrawing.
fn person_typing(herdr: &dyn Herdr, pane_id: &str) -> Option<Option<String>> {
    let agent = herdr
        .agent_list()
        .ok()?
        .into_iter()
        .find(|agent| agent.pane_id == pane_id)?;
    let read = || input_text(&agent, &screen(herdr, pane_id, 20).ok()?);
    let Some(first) = read()? else {
        return Some(None);
    };
    std::thread::sleep(TYPING_SETTLE);
    match read()? {
        Some(second) if second.starts_with(&first) || first.starts_with(&second) => {
            Some(Some(second))
        }
        Some(_) => None,
        None => Some(None),
    }
}

/// Stores what the pre-prompt read saw. A clear is written only after a bare
/// read and only while a person's typing is the latest input seen.
fn record_typing(engine: &Engine, dispatch: &DispatchId, seen: Option<Option<&str>>) -> Result<()> {
    let Some(typed) = seen else {
        return Ok(());
    };
    let now = engine.clock.now();
    engine.store.tx(|tx| {
        if typed.is_some() || observe::user_typing(tx, dispatch)?.is_some() {
            observe::record_user_typing(tx, now, dispatch, typed)?;
        }
        Ok(())
    })
}

/// Pastes `text`, confirms it is visible, and only then sends Enter.
pub fn type_and_submit(herdr: &dyn Herdr, pane_id: &str, text: &str) -> Result<InputOutcome> {
    if text.is_empty() {
        return Ok(InputOutcome::Skipped(
            "text is empty; Enter withheld".into(),
        ));
    }
    let key = pane_key(herdr, pane_id);
    if uncertain_inputs()
        .lock()
        .expect("uncertain input mutex poisoned")
        .contains(&key)
    {
        return Ok(InputOutcome::Skipped(
            "an earlier paste is unconfirmed; input has not been proven cleared".into(),
        ));
    }

    let (agent, before) = match readiness(herdr, pane_id) {
        Ok(ready) => ready,
        Err(outcome) => return Ok(outcome),
    };
    if let Err(error) = herdr.pane_send_text(pane_id, text) {
        uncertain_inputs()
            .lock()
            .expect("uncertain input mutex poisoned")
            .insert(key);
        return Ok(InputOutcome::Failed(error.message));
    }
    // Keep the first pasted line and its prompt marker inside the bounded
    // snapshot. The base worker preamble is already longer than 40 logical
    // lines, while a nudge should retain the small read it has always used.
    let confirmation_lines = text
        .lines()
        .count()
        .saturating_add(20)
        .min(MAX_CONFIRMATION_LINES) as u32;
    // Herdr acknowledges the PTY write before an application necessarily
    // redraws its input box. Allow that redraw one short bounded window; the
    // text is never sent again and Enter is still withheld unless a snapshot
    // proves this exact paste.
    // Measured on Codex 0.160.1 under herdr 0.9.3: a 4.6 KB paste is fully
    // drawn within 100 ms on an idle machine; ten panes starting at once
    // need more, so the window is 600 ms (still under the 1 s bound).
    let deadline = Instant::now() + Duration::from_millis(600);
    let confirmed = loop {
        match screen(herdr, pane_id, confirmation_lines) {
            Ok(after) if after != before && rendered(&agent, &after, text) => break true,
            Ok(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(_) | Err(_) => break false,
        }
    };
    if !confirmed {
        uncertain_inputs()
            .lock()
            .expect("uncertain input mutex poisoned")
            .insert(key);
        return Ok(InputOutcome::RenderedUnconfirmed);
    }
    // The confirmed text is in the input; if Enter cannot be confirmed the
    // text is still there, which is `rendered_unconfirmed`, never `failed`.
    if herdr.pane_send_keys(pane_id, &["Enter"]).is_err() {
        uncertain_inputs()
            .lock()
            .expect("uncertain input mutex poisoned")
            .insert(key);
        return Ok(InputOutcome::RenderedUnconfirmed);
    }
    Ok(InputOutcome::Delivered)
}

/// How long a shell gets to show a typed line, and how often pod looks.
const ECHO_WAIT: Duration = Duration::from_secs(2);
const ECHO_POLL: Duration = Duration::from_millis(50);

/// Types one command line into a shell pane pod just created (the repo
/// setup argv, spec 7.3): paste, confirm it is visible, then Enter. There is
/// no agent to prove idle, so the agent preconditions of `type_and_submit`
/// do not apply; the pane is new and holds nothing else. Visibility ignores
/// whitespace, because a narrow pane soft-wraps the line. A shell echoes a
/// long line over some tens of milliseconds, so the screen is polled for up
/// to [`ECHO_WAIT`].
pub fn type_command(herdr: &dyn Herdr, pane_id: &str, command: &str) -> Result<InputOutcome> {
    if let Err(error) = herdr.pane_send_text(pane_id, command) {
        return Ok(InputOutcome::Failed(error.message));
    }
    let deadline = Instant::now() + ECHO_WAIT;
    loop {
        match screen(herdr, pane_id, 2000) {
            Ok(screen) if squash(&screen).contains(&squash(command)) => break,
            _ if Instant::now() >= deadline => return Ok(InputOutcome::RenderedUnconfirmed),
            _ => std::thread::sleep(ECHO_POLL),
        }
    }
    if herdr.pane_send_keys(pane_id, &["Enter"]).is_err() {
        return Ok(InputOutcome::RenderedUnconfirmed);
    }
    Ok(InputOutcome::Delivered)
}

/// The proof that `pane_id` may be pasted into: a detected agent, idle on
/// evidence no older than 15 seconds, whose input line is empty. `Err` is the
/// outcome to report instead; nothing has been typed.
fn readiness(
    herdr: &dyn Herdr,
    pane_id: &str,
) -> std::result::Result<(AgentInfo, String), InputOutcome> {
    let agent = match herdr.agent_list() {
        Ok(agents) => agents.into_iter().find(|agent| agent.pane_id == pane_id),
        Err(error) => return Err(InputOutcome::Failed(error.message)),
    };
    let Some(agent) = agent else {
        return Err(InputOutcome::Skipped(
            "no detected agent owns the target pane".into(),
        ));
    };
    // herdr reports an agent that finished its turn as `done` until someone
    // looks at the pane; it is at its prompt like `idle`. `blocked` waits on
    // a person and is never typed into.
    if !matches!(agent.status, AgentStatus::Idle | AgentStatus::Done) {
        return Err(InputOutcome::Skipped("agent is not idle".into()));
    }
    if Utc::now()
        .signed_duration_since(agent.observed_at)
        .num_seconds()
        > FRESH_SECONDS
    {
        return Err(InputOutcome::Skipped("agent idle evidence is stale".into()));
    }
    let before = match screen(herdr, pane_id, 20) {
        Ok(screen) => screen,
        Err(error) => return Err(InputOutcome::Failed(error.message)),
    };
    if !bare_prompt(&agent, &before) {
        return Err(InputOutcome::Skipped(
            "pane input is not proven empty and ready".into(),
        ));
    }
    Ok((agent, before))
}

/// Waits up to `timeout` for `pane_id` to be ready for safe input (see
/// `readiness`) and to stay that way, screen unchanged, for `settle`. A
/// freshly started agent can be detected before its input line is drawn,
/// and herdr's launch can leave a stray prompt (the command name) that the
/// agent answers a moment later: a paste typed into that gap loses its head
/// (seen live 2026-10-14 with Claude Code). This reads the pane and types
/// nothing.
pub fn wait_until_ready(
    herdr: &dyn Herdr,
    pane_id: &str,
    timeout: Duration,
    settle: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut stable: Option<(Instant, String)> = None;
    loop {
        match readiness(herdr, pane_id) {
            Ok((_, screen)) => match &stable {
                Some((since, previous)) if *previous == screen => {
                    if since.elapsed() >= settle {
                        return true;
                    }
                }
                _ => stable = Some((Instant::now(), screen)),
            },
            Err(_) => stable = None,
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The input is proven empty and ready: an input line holding nothing or
/// only the agent's placeholder, with no continuation line under it.
fn bare_prompt(agent: &AgentInfo, screen: &str) -> bool {
    let lines = screen.lines().collect::<Vec<_>>();
    let Some((index, rest)) = input_line(&agent.kind, &lines) else {
        return false;
    };
    if !(rest.is_empty() || is_placeholder(&agent.kind, rest)) {
        return false;
    }
    // A composer drawn as a box ends with a frame line that may carry a
    // label (Grok: `╰──── Grok 4`); it is frame, not a continuation.
    lines
        .get(index + 1)
        .is_none_or(|next| content(next).is_empty() || is_frame_line(next))
}

/// A line that is part of an input box's frame: it starts with a frame
/// character after any indentation.
fn is_frame_line(line: &str) -> bool {
    line.trim_start().starts_with(FRAME)
}

/// The pasted `text` is visible in the input: line by line from the input
/// line down (indentation and frame ignored), or as the agent's collapsed
/// paste summary with the matching size (Claude Code
/// `[Pasted text #1 +29 lines]` counts newlines; Codex
/// `[Pasted Content 1949 chars]`). A wrapped line does not match, which only
/// withholds Enter.
///
/// A composer taller than its box scrolls to the cursor, so the marker line
/// then shows a later line of the paste and the box ends at the paste's last
/// line (Codex 0.160.1 on herdr 0.9.3 draws a 60-line paste as lines 25 to
/// 60 after the marker). That contiguous tail is accepted when at least
/// `SCROLLED_MIN_LINES` of it are visible; the input was proven empty before
/// the paste, so nothing else can be in the box.
fn rendered(agent: &AgentInfo, screen: &str, text: &str) -> bool {
    let lines = screen.lines().collect::<Vec<_>>();
    let Some((index, rest)) = input_line(&agent.kind, &lines) else {
        return false;
    };
    let newlines = text.matches('\n').count();
    let collapsed = match agent.kind.as_str() {
        "claude" => rest
            .strip_prefix("[Pasted text #")
            .and_then(|tail| tail.split_once(' '))
            .is_some_and(|(number, tail)| {
                number.chars().all(|c| c.is_ascii_digit())
                    && (tail == format!("+{newlines} lines]")
                        || tail == format!("+{} lines]", text.lines().count().saturating_sub(1)))
            }),
        "codex" | "pi" => {
            rest == format!("[Pasted Content {} chars]", text.chars().count())
                || rest == format!("[Pasted Content {} chars]", text.len())
        }
        _ => false,
    };
    if collapsed {
        return true;
    }
    // Compare without whitespace: Codex 0.160.1 soft-wraps a long pasted
    // line inside its composer and scrolls the box to the cursor (seen live
    // 2026-10-13 with the worker preamble), so neither line breaks nor the
    // first line are reliable. The input was proven empty before the paste,
    // so the box holds nothing but this paste: the screen from the marker
    // down (the agent's footer included) must contain the whole paste, or,
    // when the box scrolled, at least its last `SCROLLED_MIN_CHARS`.
    let wanted = squash(text);
    let shown = squash(
        &std::iter::once(rest)
            .chain(lines[index + 1..].iter().map(|line| content(line)))
            .collect::<Vec<_>>()
            .join(" "),
    );
    if wanted.is_empty() {
        return false;
    }
    if shown.contains(&wanted) {
        return true;
    }
    // Only a composer that scrolls can legitimately show a tail. Claude Code
    // collapses multi-line pastes instead, so a visible tail there is a
    // truncated paste and must not be confirmed.
    if !matches!(agent.kind.as_str(), "codex" | "pi") {
        return false;
    }
    let visible = wanted.len().min(SCROLLED_MIN_CHARS);
    let tail = &wanted[wanted.len() - visible..];
    wanted.len() > visible && shown.starts_with(&squash(rest)) && shown.contains(tail)
}

/// Text without any whitespace, the form screen and paste are compared in.
fn squash(value: &str) -> String {
    value.split_whitespace().collect()
}

/// The fewest characters of a scrolled paste that must be visible to count
/// as it (about three lines of a worker preamble).
const SCROLLED_MIN_CHARS: usize = 200;

/// Injects a worker preamble exactly once and records its safe-input outcome.
pub fn inject_preamble(
    engine: &Engine,
    dispatch: &DispatchId,
    handle: &str,
    text: &str,
) -> Result<InputOutcome> {
    inject_preamble_proved(engine, dispatch, handle, text, None)
}

/// `inject_preamble`; with `brief`, a prompt herdr reports submitted is
/// proved against the agent's transcript, which must show a user turn naming
/// that brief file. herdr's `agent_prompted` alone is not proof: a TUI that is
/// still starting drops the typed text while the agent's own first turn makes
/// herdr see `working` (seen live 2026-10-21).
pub fn inject_preamble_proved(
    engine: &Engine,
    dispatch: &DispatchId,
    handle: &str,
    text: &str,
    brief: Option<&Path>,
) -> Result<InputOutcome> {
    // Two processes injecting at once could both see no record and both
    // type; the per-Dispatch lock makes the read-type-record one step.
    let path = engine
        .paths
        .state_dir
        .join(format!("preamble-{dispatch}.lock"));
    let _lock = match StateLock::try_acquire(&path) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return Ok(InputOutcome::Skipped(
                "another preamble injection for this Dispatch is in progress".into(),
            ));
        }
        Err(error) => {
            return Err(crate::error::PodError::store(format!(
                "could not lock {}: {error}",
                path.display()
            )));
        }
    };
    let worker = engine.store.read(|tx| workers::get(tx, dispatch))?;
    let Some(worker) = worker else {
        return Ok(InputOutcome::Skipped("worker does not exist".into()));
    };
    if worker.preamble_input.is_some() {
        return Ok(InputOutcome::Skipped(
            "preamble input was already attempted".into(),
        ));
    }
    let (mut outcome, path, prompt_error, waited) = match worker.pane_id.as_deref() {
        Some(pane) => {
            let (outcome, path, prompt_error, waited) = prompt_or_paste_waited(
                engine,
                handle,
                pane,
                text,
                Some(dispatch),
                Patience::Launch,
            )?;
            (outcome, Some(path), prompt_error, waited)
        }
        None => (
            InputOutcome::Skipped("worker has no pane".into()),
            None,
            None,
            None,
        ),
    };
    let mut unproven = None;
    if let (Some(brief), Some(InjectPath::Prompt), InputOutcome::Delivered) =
        (brief, path, &outcome)
    {
        let kind = engine
            .store
            .read(|tx| dispatches::get(tx, dispatch))?
            .and_then(|row| row.agent_kind);
        match transcripts::wait_for_user_text(
            engine,
            dispatch,
            kind.as_deref(),
            &brief.display().to_string(),
            engine.brief_proof_wait,
        )? {
            BriefProof::Seen => {}
            BriefProof::Missing => {
                outcome = InputOutcome::RenderedUnconfirmed;
                unproven = Some(
                    "herdr reported the brief submitted but the agent's transcript shows no \
                     user turn containing it; the brief is never typed again; read the worker \
                     and, if the input is empty, type the pointer sentence yourself"
                        .to_owned(),
                );
            }
            BriefProof::Unproven => engine.warn(format!(
                "brief delivery unproven: no transcript for {}",
                kind.as_deref().unwrap_or("unknown")
            )),
        }
    }
    let now = engine.clock.now();
    engine.store.tx(|tx| {
        if let Some(row) = workers::get(tx, dispatch)?
            && row.preamble_input.is_none()
        {
            if let Some(path) = path {
                let mut effects = row
                    .effects
                    .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
                    .unwrap_or_default();
                effects.push(format!("inject:{}", path.as_str()));
                if let Some(waited) = waited {
                    effects.push(format!("preamble_waited_ms:{waited}"));
                }
                if let Some(reason) = prompt_error.as_deref() {
                    effects.push(format!("prompt_error:{reason}"));
                }
                workers::update_effects(tx, dispatch, Some(&serde_json::json!(effects)))?;
            }
            workers::update_preamble_input(tx, dispatch, Some(outcome.stored_name()))?;
            if let Some(detail) = outcome.detail().or(unproven.as_deref()) {
                workers::update_last_error(tx, dispatch, Some(detail))?;
            }
            workers::update_updated_at(tx, dispatch, now)?;
        }
        Ok(())
    })?;
    Ok(outcome)
}
