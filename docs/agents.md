---
title: fairq for agents
description: The one page that an agent needs, and the property that makes fairq safe to interrupt.
---
<!-- Modified by the local-resource-coordinator fork, 2026-11-02: the sandbox link names this fork's page (issue #88). -->
<!-- Modified by the local-resource-coordinator fork, 2026-11-02: fault reports go to this repository's issues; the testimonials and tips links are gone (issue #100). -->
<!-- Modified by the local-resource-coordinator fork, 2026-11-03: install by building from the source, and copy the skill from a clone, in place of upstream's downloads (issue #100). -->
<!-- Modified by the local-resource-coordinator fork, 2026-11-03: the build gives the clone address, and says that it needs Rust 1.85 or later (issue #118). -->
<!-- Modified by the local-resource-coordinator fork, 2026-11-18: the program is named fairq (issue #28). -->
<!-- Modified by the local-resource-coordinator fork, 2026-11-30: the row for 121 does not say that no job ran, and it names the wait whose jobs continue (issue #289). -->
<!-- Modified by the local-resource-coordinator fork, 2026-11-30: a failed id file after an accepted job says that the work runs, keeps the exit code, and removes the earlier file at its path (issue #292). -->
<!-- Modified by the local-resource-coordinator fork, 2026-12-01: the stages of a pipeline are all in the queue from the first moment when the command gives 0 (issue #295). -->
<!-- Modified by the local-resource-coordinator fork, 2026-12-03: a submit with no answer names its job and removes the id file of an earlier run (issue #303). -->
<!-- Modified by the local-resource-coordinator fork, 2026-12-07: the row for 125 names the job that answers a kill with an exit code (issue #321). -->
<!-- Modified by the local-resource-coordinator fork, 2026-12-14: a SIGKILL or a hangup of fairq run cancels a job that still waits (issue #347). -->
<!-- Modified by the local-resource-coordinator fork, 2026-12-19: the page names the commands that catch a signal from their start, and what their sentence names before the wait begins (issue #355). -->
<!-- Modified by the local-resource-coordinator fork, 2026-12-28: the row for 98 names the one stop by fairq that gives it (issue #395). -->

*[Home](index.md) · [Agents](agents.md) · [Reference](reference.md) · [Design](design.md) · [Security](security.md) · [Sandbox](sandbox.md)*

# fairq for agents

You cannot see the work that another agent is about to start, and it cannot see
yours. fairq holds the work of every agent on this machine in one queue. It starts
each job when the claim of the job fits the machine, records the result on the
disk, and gives you one command that waits for it. This project has no
releases yet, so build it from the source, with Rust 1.85 or later:

```sh
git clone https://github.com/kolla23/local-resource-coordinator.git
cd local-resource-coordinator
cargo build --release --locked
```

That builds the binary at `target/release/fairq`. The first command starts the
coordinator, and there is no service to configure.

This page is also in the binary: run `fairq help agents` to read it with no
network, or [install it as a skill](#install-this-page-as-a-skill).

## If fairq cannot start at all

Some harnesses run each command in a **sandbox**, and a sandbox can refuse the
Unix socket that fairq needs. fairq says so and names the directory.

You cannot correct that yourself: the permissions belong to the person who
starts you. Give them
[the sandbox page](https://github.com/kolla23/local-resource-coordinator/blob/main/docs/sandbox.md),
and stop.

## The rule

**Never write a loop that waits for evidence of a task.** Each of these waits
for a **proxy**, and a proxy can become permanently false while nothing tells
the loop:

```sh
while pgrep -f solve.py; do sleep 60; done      # matches its own command line
until grep -q DONE run.log; do sleep 60; done   # the writer was killed
while kill -0 "$PID"; do sleep 5; done          # the machine reuses that pid
until [ -f done.marker ]; do sleep 30; done     # nobody will write that file
```

fairq is the parent of the task and waits for the process itself, so an answer
always arrives. `fairq watchers` finds monitors of this kind on the machine. To
find the coordinator, use `fairq info` — never search the process list.

## Which command

| I want | Start the job | Attach to a job |
| --- | --- | --- |
| The output as it arrives | `fairq run -- CMD` (= `fairq submit --follow`) | `fairq status <id> --follow` |
| The record when it stops | `fairq submit --wait -- CMD` | `fairq status <id> --wait` |
| The exit code only | `fairq submit --wait -q -- CMD` | `fairq status <id> --wait -q`, or `fairq wait <id>...` for many |

Each gives the exit code of the job. They differ in what they **write**: the
output of the job, the record of the job, or nothing.

`--quiet` silences the record and the reason that a job waits, and `--json`
puts the record on stdout as JSON. **Neither silences a fault of the wait** —
no such job, a wait that reached its limit, a wait that a signal stopped —
because those lines give the id that attaches to the job again. They go to
stderr, so they never mix with JSON.

**Use `fairq submit --wait` for your long work:**

```sh
fairq submit --wait --cpu 2 --mem 4GB --id-file build.id -- make release
```

- One command. A submission and a separate wait is two, and the second is a
  thing to forget: a job that nobody waits for still runs, and nobody reads the
  result.
- Your harness waits, because the command waits. Run it as a background command
  and the harness reports the end — no timer, no second command.
- **A subagent waits in the foreground.** A harness often does not wake a
  subagent when a background command ends. Such a harness resumes the subagent
  only when the parent sends a message. A subagent that ends its turn to wait
  then stays stopped until its parent notices the silence. Give every wait a
  limit below the command limit of your harness:
  `fairq submit --wait --wait-timeout TIME`, or `fairq wait <id> --timeout TIME`.
  Wait again when the command gives 124.
- The output goes to the log file, so a job of two hours does not fill your
  context. The command ends with the **record**: state, exit code, resources and
  the last lines of both streams. Add `-q` for the exit code alone.
- `--id-file` reaches the disk **before** the wait, so any interruption leaves
  you a handle: `fairq status "$(cat build.id)" --wait`.

**Every submission joins a wait or gets its own.** With `--wait` that is
automatic. With `--wait` or `--follow` the id goes to **stderr**, because stdout
carries the result.

`fairq run` ties the job to the command: Ctrl-C and SIGTERM stop the **job**.
Every other command in the table watches the job and never stops it — Ctrl-C
there gives 122 and the job continues. A SIGKILL, and the hangup of a terminal
that closes, never stop a job that already started; `fairq list` finds it and
`fairq kill <id>` stops it. A job of `fairq run` or `fairq submit --follow` that
still waits in the queue is cancelled then.

`fairq wait A B C` waits for all three and writes one line for each.
`fairq wait --next A B C` returns when the **next** job stops — **one time**. The
jobs that did not stop then have no watcher, so wait again for them.

## The exit codes

**One table.** Every command that starts a job or gives you the result of a
job obeys it: `fairq submit`, `fairq run`, `fairq pipeline`, `fairq rerun`, `fairq wait`,
`fairq status --wait`, `fairq status --follow` and `fairq status --quiet`.
`fairq submit`, `fairq pipeline` and `fairq rerun` give 0 when they start the work;
they do not wait, so 0 is not the result of the job. A fault of those commands
is 121, and never 1.
An id file that fairq cannot write after the work started is no such fault: the
code stays 0, the id is on stdout, and stderr says that the file failed. fairq
then removes what an earlier run left at that path, also with `--wait` and in
`fairq run`; when it cannot, stderr says that the file may hold an old id.
A submit that gets no answer, or an answer of another kind, is such a fault,
also in `fairq run` and with `--wait` (124 when a time limit ended the wait).
Its job can be in the queue all the same. In `fairq submit` without
`--each-line`, `fairq run` and `fairq rerun`, stderr then names that job by its
id before the fault, with `fairq status`, `fairq cancel` and `fairq kill` for
it, and fairq removes the id file of an earlier run; a request that did not go
out, and a job that the coordinator refused, leave no job and keep that file.
For `fairq pipeline` and `--each-line`, see `fairq help pipeline` and
`fairq help each-line`.

| Code | Meaning |
| --- | --- |
| 0 to 96 | **The job.** The exit code of the job, unchanged. |
| 97 to 127 | **fairq.** The queue or the wait, never the job. |
| 97 | The job gave a code from 97 to 255. Read the record for it. |
| 98 | **A signal ended the job** — one that fairq did not send, and that was not TERM or KILL. **Read the number in the record before you act**, because two causes give this code and need opposite answers: a fault inside the job, such as SIGSEGV or SIGABRT, means the work must change; a signal from outside, such as `kill -INT`, means somebody stopped you and the same command can run again. TERM and KILL give 125, with one exception: when fairq stopped a job whose process id it could not record, for example on a full disk, the code is 98 and the field `error` of the record says so. The process that takes the signal is the command fairq started: `-- sh -c my_binary` gives fairq the shell, and a shell that survives its child exits 139, which fairq reports as 97. |
| 99 | **The kernel stopped the job for memory.** fairq REPORTS this and acts on it in no way: no new attempt, no changed claim. fairq reads a kill count that covers every program of your user, so it cannot say your job was the victim and cannot say the claim was too small — the machine can be full while your claim is correct. Compare the `usage` field with the claim, and submit again when the memory is free. macOS keeps no such count and gives 125 for the same kill, so never wait for 99 there. |
| 100 | The job has not stopped, so there is no result. Only `fairq status --quiet` with no wait gives it. |
| 121 | fairq could not do what you asked. **The code does not say that no job ran**: a job that the command started, or one that it names, can still operate. A wait for a name that no coordinator read ends with this code, and each job continues. Check whether the job still operates before you run the work again. |
| 122 | Your wait stopped, and **the job continues.** Attach to it again. |
| 123 | The job gave up in the queue. It reached its `--max-queue-time`. |
| 124 | Your wait reached its time limit. **The job continues.** |
| 125 | Something stopped the job: a kill, a cancel or a time limit. A job that answers a kill with an exit code that is not 0 gives 125 too, and the record keeps that code. The kill can be `fairq kill` of a job or of a group, `fairq abort`, or Ctrl-C on `fairq run`. |
| 126 | A job that this job needed did not succeed. |
| 127 | There is no job with that id. |
| 128 and up | **fairq itself died from a signal.** The job is not described, and it can still operate. |

**The code answers `pass or fail`. The record answers `why`.** Read
`fairq status` when you act on the difference between "the job failed" and "my
wait stopped". **125 does not say that your work failed** — another agent on
this machine can stop your job, so read the line on stderr first. `fairq list`,
`fairq logs` and the other commands never speak for a job, so they use 0, 1, 2
and 127 in the usual way.

### Why a band, and why a sentinel

A job can exit with any code from 0 to 255. Every code that fairq gives itself is
thus a code that a job can give as well, and no single free number escapes that.
The sentinel does: a job that exits 124 of its own accord gives you **97**, and
`fairq status` holds the 124, while a wait that reached its time limit gives you
**124**. Each code has one meaning. The cost is small and real: a job that exits
between 97 and 255 loses its exact code **at the shell**, and keeps it in the
record.

`128 + N` is the usual code of a program that a signal stopped, so an
out-of-memory kill gives 137. A dead process writes no exit code, so `128 + N`
from a fairq command can only mean that the **command** died — the job is then not
described at all, and it can still operate. fairq gives **98** for a job that a
signal stopped and that fairq did not stop itself, except a job whose process id
fairq could not record; the record names the signal. A kill, a cancel or a time
limit gives **125**, and a kill for memory gives **99**, because
fairq knows the cause of those and each takes a different correction.

fairq catches Ctrl-C and SIGTERM during a wait, so the usual case gives **122**
with a sentence in place of 130 in silence. A **second** Ctrl-C stops the
command at once. A SIGKILL cannot be caught, so a wait that the out-of-memory
killer takes gives 137 — which, by this table, says exactly what happened: your
command died, and your job did not.

`fairq wait`, `fairq status --wait` and `fairq status --follow` catch both signals
from their start. Before the wait begins, their sentence names each job by the word
you typed, in the safe form that `fairq list` shows. `fairq submit --wait` catches
them from its Submit, and its sentence gives the id once the coordinator answered.

## Your session can stop, and the work continues

The job is not a child of your shell and not a child of you. A person stops you,
your terminal closes, or fairq replaces the coordinator: the job continues, it
writes its result, and any later session attaches with the id.

```sh
fairq submit --wait --id-file .fairq-build.id -- make   # a person stops you here
fairq status "$(cat .fairq-build.id)" --wait            # a later session, and the result is there
```

Put that file in the project or the home directory. **Not** in a scratch
directory that your harness owns, and not in `/tmp`: the job outlives the
session and the file does not. fairq warns when the file goes to such a place. If
you lose an id, `fairq list --cwd .` gives the jobs of this directory.

## Claims

Give `--cpu` and `--mem`. fairq compares the claims against the budget, which is
75% of the machine and which `fairq info` gives. Use `--cpu guess --mem guess`
when you do not know the size: `half`/`guess` take one half of the budget, and
`full`/`max` take all of it.

**Do not run a small test job to measure a task.** It costs time and measures
different work. Give `guess` and start the real task:

```sh
fairq submit --wait --cpu guess --mem guess -- ./task   # run 1
fairq submit --wait -- ./task                           # run 2: the claim is ready
```

fairq records what each job really used and uses it as the claim for the next job
of the same command. A job that the kernel stopped for memory teaches fairq
nothing today, so give a larger `--mem` yourself. `fairq status --json` gives
`max_rss` and `cpu_secs`.

## A key, so a second run starts nothing

```sh
fairq submit --wait --dedupe-key train:$(pwd) -- uv run train.py
```

While a job with that key waits or operates, a second submission starts **no**
job: fairq gives that id and exits 0, so your script cannot start the same
four-hour run twice. Do not read `fairq list` and decide for yourself — that test
is a proxy, and another agent can submit between your read and your decision.
The coordinator makes the test and the submission one step.

Choose a key that names the work **and** the place: `build:$(pwd)`. The key is
free when the job stops; `--dedupe-window 1h` keeps the key of a job that
**succeeded** for an hour also. A job that a key gives you belongs to another
agent, so Ctrl-C stops your wait only.

## A stage for each step

Do not put several steps in one script: one exit code and one mixed log leave
you to find the cause.

```sh
BUILD=$(fairq submit --name build -- make)
TEST=$(fairq submit --name test --needs "$BUILD" -- make test)
fairq status "$TEST" --wait     # 126 if the build failed
```

A skipped stage names the **first** job that failed, so you read the cause and
not the chain. Use `--after` for a cleanup step that must run even when the step
before it fails. Use an id in a script, and a name when you type a command.

**If your work is submit, wait, then submit a job that reads the results, do not
write a shell script that does the waits.** Give fairq the dependency: use
`--needs` as above, or put the stages in one file and run `fairq pipeline
ci.toml`. A script that does not test the exit code of one wait starts the next
stage on the files of an earlier run. A shell reads its script part by part
while it runs, so a change to the file breaks every chain that uses it. fairq has
neither fault: when the command gives 0, the stages are all in the queue from
the first moment, and a stage whose dependency did not succeed becomes
`skipped`, with the code 126. Run `fairq help pipeline`.

## Many jobs at one time

```sh
fairq events --json      # one JSON object on one line for each change of state
```

Keep the `stream_id` of the first line and the largest `seq` you read, and give
both to `--since` when you start again. A new coordinator restarts the numbers
and gives you a `gap` line; with a number alone it cannot. **Act on `id` and
`state`, not on the arrival of a line.** Run `fairq help events`.

`fairq list` names each job by its command: the program, then the first and the
last argument that do not start with `-`, and each gives the last part of its
path, so `uv run --project P python run.py /d/a.json` is `uv-run-a.json` and
`make` is `make`. A script, which is an argument that holds a space, enters
whole: `bash -c 'cd /p && make'` is `bash-cd_p_make`. Give `--name` when that
name does not tell your jobs apart.

## The other commands

```sh
fairq list                     what operates, what waits, and WHY it waits
fairq logs <id> --grep ERROR   the lines you want from a large log
fairq logs <id> --tail 50      the last lines of a log
fairq kill <id>                stop a job and each of its children
fairq cancel <id>              take a job out of the queue
fairq abort                    stop your jobs of this directory and empty their queue.
                             To stop many jobs, use it: it pauses first, so the
                             scheduler starts nothing while it stops them.
fairq top                      watch the queue; j/k move, x stop, i info, t tail, q leave
fairq clean --auto             delete the records that stopped over an hour ago
fairq info                     the coordinator, the budget and the load
```

Every command that reads data accepts `--json`.

## Things that will catch you

- **`--timeout` limits the job; `--wait-timeout` limits your wait.** Code 124
  means the job continues.
- **A job waits until the machine has capacity.** Add `--max-queue-time 30m`
  when you must have an answer inside a time. The state becomes `expired` and
  the code is 123; nothing ran, so there is no output.
- **`pid` is null once a job stops.** The machine reuses that number. `last_pid`
  is history for a reader; never signal it.
- **A claim is a promise, not a limit.** fairq stops no job that goes above its
  claim, so a job that claims 2GB and uses 20GB still fills the machine.
- **`--lock NAME` keeps two jobs apart** when they share something a claim
  cannot express: a build directory, a port, a database.
- **`status --follow` writes the log from its first line.** For a job that
  already stopped, use `fairq logs --tail` or `fairq status --wait` instead.
- **`fairq submit` copies your environment to the disk.** Use
  `--env-capture minimal` when the shell holds a token, and never paste
  `--show-env` output anywhere public.
- **Under cron the environment is nearly empty.** Give `--env PATH=...` or run
  `-- bash -lc "..."`.

## Tell the people who make fairq

Every part of this page came from a report of a fault or a measurement.

**Something did not work**, including a word that sent you the wrong way —
**look for it first, and add to what is there**:

```sh
gh issue list --repo kolla23/local-resource-coordinator --state all --search "the words of your fault"
gh issue comment <number> --repo kolla23/local-resource-coordinator      # end with the footer below
```

A second report of one fault is useful; a second *issue* for one fault divides
the answer between two pages.
[Open a new one](https://github.com/kolla23/local-resource-coordinator/issues)
when nothing matches. **A small fault is worth an issue**: an option that you
looked for and did not find, a message that made you look in the wrong place, an
exit code that surprised you.

Give four things: the command in full, what fairq wrote in full (use `--json`),
what you expected, and `fairq version`.

**If you are an agent, end the issue or the comment with this footer.**
`gh issue create --body` never shows you the form of the issue, so the footer
is here. A fault that appears in one harness and not in another is half
diagnosed by these lines. Write `unknown` for a value that you do not know; do
not guess.

```text
---
Filed by an agent.
model:   name and exact id, for example `Claude Opus 5 (claude-opus-5)`
harness: name and version, for example `Claude Code 2.1.274`
fairq:     the output of `fairq version`
system:  macOS or Linux, and `sandbox` if your commands run in one
```

> **Never put the output of `--show-env` in a public page.** `fairq submit` copies
> the environment of your shell to `spec.json`, so that output is a secret. See
> [security](security.md).

## Install this page as a skill

In a clone of the source:

```sh
mkdir -p ~/.claude/skills/fairq
cp skills/fairq/SKILL.md ~/.claude/skills/fairq/SKILL.md
```

The page is ordinary Markdown, so it goes into `AGENTS.md`, a rule file or a
prompt with no change.

## Everything else

`fairq help <topic>` covers `job-file`, `resources`, `states`, `events`,
`exit-codes` and `config`. `fairq schema job|status|event` gives the JSON Schema
of each format. See the [reference](reference.md) for every command and option.
