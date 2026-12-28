# sigchld-default ADR: fairq and its jobs start with SIGCHLD at its default

**Date:** 2026-12-28
**Status:** proposed; accepted when the owner merges the PR that adds this file
**Context:** issue #180 and its fix; the owner's decisions on the plan of that fix (quoted under "The owner's decisions"). Source citations are at commit `d33b62b`. This ADR takes no number, as the own-at-submit ADR and the rename ADR take none.

## Context

A process that ignores SIGCHLD hands that setting to each program that it starts, and the setting passes through `exec`. The system then collects the ended children of such a program itself, and each wait for one fails with "No child processes". fairq did not set the signal, so a fairq that was started this way lost what its children answered. Measured on Linux (WSL2) with debug builds:

- **The result of a job is lost.** A job that ends with 3 gives 121 in `fairq wait`, and its record holds no exit code. This holds for every job of a coordinator that was started this way, also for one that a usual shell submits later.
- **The stop hook gets no exit code, and fairq reports a fault of a hook that worked.** The supervisor leaves no result, so the coordinator runs the hook (src/supervisor.rs:310) with an empty `FAIRQ_EXIT_CODE`. Its own wait then fails too, and hook.log and daemon.log say that the hook "gave an error at a test of its state: No child processes".
- **`fairq version --check` cannot read its answer.** It runs `curl` or `wget` in the command itself, with no coordinator between them (src/commands.rs:6063), and says that fairq could not wait for the program.

A job got the setting of whoever started the coordinator, never that of the shell that submitted it. What a job inherits is part of the launch protocol, so a change of it needs an ADR first (AGENTS.md).

Reasoned from the code, not run: a signal could reach a process group that took the number of an ended child. Three places signal a group because an ended child keeps its number until fairq collects it: the KILL 2 s after the TERM for a hook over its time limit (`stop`, src/hook.rs:642-665), the KILL after a read that the update check gave up (`stop_the_group`, src/update.rs:548-555) and, for a moment only, the TERM or KILL of a job's time limit (`signal_unless_released`, src/supervisor.rs:530-539). With SIGCHLD ignored the system removes the ended process at once, and its number is free once its group holds no process.

## Options

- **A. One reset in `main`, for every fairq process (chosen).** One line beside the reset of SIGPIPE (src/main.rs:141), with no condition. It covers each process that waits for a child: the supervisor (its job and the stop hook), the coordinator (its supervisors, the hooks that it runs, the update check, the `ps` scan of a group) and the plain commands (`fairq version --check` everywhere; `fairq watchers` and `fairq top` off Linux). The cost: a job no longer gets an ignored SIGCHLD from the starter.
- **B. A reset in the coordinator and the supervisor only.** Rejected: `fairq version --check` keeps the fault (measured: its row fails on such a build), and off Linux `fairq watchers` and `fairq top` would keep it too.
- **C. The reset of A, and the ignored setting put back before the job's `exec`.** Rejected by the owner's first decision. The results are kept (measured: only the row on what a job inherits fails on such a build), but a job's own waits for its children would still depend on who started the coordinator.

## Decision

`main` sets SIGCHLD to its default before fairq does anything else, in every fairq process. Jobs, hooks and every other child of fairq thus start with SIGCHLD at its default, whoever started the coordinator.

The decision covers SIGCHLD only. Another signal that the starter of the coordinator ignored can still reach a job as ignored, as before (measured for SIGINT and SIGQUIT).

No stored data, message, option, exit code or help text changes.

## Consequences

- A job that relied on starting with SIGCHLD ignored now has to set it itself (reasoned, not run).
- The guards for a failed wait stay (src/hook.rs:481-503, src/supervisor.rs:1000, src/update.rs:498-500, src/os/unix.rs:489). The rule that they hold is wider than this cause: a wait that failed proves nothing about the number of the process, so no signal goes to its group. Code in the process that collects children would bring the fault back.
- A coordinator of an earlier build that was started with SIGCHLD ignored keeps the setting until it ends, which is when no job operates. A job that it starts after the program file was replaced keeps its result (measured); the hooks that it runs itself and its update check stay at fault until then.
- No test shows these with SIGCHLD ignored, and the owner accepted each as a known limit:
  - a direct start of the hidden command `fairq daemon`;
  - the coordinator's own waits where a failed wait loses a result: the hooks that it runs itself (run by hand on both sides: at fault before, right with the fix) and its update check (not run);
  - the wait for a hook that fairq stops at its time limit;
  - the three waits that a release build has only off Linux, named under "Not evaluated".

## Not evaluated

- **macOS**, for everything that this ADR says is measured. POSIX leaves open whether an ignored SIGCHLD passes through `exec`. Where it does not, the tests that run on macOS pass without the fix too, and so show nothing about it.
- **Three waits that a release build has only off Linux**, with SIGCHLD ignored: `fairq watchers` (src/watchers.rs:208), `fairq top` (src/os/unix.rs:690) and the coordinator's `ps` scan of a group (src/os/unix.rs:512-526). The one line of A has no condition, so it covers them; no test drives them.

## The owner's decisions

Word for word; the question is in brackets.

On the first draft of the plan (2026-12-27):

- [Which setting of SIGCHLD jobs get] "Default, with an ADR"
- [The ADR in the same pull request, or merged first] "Same pull request (Recommended)"
- [A test that pins the reset for a plain command] "Add the third test. Issue 180 names src/update.rs, which waits for its own child; check whether fairq update runs that as a plain command, and if so test that path, not only fairq wait." There is no `fairq update`; `fairq version --check` runs that path in the command itself, and the third test drives it.

On its later revisions (2026-12-27):

- [A fourth test, which starts `fairq daemon` itself with SIGCHLD ignored] "No fourth test (Recommended)"
- [The three waits that exist only off Linux] "Accept it (Recommended)"

On the reviewed plan (2026-12-28):

- [The coordinator's own waits, and the wait for a hook over its time limit, stay without a test] "Approved, including the two untested cases as known limits."
