//! A restarted coordinator rebinds its Run with `run-use`: its handle stays
//! the one the workers' briefs name, and every "no Run is bound" refusal says
//! how to rebind.

mod support;

use pod::ErrorCode;
use pod::engine::lifecycle::{self, Setup, StartInput, StartReceipt, Worktree};
use pod::engine::messages::{self, SendInput};
use pod::engine::{deliveries, questions, runs, tasks};
use pod::ids::RunId;
use pod::store::rows::workers;
use support::TestEnv;

const FIRST: &str = "term-a";
const SECOND: &str = "term-b";

fn seeded() -> (TestEnv, RunId) {
    let mut env = TestEnv::new();
    env.as_caller(FIRST, 42);
    let caller = env.engine.caller.clone().unwrap();
    let run = env
        .engine
        .store
        .tx(|tx| {
            runs::create(
                tx,
                env.engine.clock.now(),
                "ship the importer and everything around it",
                &caller,
                env.tmp.path(),
            )
        })
        .unwrap();
    (env, run.id)
}

fn start(env: &mut TestEnv, run: &RunId, handle: &str) -> (StartReceipt, String) {
    let task = env
        .engine
        .store
        .tx(|tx| {
            tasks::create(
                tx,
                env.engine.clock.now(),
                run,
                "work",
                None,
                None,
                &[],
                None,
                FIRST,
            )
        })
        .unwrap();
    let receipt = lifecycle::worker_start(
        &env.engine,
        StartInput {
            task: Some(task.id),
            spec: None,
            agent: Some("codex".into()),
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
            allow_shared_worktree: false,
            task_title: None,
            deps: Vec::new(),
            parent: None,
            retry_of: None,
            timeout_ms: Some(100),
            run: Some(run.clone()),
            handle: Some(handle.into()),
        },
    )
    .unwrap();
    let terminal = env
        .engine
        .store
        .read(|tx| workers::get(tx, &receipt.dispatch_id))
        .unwrap()
        .unwrap()
        .terminal_id
        .unwrap();
    (receipt, terminal)
}

fn rebind(env: &mut TestEnv, run: &RunId) {
    env.as_caller(SECOND, 43);
    let caller = env.engine.caller.clone().unwrap();
    env.engine
        .store
        .tx(|tx| runs::use_run(tx, env.engine.clock.now(), run, &caller))
        .unwrap();
}

fn note(to: Option<&str>) -> SendInput {
    SendInput {
        to: to.map(str::to_owned),
        subject: "rebase before you push".into(),
        body: None,
        r#type: "status".into(),
        priority: "normal".into(),
        thread_id: None,
        payload: None,
        task_id: None,
        dispatch_id: None,
        outcome: None,
        reason: None,
        reason_target: None,
        files_modified: Vec::new(),
        report_path: None,
        phase: None,
        evidence: None,
        recommendation: None,
        from: None,
    }
}

#[test]
fn a_rebound_coordinator_keeps_the_handle_the_workers_know() {
    let (mut env, run) = seeded();
    let (receipt, terminal) = start(&mut env, &run, "importer");
    env.as_caller(&terminal, std::process::id());
    let (question, _) = questions::ask_store(&env.engine, "which?", &[], None).unwrap();

    rebind(&mut env, &run);
    messages::send(&env.engine, note(Some("importer"))).unwrap();
    questions::reply(&env.engine, &question, "the second").unwrap();

    env.as_caller(&terminal, std::process::id());
    let mail = deliveries::worker_check(&env.engine, "importer").unwrap();
    let senders: Vec<_> = mail.iter().map(|row| row.from_handle.as_str()).collect();
    assert_eq!(senders, [FIRST, FIRST], "{mail:?}");
    let brief = std::fs::read_to_string(lifecycle::brief_path(
        &env.engine.paths,
        &run,
        &receipt.dispatch_id,
    ))
    .unwrap();
    assert!(
        brief.contains(&format!("Your coordinator's handle is: {FIRST}")),
        "{brief}"
    );

    // A worker started after the rebind is told the same handle.
    env.as_caller(SECOND, 43);
    let (later, _) = start(&mut env, &run, "later");
    let brief = std::fs::read_to_string(lifecycle::brief_path(
        &env.engine.paths,
        &run,
        &later.dispatch_id,
    ))
    .unwrap();
    assert!(
        brief.contains(&format!("Your coordinator's handle is: {FIRST}")),
        "{brief}"
    );
}

fn assert_names_run_use(steps: &[String], run: &RunId) {
    let steps = steps.join("\n");
    assert!(
        steps.contains(&format!("pod run-use --id {run}")),
        "{steps}"
    );
    assert!(steps.contains("ship the importer"), "{steps}");
    assert!(steps.contains("last update 20"), "{steps}");
}

#[test]
fn every_unbound_refusal_names_run_use_with_the_live_runs() {
    let (mut env, run) = seeded();
    start(&mut env, &run, "importer");
    env.as_caller("term-new", 44);

    let send = messages::send(&env.engine, note(Some("importer"))).unwrap_err();
    assert_eq!(send.code, ErrorCode::InvalidRecipient);
    assert_names_run_use(&send.next_steps, &run);

    let mailbox = messages::mailbox_for(&env.engine, None).unwrap_err();
    assert_names_run_use(&mailbox.next_steps, &run);

    let gc = lifecycle::gc(&env.engine, None, false, false).unwrap_err();
    assert_names_run_use(&gc.next_steps, &run);

    let mut spec_start = StartInput {
        task: None,
        spec: Some("more".into()),
        agent: Some("codex".into()),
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
        allow_shared_worktree: false,
        task_title: None,
        deps: Vec::new(),
        parent: None,
        retry_of: None,
        timeout_ms: Some(100),
        run: None,
        handle: None,
    };
    spec_start.handle = Some("other".into());
    let start = lifecycle::worker_start(&env.engine, spec_start).unwrap_err();
    assert_names_run_use(&start.next_steps, &run);

    let command = env
        .pod(Some("term-new"))
        .args(["task-list", "--json"])
        .assert()
        .failure();
    let output = String::from_utf8_lossy(&command.get_output().stdout).into_owned()
        + &String::from_utf8_lossy(&command.get_output().stderr);
    assert!(
        output.contains(&format!("pod run-use --id {run}")),
        "{output}"
    );

    // The command the hint names is real, and ends the refusals.
    env.pod(Some("term-new"))
        .args(["run-use", "--id", run.as_str()])
        .assert()
        .success();
    env.pod(Some("term-new"))
        .args(["task-list", "--json"])
        .assert()
        .success();
}

#[test]
fn only_runs_with_live_workers_are_offered() {
    let (mut env, run) = seeded();
    env.as_caller("term-new", 44);
    let error = messages::send(&env.engine, note(Some("importer"))).unwrap_err();
    let steps = error.next_steps.join("\n");
    assert!(!steps.contains(run.as_str()), "{steps}");
    assert!(steps.contains("pod run-list"), "{steps}");
}
