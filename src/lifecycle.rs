// Modified by the local-resource-coordinator fork, 2026-10-01: tests pass the clocks Coordinator::new now takes (issue #17); tests use testutil::temp_dir (issue #5).
// Modified by the local-resource-coordinator fork, 2026-11-13: qex kill checks the job's identity before its first signal, with reap's check for a leader that ended, and a second refusal for group members qex could not verify (issue #163).
// Modified by the local-resource-coordinator fork, 2026-11-18: the program is named fairq (issue #28).
// Modified by the local-resource-coordinator fork, 2026-12-04: fairq kill takes the stages that wait, of every pipeline or fan-out that one request names, out of the queue first, under one lock, and then signals (issue #315).
// Modified by the local-resource-coordinator fork, 2026-12-08: fairq kill refuses, and sends no signal, when it cannot make its mark (issue #328).
// Modified by the local-resource-coordinator fork, 2026-12-08: fairq kill of a job between two attempts writes its mark and waits for the stop (issue #329).
// Modified by the local-resource-coordinator fork, 2026-12-09: the cancel step takes the reason of the record and is shared with fairq cancel, with the refusal for a record that fairq could not write (issue #322).
// Modified by the local-resource-coordinator fork, 2026-12-10: fairq cancel takes every job of one request out of the queue under one lock, in cancel_many (issue #339).
// Modified by the local-resource-coordinator fork, 2026-12-18: fairq run reads STARTING_WAIT (issue #360).
// Modified by the local-resource-coordinator fork, 2026-12-24: the answer to an abort says when its pause was not saved (issue #166).
//! This module stops jobs and deletes job records.
//!
//! fairq signals the process group of a job, and not the first process only. A
//! job that forks children thus stops completely, and no process stays and
//! holds memory that fairq counted.

use crate::daemon::{log, Coordinator, State};
use crate::job::{self, JobState, JobStatus};
use crate::paths;
use crate::proto::{AbortedJob, ErrorKind, Response};
use crate::supervisor::LeftGroup;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Reads a signal name such as `TERM`, `SIGTERM`, `KILL` or `9`.
pub fn parse_signal(s: &str) -> Result<i32, String> {
    let t = s.trim().to_ascii_uppercase();
    let t = t.strip_prefix("SIG").unwrap_or(&t);

    if let Ok(n) = t.parse::<i32>() {
        if (1..=64).contains(&n) {
            return Ok(n);
        }
        return Err(format!("the signal number {n} is not in the range 1 to 64"));
    }

    match t {
        "TERM" => Ok(libc::SIGTERM),
        "KILL" => Ok(libc::SIGKILL),
        "INT" => Ok(libc::SIGINT),
        "HUP" => Ok(libc::SIGHUP),
        "QUIT" => Ok(libc::SIGQUIT),
        "USR1" => Ok(libc::SIGUSR1),
        "USR2" => Ok(libc::SIGUSR2),
        other => Err(format!(
            "unknown signal `{other}`. Use TERM, KILL, INT, HUP, QUIT, USR1, USR2, or a number."
        )),
    }
}

/// Stops one job.
///
/// fairq sends the first signal, waits for the grace time, then sends `KILL`.
/// A job that handles `SIGTERM` can thus write its files before it stops.
pub fn kill(coord: &Arc<Coordinator>, id: uuid::Uuid, signal: i32, grace_secs: u64) -> Response {
    let deadline = std::time::Instant::now() + STARTING_WAIT;
    kill_before(coord, id, signal, grace_secs, deadline, false)
}

/// `kill`, with the end of its wait for a job between two attempts (#329). `asked` is true once
/// this request wrote the mark for such a job: its supervisor reads it before the next attempt.
fn kill_before(
    coord: &Arc<Coordinator>,
    id: uuid::Uuid,
    signal: i32,
    grace_secs: u64,
    deadline: std::time::Instant,
    mut asked: bool,
) -> Response {
    let (pid, pid_start, pid_ns) = loop {
        let mut state = coord.state.lock().unwrap();
        // Read the status file first. The supervisor writes the process id
        // there, and this command needs that value to signal the job.
        state.refresh_active();
        state.publish_changes();
        let job = match state.known(id) {
            Some(crate::daemon::Known::Live(job)) => job,
            Some(crate::daemon::Known::Stopped(job)) => return stopped(id, job.row.state, asked),
            None => {
                return Response::error(
                    ErrorKind::NoSuchJob,
                    format!("there is no job with the id {id}"),
                )
            }
        };

        match job.status.state {
            JobState::Queued => {
                return Response::error(
                    ErrorKind::WrongState,
                    format!("the job {id} waits in the queue. Use `fairq cancel {id}`."),
                )
            }
            s if s.is_terminal() => return stopped(id, s, asked),
            _ => {}
        }

        match job.status.pid {
            Some(p) => {
                break (
                    p,
                    job.status.pid_start_token,
                    job.status.pid_ns.clone().zip(job.status.pid_ns_init_start),
                )
            }
            // The record of a first attempt counts no attempt before it holds a pid.
            None if job.status.attempts == 0 => {
                return Response::error(
                    ErrorKind::WrongState,
                    format!("the job {id} starts now. Try the command again."),
                )
            }
            None => {}
        }
        drop(state);

        // Between two attempts of `--retries` there is no process to signal (#329).
        if !asked {
            if let Some(refusal) = record_the_kill(id) {
                return refusal;
            }
            asked = true;
        }
        if std::time::Instant::now() >= deadline {
            return Response::error(
                ErrorKind::WrongState,
                format!(
                    "the job {id} is between two attempts, and it did not stop in the time \
                     that fairq waits. fairq recorded the kill. Read `fairq status {id}`, and \
                     run the command again if the job operates."
                ),
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    // Record the cause BEFORE the signal.
    //
    // The kernel uses SIGKILL for an out-of-memory kill, and this command uses
    // the same signal. The state `oom` names the memory of the machine as the
    // cause, so a job that a person stopped must never take it: the reader who
    // sent this command knows the cause, and fairq must not give a different one.
    //
    // The mark goes to the disk first: the supervisor can read it right after the signal.
    // It is written again here after a wait, because an older supervisor deleted it (#329).
    if let Some(refusal) = record_the_kill(id) {
        return refusal;
    }

    // The check sits directly before the signal: a pid in a record is not a name (#163).
    let pid_ns = pid_ns.as_ref().map(|(ns, init)| (ns.as_str(), *init));
    if let Some(refusal) = refusal_before_the_first_signal(id, pid, pid_start, pid_ns) {
        // After this kill's mark, the record says how an attempt that ended did end (#329).
        if asked && !the_leader_left_its_group(pid, pid_start) && wait_a_turn(deadline) {
            return kill_before(coord, id, signal, grace_secs, deadline, true);
        }
        return refusal;
    }

    // Signal the process group. The supervisor put the job in its own group,
    // so this call reaches each child of the job.
    let sent = unsafe { libc::killpg(pid, signal) };
    if sent != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ESRCH) {
            // There is no process in that group. The job stopped in the moment
            // before this command. Report that result. A message that says
            // "the job received the signal" would be false.
            if asked && wait_a_turn(deadline) {
                return kill_before(coord, id, signal, grace_secs, deadline, true);
            }
            return no_process(id);
        }
        return Response::error(
            ErrorKind::Internal,
            format!("fairq could not signal the job {id}: {e}"),
        );
    }

    log(&format!("job {id} received the signal {signal}"));

    // Send KILL after the grace time. The job cannot avoid that signal.
    if signal != libc::SIGKILL && grace_secs > 0 {
        let coord = Arc::clone(coord);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(grace_secs));

            // Read the pid again after the sleep. The grace time is long: the
            // job can stop in it and the machine can give its number to a new
            // process, and a job with `--retries` can start a new attempt
            // with a new pid. The KILL goes to the group of the recorded pid
            // only while that pid is still the pid of this job, only while it
            // still leads its group, and only while the process has the start
            // time that the record gave at the first signal.
            let pid_now = {
                let state = coord.state.lock().unwrap();
                state
                    .jobs
                    .get(&id)
                    .filter(|j| j.status.state.is_active())
                    .and_then(|j| j.status.pid)
            };

            if pid_now == Some(pid) && the_job_leads_its_group(pid, pid_start) {
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                }
                log(&format!(
                    "job {id} did not stop in {grace_secs} seconds; fairq sent KILL"
                ));
            }
        });
    }

    Response::Ok
}

/// Waits one turn of kill's poll. Says no, at once, when the time of the kill ended.
fn wait_a_turn(deadline: std::time::Instant) -> bool {
    if std::time::Instant::now() >= deadline {
        return false;
    }
    std::thread::sleep(Duration::from_millis(100));
    true
}

/// The answer for a job that stopped: after a kill between two attempts, `killed` is `ok`.
fn stopped(id: uuid::Uuid, s: JobState, asked: bool) -> Response {
    if asked && s == JobState::Killed {
        return Response::Ok;
    }
    Response::error(
        ErrorKind::WrongState,
        format!("the job {id} stopped. Its state is `{s}`."),
    )
}

/// Writes the mark of a kill, or gives the refusal: with no mark a job can end as `failed`, and
/// `--retries` then starts again what a command stopped (#328).
fn record_the_kill(id: uuid::Uuid) -> Option<Response> {
    let made = paths::job_dir(&id)
        .map_err(|e| format!("{e:#}"))
        .and_then(|dir| {
            crate::enforce::mark_user_kill(&dir)
                .map_err(|e| format!("{}: {e}", dir.join("killed-by-user").display()))
        });
    made.err().map(|why| {
        log(&format!("job {id}: fairq could not record a kill: {why}"));
        Response::error(
            ErrorKind::Internal,
            format!(
                "fairq could not record the kill of the job {id}, so it sent no signal: {why}. \
                 Without that record a job that answers the signal with an exit code ends as \
                 `failed`, and `--retries` starts it again. Remove the cause and run the command \
                 again."
            ),
        )
    })
}

/// The test of both of kill's signals: the job's leader runs, leads its group and has the start
/// time that the record gives.
fn the_job_leads_its_group(pid: i32, pid_start: Option<u64>) -> bool {
    crate::sys::job_pid_alive(pid) && crate::sys::same_process_start(pid, pid_start)
}

/// Gives the refusal when group `pid` may not get kill's first signal, or `None`: a leader that
/// is no longer the job leaves a signal only for what the job left, as reap decides it.
fn refusal_before_the_first_signal(
    id: uuid::Uuid,
    pid: i32,
    pid_start: Option<u64>,
    pid_ns: Option<(&str, u64)>,
) -> Option<Response> {
    if the_job_leads_its_group(pid, pid_start) {
        return None;
    }
    if the_leader_left_its_group(pid, pid_start) {
        log(&format!(
            "job {id}: fairq leaves the process group {pid} alone: the job's leader {pid} runs \
             with the recorded start but leads another group"
        ));
        return Some(unconfirmed(id));
    }
    match crate::supervisor::check_what_the_job_left(id, pid, pid_start, pid_ns) {
        LeftGroup::TheJobs => None,
        LeftGroup::Nothing => Some(no_process(id)),
        LeftGroup::Unverified => Some(unconfirmed(id)),
    }
}

/// Says yes for a live process at `pid`, not a zombie, with the recorded start, that leads
/// another group than `pid`: the job's leader left its group.
fn the_leader_left_its_group(pid: i32, pid_start: Option<u64>) -> bool {
    if pid <= 0 || pid_start.is_none() || unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    let group = unsafe { libc::getpgid(pid) };
    !crate::sys::process_is_zombie(pid)
        && crate::sys::same_process_start(pid, pid_start)
        && group > 0
        && group != pid
}

/// The refusal for a job with no process left in its group.
fn no_process(id: uuid::Uuid) -> Response {
    log(&format!("job {id} has no process; it stopped already"));
    Response::error(
        ErrorKind::WrongState,
        format!(
            "the job {id} has no process. It stopped in the moment before this \
             command. Read `fairq status {id}` for the result."
        ),
    )
}

/// The refusal for a group whose members fairq could not verify as the job's.
fn unconfirmed(id: uuid::Uuid) -> Response {
    Response::error(
        ErrorKind::WrongState,
        format!(
            "fairq could not confirm that the processes left in the group of the job {id} are its \
             own, so it sent no signal. The log of the coordinator says why."
        ),
    )
}

/// Deletes the record of one job.
///
/// This command does not stop a job. A job that operates keeps its record.
pub fn clean(coord: &Arc<Coordinator>, id: uuid::Uuid) -> Response {
    // The dependency check and the removal from `state.jobs` are one critical
    // section. `handle_submit` validates dependencies under this same mutex,
    // so no submission can name this job in the window between the check and
    // the removal.
    let mut state = coord.state.lock().unwrap();

    match state.known(id) {
        None => {
            return Response::error(
                ErrorKind::NoSuchJob,
                format!("there is no job with the id {id}"),
            )
        }
        Some(job) if !job.state().is_terminal() => {
            return Response::error(
                ErrorKind::WrongState,
                format!(
                    "the job {id} is in the state `{}`. Stop it first with `fairq kill {id}`.",
                    job.state()
                ),
            )
        }
        Some(_) => {}
    }

    // Keep a job that a job in the queue needs.
    //
    // Without this rule, the record of the cause disappears, and a job that
    // waits for it cannot report why it did not run.
    //
    // This test is the LAST one, so every deletion meets it, whatever asked
    // for the deletion. It uses the rule of `crate::deps`, which `fairq clean`
    // and `fairq gc` use as well: one rule gives one answer, and a command
    // cannot say that it kept a record while this code deletes it.
    if let Some(hold) = crate::deps::hold_reason(&dep_nodes(&state), id) {
        // Each rule is a DIFFERENT relation, so each gets its own words. A
        // stage of a pipeline that no other stage waits for is not a job
        // that another job needs, and a message that says so is false.
        let text = match &hold {
            crate::deps::Hold::Needed(holders) => {
                let one = holders.len() == 1;
                format!(
                    "the job {id} is needed by {}. Wait for {}, or cancel {}.",
                    named(&state, holders),
                    if one { "that job" } else { "those jobs" },
                    if one { "it" } else { "them" }
                )
            }
            crate::deps::Hold::Pipeline(holders) => {
                let one = holders.len() == 1;
                format!(
                    "the job {id} belongs to a pipeline that has work left: {}. \
                         The record of a stage stays while the pipeline operates, so that \
                         a reader can see the whole pipeline. Wait for {}, or cancel {}.",
                    named(&state, holders),
                    if one { "that job" } else { "those jobs" },
                    if one { "it" } else { "them" }
                )
            }
        };

        return Response::error(ErrorKind::WrongState, text);
    }

    // Remove the job while the dependency check is still protected by the
    // same lock. A submit can run as soon as this lock goes, and it must then
    // see either the job throughout or no job throughout.
    let Some(removal) = remove_record(&mut state, id) else {
        return Response::error(
            ErrorKind::NoSuchJob,
            format!("there is no job with the id {id}"),
        );
    };
    state.publish_changes();
    drop(state);
    coord.notify();

    match finish_removal(removal) {
        Ok(()) => Response::Ok,
        Err(message) => Response::error(ErrorKind::Internal, message),
    }
}

/// Gives the records in the form that the rule of `crate::deps` reads.
///
/// The jobs that stopped are in the list as well: a stage that stopped still
/// belongs to its pipeline, and the rule counts it.
fn dep_nodes(state: &State) -> Vec<crate::deps::Node<'_>> {
    let live = state.jobs.values().map(|j| crate::deps::Node {
        id: j.status.id,
        group: j.status.group,
        terminal: j.status.state.is_terminal(),
        needs: &j.spec.needs,
        after: &j.spec.after,
    });
    let stopped = state.stopped.values().map(|j| crate::deps::Node {
        id: j.row.id,
        group: j.row.group,
        terminal: true,
        needs: &j.needs,
        after: &j.after,
    });
    live.chain(stopped).collect()
}

/// Names jobs for a sentence, as `a1b2c3d4 (train), e5f6a7b8 (test)`.
fn named(state: &State, ids: &[uuid::Uuid]) -> String {
    ids.iter()
        .filter_map(|holder| {
            state
                .known(*holder)
                .map(|j| format!("{} ({})", &holder.to_string()[..8], j.display_name()))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The removal of one record, in two parts.
///
/// `remove_record` changes the memory of the coordinator, and it runs under the
/// lock. `finish_removal` does the disk work, and it must NOT run under the
/// lock: the deletion of a large log is slow, and a lock held for it stops the
/// scheduler. This structure carries what the second part needs from the
/// first.
pub struct Removal {
    id: uuid::Uuid,
    /// The name as the record held it, and the rest of the line that the
    /// history keeps.
    name: String,
    submitted_at: u64,
    state: JobState,
    /// The jobs that named the removed job as their cause, with the text that
    /// each one carries now.
    dependents: Vec<(uuid::Uuid, String)>,
}

/// Takes one record out of the memory of the coordinator.
///
/// The caller holds the lock, and it made the checks: the job stopped, and no
/// job needs its record. Gives `None` when there is no such job.
fn remove_record(state: &mut State, id: uuid::Uuid) -> Option<Removal> {
    let (name, submitted_at, cause) = match state.known(id)? {
        crate::daemon::Known::Live(j) => {
            (j.status.name.clone(), j.status.submitted_at, j.status.state)
        }
        crate::daemon::Known::Stopped(j) => (j.row.name.clone(), j.row.submitted_at, j.row.state),
    };
    state.forget_job(id);
    // The SAFE name: this value goes into a sentence that a reader sees,
    // through `status.error`. See `job::safe_name`.
    let cause_name = job::safe_name(&name);

    state.queue.retain(|q| *q != id);

    // Free the dedupe key of this job with its record.
    //
    // The key must go at the same moment as the record. A key that names a job
    // with no record would give an id that `fairq status` cannot answer, and the
    // caller could not learn anything about the work.
    crate::daemon::release_dedupe(state, id);

    // Make each job that names this job as its cause self-contained.
    //
    // A skipped job holds `caused_by` and a text that says "Read `fairq logs X`
    // for the cause". After the deletion of X, that text sends the reader to a
    // job that does not exist. The one thing that `caused_by` exists to give
    // would then be lost.
    //
    // Write the name and the state of the deleted job into the text of each
    // dependent, so the record still answers the question. A dependent is a
    // job that fairq skipped, so it stopped, and it can be in either map.
    let text = format!(
        "the job `{cause_name}` ({cause}) did not succeed, so this job did not run. \
         Its record is deleted, so there is no log to read."
    );
    let mut dependents = Vec::new();
    for job in state.jobs.values_mut() {
        if job.status.caused_by != Some(id) {
            continue;
        }
        job.status.error = Some(text.clone());
        job.status.caused_by = None;
        dependents.push((job.status.id, text.clone()));
    }
    for job in state.stopped.values_mut() {
        if job.caused_by != Some(id) {
            continue;
        }
        job.row.error = Some(text.clone());
        job.caused_by = None;
        dependents.push((job.row.id, text.clone()));
    }

    Some(Removal {
        id,
        name,
        submitted_at,
        state: cause,
        dependents,
    })
}

/// Does the disk work of one removal.
///
/// Gives the fault when the directory stays. Such a record is not deleted: the
/// next coordinator reads the directory and holds the job again.
fn finish_removal(removal: Removal) -> Result<(), String> {
    // The record of a dependent on the disk is the record that a reader of
    // that job gets, so the new text goes there. The dependent stopped, so no
    // supervisor writes its record in this moment.
    for (dep, text) in removal.dependents {
        let Ok(dir) = paths::job_dir(&dep) else {
            continue;
        };
        if let Ok(mut status) = job::read_status(&dir) {
            status.error = Some(text);
            status.caused_by = None;
            job::write_status(&dir, &status).ok();
        }
    }

    // Record the removal before deleting the directory. A reader of history
    // can then learn that this job existed and that its work happened.
    crate::history::record_removed(
        removal.id,
        &removal.name,
        removal.submitted_at,
        removal.state,
    );

    let dir = paths::job_dir(&removal.id).map_err(|e| e.to_string())?;

    // Let a stop hook of this job end first. It writes its verdict into this
    // directory AFTER the job has its final state, and a file that arrives in
    // the middle of the deletion leaves the directory in place with no record
    // for it. The wait has an end of its own: `hook::still_runs` gives `false`
    // for a hook that is older than its limit. See that function.
    let limit = crate::config::Config::load_short()
        .ok()
        .and_then(|cfg| cfg.hook_timeout().ok())
        .unwrap_or(std::time::Duration::from_secs(30));
    while crate::hook::still_runs(&dir, limit, crate::sys::now_secs()) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("fairq could not delete {}: {e}", dir.display())),
    }
}

/// What the part of an abort that runs under the lock decided.
///
/// The lists name jobs, and the counts come from the lists. A number that a
/// later change computed from the request would say what the reader asked
/// for, and the answer must say what fairq did.
pub struct AbortPlan {
    /// The jobs that waited and that the plan cancelled, with the record that
    /// each one holds now. The caller writes each record to the disk and runs
    /// the stop hook, as `fairq cancel` does.
    pub cancelled: Vec<(uuid::Uuid, JobStatus)>,
    /// The queued jobs whose record fairq could not write. Each one stays in
    /// the queue, and the answer names it.
    pub not_cancelled: Vec<AbortedJob>,
    /// The jobs of the scope that operate: each one is a job to signal.
    pub running: Vec<(uuid::Uuid, String)>,
    /// The jobs that wait or operate outside the scope.
    pub outside: usize,
    /// The receipt of the pause request that the plan added.
    pub pause: Option<crate::proto::PauseReceipt>,
    /// Why that request is not on the disk. It holds the queue all the same: a refusal would
    /// leave the jobs to start.
    pub pause_not_saved: Option<String>,
}

/// Tests one job against the scope of an abort.
///
/// Every part of the scope narrows it, and a part that is `None` narrows
/// nothing. The directory is the directory OF THE JOB, as `fairq status` shows
/// it, and not the directory of the process that submitted it: a reader can
/// see the first one on every record.
///
/// `boot` is the identifier of the current start of the machine. The start
/// time of a process counts from that start, and a queued record survives a
/// restart of the machine, so a record from an earlier start could name a
/// process of this start by accident. Such a record is outside every context.
fn in_scope(job: &crate::daemon::Job, scope: &crate::proto::AbortScope, boot: &str) -> bool {
    if let Some(dir) = &scope.cwd {
        if Path::new(&job.status.cwd) != Path::new(dir) {
            return false;
        }
    }
    if let Some(caller) = &scope.submitter {
        if job.status.boot_id.as_deref() != Some(boot) {
            return false;
        }
        if !crate::context::shared(&job.status.submitter, caller) {
            return false;
        }
    }
    scope.tags.is_empty() || scope.tags.iter().any(|t| job.spec.tags.contains(t))
}

/// The part of an abort that runs under the lock: the pause, the cancel, and
/// the list of the jobs to signal.
///
/// THE THREE STEPS ARE ONE LOCK HOLD, AND THAT IS THE WHOLE GUARANTEE. The
/// scheduler moves a job from the queue to a process under this same lock,
/// and it reads the pause there. So after this function returns, every job
/// that waited in the scope is cancelled, every job of the scope that left the
/// queue is in `running`, and no job of the queue can start until a resume.
/// A command that paused, released the lock, and then cancelled would let the
/// scheduler start a job between the two steps, which is the fault that a
/// cancel loop in a script has.
///
/// THE RECORD OF A CANCELLED JOB STAYS, in the state `cancelled`, exactly as
/// after `fairq cancel`. A reader that waits for the job, a reader that asks
/// `fairq status`, and the stop hook each need that record, and each must get
/// the answer that a cancel gives. `fairq clean cancelled` deletes the records.
pub fn plan_abort(
    state: &mut State,
    scope: &crate::proto::AbortScope,
    by_pid: i32,
    issuer: Option<Vec<crate::job::Ancestor>>,
    boot: &str,
) -> AbortPlan {
    // The process id of each job that operates comes from the disk. Without
    // this read, a job that started a moment ago has no pid and no signal
    // reaches it.
    state.refresh_active();

    // The pause comes FIRST. It is a request of its own, with no end, and it
    // changes no request that stood before: see `pause::PauseRecord`.
    let created = state.paused.add_queue(crate::daemon::new_request(
        by_pid,
        Some(String::from("fairq abort")),
        None,
        issuer,
    ));
    let pause = state
        .paused
        .queue
        .last()
        .map(|r| crate::proto::PauseReceipt {
            pause_id: r.id.clone(),
            created,
            until: None,
        });
    let pause_not_saved = state.save_pause();

    let now = crate::sys::now_secs();
    let mut cancelled = Vec::new();
    let mut not_cancelled = Vec::new();
    let mut running = Vec::new();
    let mut outside = 0usize;
    for job in state.jobs.values_mut() {
        if !in_scope(job, scope, boot) {
            if !job.status.state.is_terminal() {
                outside += 1;
            }
            continue;
        }
        match job.status.state {
            JobState::Queued => {
                // THE RECORD GOES TO THE DISK FIRST, UNDER THE LOCK, AND THE
                // MEMORY FOLLOWS. A coordinator can die at any moment, and
                // the next coordinator reads the disk. A record that this
                // coordinator cancelled in memory and did not write would
                // come back as a queued job, and one `fairq resume queue` would
                // start the work that the abort stopped. A record that fairq
                // could not write therefore stays queued in memory as well,
                // and the answer names it: the count of cancelled jobs is the
                // count of records on the disk that say so.
                //
                // The write does not wait for the disk. Every other request
                // waits for this lock, and a wait for the disk on each of
                // thousands of records would hold them all for the whole
                // abort. The page cache survives the death of the
                // coordinator, which is the death that this write protects
                // against.
                match cancel_under_the_lock(job, now, None) {
                    Ok(()) => cancelled.push((job.status.id, job.status.clone())),
                    Err(why) => {
                        log(&format!(
                            "fairq abort could not write the record of the job {}: {why}",
                            job.status.id
                        ));
                        not_cancelled.push(AbortedJob {
                            id: job.status.id,
                            name: job.status.display_name(),
                            why,
                        });
                    }
                }
            }
            JobState::Starting | JobState::Running => {
                running.push((job.status.id, job.status.display_name()));
            }
            _ => {}
        }
    }

    // One pass over the queue for every cancelled job. A pass for each job
    // would cost the square of the queue, and the queue is large exactly when
    // this command matters.
    let gone: std::collections::HashSet<uuid::Uuid> = cancelled.iter().map(|(id, _)| *id).collect();
    state.queue.retain(|q| !gone.contains(q));
    state.publish_changes();

    AbortPlan {
        cancelled,
        not_cancelled,
        running,
        outside,
        pause,
        pause_not_saved,
    }
}

/// Cancels one job that waits, under the lock: the record goes to the disk first, as `plan_abort`
/// says. The caller takes the id out of the queue.
pub fn cancel_under_the_lock(
    job: &mut crate::daemon::Job,
    now: u64,
    reason: Option<String>,
) -> Result<(), String> {
    let mut next = job.status.clone();
    next.state = JobState::Cancelled;
    next.finished_at = Some(now);
    next.blocked_reason = None;
    // A cancel that a person asked for leaves no error text (`None`). See
    // `cancel_queued` in the daemon module.
    next.error = reason;
    let dir = paths::job_dir(&job.status.id).map_err(|e| e.to_string())?;
    job::write_status_unsynced(&dir, &next).map_err(|e| format!("{e:#}"))?;
    job.status = next.into();
    Ok(())
}

/// The refusal for a cancel whose record did not reach the disk (#315, #322).
pub fn not_written(id: uuid::Uuid, why: &str) -> Response {
    Response::error(
        ErrorKind::Internal,
        format!(
            "fairq could not write the record of the job {id}, so the job stays in the queue: \
             {why}"
        ),
    )
}

/// Names the variable that makes the coordinator stop after the lock section
/// of an abort. **This variable exists for the tests of fairq**, and a release
/// build does not read it.
#[cfg(debug_assertions)]
const CRASH_AFTER_PLAN: &str = "FAIRQ_TEST_CRASH_AFTER_ABORT_PLAN";

/// How long an abort waits for a job that is between the queue and its first
/// process.
///
/// The scheduler took such a job out of the queue before the abort, so the
/// abort must signal it, and the signal needs the pid that the supervisor
/// writes a moment after the fork. A job that has no pid after this time is
/// reported. A kill of a job between two attempts waits this long for its stop.
pub(crate) const STARTING_WAIT: Duration = Duration::from_secs(5);

/// Tests if a job left the queue and has no process yet.
fn starts_now(coord: &Arc<Coordinator>, id: uuid::Uuid) -> bool {
    let state = coord.state.lock().unwrap();
    state
        .jobs
        .get(&id)
        .map(|j| j.status.state.is_active() && j.status.pid.is_none())
        .unwrap_or(false)
}

/// Signals each job and gives the last answer of `kill` for it. A job between the queue and its
/// first process has no pid yet, so it gets the signal again until `STARTING_WAIT` ends.
fn signal_each<T>(
    coord: &Arc<Coordinator>,
    mut pending: Vec<(uuid::Uuid, T)>,
    signal: i32,
    grace_secs: u64,
) -> Vec<(uuid::Uuid, T, Response)> {
    let deadline = std::time::Instant::now() + STARTING_WAIT;
    let mut answers = Vec::new();
    loop {
        let mut later = Vec::new();
        for (id, with) in pending {
            let answer = kill_before(coord, id, signal, grace_secs, deadline, false);
            // Only a job with no pid yet is asked again: a fault of fairq is the answer (#328).
            let no_pid = matches!(
                answer,
                Response::Error {
                    kind: ErrorKind::WrongState,
                    ..
                }
            );
            if no_pid && starts_now(coord, id) && std::time::Instant::now() < deadline {
                later.push((id, with));
            } else {
                answers.push((id, with, answer));
            }
        }
        if later.is_empty() {
            return answers;
        }
        std::thread::sleep(Duration::from_millis(100));
        pending = later;
    }
}

/// Stops the jobs of one scope, and empties their part of the queue.
///
/// See `plan_abort` for the part that gives the guarantee. This function does
/// the disk work outside the lock, and it then stops each job that operates
/// with `kill`, which is the one way that fairq stops a process tree.
pub fn abort(
    coord: &Arc<Coordinator>,
    scope: crate::proto::AbortScope,
    keep_running: bool,
    grace_secs: u64,
    by_pid: i32,
    peer: Option<i32>,
) -> Response {
    let boot = crate::sys::boot_id();
    // Before the lock, and long before the answer: the command still waits,
    // so its chain is still there to read. See `daemon::issuer_chain`.
    let issuer = crate::daemon::issuer_chain(coord, peer);
    let plan = {
        let mut state = coord.state.lock().unwrap();
        plan_abort(&mut state, &scope, by_pid, issuer.clone(), &boot)
    };
    // Wake the scheduler, so the jobs that wait get the pause as their reason.
    coord.notify();

    // A test of fairq stops the coordinator here, in the moment after the lock
    // and before any answer. The next coordinator must then hold every
    // cancelled job as cancelled. A release build has no such switch: a
    // coordinator inherits the environment of the shell that started it, and
    // a variable that a person left set must not stop a real queue.
    #[cfg(debug_assertions)]
    if std::env::var_os(CRASH_AFTER_PLAN).is_some() {
        log("fairq stops here because FAIRQ_TEST_CRASH_AFTER_ABORT_PLAN is set");
        std::process::abort();
    }

    // The stop hook, for each cancelled job, outside the lock: a reader whose
    // filter names `cancelled` gets one line for each job, as after
    // `fairq cancel`. The record itself went to the disk under the lock.
    for (id, status) in &plan.cancelled {
        if let Ok(dir) = paths::job_dir(id) {
            crate::hook::fire_detached(&dir, status);
        }
    }

    let mut signalled = Vec::new();
    let mut not_stopped = Vec::new();
    let mut continues = Vec::new();

    if keep_running {
        continues.extend(plan.running.into_iter().map(|(id, _)| id));
    } else {
        for (id, name, answer) in signal_each(coord, plan.running, libc::SIGTERM, grace_secs) {
            match answer {
                Response::Ok => signalled.push(id),
                Response::Error { message, .. } => not_stopped.push(AbortedJob {
                    id,
                    name,
                    why: message,
                }),
                other => not_stopped.push(AbortedJob {
                    id,
                    name,
                    why: format!("fairq gave an answer that this command cannot read: {other:?}"),
                }),
            }
        }
    }

    log(&format!(
        "fairq abort: {} cancelled, {} not cancelled, {} signalled, {} not stopped, \
         {} continue, {} outside the scope; the queue is paused",
        plan.cancelled.len(),
        plan.not_cancelled.len(),
        signalled.len(),
        not_stopped.len(),
        continues.len(),
        plan.outside,
    ));

    Response::Aborted {
        cancelled: plan.cancelled.len(),
        not_cancelled: plan.not_cancelled,
        signalled,
        not_stopped,
        continues,
        outside: plan.outside,
        pause: plan.pause,
        pause_not_saved: plan.pause_not_saved,
        pauses: crate::pause::views(&coord.state.lock().unwrap().paused.queue, issuer.as_deref()),
    }
}

/// Pauses `kill_many` after the signals of each target, in milliseconds. **This variable exists
/// for the tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const PAUSE_AFTER_KILL_SIGNALS: &str = "FAIRQ_TEST_PAUSE_AFTER_KILL_SIGNALS_MS";

/// Makes the line of a `CancelMany` or a `KillMany` for one job: `done`, or the refusal.
pub fn stop_line(id: uuid::Uuid, done: &str, answer: Response) -> crate::proto::StopLine {
    match answer {
        Response::Error { message, kind } => crate::proto::StopLine {
            id,
            did: String::from("refused"),
            refusal: Some(message),
            kind: Some(kind),
        },
        _ => crate::proto::StopLine {
            id,
            did: String::from(done),
            refusal: None,
            kind: None,
        },
    }
}

/// Answers a `KillMany` (#315). A target is the ids of one text and whether it named a pipeline.
/// EVERY pipeline of the request leaves the queue FIRST, under ONE lock: a signal frees a slot.
pub fn kill_many(
    coord: &Arc<Coordinator>,
    targets: &[(&[uuid::Uuid], bool)],
    signal: i32,
    grace_secs: u64,
) -> Vec<Vec<crate::proto::StopLine>> {
    let now = crate::sys::now_secs();
    let mut lines = std::collections::HashMap::new();
    let mut left = Vec::new();
    let mut operate = vec![Vec::new(); targets.len()];
    {
        let mut state = coord.state.lock().unwrap();
        state.refresh_active();
        for (n, (ids, _)) in targets.iter().enumerate().filter(|(_, (_, whole))| *whole) {
            for &id in *ids {
                let stopped = matches!(state.known(id), Some(crate::daemon::Known::Stopped(_)));
                let (done, answer) = match state.jobs.get_mut(&id) {
                    Some(job) if job.status.state == JobState::Queued => {
                        match cancel_under_the_lock(job, now, None) {
                            Ok(()) => {
                                left.push((id, job.status.clone()));
                                ("left-the-queue", Response::Ok)
                            }
                            Err(why) => ("refused", not_written(id, &why)),
                        }
                    }
                    Some(job) if job.status.state.is_terminal() => {
                        ("already-stopped", Response::Ok)
                    }
                    None if stopped => ("already-stopped", Response::Ok),
                    // A stage that operates, or a record that `fairq clean` took: `kill` answers.
                    _ => {
                        operate[n].push((id, ()));
                        continue;
                    }
                };
                lines.insert((n, id), stop_line(id, done, answer));
            }
        }
        let gone: std::collections::HashSet<uuid::Uuid> = left.iter().map(|(id, _)| *id).collect();
        state.queue.retain(|q| !gone.contains(q));
        state.publish_changes();
    }
    coord.notify();

    // The stop hook of each stage that left the queue, before the signals, as `abort` runs it.
    for (id, status) in &left {
        if let Ok(dir) = paths::job_dir(id) {
            crate::hook::fire_detached(&dir, status);
        }
    }

    for (n, ((ids, whole), pending)) in targets.iter().zip(operate).enumerate() {
        let signalled = if *whole {
            signal_each(coord, pending, signal, grace_secs)
        } else {
            // ONE named job keeps the answer of `kill`, also when it waits or starts.
            let one = |&id: &uuid::Uuid| (id, (), kill(coord, id, signal, grace_secs));
            ids.iter().map(one).collect()
        };
        // A test holds the kill here: a version that signals before every pipeline left the
        // queue leaves this time for a stage to start.
        #[cfg(debug_assertions)]
        if let Some(ms) = std::env::var(PAUSE_AFTER_KILL_SIGNALS)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|_| !signalled.is_empty())
        {
            log(&format!(
                "fairq pauses {ms} ms after the signals of a kill because \
                 {PAUSE_AFTER_KILL_SIGNALS} is set"
            ));
            std::thread::sleep(Duration::from_millis(ms));
        }
        for (id, (), answer) in signalled {
            lines.insert((n, id), stop_line(id, "signalled", answer));
        }
    }

    // Outside the lock, as `cancel_queued` does it: the write that waits for the disk.
    for (id, status) in &left {
        if let Ok(dir) = paths::job_dir(id) {
            if let Err(e) = job::write_status(&dir, status) {
                log(&format!(
                    "the cancelled record of the job {id} did not reach the disk: {e:#}"
                ));
            }
        }
    }

    let of = |(n, (ids, _)): (usize, &(&[uuid::Uuid], bool))| {
        ids.iter()
            .filter_map(|id| lines.remove(&(n, *id)))
            .collect()
    };
    targets.iter().enumerate().map(of).collect()
}

/// Pauses `cancel_many` after the jobs of each name, with the lock held, in milliseconds. **This
/// variable exists for the tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const PAUSE_AFTER_CANCEL_NAME: &str = "FAIRQ_TEST_PAUSE_AFTER_CANCEL_NAME_MS";

/// Answers a `CancelMany` (#339). EVERY job of the request leaves the queue under ONE lock: a job
/// that waits for a cancelled job starts, or is skipped, as soon as the lock is free.
pub fn cancel_many(
    coord: &Arc<Coordinator>,
    targets: &[(&[crate::proto::NamedJob], bool)],
) -> Vec<Vec<crate::proto::StopLine>> {
    let now = crate::sys::now_secs();
    let mut left = Vec::new();
    let mut lines = Vec::new();
    {
        let mut state = coord.state.lock().unwrap();
        for (jobs, whole) in targets {
            let mut of_this_name = Vec::new();
            for named in *jobs {
                let id = named.id;
                // The state of this moment, so a later name finds what an earlier name cancelled.
                let known = state.known(id).map(|j| j.state());
                let (done, answer) = match state.jobs.get_mut(&id) {
                    Some(job) if job.status.state == JobState::Queued => {
                        match cancel_under_the_lock(job, now, None) {
                            Ok(()) => {
                                left.push((id, job.status.clone()));
                                ("left-the-queue", Response::Ok)
                            }
                            Err(why) => ("refused", not_written(id, &why)),
                        }
                    }
                    _ => match known {
                        Some(s) if *whole && s.is_terminal() => ("already-stopped", Response::Ok),
                        Some(s) => ("refused", crate::daemon::refusal_for_a_cancel(id, s)),
                        // `fairq clean` took the record after the name was read.
                        None if *whole && named.state.is_terminal() => {
                            ("already-stopped", Response::Ok)
                        }
                        None => ("refused", crate::daemon::no_such_job(id)),
                    },
                };
                of_this_name.push(stop_line(id, done, answer));
            }
            lines.push(of_this_name);
            // A test holds the cancel here: a version that frees the lock between two names
            // leaves this time for the scheduler to start or skip a job of a later name.
            #[cfg(debug_assertions)]
            if let Some(ms) = std::env::var(PAUSE_AFTER_CANCEL_NAME)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
            {
                log(&format!(
                    "fairq pauses {ms} ms after a name of a cancel because \
                     {PAUSE_AFTER_CANCEL_NAME} is set"
                ));
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
        let gone: std::collections::HashSet<uuid::Uuid> = left.iter().map(|(id, _)| *id).collect();
        state.queue.retain(|q| !gone.contains(q));
        state.publish_changes();
    }
    coord.notify();

    // Outside the lock, as `cancel_queued` does it: the write that waits for the disk, and then
    // the stop hook of each job that left the queue.
    for (id, status) in &left {
        if let Ok(dir) = paths::job_dir(id) {
            if let Err(e) = job::write_status(&dir, status) {
                log(&format!(
                    "the cancelled record of the job {id} did not reach the disk: {e:#}"
                ));
            }
            crate::hook::fire_detached(&dir, status);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn queued_job(boot: Option<&str>, chain: Vec<crate::job::Ancestor>) -> crate::daemon::Job {
        let spec = crate::spec::JobSpec {
            id: uuid::Uuid::new_v4(),
            name: "t".into(),
            cwd: "/".into(),
            command: vec!["true".into()],
            env: Default::default(),
            cpu: 1,
            mem: 1 << 20,
            timeout: None,
            max_queue_time: None,
            tags: vec![],
            priority: 0,
            env_capture: crate::config::EnvCapture::None,
            claim_source: "explicit".into(),
            cpu_source: "explicit".into(),
            mem_source: "explicit".into(),
            group: None,
            group_name: None,
            locks: vec![],
            claims: Default::default(),
            retries: 0,
            nice: None,
            needs: vec![],
            after: vec![],
            dedupe_key: None,
            dedupe_window: 0,
            learn_key: None,
            submitted_at: 0,
        };
        let mut status = JobStatus::new(&spec);
        status.boot_id = boot.map(String::from);
        status.submitter = chain;
        crate::daemon::Job {
            spec,
            status: status.into(),
            supervisor_pid: None,
        }
    }

    fn chain() -> Vec<crate::job::Ancestor> {
        vec![
            crate::job::Ancestor {
                pid: 50,
                ppid: 1,
                start: Some(7),
                name: "claude".into(),
                cwd: None,
                terminal: true,
            },
            crate::job::Ancestor {
                pid: 1,
                ppid: 0,
                start: Some(0),
                name: "systemd".into(),
                cwd: None,
                terminal: false,
            },
        ]
    }

    /// Points the state directory at a directory of this test.
    ///
    /// `plan_abort` writes the pause file, and a unit test inherits the
    /// environment of the person who runs it. Without this guard the test
    /// would pause the real queue of that person.
    fn isolated_state() -> (
        std::sync::MutexGuard<'static, ()>,
        crate::testutil::EnvVar,
        std::path::PathBuf,
    ) {
        let lock = crate::testutil::env_lock();
        let dir = crate::testutil::temp_dir().join(format!(
            "fairq-lifecycle-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let var = crate::testutil::EnvVar::set("XDG_STATE_HOME", dir.to_str().unwrap());
        (lock, var, dir)
    }

    /// A record from an earlier start of the machine is outside the context,
    /// whatever its chain says: the start time of a process counts from the
    /// start of the machine, so the chain can name a process of this start by
    /// accident.
    #[test]
    fn a_record_from_an_earlier_start_of_the_machine_is_outside_the_context() {
        let (_lock, _var, dir) = isolated_state();
        let coord = Arc::new(Coordinator::new(
            crate::config::Config::default(),
            0,
            crate::config::LookClocks::now(),
        ));
        let mut state = coord.state.lock().unwrap();
        let this_start = queued_job(Some("boot-now"), chain());
        let earlier_start = queued_job(Some("boot-before"), chain());
        let ids = [this_start.status.id, earlier_start.status.id];
        for job in [this_start, earlier_start] {
            // The cancel goes to the disk first, so each job needs its
            // directory, as a submission makes it.
            std::fs::create_dir_all(paths::job_dir(&job.status.id).unwrap()).unwrap();
            state.queue.push(job.status.id);
            state.jobs.insert(job.status.id, job);
        }

        let scope = crate::proto::AbortScope {
            cwd: Some("/".into()),
            submitter: Some(chain()),
            tags: vec![],
        };
        let plan = plan_abort(&mut state, &scope, 1, None, "boot-now");

        assert_eq!(plan.cancelled.len(), 1);
        assert_eq!(plan.cancelled[0].0, ids[0]);
        assert_eq!(plan.outside, 1);
        assert_eq!(state.jobs[&ids[1]].status.state, JobState::Queued);
        drop(state);
        std::fs::remove_dir_all(dir).ok();
    }

    /// An abort waits for the pid of a job that is between the queue and its
    /// first process, and then signals it.
    ///
    /// WHAT THIS TEST OBSERVES: the wait, with a pid that arrives late. The
    /// job is `starting` with no pid, as the coordinator holds it in the
    /// moment after the scheduler took it and before the supervisor wrote the
    /// pid. A thread of the test then gives it the pid of a process that the
    /// test owns, in its own process group, as the supervisor would. A race
    /// against a real supervisor cannot hold that window open, so this test
    /// makes the state instead of racing for it.
    #[test]
    fn an_abort_waits_for_the_pid_of_a_job_that_starts() {
        use std::os::unix::process::CommandExt;

        let (_lock, _var, dir) = isolated_state();
        let coord = Arc::new(Coordinator::new(
            crate::config::Config::default(),
            0,
            crate::config::LookClocks::now(),
        ));
        let mut job = queued_job(Some("boot"), chain());
        job.status.state = JobState::Starting;
        job.status.pid = None;
        let id = job.status.id;
        std::fs::create_dir_all(paths::job_dir(&id).unwrap()).unwrap();
        coord.state.lock().unwrap().jobs.insert(id, job);

        // The process that the job "starts": a child of this test, in its own
        // group, so that the signal reaches it and nothing else.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("the test cannot start sleep");
        let pid = child.id() as i32;

        let late = Arc::clone(&coord);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            let mut state = late.state.lock().unwrap();
            if let Some(job) = state.jobs.get_mut(&id) {
                job.status.state = JobState::Running;
                job.status.pid = Some(pid);
            }
        });

        let answer = abort(
            &coord,
            crate::proto::AbortScope::default(),
            false,
            0,
            1,
            None,
        );
        writer.join().unwrap();

        let (signalled, not_stopped) = match answer {
            Response::Aborted {
                signalled,
                not_stopped,
                ..
            } => (signalled, not_stopped),
            other => panic!("the abort gave {other:?}"),
        };
        assert_eq!(
            not_stopped,
            Vec::<AbortedJob>::new(),
            "the abort must wait for the pid and then signal the job"
        );
        assert_eq!(signalled, vec![id]);

        let status = child.wait().expect("the test cannot reap its child");
        assert!(
            !status.success(),
            "the signal must reach the process of the job: {status:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A kill of a group waits for the pid of a stage that starts, as an abort does. The test
    /// makes that state: a race against a real supervisor cannot hold the window open.
    #[test]
    fn a_kill_of_a_group_waits_for_the_pid_of_a_stage_that_starts() {
        use std::os::unix::process::CommandExt;

        let (_lock, _var, dir) = isolated_state();
        let coord = Arc::new(Coordinator::new(
            crate::config::Config::default(),
            0,
            crate::config::LookClocks::now(),
        ));
        let mut job = queued_job(Some("boot"), chain());
        job.status.state = JobState::Starting;
        job.status.pid = None;
        let id = job.status.id;
        std::fs::create_dir_all(paths::job_dir(&id).unwrap()).unwrap();
        coord.state.lock().unwrap().jobs.insert(id, job);

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("the test cannot start sleep");
        let pid = child.id() as i32;

        let late = Arc::clone(&coord);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            let mut state = late.state.lock().unwrap();
            if let Some(job) = state.jobs.get_mut(&id) {
                job.status.state = JobState::Running;
                job.status.pid = Some(pid);
            }
        });

        let lines = kill_many(&coord, &[(&[id][..], true)], libc::SIGTERM, 0);
        writer.join().unwrap();

        assert_eq!(
            lines,
            vec![vec![stop_line(id, "signalled", Response::Ok)]],
            "the kill must wait for the pid and then signal the stage"
        );
        let status = child.wait().expect("the test cannot reap its child");
        assert!(
            !status.success(),
            "the signal must reach the process of the stage: {status:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Makes a coordinator that holds one job with no pid and a folder: the state and the count of
    /// attempts given. Gives the folder of the job too.
    fn a_job_with_no_pid(
        state: JobState,
        attempts: u32,
    ) -> (Arc<Coordinator>, uuid::Uuid, PathBuf) {
        let coord = Arc::new(Coordinator::new(
            crate::config::Config::default(),
            0,
            crate::config::LookClocks::now(),
        ));
        let mut job = queued_job(Some("boot"), chain());
        job.status.state = state;
        job.status.pid = None;
        job.status.attempts = attempts;
        let id = job.status.id;
        let folder = paths::job_dir(&id).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        coord.state.lock().unwrap().jobs.insert(id, job);
        (coord, id, folder)
    }

    /// A kill between two attempts that arrives after the supervisor read the mark signals the
    /// attempt that started. The test makes that state: no race holds the window open.
    #[test]
    fn a_kill_between_two_attempts_signals_an_attempt_that_started() {
        use std::os::unix::process::CommandExt;

        let (_lock, _var, dir) = isolated_state();
        let (coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("the test cannot start sleep");
        let pid = child.id() as i32;
        let late = Arc::clone(&coord);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let mut state = late.state.lock().unwrap();
            state.jobs.get_mut(&id).unwrap().status.pid = Some(pid);
        });

        let answer = kill(&coord, id, libc::SIGTERM, 0);
        writer.join().unwrap();

        assert!(matches!(answer, Response::Ok), "{answer:?}");
        assert!(crate::enforce::was_user_killed(&folder));
        let status = child.wait().expect("the test cannot reap its child");
        assert!(
            !status.success(),
            "the signal reaches the attempt: {status:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A kill between two attempts answers `ok` when the record says `killed` after its mark.
    #[test]
    fn a_kill_between_two_attempts_answers_ok_when_the_job_stops() {
        let (_lock, _var, dir) = isolated_state();
        let (coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);
        let mut stopped = coord.state.lock().unwrap().jobs[&id].status.clone();
        stopped.state = JobState::Killed;
        let record = folder.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                crate::enforce::was_user_killed(&record),
                "the mark came first"
            );
            job::write_status(&record, &stopped).unwrap();
        });

        let answer = kill(&coord, id, libc::SIGTERM, 0);
        writer.join().unwrap();

        assert!(matches!(answer, Response::Ok), "{answer:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A kill between two attempts that cannot make its mark is refused at once, and a kill
    /// whose wait ends says that it recorded the kill.
    #[test]
    fn a_kill_between_two_attempts_names_a_mark_it_cannot_make_and_a_wait_that_ended() {
        let (_lock, _var, dir) = isolated_state();
        let (coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);

        std::fs::remove_dir(&folder).unwrap();
        let answer = kill(&coord, id, libc::SIGTERM, 0);
        assert!(
            matches!(&answer, Response::Error { message, kind: ErrorKind::Internal }
                if message.contains("could not record the kill")),
            "{answer:?}"
        );

        std::fs::create_dir_all(&folder).unwrap();
        let answer = kill_before(
            &coord,
            id,
            libc::SIGTERM,
            0,
            std::time::Instant::now(),
            false,
        );
        assert!(
            matches!(&answer, Response::Error { message, kind: ErrorKind::WrongState }
                if message.contains("is between two attempts")),
            "{answer:?}"
        );
        assert!(crate::enforce::was_user_killed(&folder), "the mark is made");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A kill that wrote its mark between two attempts, then saw the pid of an attempt that ended
    /// under it, answers from the ending in the record and not with "has no process".
    #[test]
    fn a_kill_between_two_attempts_reads_the_ending_of_an_attempt_that_ended_under_it() {
        let (_lock, _var, dir) = isolated_state();
        let (coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("the test cannot start true");
        let gone = child.id() as i32;
        child.wait().expect("the test cannot reap its child");
        let mut ended = coord.state.lock().unwrap().jobs[&id].status.clone();
        ended.state = JobState::Killed;
        let late = Arc::clone(&coord);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            {
                let mut state = late.state.lock().unwrap();
                let status = &mut state.jobs.get_mut(&id).unwrap().status;
                // A start that no process has: a reused number is never taken for the job.
                (status.pid, status.pid_start_token) = (Some(gone), Some(1));
            }
            std::thread::sleep(Duration::from_millis(400));
            job::write_status(&folder, &ended).unwrap();
        });

        let answer = kill(&coord, id, libc::SIGTERM, 0);
        writer.join().unwrap();

        assert!(matches!(answer, Response::Ok), "{answer:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A kill of one job that starts its FIRST attempt keeps its refusal: at once, with no mark.
    #[test]
    fn a_kill_of_a_job_that_starts_its_first_attempt_is_refused_at_once() {
        let (_lock, _var, dir) = isolated_state();
        let (coord, id, folder) = a_job_with_no_pid(JobState::Starting, 0);

        let asked = std::time::Instant::now();
        let answer = kill(&coord, id, libc::SIGTERM, 0);

        let text = format!("the job {id} starts now. Try the command again.");
        assert!(
            matches!(&answer, Response::Error { message, kind: ErrorKind::WrongState }
                if *message == text),
            "{answer:?}"
        );
        assert!(asked.elapsed() < Duration::from_secs(1), "no wait");
        assert!(!crate::enforce::was_user_killed(&folder), "no mark");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A kill of a group gives the fault of a mark as its answer at once: it asks again only a
    /// job that has no pid yet.
    #[test]
    fn a_kill_of_a_group_does_not_ask_again_after_a_mark_it_cannot_make() {
        let (_lock, _var, dir) = isolated_state();
        let (coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);
        std::fs::remove_dir(&folder).unwrap();

        let asked = std::time::Instant::now();
        let lines = kill_many(&coord, &[(&[id][..], true)], libc::SIGTERM, 0);

        let line = &lines[0][0];
        assert_eq!(line.kind, Some(ErrorKind::Internal), "{line:?}");
        assert!(asked.elapsed() < Duration::from_secs(2), "no second turn");
        std::fs::remove_dir_all(dir).ok();
    }

    /// `cancel_many` reads each state under its lock (#339): a stage that started after its name
    /// was read keeps its refusal, and a record that `fairq clean` took is no fault of a pipeline.
    #[test]
    fn a_cancel_of_many_reads_each_state_under_its_lock() {
        let (_lock, _var, dir) = isolated_state();
        let coord = Arc::new(Coordinator::new(
            crate::config::Config::default(),
            0,
            crate::config::LookClocks::now(),
        ));
        let mut job = queued_job(Some("boot"), chain());
        job.status.state = JobState::Running;
        let started = job.status.id;
        coord.state.lock().unwrap().jobs.insert(started, job);
        let gone = uuid::Uuid::new_v4();
        let named = |id, state| crate::proto::NamedJob {
            id,
            name: "t".into(),
            state,
        };
        let read = [
            named(started, JobState::Queued),
            named(gone, JobState::Completed),
        ];

        let lines = cancel_many(&coord, &[(&read[..], true), (&read[1..], false)]);

        let refusal = lines[0][0].refusal.as_deref().unwrap_or_default();
        assert!(refusal.contains("operates now"), "{lines:?}");
        assert_eq!(
            lines[0][1],
            stop_line(gone, "already-stopped", Response::Ok)
        );
        assert_eq!(lines[1][0].kind, Some(ErrorKind::NoSuchJob), "{lines:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn signal_names_parse_in_each_usual_form() {
        assert_eq!(parse_signal("TERM").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("SIGTERM").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("term").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("KILL").unwrap(), libc::SIGKILL);
        assert_eq!(parse_signal("9").unwrap(), 9);
        assert_eq!(parse_signal("INT").unwrap(), libc::SIGINT);
    }

    #[test]
    fn an_unknown_signal_gives_a_message_with_the_permitted_names() {
        let err = parse_signal("BANANA").unwrap_err();
        assert!(err.contains("TERM"), "the error must list the names: {err}");
        assert!(
            parse_signal("0").is_err(),
            "the signal 0 tests a process only"
        );
        assert!(parse_signal("99").is_err());
    }
}
