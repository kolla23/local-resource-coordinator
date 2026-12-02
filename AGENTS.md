# fairq (repository: local-resource-coordinator)

An independently maintained fork of qex (Apache-2.0). It is a local coordinator that decides RUN/WAIT for commands that humans and AI agents submit in parallel, so that shared work doesn't exhaust CPU or RAM. The users are developers running several agents or builds on one machine.

## Stack
- Rust (edition 2021, MSRV 1.85), a single crate `fairq`. Dependencies: clap, serde/serde_json, toml, serde_yaml_ng, uuid, libc, anyhow.
- No database. State lives in atomic job files. IPC runs over Unix sockets.
- Upstream builds only on Unix (Linux, macOS). On Windows, build and test inside WSL2.
- Upstream: https://github.com/stephenc/qex. We fork from v0.33.0 (`78b4e86`, tag `base/qex-v0.33.0`).

## Commands (run in WSL2 or on Linux/macOS)
- Format check: `cargo fmt --all --check`
- Lint: `cargo clippy --features test-fixtures --all-targets -- -D warnings`
- Unit tests: `cargo test --bins`
- Response check: `cargo test --test response_arms` (no feature; the Style job runs it). It fails when a fallback (`_`, a binding, `else`) on a coordinator's `Response` names no `Response::Error`, or no `Err(..)` on a Result. It also fails when the `Err` of a coordinator reader (a free function that takes a `Client`, or `Client::call`, `call_within`, `can`, `recv`, `recv_opt`) is dropped by `.ok()`, `.unwrap_or(..)`, `.unwrap_or_default()`, `.unwrap_or_else(..)`, `.map_or(..)`, `.map_or_else(..)`, `.is_ok()`, `.is_ok_and(..)`, `.is_err()`, `.is_err_and(..)` or `let _ =`, or goes unread to `Err(_)`, `_`, a binding or an `else` (#242); a `?` or an `Err(e)` arm passes. A fallback or a drop that is right gets `// response-fallback: <why>` on the line directly above it.
- End-to-end tests: `cargo test --features test-fixtures --test e2e -- --test-threads=2` (about 6 minutes). The feature builds `testjob`, the portable job some tests run; without it `--test e2e` stops with an error and a plain `cargo test` skips the suite. On Linux the three freed-pid tests (`the_time_limits_*_spares_*` and `the_hooks_failed_state_test_spares_*`) need `unshare` (util-linux) and unprivileged user and pid namespaces, and fail as "not evaluated" where those are refused.
- Fast check while working: `cargo test --features test-fixtures --test e2e a_job_that_succeeds_gives_the_exit_code_zero` (in WSL2; about 4 s once built, measured 2026-10-09).
- Shell scripts: `git ls-files -z '*.sh' | xargs -0 -t shellcheck` (needs shellcheck, apt in WSL; the Style job runs the same pipeline and prints the version it used)
- Stop hook test: `bash .claude/hooks/rust-checks-test.sh` (Git Bash on Windows, or Linux/WSL in a clone of its own: a Windows worktree's `.git` points at a C:/ path that WSL can't read; needs cargo and rustfmt; the Style job runs it). On Windows the hook builds in WSL under `~/.cache/lrc-stop-hook/<hash>`, one target per worktree (about 200 MB each). Each target's `path` file names its worktree, and the hook removes a target whose worktree is gone; a target with no `path` file (made before #78) stays until you delete it.
- Release build: `cargo build --release --locked`
- MSRV check: `cargo +1.85 check --features test-fixtures --all-targets --locked`
- The upstream baseline, with logs: `docs/baseline/run-baseline-linux.sh <clone> <log-dir>` (it checks out upstream v0.33.0, which has no `test-fixtures` feature, so it keeps the upstream commands)
- Control characters: stage your changes (by name), then `python3 .github/scripts/check-control-chars.py` (`python` in Git Bash on Windows). It checks staged content only and names any unstaged or untracked files it skipped. Tests: `check-control-chars-test.py`
- Move checker (the R-PRs of `docs/fork/PORT_PLAN.md`): `python3 .github/scripts/check-moves.py <base> [<head>]` (`python` in Git Bash on Windows). It pairs each function with a byte-identical copy and lists every other line, in every changed file: a changed line is left out only when it belongs to a paired function, and every line of a new function that pairs with nothing (a forwarder, an edited copy left behind) is listed. It exits 1 when a changed function has no byte-identical copy, 2 on a usage error and 3 when it fails itself; at any exit code, the PR explains every listed line. The authoritative run is CI's Move check job on `refactor/` PRs. Tests: `check-moves-test.py`

## Structure
- `src/`: upstream qex (coordinator `daemon.rs`, scheduler `sched.rs`, per-job `supervisor.rs`, platform metrics `sys.rs`).
- `tests/e2e.rs`: upstream end-to-end suite.
- `docs/fork/`: our handoff, SPEC (target V1 contract), qex assessment and protocol schema.
- `docs/baseline/`: recorded baseline results and raw logs. Update these; don't rewrite history.
- `docs/*.md` at the top level is upstream's shipped documentation, and an e2e test scans it.

## Rules for this project
- Run the checks above before saying done, and show the command and its result. Never claim a build, test or benchmark passed unless it ran in this session.
- Never label an untested platform as passing. Missing access means "not evaluated".
- Never commit secrets. Job records and logs can contain them.
- Keep to the V1 scope in `docs/fork/SPEC.md` and `docs/fork/CLAUDE_HANDOFF.md`. V2 items (Windows/WSL shared budgets, containers, PTY, GPU, result reuse, rich integrations) are out of scope; ask before adding features.
- Every independent request executes. Don't add dedupe or result reuse.
- License (Apache-2.0):
  - Keep `LICENSE` and all notices.
  - Every upstream file we modify gets a header line: `// Modified by the local-resource-coordinator fork, <date>: <what>`.
  - Never use "qex" as our product name.
- Git:
  - `upstream` is fetch-only (push URL `DISABLED`); never contact or contribute upstream.
  - One purpose per branch and PR. Split work into PRs at planning time, aiming for about 400 changed lines each, counted as `.github/scripts/check-pr-body.sh` counts them: no logs, lockfiles or generated files. Finish the agreed task in the same PR; if it grows past about twice the estimate (~800 lines, same count), stop and ask the owner whether to continue or split. When the owner OKs a PR past about 800 lines, its description carries `Owner OK for size` (the phrase `check-pr-body.sh` looks for). Never move planned work to a later PR without the owner's OK. Never commit directly to `main`; never merge without the owner's OK.
  - Every PR description lists the task's acceptance criteria as checkboxes, ticked only when done and verified, and a "Found, not done" section for unplanned work found along the way (ask the owner before including it). Each "Found, not done" item gets a GitHub issue in this repo (`--repo kolla23/local-resource-coordinator`, never upstream), labelled `found-in-pr`, with its number next to the item; list only work that still needs doing. Search open issues first and link an existing one instead of opening a duplicate. Issue text is public, so no local paths or usernames (repo file:line is fine). In the "Found, not done" list, link each issue as plain "#N", never with Fixes/Closes/Resolves (those words close the issue when this PR merges); only the PR that does the work says "Fixes #N", once per issue.
  - Every PR body has a line `Size: small | normal | big-risky — <reason>` (checked by `.github/scripts/check-pr-body.sh`).
  - Start each branch from a fresh `origin/main` (`git fetch` first).
  - Every PR runs the review loop in `~/.claude/standards/REVIEW_LOOP.md` (the one copy). Here, the CI check "Reviewed at the head commit" (`.github/scripts/check-reviewed.sh`) runs only on ready PRs and confirms the body's `Reviewed at` line names the head commit.
- Don't add fork documents directly in `docs/`; use `docs/fork/` or another subfolder.
- Decisions that change upstream interfaces (persistence, IPC framing, CLI compatibility, launch protocol) need an ADR first.
- Scripts may write code only for pure moves that check-moves.py verifies; every other change uses the normal edit tools.

## Gotchas
Add one line each time the same mistake happens twice.
- On Windows, Git Bash's `/usr/bin/link.exe` can shadow the MSVC linker. From Git Bash, pass Linux paths to `wsl.exe` with `MSYS_NO_PATHCONV=1`, and git `rev:path` arguments too (`MSYS_NO_PATHCONV=1 git cat-file -e base/qex-v0.33.0:<path>`): Git Bash rewrote one into `base\...;...`, the lookup failed, and an upstream file was taken for a fork file (twice).
- When a change replaces what a test runs (a port, a de-flake, a faster fixture), list each assertion and the quantity it depends on (CPU time, wall time, bytes, exit code, output), and measure that quantity before and after: a replacement that only keeps the command's shape can leave an assertion guarding nothing.
- Keep this repo's `core.autocrlf=false`, so upstream files stay LF.
- PR titles must match `type(scope): summary` (lower-case type, scope optional), be at most 72 characters and not end with a full stop (`.github/scripts/check-title.sh`); count before `gh pr create`.
- A Rust string with a `\` line continuation, written through a Python edit script, came out as one long line with the spaces inside the string (twice). Edit those lines with the Edit tool, then check the added lines: `git diff -U0 | grep '^+[^+]' | awk 'length > 101'` (the fork header lines are expected to show up).
- A `\0` written through a Python edit script inside a shell heredoc came out as a raw NUL byte (three times). Write escapes with the Write or Edit tool; CI rejects raw control bytes and bare CRs (`.github/scripts/check-control-chars.py`).
- A Unicode escape such as the one for U+2028, typed into the Edit or Write tool, landed as the raw invisible character (three times). Name the character as U+XXXX in prose, and write UTF-8 byte escapes (`b"\xe2\x80\xa8"`) or `chr(0x2028)` in code; `check-control-chars.py` rejects C1, U+2028/2029 and format characters (issue #50).
- Under Git Bash, `PATH` splits at `:`, so a fake tool's folder written as `C:/...` is never searched and the real tool runs: a sandboxed hook check ran the real `wsl.exe` with the real HOME and still exited 0. Write the entry as `/c/...`, and before the check run `command -v <tool>` with that `PATH`; it must print the fake.
- A duration taken from two wall-clock readings broke when WSL2 stepped the clock (twice: the config file's age in #17, a test's run time in #181). Time an interval with `Instant`; a record's `started_at` and `finished_at` are timestamps. Tests that read them: `git grep -n -E '_at"\]\.as_' -- tests/`.
- A `match` on a coordinator's answer whose `_` arm gives a default (0, an empty list, `None`, the words for no coordinator) read a refusal as a fact (#205, #212, #213, #218, #219, #221, #222, #234; #222 printed the remedy `kill 0`). A named `ok` arm in a shared reporter did the same, which `response_arms` cannot see (#250). Add a `Response::Error` arm that passes on the coordinator's `message`, and send other answers and read faults to the caller; the e2e `ARecordingCoordinator` can refuse a named request. `cargo test --test response_arms` fails on this shape (#238), and on a reader's `Err` dropped by `.ok()`, `.unwrap_or(..)` or an `Err(_)` arm (#214, #226; the check of #242). On the wait path a reader marks the coordinator's answer with `client::an_answer(..)`, never a plain `bail!`, and the wait tells it from no answer with `client::is_an_answer` (#214).
- Work in the shared peer directory (`src/peers.rs`) through directory handles opened without following a link (`openat`, `mkdirat`, `fstat`, `fchmod`, `renameat`, `unlinkat` relative to the handle), never by path; the state and job directories follow the same rule since #88 (twice).
- A value that is not a full id (a name, a short id) went to the records on the disk when no coordinator read it, and its missing folder was reported as "there is no job" with 127 (#264: `fairq wait --next` at once, `fairq wait` after its 10 s for a new coordinator, `fairq logs` at once). `find_id_on_disk` gives a `JobOnDisk`: only `NoSuchId` (a full id with no folder) is "no such job"; `CannotJudge` keeps the wait, or ends with `no_coordinator_read`, or in `fairq logs` with a fault of its own.
- A change to the code that a command ends with left that code's row in the help stale (twice: #264 and #270 made a wait for a name end with 121 and kept the help's row for 124, which said that all commands give it; #289 found the row for 121 still saying that no job ran). Update both rows, the row of the code the command ends with now and the row of the code it left, in both help tables (`fairq help agents` and `fairq help exit-codes`, src/help.rs) and in the tables of docs/agents.md, docs/reference.md and skills/fairq/SKILL.md; find them with `git grep -n -E '^ +(9[7-9]|100|12[0-9]) ' -- src/help.rs` and `git grep -n -E '^\| (9[7-9]|100|12[0-9]) ' -- docs/*.md skills`.
- A name from a pipeline file (a stage, or a name it waits for) went to stderr as the file gives it, so an ESC byte in a name reached the terminal (#305: the warning line and the fault texts, after #295 had made the lines of its reporter safe). Pass each such name through `job::safe_name` where the text is made. `git grep -n -P '^(?!.*safe_name).*(stage\.name|stage\.stage|\bs\.name|jobs\[[^]]*\]\.name)' -- src/pipeline.rs src/commands.rs src/capabilities.rs` lists each line that holds a stage's name with no `safe_name`: 13 lines after #305, and none of them makes a text.
