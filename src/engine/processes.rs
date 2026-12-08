//! The machine's process table, and which processes of a worker pane are a
//! tool command its agent is running.
//!
//! herdr's `pane.process_info` lists only the pane's foreground process
//! group. Claude Code and Codex run their tool commands in process groups of
//! their own (seen live 2026-12-08), so a tool command is found as a
//! descendant of the agent, and the group's own helpers are not tools.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{PodError, Result};
use crate::herdr::ProcessInfo;

/// An agent starts its helpers (MCP servers, Codex's own binary and hosts)
/// as it launches; anything this close to the agent's own start is one.
const HELPER_SECONDS: u64 = 15;
/// The width a command is cut to in a subject line.
const COMMAND_WIDTH: usize = 80;

/// One row of the process table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    /// Seconds since the process started.
    pub age_seconds: u64,
    pub command: String,
}

/// Where pod reads the process table from; tests put a fixed one here.
pub trait ProcessTable: Send + Sync {
    fn list(&self) -> Result<Vec<ProcessEntry>>;
}

/// `ps`, once per call.
pub struct SystemProcesses;

impl ProcessTable for SystemProcesses {
    fn list(&self) -> Result<Vec<ProcessEntry>> {
        let output = std::process::Command::new("ps")
            .args(["-axo", "pid=,ppid=,etime=,command="])
            .output()
            .map_err(|error| PodError::usage(format!("could not run ps: {error}")))?;
        if !output.status.success() {
            return Err(PodError::usage(format!("ps exited with {}", output.status)));
        }
        Ok(parse(&String::from_utf8_lossy(&output.stdout)))
    }
}

fn parse(listing: &str) -> Vec<ProcessEntry> {
    listing
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let (ppid, rest) = rest.trim_start().split_once(char::is_whitespace)?;
            let (elapsed, command) = rest.trim_start().split_once(char::is_whitespace)?;
            Some(ProcessEntry {
                pid: pid.parse().ok()?,
                ppid: ppid.parse().ok()?,
                age_seconds: seconds(elapsed)?,
                command: command.trim().to_owned(),
            })
        })
        .collect()
}

/// `ps`'s `etime`: `[[days-]hours:]minutes:seconds`.
fn seconds(elapsed: &str) -> Option<u64> {
    let (days, clock) = match elapsed.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, elapsed),
    };
    let mut total = 0;
    for part in clock.split(':') {
        total = total * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86_400 + total)
}

/// A tool command an agent is running.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCommand {
    pub pid: u32,
    pub age_seconds: u64,
    pub command: String,
}

/// The youngest tool command in the worker pane, if any: a descendant of the
/// agent, or a process herdr lists in the pane, that is neither the shell,
/// the agent, nor one of its helpers.
pub fn tool_command(
    table: &[ProcessEntry],
    pane: &ProcessInfo,
    agent_pid: u32,
) -> Option<ToolCommand> {
    let agent = if pane.foreground_pid == pane.shell_pid {
        agent_pid
    } else {
        pane.foreground_pid
    };
    let by_pid: BTreeMap<u32, &ProcessEntry> =
        table.iter().map(|entry| (entry.pid, entry)).collect();
    let mut candidates = descendants(table, agent);
    candidates.extend(
        pane.pids
            .iter()
            .copied()
            .filter(|pid| by_pid.contains_key(pid)),
    );
    for own in [pane.shell_pid, pane.foreground_pid, agent_pid, agent] {
        candidates.remove(&own);
    }
    let agent_age = by_pid.get(&agent).map(|entry| entry.age_seconds);
    // A heartbeat loop and everything it runs is not work.
    let beating: BTreeSet<u32> = candidates
        .iter()
        .filter(|pid| is_heartbeat_loop(&by_pid[pid].command))
        .flat_map(|pid| {
            let mut tree = descendants(table, *pid);
            tree.insert(*pid);
            tree
        })
        .collect();
    let tools: BTreeSet<u32> = candidates
        .into_iter()
        .filter(|pid| {
            let entry = by_pid[pid];
            let at_launch = agent_age.is_some_and(|age| entry.age_seconds + HELPER_SECONDS >= age);
            !at_launch && !beating.contains(pid) && !is_helper(&entry.command)
        })
        .collect();
    // One command is a tree; its top is what the agent started.
    let top = tools
        .iter()
        .map(|pid| by_pid[pid])
        .filter(|entry| !tools.contains(&entry.ppid))
        .min_by_key(|entry| entry.age_seconds)?;
    // Claude Code wraps each command in a shell that sources its snapshot.
    let named = top
        .command
        .contains("shell-snapshots/")
        .then(|| {
            tools
                .iter()
                .map(|pid| by_pid[pid])
                .filter(|entry| entry.ppid == top.pid)
                .max_by_key(|entry| entry.age_seconds)
        })
        .flatten()
        .unwrap_or(top);
    Some(ToolCommand {
        pid: top.pid,
        age_seconds: top.age_seconds,
        command: named
            .command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(COMMAND_WIDTH)
            .collect(),
    })
}

fn descendants(table: &[ProcessEntry], root: u32) -> BTreeSet<u32> {
    let mut found = BTreeSet::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for entry in table.iter().filter(|entry| entry.ppid == parent) {
            if entry.pid != root && found.insert(entry.pid) {
                parents.push(entry.pid);
            }
        }
    }
    found
}

fn is_heartbeat_loop(command: &str) -> bool {
    command.contains("--type heartbeat") && command.contains("sleep")
}

/// Helpers that start or restart while a turn runs.
fn is_helper(command: &str) -> bool {
    let program = command.split_whitespace().next().unwrap_or_default();
    let name = program.rsplit('/').next().unwrap_or(program);
    matches!(name, "caffeinate" | "codex-code-mode-host")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, ppid: u32, age_seconds: u64, command: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            ppid,
            age_seconds,
            command: command.into(),
        }
    }

    #[test]
    fn ps_rows_are_parsed_with_every_elapsed_time_shape() {
        let rows = parse(
            "    1     0 05-16:38:08 /sbin/launchd\n  200     1       02:03:04 node server.js --a  b\n  201   200 00:07 sleep 30\nnot a row\n",
        );
        assert_eq!(
            rows,
            vec![
                entry(1, 0, 5 * 86_400 + 16 * 3_600 + 38 * 60 + 8, "/sbin/launchd"),
                entry(200, 1, 2 * 3_600 + 3 * 60 + 4, "node server.js --a  b"),
                entry(201, 200, 7, "sleep 30"),
            ]
        );
    }

    #[test]
    fn a_tool_of_codex_is_found_below_its_native_binary() {
        let pane = ProcessInfo {
            shell_pid: 10,
            foreground_pid: 20,
            pids: vec![10, 20, 21],
        };
        let table = [
            entry(20, 10, 1_000, "node /n/bin/codex"),
            entry(21, 20, 1_000, "/n/vendor/bin/codex"),
            entry(22, 21, 993, "/n/vendor/codex-code-mode-host"),
            entry(23, 21, 400, "/bin/zsh -lc cargo test"),
            entry(24, 23, 399, "cargo test"),
        ];
        let tool = tool_command(&table, &pane, 20).expect("a tool command");
        assert_eq!(tool.pid, 23);
        assert_eq!(tool.age_seconds, 400);
        assert_eq!(tool.command, "/bin/zsh -lc cargo test");
        assert_eq!(tool_command(&table[..3], &pane, 20), None);
    }

    #[test]
    fn the_youngest_command_is_named_on_one_short_line() {
        let pane = ProcessInfo {
            shell_pid: 10,
            foreground_pid: 20,
            pids: vec![10, 20],
        };
        let long = format!("python -c 'x = 1\n{}'", "y".repeat(200));
        let table = [
            entry(20, 10, 5_000, "claude"),
            entry(30, 20, 900, "bash old.sh"),
            entry(31, 20, 100, &long),
        ];
        let tool = tool_command(&table, &pane, 20).expect("a tool command");
        assert_eq!(tool.pid, 31);
        assert!(!tool.command.contains('\n'), "{}", tool.command);
        assert_eq!(tool.command.chars().count(), 80);
    }
}
