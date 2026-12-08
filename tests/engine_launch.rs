//! Launching workers and delivering the brief: launch prompts, Codex's
//! splash, the new shell, `path:` checks, re-dispatch, and `worker-restart`.
mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use pod::ErrorCode;
use pod::engine::lifecycle::{self, Setup, StartInput, StartReceipt, Worktree};
use pod::engine::safe_input::{self, InputOutcome, Patience};
use pod::engine::{reconcile, runs, tasks, wake};
use pod::herdr::{AgentInfo, AgentStatus, PromptOutcome};
use pod::ids::{DispatchId, RunId, TaskId};
use pod::store::rows::{dispatches, messages, workers};

use support::{TestEnv, brief_of};

/// Codex 0.162's update menu, as the ticket shows it.
const UPDATE_MENU: &str = "\
  Update available · 0.162.1 → 0.165.0
› 1. Update now (runs `npm install -g @openai/codex`)
  2. Skip
  3. Skip until next version";

/// Codex's animated splash on the input line, as the ticket's `lastFailure`
/// quotes it.
const SPLASH: &str = "› ⠈     ⠈ ⠂    ⠁";

fn seeded() -> (TestEnv, RunId) {
    let mut env = TestEnv::new();
    env.as_caller("term-coord", 42);
    let caller = env.engine.caller.clone().unwrap();
    let run = env
        .engine
        .store
        .tx(|tx| runs::create(tx, env.engine.clock.now(), "run", &caller, env.tmp.path()))
        .unwrap();
    env.engine.config.defaults.launch_prompt_wait_ms = 200;
    (env, run.id)
}

fn new_task(env: &TestEnv, run: &RunId, spec: &str) -> TaskId {
    env.engine
        .store
        .tx(|tx| {
            tasks::create(
                tx,
                env.engine.clock.now(),
                run,
                spec,
                None,
                None,
                &[],
                None,
                "term-coord",
            )
        })
        .unwrap()
        .id
}

fn input(env: &TestEnv, run: &RunId, agent: &str) -> StartInput {
    StartInput {
        task: Some(new_task(env, run, "do work")),
        spec: None,
        agent: Some(agent.into()),
        terminal: None,
        worktree: Worktree::Current,
        name: None,
        repo: None,
        base_branch: None,
        display_name: None,
        comment: None,
        setup: Setup::Run,
        model: None,
        effort: None,
        fast: false,
        yolo: false,
        task_title: None,
        deps: Vec::new(),
        parent: None,
        retry_of: None,
        timeout_ms: Some(100),
        run: Some(run.clone()),
        handle: None,
        allow_shared_worktree: false,
    }
}

fn reuse(env: &TestEnv, run: &RunId, target: &str) -> StartInput {
    StartInput {
        agent: None,
        terminal: Some(target.into()),
        ..input(env, run, "codex")
    }
}

fn start(env: &TestEnv, run: &RunId, agent: &str) -> StartReceipt {
    lifecycle::worker_start(&env.engine, input(env, run, agent)).unwrap()
}

fn dispatch_row(env: &TestEnv, id: &DispatchId) -> dispatches::DispatchRow {
    env.engine
        .store
        .read(|tx| dispatches::get(tx, id))
        .unwrap()
        .unwrap()
}

fn worker_row(env: &TestEnv, id: &DispatchId) -> workers::WorkerRow {
    env.engine
        .store
        .read(|tx| workers::get(tx, id))
        .unwrap()
        .unwrap()
}

fn mail(env: &TestEnv, run: &RunId) -> Vec<messages::MessageRow> {
    env.engine
        .store
        .read(|tx| messages::history(tx, &format!("run:{run}"), 1000))
        .unwrap()
}

fn escalation(env: &TestEnv, run: &RunId, prefix: &str) -> messages::MessageRow {
    let all = mail(env, run);
    all.iter()
        .find(|m| m.r#type == "escalation" && m.subject.starts_with(prefix))
        .unwrap_or_else(|| {
            panic!(
                "no escalation {prefix:?} in {:?}",
                all.iter().map(|m| &m.subject).collect::<Vec<_>>()
            )
        })
        .clone()
}

fn prompts(env: &TestEnv) -> usize {
    env.herdr
        .calls()
        .iter()
        .filter(|c| c.starts_with("agent_prompt:"))
        .count()
}

/// Reports the worker's task done, as an accepted `worker_done` would.
fn settle(env: &TestEnv, dispatch: &DispatchId) {
    env.engine
        .store
        .tx(|tx| {
            let row = dispatches::get(tx, dispatch)?.unwrap();
            dispatches::update_status(tx, dispatch, "completed")?;
            pod::store::rows::tasks::update_status(tx, &row.task_id, "completed")?;
            workers::update_state(tx, dispatch, "succeeded")?;
            workers::update_terminal_state(tx, dispatch, "reclaimable")
        })
        .unwrap();
}

fn git_repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    let ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(path)
        .status()
        .unwrap()
        .success();
    assert!(ok);
}

fn folder(env: &TestEnv, name: &str) -> PathBuf {
    let path = env.tmp.path().join(name);
    std::fs::create_dir_all(&path).unwrap();
    path
}

// 1. Launch prompts.

#[test]
fn every_codex_launch_turns_the_update_check_off() {
    let (mut env, run) = seeded();
    let receipt = start(&env, &run, "codex");
    assert_eq!(receipt.state, "ready");
    assert_eq!(
        env.herdr.agent_start_argv().pop().unwrap(),
        ["--no-daemon", "-c", "check_for_update_on_startup=false"]
    );
    // A preset with its own `-c` keeps both pairs whole, and a config launch
    // table that replaces `always` still gets the flag.
    env.engine.config = toml::from_str(
        "[agents.codex]\nlaunch = { always = [] }\n\
         [presets.sol]\nagent = \"codex\"\nargs = [\"-c\", \"hide_agent_reasoning=true\"]\n",
    )
    .unwrap();
    start(&env, &run, "sol");
    assert_eq!(
        env.herdr.agent_start_argv().pop().unwrap(),
        [
            "-c",
            "check_for_update_on_startup=false",
            "-c",
            "hide_agent_reasoning=true"
        ]
    );
    start(&env, &run, "claude");
    let argv = env.herdr.agent_start_argv().pop().unwrap();
    assert!(
        !argv.iter().any(|a| a.contains("check_for_update")),
        "{argv:?}"
    );
}

#[test]
fn launch_prompt_wait_defaults_to_one_minute() {
    assert_eq!(
        pod::Config::default().defaults.launch_prompt_wait_ms,
        60_000
    );
}

#[test]
fn a_launch_at_a_prompt_waits_and_types_the_brief_once_it_is_answered() {
    let (mut env, run) = seeded();
    env.engine.config.defaults.launch_prompt_wait_ms = 10_000;
    env.herdr.block_next_launch(UPDATE_MENU, None);
    for status in [
        AgentStatus::Blocked,
        AgentStatus::Blocked,
        AgentStatus::Blocked,
        AgentStatus::Idle,
    ] {
        env.herdr.script_agent_status("codex", status);
    }
    let receipt = start(&env, &run, "codex");
    assert_eq!(receipt.state, "ready", "{receipt:?}");
    assert_eq!(receipt.outcome, None, "{receipt:?}");
    assert_eq!(prompts(&env), 1);
    assert!(brief_of(&env.herdr.submissions().pop().unwrap().1).contains("do work"));
    assert_eq!(
        dispatch_row(&env, &receipt.dispatch_id).status,
        "dispatched"
    );
    let blocked = escalation(&env, &run, "Blocked on a prompt: codex");
    let body = blocked.body.unwrap();
    assert!(body.contains("2. Skip"), "{body}");
    assert!(body.contains("do not type the brief"), "{body}");
}

/// herdr answers `agent.start` with `agent_not_ready` for an agent that comes
/// up at a prompt, and keeps its name.
#[test]
fn a_start_herdr_calls_not_ready_because_of_a_prompt_also_waits() {
    let (mut env, run) = seeded();
    env.engine.config.defaults.launch_prompt_wait_ms = 10_000;
    env.herdr
        .block_next_launch(UPDATE_MENU, Some("agent is not ready for input"));
    for status in [AgentStatus::Blocked, AgentStatus::Idle] {
        env.herdr.script_agent_status("codex", status);
    }
    let receipt = start(&env, &run, "codex");
    assert_eq!(receipt.state, "ready", "{receipt:?}");
    assert_eq!(prompts(&env), 1);
}

#[test]
fn a_prompt_herdr_refuses_as_blocked_is_retried_after_the_block_clears() {
    let (mut env, run) = seeded();
    env.engine.config.defaults.launch_prompt_wait_ms = 10_000;
    env.herdr.script_prompt_outcome(PromptOutcome::Blocked);
    let receipt = start(&env, &run, "codex");
    assert_eq!(receipt.state, "ready", "{receipt:?}");
    assert_eq!(prompts(&env), 2);
}

#[test]
fn a_prompt_nobody_answers_fails_the_launch_and_names_the_recovery() {
    let (env, run) = seeded();
    env.herdr.block_next_launch(UPDATE_MENU, None);
    env.herdr.script_agent_status("codex", AgentStatus::Blocked);
    let receipt = start(&env, &run, "codex");
    assert_eq!(receipt.state, "failed", "{receipt:?}");
    assert_eq!(receipt.failed_stage.as_deref(), Some("inject"));
    assert_eq!(prompts(&env), 0);
    let restart = format!("pod worker-restart --dispatch {}", receipt.dispatch_id);
    assert!(receipt.next_commands.contains(&restart), "{receipt:?}");
    let failed = escalation(&env, &run, "Launch failed: codex blocked on a prompt");
    let body = failed.body.unwrap();
    assert!(body.contains("2. Skip"), "{body}");
    assert!(failed.recommendation.unwrap().contains(&restart));
    assert!(
        dispatch_row(&env, &receipt.dispatch_id)
            .last_failure
            .unwrap()
            .contains("blocked at a prompt")
    );
}

/// Item 11: a full-screen menu drawn at the top of a tall pane leaves the
/// last 40 rows blank, so the escalation quoted nothing.
#[test]
fn the_prompt_text_survives_a_menu_at_the_top_of_a_tall_pane() {
    let (env, run) = seeded();
    let screen = format!("{UPDATE_MENU}{}", "\n".repeat(60));
    env.herdr.block_next_launch(&screen, None);
    env.herdr.script_agent_status("codex", AgentStatus::Blocked);
    start(&env, &run, "codex");
    for prefix in ["Blocked on a prompt", "Launch failed"] {
        let body = escalation(&env, &run, prefix).body.unwrap();
        assert!(body.contains("3. Skip until next version"), "{body}");
    }
}

#[test]
fn a_dispatch_stopped_while_its_launch_waits_gets_no_brief() {
    let (mut env, run) = seeded();
    env.engine.config.defaults.launch_prompt_wait_ms = 10_000;
    env.herdr.block_next_launch(UPDATE_MENU, None);
    env.herdr.script_agent_status("codex", AgentStatus::Blocked);
    let other = env.second_engine();
    let start_input = input(&env, &run, "codex");
    let task = start_input.task.clone().unwrap();
    let receipt = std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let pending = other
                    .store
                    .read(|tx| dispatches::list_by_task(tx, &task))
                    .unwrap()
                    .into_iter()
                    .find(|row| row.assignee_pid.is_some());
                if let Some(row) = pending {
                    lifecycle::stop(&other, &row.id).unwrap();
                    return;
                }
                assert!(std::time::Instant::now() < deadline, "no pending Dispatch");
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        lifecycle::worker_start(&env.engine, start_input).unwrap()
    });
    assert_eq!(receipt.state, "failed", "{receipt:?}");
    assert_eq!(prompts(&env), 0);
    let row = dispatch_row(&env, &receipt.dispatch_id);
    assert_eq!(row.status, "failed");
    assert_eq!(row.termination_reason.as_deref(), Some("canceled"));
    assert_eq!(row.failure_count, 1, "the stop counted once");
    assert_eq!(worker_row(&env, &receipt.dispatch_id).state, "stopped");
}

// 2. The splash animation is not a person typing.

fn codex_at(env: &TestEnv, screen: &str) -> String {
    env.herdr.add_pane("pane_c", "term_c", "ws_fake");
    env.herdr.set_screen("pane_c", screen);
    env.herdr.set_agent(
        "cx",
        AgentInfo {
            name: "cx".into(),
            kind: "codex".into(),
            pane_id: "pane_c".into(),
            pid: 7,
            status: AgentStatus::Idle,
            session_id: None,
            session_path: None,
            needs_input: Vec::new(),
            observed_at: chrono::Utc::now(),
        },
    );
    "pane_c".into()
}

fn nudge(env: &TestEnv, pane: &str) -> InputOutcome {
    safe_input::prompt_or_paste(&env.engine, "cx", pane, "hello", None, Patience::Nudge)
        .unwrap()
        .0
}

#[test]
fn codex_splash_glyphs_are_not_typing() {
    let (env, _) = seeded();
    let screen = format!("  >_ OpenAI Codex (v0.162.1)\n\n{SPLASH}\n");
    let pane = codex_at(&env, &screen);
    assert_eq!(nudge(&env, &pane), InputOutcome::Delivered);
    // Spinner glyphs alone are the same.
    env.herdr.set_screen(&pane, "› ✻ ✶  ◐\n");
    assert_eq!(nudge(&env, &pane), InputOutcome::Delivered);
    // Braille beside real text is still a draft.
    env.herdr.set_screen(&pane, "› ⠈ fix the bug\n");
    assert!(matches!(nudge(&env, &pane), InputOutcome::Skipped(_)));
}

#[test]
fn typing_is_two_reads_of_the_same_draft_300_ms_apart() {
    let (env, _) = seeded();
    let pane = codex_at(&env, "› \n");
    // Text that is gone or replaced on the second read was never a draft.
    env.herdr
        .script_screens(&pane, &["› Booting\n", "› Loading\n"]);
    assert_eq!(nudge(&env, &pane), InputOutcome::Delivered);
    env.herdr.script_screens(&pane, &["› Booting\n", "› \n"]);
    assert_eq!(nudge(&env, &pane), InputOutcome::Delivered);
    // A draft that holds, or grows under the person's hands, is typing.
    for second in ["› fix the\n", "› fix the bug\n"] {
        env.herdr.script_screens(&pane, &["› fix the\n", second]);
        let started = std::time::Instant::now();
        assert!(matches!(nudge(&env, &pane), InputOutcome::Skipped(_)));
        assert!(started.elapsed() >= Duration::from_millis(300));
    }
}

// 3. The new shell.

#[test]
fn pods_new_shells_never_ask_to_update_themselves() {
    let (env, run) = seeded();
    let env_calls = |label: &str, call: &str| {
        let calls = env.herdr.calls();
        for key in ["DISABLE_AUTO_UPDATE=true", "DISABLE_UPDATE_PROMPT=true"] {
            let wanted = format!("{call}:{label}:{key}");
            assert!(calls.contains(&wanted), "{wanted} not in {calls:?}");
        }
    };
    start(&env, &run, "codex");
    env_calls("codex · do work", "tab_env");
    // A plain folder's new workspace.
    let mut plain = input(&env, &run, "codex");
    plain.worktree = Worktree::Path(folder(&env, "monaco"));
    lifecycle::worker_start(&env.engine, plain).unwrap();
    env_calls("monaco", "workspace_env");
}

/// oh-my-zsh's question, as `tools/check_for_upgrade.sh` prints it. It reads
/// one key.
const OMZ_QUESTION: &str =
    "Last login: Wed Nov 11 09:00:00 on ttys004\n[oh-my-zsh] Would you like to update? [Y/n] ";

/// herdr's `worktree.create` takes no environment, so the shell it opens can
/// still ask. pod declines, and only that question.
#[test]
fn a_shell_herdr_opened_has_its_update_question_declined_before_the_agent() {
    let (env, run) = seeded();
    let repo = env.tmp.path().join("api");
    git_repo(&repo);
    let after = format!("{OMZ_QUESTION}n\n➜  api ");
    env.herdr
        .script_screens("*", &[OMZ_QUESTION, OMZ_QUESTION, &after, &after]);
    let mut child = input(&env, &run, "codex");
    child.worktree = Worktree::NewChild;
    child.name = Some("limiter".into());
    child.repo = Some(format!("path:{}", repo.display()));
    child.timeout_ms = Some(5_000);
    let receipt = lifecycle::worker_start(&env.engine, child).unwrap();
    assert_eq!(receipt.state, "ready", "{receipt:?}");
    assert_eq!(
        env.herdr.sent_texts().iter().filter(|t| *t == "n").count(),
        1,
        "declined once: {:?}",
        env.herdr.sent_texts()
    );
    let calls = env.herdr.calls();
    let at = |prefix: &str| calls.iter().position(|c| c.starts_with(prefix)).unwrap();
    let declined = at("pane_send_text:");
    assert!(calls[declined + 1].ends_with(":Enter"), "{calls:?}");
    assert!(declined < at("agent_start:"), "{calls:?}");
}

#[test]
fn no_other_question_in_a_new_shell_is_ever_answered() {
    for screen in [
        "Would you like to update? [Y/n] ",
        "[oh-my-zsh] You can update manually by running `omz update`\n➜  api ",
        "[oh-my-zsh] Would you like to update? [Y/n] n\n➜  api ",
        "Password: ",
        "Do you trust this folder? [y/N] ",
    ] {
        let (env, run) = seeded();
        env.herdr.script_screens("*", &[screen, screen, screen]);
        let mut start_input = input(&env, &run, "codex");
        start_input.timeout_ms = Some(1_000);
        lifecycle::worker_start(&env.engine, start_input).unwrap();
        assert!(
            !env.herdr.sent_texts().iter().any(|t| t == "n"),
            "{screen:?}"
        );
    }
}

#[test]
fn the_agent_starts_only_at_a_quiet_prompt() {
    let (env, run) = seeded();
    env.herdr
        .script_screens("*", &["loading", "loading oh-my-zsh", "$ ", "$ "]);
    let mut start_input = input(&env, &run, "codex");
    start_input.timeout_ms = Some(5_000);
    lifecycle::worker_start(&env.engine, start_input).unwrap();
    let calls = env.herdr.calls();
    let started = calls
        .iter()
        .position(|c| c.starts_with("agent_start:"))
        .unwrap();
    let reads = calls[..started]
        .iter()
        .filter(|c| c.starts_with("pane_read:"))
        .count();
    assert!(reads >= 4, "{calls:?}");
}

#[test]
fn an_eaten_command_fails_with_the_shells_own_line() {
    let (env, run) = seeded();
    env.herdr
        .fail_agent_start("timed out waiting for agent startup");
    env.herdr.show_on_start_failure(
        "➜  api laude --session-id 1\nzsh: command not found: laude\n➜  api",
    );
    let receipt = start(&env, &run, "claude");
    assert_eq!(receipt.failed_stage.as_deref(), Some("agent"));
    let wanted = "agent command not found: zsh: command not found: laude";
    assert_eq!(receipt.last_error.as_deref(), Some(wanted));
    assert_eq!(
        dispatch_row(&env, &receipt.dispatch_id)
            .last_failure
            .as_deref(),
        Some(wanted)
    );
    let mail = escalation(&env, &run, "Launch failed: claude");
    assert!(mail.body.unwrap().contains(wanted));
}

#[test]
fn every_failed_start_stores_a_reason_and_tells_the_coordinator() {
    let (env, run) = seeded();
    env.herdr.fail_agent_start("");
    let receipt = start(&env, &run, "codex");
    assert_eq!(receipt.state, "failed");
    let row = dispatch_row(&env, &receipt.dispatch_id);
    assert!(!row.last_failure.unwrap().trim().is_empty());
    let mail = escalation(&env, &run, "Launch failed: codex");
    assert_eq!(
        mail.payload.unwrap()["dispatch_id"],
        receipt.dispatch_id.to_string()
    );
    assert_eq!(mail.from_handle, "pod");
}

// 4. `--worktree path:`.

#[test]
fn a_missing_path_or_a_file_is_refused_before_anything_is_created() {
    let (env, run) = seeded();
    let file = env.tmp.path().join("notes.txt");
    std::fs::write(&file, "x").unwrap();
    for path in [env.tmp.path().join("nowhere"), file] {
        let mut start_input = input(&env, &run, "codex");
        start_input.task = None;
        start_input.spec = Some("new work".into());
        start_input.worktree = Worktree::Path(path.clone());
        let before = env
            .engine
            .store
            .read(|tx| tasks::list_by_run(tx, &run, None))
            .unwrap()
            .len();
        let error = lifecycle::worker_start(&env.engine, start_input).unwrap_err();
        assert_eq!(error.code, ErrorCode::Usage, "{error:?}");
        assert!(
            error.message.contains(&path.display().to_string()),
            "{error:?}"
        );
        assert!(
            error
                .next_steps
                .iter()
                .any(|s| s.contains("pod worker-start")),
            "{error:?}"
        );
        let after = env
            .engine
            .store
            .read(|tx| tasks::list_by_run(tx, &run, None))
            .unwrap()
            .len();
        assert_eq!(before, after, "no Task was created");
    }
    assert!(
        !env.herdr
            .calls()
            .iter()
            .any(|c| c.starts_with("tab_create"))
    );
}

#[test]
fn a_plain_folder_is_placed_when_herdr_says_not_a_git_work_tree() {
    let (env, run) = seeded();
    env.herdr
        .fail_worktree_list("Herdr worktree actions require a path inside a Git work tree");
    let mut start_input = input(&env, &run, "codex");
    start_input.worktree = Worktree::Path(folder(&env, "mac-vm-poc"));
    let receipt = lifecycle::worker_start(&env.engine, start_input).unwrap();
    assert_eq!(receipt.state, "ready", "{receipt:?}");
}

#[test]
fn a_placement_failure_stores_a_reason_and_tells_the_coordinator() {
    let (env, run) = seeded();
    env.herdr.fail_worktree_list("herdr exploded");
    let mut start_input = input(&env, &run, "codex");
    start_input.worktree = Worktree::Path(folder(&env, "api"));
    let receipt = lifecycle::worker_start(&env.engine, start_input).unwrap();
    assert_eq!(receipt.failed_stage.as_deref(), Some("placement"));
    let mail = escalation(&env, &run, "Launch failed: codex-api");
    assert!(mail.body.unwrap().contains("herdr exploded"));
}

// 5. Re-dispatch and shared worktrees.

#[test]
fn terminal_busy_names_the_active_dispatch_and_how_to_stop_it() {
    let (env, run) = seeded();
    let first = start(&env, &run, "codex");
    let error = lifecycle::worker_start(&env.engine, reuse(&env, &run, "codex")).unwrap_err();
    assert_eq!(error.code, ErrorCode::TerminalBusy);
    for part in [
        first.dispatch_id.as_str(),
        "codex",
        "dispatched",
        "started",
        "ago",
    ] {
        assert!(error.message.contains(part), "{part}: {}", error.message);
    }
    let stop = format!("pod worker-stop --dispatch {}", first.dispatch_id);
    assert!(
        error.next_steps.iter().any(|s| s.contains(&stop)),
        "{error:?}"
    );
}

#[test]
fn a_second_worker_in_a_busy_worktree_is_refused_unless_allowed() {
    let (env, run) = seeded();
    let tree = folder(&env, "tree");
    let at = |env: &TestEnv| {
        let mut start_input = input(env, &run, "codex");
        start_input.worktree = Worktree::Path(tree.clone());
        start_input
    };
    let first = lifecycle::worker_start(&env.engine, at(&env)).unwrap();
    let before = env.herdr.calls().len();
    let error = lifecycle::worker_start(&env.engine, at(&env)).unwrap_err();
    assert_eq!(error.code, ErrorCode::WorktreeBusy, "{error:?}");
    assert!(error.message.contains(first.dispatch_id.as_str()));
    let hints = error.next_steps.join("\n");
    assert!(hints.contains("--allow-shared-worktree"), "{hints}");
    assert!(
        hints.contains(&format!("pod worker-stop --dispatch {}", first.dispatch_id)),
        "{hints}"
    );
    assert!(
        !env.herdr.calls()[before..]
            .iter()
            .any(|c| c.starts_with("tab_create"))
    );
    let mut allowed = at(&env);
    allowed.allow_shared_worktree = true;
    let second = lifecycle::worker_start(&env.engine, allowed).unwrap();
    assert_eq!(second.state, "ready");
    settle(&env, &first.dispatch_id);
    settle(&env, &second.dispatch_id);
    let third = lifecycle::worker_start(&env.engine, at(&env)).unwrap();
    assert_eq!(third.state, "ready");
    // The coordinator's own folder is shared by design.
    start(&env, &run, "codex");
    start(&env, &run, "codex");
}

#[test]
fn a_terminal_is_found_by_handle_terminal_id_or_pane_id() {
    let (env, run) = seeded();
    let first = start(&env, &run, "codex");
    let row = worker_row(&env, &first.dispatch_id);
    let mut previous = first.dispatch_id.clone();
    for target in [
        row.terminal_id.clone().unwrap(),
        row.pane_id.clone().unwrap(),
        "codex".into(),
    ] {
        settle(&env, &previous);
        let receipt = lifecycle::worker_start(&env.engine, reuse(&env, &run, &target)).unwrap();
        assert_eq!(receipt.state, "ready", "{target}: {receipt:?}");
        assert_eq!(receipt.handle, "codex", "{target}");
        previous = receipt.dispatch_id;
    }
    let error = lifecycle::worker_start(&env.engine, reuse(&env, &run, "term_nope")).unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownAgent);
}

/// A reused terminal's brief goes through the same idle wait and transcript
/// proof as a fresh launch.
#[test]
fn a_re_dispatch_waits_for_idle_and_proves_the_brief() {
    let (mut env, run) = seeded();
    env.engine.ready_wait = Duration::from_secs(5);
    let transcript = env.tmp.path().join("session.jsonl");
    std::fs::write(&transcript, "").unwrap();
    env.herdr
        .report_agent_session(Some("s-1"), Some(&transcript));
    env.herdr.set_transcript_echo(true);
    let first = start(&env, &run, "claude");
    settle(&env, &first.dispatch_id);
    env.herdr.set_transcript_echo(false);
    env.herdr
        .script_agent_status("claude", AgentStatus::Working);
    env.herdr
        .script_agent_status("claude", AgentStatus::Working);
    env.herdr
        .script_agent_status("claude", AgentStatus::Working);
    env.herdr.script_agent_status("claude", AgentStatus::Idle);
    let receipt = lifecycle::worker_start(&env.engine, reuse(&env, &run, "claude")).unwrap();
    assert_eq!(
        receipt.outcome.as_deref(),
        Some("dispatched_unobserved"),
        "no user turn for the new brief: {receipt:?}"
    );
    let effects: Vec<String> =
        serde_json::from_value(worker_row(&env, &receipt.dispatch_id).effects.unwrap()).unwrap();
    let waited = effects
        .iter()
        .find_map(|e| e.strip_prefix("preamble_waited_ms:"))
        .expect("the wait is recorded");
    assert!(waited.parse::<u64>().unwrap() >= 400, "{waited}");
}

// 6. `worker-restart`.

#[test]
fn restart_stops_the_worker_and_starts_the_same_launch_in_the_same_folder() {
    let (env, run) = seeded();
    let tree = folder(&env, "tree");
    let mut first_input = input(&env, &run, "codex");
    first_input.worktree = Worktree::Path(tree.clone());
    first_input.model = Some("gpt-x".into());
    first_input.effort = Some("high".into());
    first_input.fast = true;
    first_input.yolo = true;
    let task = first_input.task.clone().unwrap();
    let first = lifecycle::worker_start(&env.engine, first_input).unwrap();
    let first_argv = env.herdr.agent_start_argv().pop().unwrap();
    let first_pane = worker_row(&env, &first.dispatch_id).pane_id.unwrap();

    let second = lifecycle::restart(&env.engine, &first.dispatch_id, None).unwrap();
    assert_eq!(second.state, "ready", "{second:?}");
    assert_eq!(second.handle, format!("{}-r1", first.handle));
    assert_ne!(second.dispatch_id, first.dispatch_id);
    assert_eq!(second.task_id, task);
    assert_eq!(env.herdr.agent_start_argv().pop().unwrap(), first_argv);
    let old = dispatch_row(&env, &first.dispatch_id);
    assert_eq!(old.status, "failed");
    assert_eq!(old.termination_reason.as_deref(), Some("superseded"));
    assert_eq!(old.failure_count, 0, "a restart is not a failure");
    assert!(
        env.herdr
            .calls()
            .contains(&format!("pane_close:{first_pane}"))
    );
    let row = worker_row(&env, &second.dispatch_id);
    assert_eq!(row.worktree_path.as_deref(), tree.to_str());
    assert_ne!(row.pane_id.as_deref(), Some(first_pane.as_str()));
    assert_eq!(
        dispatch_row(&env, &second.dispatch_id).retry_of_dispatch_id,
        Some(first.dispatch_id.clone())
    );

    let third = lifecycle::restart(&env.engine, &second.dispatch_id, None).unwrap();
    assert_eq!(third.handle, format!("{}-r2", first.handle));
}

#[test]
fn restart_takes_a_new_handle_and_works_after_a_failed_launch() {
    let (env, run) = seeded();
    env.herdr.block_next_launch(UPDATE_MENU, None);
    env.herdr.script_agent_status("codex", AgentStatus::Blocked);
    let first = start(&env, &run, "codex");
    assert_eq!(first.state, "failed");
    let second = lifecycle::restart(&env.engine, &first.dispatch_id, Some("fresh")).unwrap();
    assert_eq!(second.state, "ready", "{second:?}");
    assert_eq!(second.handle, "fresh");
}

#[test]
fn restart_refuses_a_completed_dispatch_and_changes_nothing() {
    let (env, run) = seeded();
    let first = start(&env, &run, "codex");
    settle(&env, &first.dispatch_id);
    let before = env.herdr.calls().len();
    let error = lifecycle::restart(&env.engine, &first.dispatch_id, None).unwrap_err();
    assert!(error.message.contains("completed"), "{error:?}");
    assert!(
        error
            .next_steps
            .iter()
            .any(|s| s.contains("pod worker-start")),
        "{error:?}"
    );
    assert!(
        !env.herdr.calls()[before..]
            .iter()
            .any(|c| c.starts_with("pane_close") || c.starts_with("tab_create"))
    );
}

/// A restart is the coordinator replacing a worker, not the Task failing, so
/// it never feeds the circuit breaker.
#[test]
fn restarts_never_count_against_the_breaker() {
    let (env, run) = seeded();
    let mut latest = start(&env, &run, "codex");
    for _ in 0..4 {
        let next = lifecycle::restart(&env.engine, &latest.dispatch_id, None).unwrap();
        assert_eq!(next.state, "ready", "{next:?}");
        let old = dispatch_row(&env, &latest.dispatch_id);
        assert_eq!(old.status, "failed");
        assert_eq!(old.termination_reason.as_deref(), Some("superseded"));
        assert_eq!(old.failure_count, 0);
        latest = next;
    }
    assert_eq!(dispatch_row(&env, &latest.dispatch_id).failure_count, 0);
    // A real stop still counts, and a restart carries that count on.
    lifecycle::stop(&env.engine, &latest.dispatch_id).unwrap();
    assert_eq!(dispatch_row(&env, &latest.dispatch_id).failure_count, 1);
    let again = lifecycle::restart(&env.engine, &latest.dispatch_id, None).unwrap();
    assert_eq!(dispatch_row(&env, &again.dispatch_id).failure_count, 1);
}

#[test]
fn restart_still_refuses_a_task_whose_breaker_is_open() {
    let (env, run) = seeded();
    let mut input = input(&env, &run, "codex");
    let task = input.task.clone().unwrap();
    let mut latest = lifecycle::worker_start(&env.engine, input.clone()).unwrap();
    lifecycle::stop(&env.engine, &latest.dispatch_id).unwrap();
    for _ in 0..2 {
        input.task = Some(task.clone());
        latest = lifecycle::worker_start(&env.engine, input.clone()).unwrap();
        lifecycle::stop(&env.engine, &latest.dispatch_id).unwrap();
    }
    assert_eq!(
        dispatch_row(&env, &latest.dispatch_id).status,
        "circuit_broken"
    );
    let error = lifecycle::restart(&env.engine, &latest.dispatch_id, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::TaskNotStartable, "{error:?}");
}

/// Two earlier failures no longer stop a restart: it adds none.
#[test]
fn restart_works_with_two_failures_already_counted() {
    let (env, run) = seeded();
    let mut input = input(&env, &run, "codex");
    let first = lifecycle::worker_start(&env.engine, input.clone()).unwrap();
    lifecycle::stop(&env.engine, &first.dispatch_id).unwrap();
    input.task = Some(first.task_id.clone());
    let second = lifecycle::worker_start(&env.engine, input.clone()).unwrap();
    lifecycle::stop(&env.engine, &second.dispatch_id).unwrap();
    input.task = Some(first.task_id.clone());
    let third = lifecycle::worker_start(&env.engine, input).unwrap();
    let fourth = lifecycle::restart(&env.engine, &third.dispatch_id, None).unwrap();
    assert_eq!(fourth.state, "ready", "{fourth:?}");
    assert_eq!(dispatch_row(&env, &fourth.dispatch_id).failure_count, 2);
}

#[test]
fn restart_of_a_reused_terminal_launches_what_first_filled_the_pane() {
    let (env, run) = seeded();
    let mut first_input = input(&env, &run, "codex");
    first_input.yolo = true;
    let first = lifecycle::worker_start(&env.engine, first_input).unwrap();
    let argv = env.herdr.agent_start_argv().pop().unwrap();
    settle(&env, &first.dispatch_id);
    let reused = lifecycle::worker_start(&env.engine, reuse(&env, &run, "codex")).unwrap();
    let restarted = lifecycle::restart(&env.engine, &reused.dispatch_id, None).unwrap();
    assert_eq!(restarted.state, "ready", "{restarted:?}");
    assert_eq!(env.herdr.agent_start_argv().pop().unwrap(), argv);
}

#[test]
fn restart_refuses_before_stopping_when_the_new_start_would_be_refused() {
    let (mut env, run) = seeded();
    let first = start(&env, &run, "codex");
    let other = start(&env, &run, "claude");
    // A handle another live agent holds.
    let error =
        lifecycle::restart(&env.engine, &first.dispatch_id, Some(&other.handle)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Usage, "{error:?}");
    assert!(
        error
            .next_steps
            .iter()
            .any(|s| s.contains("pod worker-restart --dispatch")),
        "{error:?}"
    );
    assert_eq!(dispatch_row(&env, &first.dispatch_id).status, "dispatched");
    // A cap the old worker does not account for.
    env.engine.config.limits.max_active_workers = Some(1);
    let error = lifecycle::restart(&env.engine, &first.dispatch_id, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitReached, "{error:?}");
    assert_eq!(dispatch_row(&env, &first.dispatch_id).status, "dispatched");
    // The worker being replaced does not count against the cap.
    env.engine.config.limits.max_active_workers = Some(2);
    let second = lifecycle::restart(&env.engine, &first.dispatch_id, None).unwrap();
    assert_eq!(second.state, "ready", "{second:?}");
}

#[test]
fn the_worker_restart_command_prints_the_new_dispatch() {
    let env = TestEnv::new();
    let json = |args: &[&str]| -> serde_json::Value {
        let output = env
            .pod(Some("term-cli"))
            .current_dir(env.tmp.path())
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "{args:?}: {error}: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        })
    };
    json(&["run-create", "--objective", "cli"]);
    let first = json(&["worker-start", "--spec", "work", "--agent", "codex"]);
    let old = first["dispatchId"].as_str().unwrap();
    let second = json(&["worker-restart", "--dispatch", old, "--handle", "again"]);
    assert_eq!(second["restartedFrom"], old, "{second}");
    assert_ne!(second["dispatchId"], old, "{second}");
    assert_eq!(second["handle"], "again", "{second}");
    assert_eq!(second["taskId"], first["taskId"], "{second}");
}

/// A worker may not start workers, so its restart must not stop one first.
#[test]
fn restart_by_a_worker_stops_nothing() {
    let (mut env, run) = seeded();
    let first = start(&env, &run, "codex");
    let second = start(&env, &run, "codex");
    let row = worker_row(&env, &second.dispatch_id);
    env.as_caller(row.terminal_id.as_deref().unwrap(), 4242);
    let error = lifecycle::restart(&env.engine, &first.dispatch_id, None).unwrap_err();
    assert_eq!(
        error.code,
        ErrorCode::NestedWorkerDepthExceeded,
        "{error:?}"
    );
    assert_eq!(dispatch_row(&env, &first.dispatch_id).status, "dispatched");
}

/// herdr forgets a finished agent's name; the coordinator still knows the
/// worker by it.
#[test]
fn a_handle_herdr_dropped_is_found_through_the_store() {
    let (env, run) = seeded();
    let first = start(&env, &run, "codex");
    settle(&env, &first.dispatch_id);
    let mut agent = env
        .engine
        .herdr
        .agent_get("codex")
        .unwrap()
        .expect("the worker's agent");
    env.herdr.remove_agent("codex");
    agent.name = String::new();
    env.herdr.set_agent("unnamed", agent);
    let receipt = lifecycle::worker_start(&env.engine, reuse(&env, &run, "codex")).unwrap();
    assert_eq!(receipt.handle, "codex", "{receipt:?}");
    assert_eq!(receipt.state, "ready", "{receipt:?}");
    assert!(
        brief_of(&env.herdr.submissions().pop().unwrap().1).contains("do work"),
        "{receipt:?}"
    );
}

// 7. A `worker-start` killed while it waits (a coordinator's tool timeout).

/// Runs `pod worker-start` as its own process against a launch that stops at a
/// prompt, and kills it once it is waiting for a person.
fn killed_start(env: &TestEnv) -> (RunId, dispatches::DispatchRow) {
    let command = |args: &[&str]| {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("pod"));
        command
            .env_clear()
            .env("HOME", env.tmp.path())
            .env("POD_STATE_DIR", env.tmp.path().join("state"))
            .env("HERDR_SOCKET_PATH", "/tmp/herdr/test.sock")
            .env("POD_FAKE_HERDR", "1")
            .envs(support::fake_caller_env("term-cli"))
            .current_dir(env.tmp.path())
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        command
    };
    assert!(
        command(&["run-create", "--objective", "killed"])
            .status()
            .unwrap()
            .success()
    );
    let mut child = command(&["worker-start", "--spec", "work", "--agent", "codex"])
        .env("POD_FAKE_LAUNCH_PROMPT", UPDATE_MENU)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let row = loop {
        let waiting = env
            .engine
            .store
            .read(dispatches::list_active)
            .unwrap()
            .into_iter()
            .find(|row| {
                mail(env, &row.run_id)
                    .iter()
                    .any(|m| m.subject.starts_with("Blocked on a prompt"))
            });
        if let Some(row) = waiting {
            break row;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the start never reached its prompt"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(dispatch_row(env, &row.id).status, "pending");
    // The worker pane outlives the killed command, as it does in herdr.
    let worker = worker_row(env, &row.id);
    env.herdr.add_pane(
        worker.pane_id.as_deref().unwrap(),
        worker.terminal_id.as_deref().unwrap(),
        "ws_fake",
    );
    (row.run_id.clone(), row)
}

fn assert_failed_as_killed(env: &TestEnv, run: &RunId, row: &dispatches::DispatchRow) {
    let ended = dispatch_row(env, &row.id);
    assert_eq!(ended.status, "failed");
    let reason = ended.last_failure.unwrap();
    assert!(
        reason.contains("ended before the start finished"),
        "{reason}"
    );
    assert_eq!(ended.failure_count, 1);
    let worker = worker_row(env, &row.id);
    assert_eq!(worker.state, "failed");
    assert_eq!(worker.terminal_state, "reclaimable");
    let failed = escalation(env, run, "Launch failed: codex");
    assert!(
        failed
            .body
            .unwrap()
            .contains("ended before the start finished")
    );
    assert!(
        failed
            .recommendation
            .unwrap()
            .contains(&format!("pod worker-restart --dispatch {}", row.id))
    );
    let task = env
        .engine
        .store
        .read(|tx| pod::store::rows::tasks::get(tx, &row.task_id))
        .unwrap()
        .unwrap();
    assert_eq!(task.status, "ready");
}

#[test]
fn a_start_killed_during_the_prompt_wait_is_failed_by_the_next_tick() {
    let env = TestEnv::new();
    let (run, row) = killed_start(&env);
    wake::tick(&env.engine, &run, wake::Trigger::WaitTick).unwrap();
    assert_failed_as_killed(&env, &run, &row);
    // Once only.
    wake::tick(&env.engine, &run, wake::Trigger::WaitTick).unwrap();
    let launches = mail(&env, &run)
        .iter()
        .filter(|m| m.subject.starts_with("Launch failed"))
        .count();
    assert_eq!(launches, 1);
}

#[test]
fn a_start_killed_during_the_prompt_wait_is_failed_by_the_bar_tick_and_reconcile() {
    // The bar tick visits Runs with `dispatched` work; this Run has none.
    let env = TestEnv::new();
    let (run, row) = killed_start(&env);
    wake::tick_all(&env.engine, wake::Trigger::BarTick).unwrap();
    assert_failed_as_killed(&env, &run, &row);

    let env = TestEnv::new();
    let (run, row) = killed_start(&env);
    reconcile::startup(&env.engine).unwrap();
    assert_failed_as_killed(&env, &run, &row);
}

#[test]
fn a_tick_leaves_a_start_that_is_still_running_alone() {
    let (mut env, run) = seeded();
    env.engine.config.defaults.launch_prompt_wait_ms = 10_000;
    env.herdr.block_next_launch(UPDATE_MENU, None);
    env.herdr.script_agent_status("codex", AgentStatus::Blocked);
    let other = env.second_engine();
    let start_input = input(&env, &run, "codex");
    let task = start_input.task.clone().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let row = loop {
                let waiting = other
                    .store
                    .read(|tx| dispatches::list_by_task(tx, &task))
                    .unwrap()
                    .into_iter()
                    .find(|row| row.assignee_pid.is_some());
                if let Some(row) = waiting {
                    break row;
                }
                assert!(std::time::Instant::now() < deadline, "no pending Dispatch");
                std::thread::sleep(Duration::from_millis(20));
            };
            wake::tick(&other, &run, wake::Trigger::WaitTick).unwrap();
            let status = other
                .store
                .read(|tx| dispatches::get(tx, &row.id))
                .unwrap()
                .unwrap()
                .status;
            assert_eq!(status, "pending");
            lifecycle::stop(&other, &row.id).unwrap();
        });
        lifecycle::worker_start(&env.engine, start_input).unwrap()
    });
}

/// The retry a coordinator makes first must not be refused for the dead row.
#[test]
fn starting_the_task_again_clears_a_killed_start_first() {
    let env = TestEnv::new();
    let (_, row) = killed_start(&env);
    let again = env
        .pod(Some("term-cli"))
        .current_dir(env.tmp.path())
        .args([
            "worker-start",
            "--task",
            row.task_id.as_str(),
            "--agent",
            "codex",
            "--json",
        ])
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(value["state"], "ready", "{value}");
    assert_eq!(dispatch_row(&env, &row.id).status, "failed");
}

#[test]
fn a_finished_start_leaves_no_start_lock_behind() {
    let (env, run) = seeded();
    start(&env, &run, "codex");
    env.herdr.fail_agent_start("agent command not found");
    start(&env, &run, "claude");
    let left: Vec<String> = std::fs::read_dir(&env.engine.paths.state_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("start-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

// 8. A shell that is still echoing a long line (herdr 0.9.4, `pod board`).

#[test]
fn a_command_the_shell_is_still_echoing_is_waited_for_then_entered() {
    let (env, _) = seeded();
    env.herdr.add_pane("pane_s", "term_s", "ws_fake");
    let command = "'/usr/local/bin/dagr' view '/a/long/path/to/run.json'";
    let half = "% '/usr/local/bin/da".to_owned();
    let whole = format!("% {command}");
    env.herdr.script_screens("pane_s", &[&half, &half, &whole]);
    let outcome = safe_input::type_command(env.engine.herdr.as_ref(), "pane_s", command).unwrap();
    assert_eq!(outcome, InputOutcome::Delivered);
    assert!(
        env.herdr
            .calls()
            .iter()
            .any(|call| call.starts_with("pane_send_keys:pane_s")),
        "{:?}",
        env.herdr.calls()
    );
}
