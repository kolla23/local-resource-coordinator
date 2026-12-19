# own-at-submit ADR: the Submit of fairq run carries the ownership of its job

**Date:** 2026-12-14
**Status:** proposed; accepted when the owner merges the PR that adds this file
**Context:** issue #347 and its fix; the owner's decisions on the plan of that fix (quoted under "The owner's decisions"). Source citations are at commit `30f002a` unless they say otherwise. This ADR takes no number, as the gc free-ids ADR and the rename ADR take none.

## Context

`fairq run` and `fairq submit --follow` own their job until it starts: when the command stops and the job still waits, the coordinator cancels the job (`fairq help agents`, src/help.rs:136-141; src/cli.rs:40-44 and 350-352). The coordinator keeps the ownership on the connection: `OwnedJobs` holds the ids of one connection, and its `Drop` cancels each one that still waits when the connection ends, whatever ended it (src/daemon.rs:2068-2094).

The command takes the ownership late. It sends `Submit` (src/commands.rs:6364), says the id on stderr and writes the id file (6387), starts to catch SIGINT and SIGTERM (6394), and only then sends `OwnJob` (6400-6402), which the coordinator accepts for a job that it knows (src/daemon.rs:2135-2142). Between the answer to the Submit and those two steps:

- SIGINT and SIGTERM meet the default action. The command ends; its job stays in the queue, or goes on running, with no reader and no word.
- SIGKILL, or any other end without notice, closes a connection that owns nothing. A job that waits stays in the queue and starts later.

The moment is as long as the write of the id line: a caller that reads the stderr of the command late holds the command in it (a pipe with no room). The regression rows hold the command there with a pause that only a debug build has (D9). With that pause and nothing else added to `30f002a`, all nine rows fail; see the plan.

This changes the IPC (a field of `Submit` and a capability), so it needs an ADR first (AGENTS.md).

## Decisions

### D1 The field `owned` of `Submit`

The CLI sends `{"op":"submit","spec":{...},"submitter":[...],"owned":true}`. When the answer is `submitted` with `deduplicated: false`, the connection that sent the request owns the job, exactly as after `own_job`: the coordinator puts the id in the `OwnedJobs` of that connection on the thread that serves it, after the request went through `handle`, the one path that answers every Submit, and before it writes the answer. That thread is the only one that ends the connection, so no moment exists in which the job is in the queue and the end of the connection would not find it. What the ownership does is unchanged: at the end of the connection the coordinator cancels the job if it still waits, with the reason it writes today; a job that started continues.

The field has `#[serde(default)]`; absent means `false`. A value that is no boolean makes the request one that the coordinator cannot read, and no job is made.

### D2 The capability `own-at-submit`

The coordinator names `own-at-submit` in its Capabilities answer. It joins `capabilities::ALL` (src/capabilities.rs:187), so `fairq version` names it under `can do:` and, beside an older coordinator, prints `cannot do:   own-at-submit (this coordinator is older)` (src/commands.rs:5983, 5997).

### D3 What gives no ownership

A Submit that a dedupe key answered with the job of another command (`deduplicated: true`) gives the connection nothing: the job is not the work of this command, as `fairq run` already says for Ctrl-C (src/commands.rs:6413-6419). A refused Submit gives nothing. `owned: false`, or no field, gives nothing.

### D4 Which commands say it

`fairq run` and `fairq submit --follow`, the two commands that the three texts name. Every other Submit (`fairq submit`, `--wait`, `--each-line`, `fairq pipeline`, `fairq rerun`) says `owned: false`.

### D5 A coordinator without the capability

An older coordinator ignores a field that it does not know (src/proto.rs:25-32), so the command asks first; it already asks what the coordinator can do before the Submit (src/commands.rs:6352). Beside a coordinator that names `own-job` and not `own-at-submit`, the command sends `owned: false` and then `OwnJob` after the id line, as today. The moment stays open there for an end without notice (SIGKILL); D6 closes it for SIGINT and SIGTERM, which is a change of the command alone. The command prints no notice about it: the coordinator stops when no job operates, and the next one is of this version. Beside a coordinator with neither capability the command prints today's notice, unchanged.

### D6 The signals are caught before the Submit

`fairq run` starts to catch SIGINT and SIGTERM directly before it sends the Submit, so no moment exists in which a job of this command can exist and the signal meets the default action. A signal that arrives while the Submit is in flight is noted. The command reads the answer and says the id, and then does what it does for any Ctrl-C: it stops its job (a Kill, or a Cancel while the job waits) and ends with 125; for a job that a dedupe key gave it stops its wait only and ends with 122; and when the Submit made no job, it ends with the fault of the Submit.

The cost, a known limit that the PR names: such a signal does not end the command until the answer to the Submit arrives. Beside a coordinator that does not answer, that is the ceiling of the client, 300 s unless `FAIRQ_COORDINATOR_CEILING_SECS` sets another (src/client.rs:64). Before, the signal ended the command at once and left the job.

Since #355 `fairq submit --wait` follows the same rule at the same cost: it starts to catch both signals directly before its Submit, and a signal noted there ends its wait with 122 once the command said the id. It owns no job, so it stops none.

### D7 A new connection

A connection carries the ownership, so a new connection holds none. After its coordinator stopped, `fairq run` attaches to the new one and asks it with `OwnJob`, as today (src/commands.rs:6744-6774): the job exists, so no Submit can carry the ownership. `OwnJob` stays in the protocol for this and for D5, and a coordinator that names `own-at-submit` also names `own-job`.

### D8 What does not change

The three help texts stay as they are: beside a coordinator of this version they are now true from the moment the job exists. `docs/fork/protocol.schema.json` is the proposed V1 schema and not this wire (docs/fork/CLAUDE_HANDOFF.md:48), so it does not change.

Three documents said that a SIGKILL, and the hangup of a terminal that closes, never stop a job: README.md, docs/agents.md and skills/fairq/SKILL.md. That has not been the whole truth since `own-job`: a job that still waits is cancelled. The same PR corrects them, and the doc comment of `run` that said the same (src/commands.rs:6244-6246).

### D9 A pause for the tests

A debug build of `fairq run` reads `FAIRQ_TEST_PAUSE_AFTER_SUBMIT_MS`: after the answer to its Submit and before the line of its id, it says on stderr that it pauses and waits that many milliseconds, or until it caught a signal. A release build has no such variable, as for the other `FAIRQ_TEST_` switches (src/daemon.rs:1259-1262). It is no part of the interface, and no document for users names it.

## Options

- **A. A field of `Submit`, and a capability (chosen).** One request makes the job and gives it its owner. Additive on the wire, 119 changed lines of product code in the prototype with the pause of D9 and the corrected texts, and the rule for what the ownership does stays in one place.
- **B. `OwnJob` before the Submit.** The CLI mints the id of its job, so it could ask for the ownership first, and the coordinator would hold it until a Submit with that id arrives. This changes what `OwnJob` means for an id that the coordinator does not know (a refusal today), needs the capability as well, costs a second request on every run, and a Submit that is refused because the id names a job of another command would leave this connection the owner of that job.
- **C. Only catch the signals earlier (D6 alone).** No change to the wire. It closes SIGINT and SIGTERM and leaves SIGKILL, which is the case that the help text promises by name.
- **D. The field with no capability.** The command would always send `owned: true` and always send `OwnJob` after it. Less code in the command; but every run pays a request that does nothing beside a coordinator of this version, and neither `fairq version` nor a test can tell whether a coordinator reads the field.

## Consequences

- The wire stays additive (src/proto.rs:9-32). An older CLI sends no field and then `OwnJob`, and this coordinator serves it as before. This CLI meets an older coordinator through D5.
- A job that started before its command stopped continues, as before: the ownership ends when the job starts.
- A Submit whose answer is lost: when the command ends, the coordinator of this version cancels the job if it waits. The text of the command for that case (`a_job_in_doubt_text`, src/commands.rs) said "this command ends here and does not stop that job", which this change makes false. For a Submit that carried the ownership and got no answer it now says, in the owner's words: "fairq: this command ends here. If the coordinator received the job, it cancels it while it still waits; a job that already started keeps running, and fairq list shows it." Every other case keeps its words. A coordinator that stopped after it received the job cancels nothing (the next point); the text goes on to name `fairq status <id>`, `fairq cancel <id>` and `fairq kill <id>`.
- A coordinator that stops between the record of the job and its answer leaves a job with no owner, as before: a connection that no longer exists carries nothing.
- Ctrl-C on a job that starts at this moment can still be refused in silence ("starts now"); the command then waits on, and a second Ctrl-C stops the job. That is #335, a different cause, and D6 makes the command reach it where it died before. #335 is the next task, and this change does not touch it.

## The owner's decisions

Word for word; the question is in brackets.

On the first draft of the plan (2026-12-14):

- [The approach] "A: field + capability (Recommended)"
- [Where the signals are caught: option 1 is directly before the Submit] "pick option 1 and Name the 300 s wait during an unanswered Submit as a known limit in the PR, and record #335 as the next task."
- [The test seam] "Debug-only pause variable"
- [The size: option 1 is one PR with three commits] "pick option 1 and Owner OK for size: stop at about 650. Remeasure after switching to the pause variable; if it goes past 650, ask me."
- [A notice beside an older coordinator] "No notice (Recommended)"
- [The wording on SIGKILL in README.md, docs/agents.md and skills/fairq/SKILL.md] "Correct them here"
- [Lines 70 and 74 of AGENTS.md] "Yes, both lines (Recommended)"
- [A mixed-version run as build-time evidence] "Yes (Recommended)"

On its second revision:

- [The doc comment of `run` at src/commands.rs:6244-6246, which holds the same sentence as the three documents] "Correct it here (Recommended)"
- [The row for a hangup] "Keep it (Recommended)"
- [The wording of the corrected documents, as prototyped] "Accept (Recommended)"
- [The pause ends early once the command caught a signal] "Ends on a signal (Recommended)"

On the engineering review of that revision:

- [The text of a lost answer, "this command ends here and does not stop that job", false for a run that owns its job] "Correct it here (Recommended)"
- [How the coordinator reaches the ownership: every Submit through `handle`, and the id recorded afterwards] "One path via handle() (Recommended)"
- [The row for a signal while the Submit is unanswered: the test coordinator holds the Submit until the row frees it] "Gated refusal (Recommended)"
- [The row for a hangup, in a test run that ignores SIGHUP] "Reset in the child"

On its third revision:

- [The size: 666 changed lines by the measured count, past the stop at about 650] "One PR, new stop at ~750 (Recommended)"
- [The memory read before each heavy run: the Linux side and the Windows side, each with a floor] "Both, Windows 4 GB"
- [When the runs that were stopped are made] "Now, before rounds (Recommended)"
- [The wording of the text of a lost answer] "pick option 2 and fairq: this command ends here. If the coordinator received the job, it cancels it while it still waits; a job that already started keeps running, and fairq list shows it."

On its fourth revision:

- [Where the build folders of the planning runs live, so that the runs that were refused for memory can be made] "WSL disk for targets (Recommended)"

On the first review round of the plan:

- [The first commit copies the draft of this ADR with cp and checks it with cmp, instead of typing it] "cp + cmp is fine"
