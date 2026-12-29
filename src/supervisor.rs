// Modified by the local-resource-coordinator fork, 2026-10-01: tests use testutil::temp_dir (issue #5).
// Modified by the local-resource-coordinator fork, 2026-11-01: supervisor.log and the job's output files are set to 0600 when they exist (issue #56).
// Modified by the local-resource-coordinator fork, 2026-11-02: the watch of a recovered supervisor ends on a zombie (issue #85).
// Modified by the local-resource-coordinator fork, 2026-11-02: supervisor.log and the job's output files are opened with O_NOFOLLOW (issue #88).
// Modified by the local-resource-coordinator fork, 2026-11-03: stop_process_group, reap and recovery count a zombie job process as ended and SIGKILL what its group left (issue #97).
// Modified by the local-resource-coordinator fork, 2026-11-03: once the system collected a job's leader, recovery and reap check every member of its group before the SIGKILL; after qex's TERM the group gets the rest of the grace; a refused group gets one log line; the record's pid_ns and pid_ns_init_start, written with the pid, must name this pid namespace (issue #115).
// Modified by the local-resource-coordinator fork, 2026-11-12: the rest of the grace after qex's TERM ends once the job's process group is empty (issue #139).
// Modified by the local-resource-coordinator fork, 2026-11-14: a debug-only pause before the time limit's TERM, for the tests (issue #171).
// Modified by the local-resource-coordinator fork, 2026-11-14: the time limit's TERM and KILL go to the job's group only while the job's pid is unreaped (issue #171).
// Modified by the local-resource-coordinator fork, 2026-11-12: reap releases the state lock while it signals the job's group and takes it again to write the record; a fault there ends the coordinator with the code 101, and a debug-only switch makes one for the tests (issue #140).
// Modified by the local-resource-coordinator fork, 2026-11-13: log_without_panic is visible to the crate, for recovery's stop thread (issue #162).
// Modified by the local-resource-coordinator fork, 2026-11-13: the check in kill_what_the_job_left is its own function with three verdicts, so qex kill uses it before its first signal (issue #163).
// Modified by the local-resource-coordinator fork, 2026-11-13: a debug-only pause before kill_what_the_job_left's check, for the tests, and group_has_no_process, recovery's probe (issue #162).
// Modified by the local-resource-coordinator fork, 2026-11-18: the program is named fairq (issue #28).
// Modified by the local-resource-coordinator fork, 2026-12-07: a job that answers fairq kill with an exit code that is not 0 is killed and starts no new attempt (issue #321).
// Modified by the local-resource-coordinator fork, 2026-12-08: the unit rows read the result of the mark (issue #328).
// Modified by the local-resource-coordinator fork, 2026-12-08: a kill between two attempts ends the pause, and the job stops before the next attempt (issue #329).
// Modified by the local-resource-coordinator fork, 2026-12-18: a debug build can hold a first attempt before its process, for the rows of issue #360.
// Modified by the local-resource-coordinator fork, 2026-12-20: the debug-only switch before kill_what_the_job_left's check holds it until a file is there, for at most 60 s, in place of a pause (issue #357).
// Modified by the local-resource-coordinator fork, 2026-12-22: a debug-only switch holds stop_process_group at the last check of its TERM grace until a file is there, for at most 60 s, for the tests (issue #215).
// Modified by the local-resource-coordinator fork, 2026-12-23: the lines for stderr go through daemon::say, log_without_panic is gone, since daemon::log ignores a failed write, and a write of the output that failed is named in the record (issue #166).
// Modified by the local-resource-coordinator fork, 2026-12-27: a group with no member listed is asked once more, and one that is gone holds nothing (issue #176); the zombie leader's start is read with its group (issue #173); the text of a stop between two attempts comes from job.rs, and a kill that comes once an attempt failed writes it too (issue #336).
// Modified by the local-resource-coordinator fork, 2026-12-28: a record that cannot be written is tried for 30 s, a job whose pid cannot be recorded is stopped, and a job with no result reads killed when a kill came before its end (issues #395, #334).
//! This module holds the supervisor. One supervisor controls one job.
//!
//! The supervisor is a separate process for one reason: the coordinator can
//! stop, fail or restart, and the job must continue and must still record its
//! result. The supervisor writes `status.json` when the job stops.
//!
//! The coordinator gives the supervisor a session. The supervisor gives the
//! job a process group. The command `fairq kill` can then signal every process
//! of the job with one call, and no process of the job can avoid the signal.

use crate::daemon::{log, say, Coordinator};
use crate::job::{self, JobState, JobStatus, Usage};
use crate::paths;
use crate::sys;
use anyhow::{Context, Result};
use std::os::unix::process::CommandExt;
use std::sync::Arc;
use std::time::Duration;

/// Starts the supervisor process for one job. Gives its process id.
///
/// The supervisor is a new `fairq` process. It is not a copy of the coordinator,
/// so the coordinator does not fork its threads and its memory.
pub fn spawn(id: uuid::Uuid) -> Result<i32> {
    let exe = paths::program_path()?;
    let dir = paths::job_dir(&id)?;
    let log_path = dir.join("supervisor.log");

    use std::os::unix::fs::OpenOptionsExt;
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        // A link planted at this name fails the open: nothing is made or changed through it.
        .custom_flags(libc::O_NOFOLLOW)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    paths::make_private(&log_file);
    let log_err = log_file
        .try_clone()
        .context("copying the log file handle")?;

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("supervise")
        .arg(id.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log_file))
        .stderr(std::process::Stdio::from(log_err))
        .current_dir("/");

    unsafe {
        cmd.pre_exec(|| {
            // The coordinator gives the supervisor a session. The job stays
            // in that session, so the job continues after the terminal closes.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = cmd.spawn().context("starting the supervisor")?;
    Ok(child.id() as i32)
}

/// Writes the pid of the supervisor of a job, in a file of its own.
///
/// The coordinator knows this pid at the fork, and the supervisor cannot write
/// it before it exists. A coordinator that starts again reads this file to learn
/// that a job continues; without it, that coordinator finds a job that says
/// `starting` with no process and it marks the job failed, while the supervisor
/// operates and the job runs.
///
/// This is a file of its own, and not a field of `status.json`, because the
/// supervisor owns that record from the moment that it starts. Two processes
/// that write one file give the fault that `a_job_that_operates_says_running_
/// and_gives_its_pid` holds.
pub fn record_supervisor_pid(id: &uuid::Uuid, pid: i32) {
    let Ok(dir) = paths::job_dir(id) else { return };
    // The pid, and after it the start time of that process. The pid alone is
    // not a name — the machine uses the number again — and this file is the
    // ONLY identity of the supervisor in the window before its first write,
    // so the identity must be here.
    let text = match sys::process_start_token(pid) {
        Some(token) => format!("{pid} {token}"),
        None => pid.to_string(),
    };
    crate::job::write_atomic(&dir.join("supervisor.pid"), text.as_bytes(), 0o600).ok();
}

/// Reads that pid, and the start time beside it.
///
/// The start time is `None` for a file that an earlier version of fairq wrote,
/// which held the pid alone.
pub fn supervisor_record_of(dir: &std::path::Path) -> Option<(i32, Option<u64>)> {
    let text = std::fs::read_to_string(dir.join("supervisor.pid")).ok()?;
    let mut fields = text.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    Some((pid, fields.next().and_then(|f| f.parse().ok())))
}

/// Waits for one supervisor and puts its result in the coordinator.
///
/// This function operates in its own thread. It uses `waitpid` on the exact
/// process id. It does not read `/proc` and it does not search command lines.
pub fn reap(coord: Arc<Coordinator>, id: uuid::Uuid, pid: i32) {
    let mut wait_status: libc::c_int = 0;
    // This call blocks until the supervisor stops.
    let rc = unsafe { libc::waitpid(pid, &mut wait_status, 0) };

    if rc < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ECHILD) {
            // This supervisor is not a child of this process. A coordinator
            // that starts again finds the supervisors of the previous
            // coordinator, and the system gave them to the init process.
            //
            // `waitpid` cannot wait for such a process, so watch it instead.
            watch_until_gone(pid);
        } else {
            log(&format!(
                "fairq could not wait for the supervisor {pid} of the job {id}: {e}"
            ));
        }
    }

    // The supervisor wrote the result. Read that file, because it holds the
    // exit code of the job and the measured use.
    let dir = match paths::job_dir(&id) {
        Ok(d) => d,
        Err(_) => return,
    };

    let mut state = coord.state.lock().unwrap();
    let mut pending = None;
    let mut stopped = false;
    if let Some(job) = state.jobs.get_mut(&id) {
        job.supervisor_pid = None;

        match job::read_status(&dir) {
            Ok(status) if status.state.is_terminal() => {
                job.status = status.clone().into();

                // Run the hook here as well.
                //
                // The supervisor writes the terminal record and then runs the
                // hook. A signal in the moment between those two steps leaves a
                // job with a correct result and no notification. This call
                // closes that moment. It costs nothing when the supervisor did
                // its work: the claim file stops the second run.
                //
                // NO TEST HOLDS THIS LINE, and none can. It covers a window of
                // a few microseconds inside another process, and a test cannot
                // put a signal there. A hand deletion of it leaves the whole
                // suite green — measured, after the tests that hold the two
                // calls in the supervisor were written. Do not read that green
                // as "this line does nothing": read it as "the fault that this
                // line stops is one that a test cannot make happen".
                crate::hook::fire_detached(&dir, &status);
            }
            // The supervisor left a `queued` record. A current supervisor does
            // not write that state for a retry: the job stays `running` and
            // keeps its slot. An older supervisor wrote `queued` and then
            // stopped. Put the job back in the queue so the work can start
            // again when there is room. Without this branch the job would go
            // to `failed` with "the supervisor stopped without a result".
            Ok(status) if status.state == JobState::Queued => {
                job.status = status.into();
                persist_legacy_requeue(&dir, &mut job.status);
                let claim = job.status.mem;
                // Use the rule of the submission, so a job that starts again
                // does not go in front of the jobs that waited for it.
                state.enqueue(id);
                log(&format!(
                    "job {id} is in the queue again, and it waits for capacity for {}",
                    crate::units::format_size(claim)
                ));
            }
            other => {
                // The supervisor stopped before it wrote a result. Something
                // stopped it: a signal, or the out-of-memory killer.
                //
                // The job process can still operate. The system gives it to the
                // init process, and it continues to use memory and cores. fairq
                // must stop it here. Without this step, the job continues, the
                // budget shows the memory as free, and no fairq command can stop
                // the job, because its record says that it stopped.
                // The pid and its start time come from ONE record: the pair is
                // the identity, and a pid of one write with the start time of
                // another names nothing.
                let (job_pid, job_start, job_ns) = match other.ok().filter(|s| s.pid.is_some()) {
                    Some(s) => (s.pid, s.pid_start_token, s.pid_ns.zip(s.pid_ns_init_start)),
                    None => (
                        job.status.pid,
                        job.status.pid_start_token,
                        job.status.pid_ns.clone().zip(job.status.pid_ns_init_start),
                    ),
                };
                pending = Some((job_pid, job_start, job_ns));
            }
        }
        state.publish_changes();
    } else if state.stopped.contains_key(&id) {
        stopped = true;
    }
    drop(state);

    if let Some((job_pid, job_start, job_ns)) = pending {
        // The signal step can take the whole grace, so the lock stays free for commands and the
        // scheduler (#140).
        let outcome = std::panic::catch_unwind(|| {
            let job_ns = job_ns.as_ref().map(|(ns, init)| (ns.as_str(), *init));
            let mut note = "the supervisor stopped without a result".to_string();

            // Give the words of the supervisor itself.
            //
            // The supervisor writes each fault to its own log, and NO
            // COMMAND READ THAT FILE. A user thus met "the supervisor
            // stopped without a result", which names no cause and gives no
            // remedy, while the cause was on the disk beside the record.
            if let Some(text) = supervisor_log_tail(&dir) {
                note.push_str(&format!(". The supervisor said: {text}"));
            }

            if let Some(pid) = job_pid {
                // `job_pid_alive` with the start time, and not `pid_alive`:
                // the machine can give this number to a new process, and
                // the group signal below must not reach a stranger. The
                // job process leads its own group and has the recorded
                // start time; a stranger fails one of the two.
                if sys::job_pid_alive(pid) && sys::same_process_start(pid, job_start) {
                    log(&format!(
                        "the supervisor of the job {id} stopped, and the job {pid} \
                         continues; fairq stops the job now"
                    ));
                    // A test of fairq makes the signal step fail here; a release build has no switch.
                    #[cfg(debug_assertions)]
                    if std::env::var_os(PANIC_IN_SIGNAL_STEP).is_some() {
                        panic!("{PANIC_IN_SIGNAL_STEP} is set: reap's signal step fails here");
                    }
                    stop_process_group(id, pid, job_start, job_ns);
                    note.push_str("; fairq stopped the job process");
                    return (JobState::Failed, note);
                }
                let found = ended_without_a_result(&dir, note);
                kill_what_the_job_left(id, pid, job_start, job_ns);
                return found;
            }
            ended_without_a_result(&dir, note)
        });
        let (end, note) = match outcome {
            Ok(found) => found,
            // A fault here must not leave the job active with its claim: end the coordinator, so
            // the next recovery fails the job and stops what it left.
            Err(_) => {
                log(&format!(
                    "job {id}: a fault in fairq ended reap's signal step; the coordinator stops \
                     now, and the next coordinator's recovery fails the job and stops what it left"
                ));
                unsafe { libc::_exit(101) }
            }
        };

        let mut state = coord.state.lock().unwrap();
        match state.jobs.get_mut(&id) {
            Some(job) if job.status.state.is_active() => {
                job.status.state = end;
                job.status.finished_at = Some(sys::now_secs());
                // A pid in a terminal record invites a signal to whoever holds
                // the number later. Keep it as history only, as the supervisor
                // does in its own stop write.
                if let Some(p) = job.status.pid.take() {
                    job.status.last_pid = Some(p);
                }
                job.status.pid_start_token = None;
                job.status.pid_ns = None;
                job.status.pid_ns_init_start = None;
                job.status.supervisor_pid = None;
                // A job that failed waits for nothing, so this text belongs in
                // the error field.
                job.status.error = Some(note);
                job.status.blocked_reason = None;
                let status = job.status.clone();
                job::write_status(&dir, &status).ok();
                log(&format!("the supervisor of the job {id} left no result"));

                // The supervisor of this job stopped before it could run the
                // hook, so the coordinator runs it. The claim file stops a
                // second run if the supervisor already started one.
                crate::hook::fire_detached(&dir, &status);
                state.publish_changes();
            }
            Some(job) => log(&format!(
                "job {id} is {} once reap's signal step ended, so reap leaves its record alone",
                job.status.state.as_str()
            )),
            None => {}
        }
        drop(state);
    } else if stopped {
        // The record on the disk said that the job stopped, and the job left
        // the map above, BEFORE this supervisor stopped: a supervisor writes
        // the final record and then runs the hook, and a hook can run for a
        // long time. The guard of the first branch must hold here also, or a
        // supervisor that a signal stopped between its two steps leaves a job
        // with a result and no notification.
        if let Ok(status) = job::read_status(&dir) {
            if status.state.is_terminal() {
                crate::hook::fire_detached(&dir, &status);
            }
        }
    }

    coord.notify();
}

/// The state and the text of a job with no result whose leader had ended: the mark of a kill
/// makes it `killed` (#334). Read before the check of what the job left: a later kill met no job.
pub(crate) fn ended_without_a_result(dir: &std::path::Path, note: String) -> (JobState, String) {
    if crate::enforce::was_user_killed(dir) {
        let killed = "A command killed this job, and fairq has no result of it";
        return (JobState::Killed, format!("{note}. {killed}"));
    }
    (JobState::Failed, note)
}

/// The state of a job that fairq stopped because its record could not be written (#395). A
/// wait for a `failed` record ends with the code of the job, so the code 0 stays `completed`.
fn stopped_for_its_record(code: Option<i32>, dir: &std::path::Path) -> JobState {
    if code == Some(0) {
        return JobState::Completed;
    }
    if crate::enforce::was_user_killed(dir) {
        return JobState::Killed;
    }
    JobState::Failed
}

/// How long the supervisor tries to write a record that the disk refuses (#395). A full disk can
/// free in that time; the job keeps its claim until the end of it.
const RECORD_PATIENCE: Duration = Duration::from_secs(30);

/// Sets that time, in milliseconds. **This variable exists for the tests of fairq**, and a
/// release build does not read it.
#[cfg(debug_assertions)]
const RECORD_PATIENCE_MS: &str = "FAIRQ_TEST_RECORD_PATIENCE_MS";

/// Names a file that ends that time early for one write, which deletes the file: a test orders
/// the end of the tries after an event. **This variable exists for the tests of fairq** too.
#[cfg(debug_assertions)]
const END_THE_RECORD_PATIENCE: &str = "FAIRQ_TEST_END_THE_RECORD_PATIENCE";

/// Writes the record, and tries again for `RECORD_PATIENCE` when the write fails (#395). The
/// write replaces the whole file, so it can run twice.
fn write_with_patience(id: uuid::Uuid, dir: &std::path::Path, status: &JobStatus) -> Result<()> {
    #[allow(unused_mut)]
    let mut patience = RECORD_PATIENCE;
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(RECORD_PATIENCE_MS)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        patience = Duration::from_millis(ms);
    }
    let what = if status.state.is_terminal() {
        "result"
    } else {
        "record"
    };
    try_until(
        patience,
        || job::write_status(dir, status),
        |fault| crate::daemon::try_log(&waiting_line(id, what, patience, fault)),
    )
}

/// Runs `write` until it works or `patience` ends. `say` gets the fault until it says once that
/// its line landed: the log can be on the same full disk.
fn try_until(
    patience: Duration,
    mut write: impl FnMut() -> Result<()>,
    mut say: impl FnMut(&anyhow::Error) -> bool,
) -> Result<()> {
    let end = std::time::Instant::now() + patience;
    let mut pause = Duration::from_millis(50);
    let mut said = false;
    loop {
        let fault = match write() {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        said = said || say(&fault);
        #[cfg(debug_assertions)]
        if std::env::var_os(END_THE_RECORD_PATIENCE)
            .is_some_and(|file| std::fs::remove_file(file).is_ok())
        {
            return Err(fault);
        }
        if std::time::Instant::now() >= end {
            return Err(fault);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_secs(1));
        said = said || say(&fault);
    }
}

/// The line of a write that waits. It names disk space only for the faults that mean it.
fn waiting_line(id: uuid::Uuid, what: &str, patience: Duration, fault: &anyhow::Error) -> String {
    let code = fault
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .and_then(|e| e.raw_os_error());
    let waits = match code {
        Some(libc::ENOSPC | libc::EDQUOT) => " for disk space",
        _ => "",
    };
    format!(
        "job {id}: the {what} of the job is waiting{waits}; fairq tries to write it for {}: \
         {fault:#}",
        crate::units::format_duration(patience)
    )
}

/// Removes the dead supervisor from a legacy retry record and persists the
/// requeue before the coordinator exposes it from memory.
fn persist_legacy_requeue(dir: &std::path::Path, status: &mut JobStatus) {
    status.supervisor_pid = None;
    job::write_status(dir, status).ok();
}

/// Names the variable that makes reap's signal step fail. **This variable exists for the tests
/// of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const PANIC_IN_SIGNAL_STEP: &str = "FAIRQ_TEST_PANIC_IN_REAP_SIGNAL_STEP";

/// Waits until a process stops, for a process that is not a child.
///
/// A parent uses `waitpid`. For a coordinator that starts again and inherits
/// no supervisor, test the process instead; a zombie counts as gone.
fn watch_until_gone(pid: i32) {
    // Keep the start time of the process that the watch began with. The
    // machine can give the number to a new process during the watch, and
    // without this test the watch follows that stranger — for days, when the
    // stranger is a service.
    let token = sys::process_start_token(pid);
    while sys::pid_alive(pid) && !sys::process_is_zombie(pid) {
        if token.is_some() && sys::process_start_token(pid) != token {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Holds the last check of `stop_process_group`'s TERM grace until this file is there, 60 s at
/// most. **This variable exists for the tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const HOLD_THE_END_OF_THE_GRACE: &str = "FAIRQ_TEST_HOLD_THE_END_OF_THE_GRACE";

/// A test of fairq holds the stop of job `id` here, with its TERM sent and its KILL not yet (#215).
#[cfg(debug_assertions)]
fn hold_the_end_of_the_grace(id: uuid::Uuid) {
    let Ok(gate) = std::env::var(HOLD_THE_END_OF_THE_GRACE) else {
        return;
    };
    log(&format!(
        "job {id}: fairq holds the end of the TERM grace until {gate} is there because \
         {HOLD_THE_END_OF_THE_GRACE} is set"
    ));
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < end && !std::path::Path::new(&gate).exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Stops each process of one process group.
///
/// This function sends `SIGTERM`, waits a short time, then sends `SIGKILL`.
/// A process cannot avoid the second signal.
///
/// `recorded_start` is the start time that the record gave for `pid`, from
/// `sys::process_start_token`, or `None` when the record has no value. THE
/// IDENTITY TEST RUNS BEFORE EACH SIGNAL, and not one time at the entry: the
/// wait in the middle is long enough for the job to stop and for the machine
/// to give its number — even the lead of a group — to a new process, and a
/// signal to a group is exactly the operation that must never reach a
/// stranger.
pub(crate) fn stop_process_group(
    id: uuid::Uuid,
    pid: i32,
    recorded_start: Option<u64>,
    recorded_ns: Option<(&str, u64)>,
) {
    let is_the_job = |pid| sys::job_pid_alive(pid) && sys::same_process_start(pid, recorded_start);
    if !is_the_job(pid) {
        kill_what_the_job_left(id, pid, recorded_start, recorded_ns);
        return;
    }
    unsafe {
        libc::killpg(pid, libc::SIGTERM);
    }
    // Give the job a short time to write its files and stop.
    for check in 0..20 {
        std::thread::sleep(Duration::from_millis(100));
        // The hold comes before the last identity test, so no KILL follows it untested.
        #[cfg(debug_assertions)]
        if check == 19 {
            hold_the_end_of_the_grace(id);
        }
        if !is_the_job(pid) {
            // The rest of the group got the TERM too: it gets the rest of the grace to clean up.
            // ESRCH: no process is left in the group, so nothing is left to wait for.
            for _ in check + 1..20 {
                if unsafe { libc::killpg(pid, 0) } != 0 && last_error_is(libc::ESRCH) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            kill_what_the_job_left(id, pid, recorded_start, recorded_ns);
            return;
        }
    }
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
    }
}

/// What `check_what_the_job_left` found in the group of a job whose leader is no longer the job.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeftGroup {
    /// The group holds only what the job left, so it may get a signal.
    TheJobs,
    /// No group of the job is left to signal: the number is held by another process, or the
    /// group is empty.
    Nothing,
    /// The group has members that fairq could not verify; the coordinator log says why.
    Unverified,
}

/// Checks the group of a job whose leader ended: a zombie leader keeps the group id reserved, and
/// a collected one leaves group N with pid N free (see `collected_group`).
pub(crate) fn check_what_the_job_left(
    id: uuid::Uuid,
    pid: i32,
    recorded_start: Option<u64>,
    recorded_ns: Option<(&str, u64)>,
) -> LeftGroup {
    if sys::zombie_group_leader(pid, recorded_start) {
        // macOS refuses each signal for a group of zombies alone: the job left nothing (#173).
        return match unsafe { libc::killpg(pid, 0) } {
            0 => LeftGroup::TheJobs,
            _ => LeftGroup::Nothing,
        };
    }
    // Pid N held (0 or EPERM) is the zombie case or another process, never a collected leader.
    if pid <= 0 || unsafe { libc::kill(pid, 0) } == 0 || !last_error_is(libc::ESRCH) {
        return LeftGroup::Nothing;
    }
    let verdict = if unsafe { libc::killpg(pid, 0) } == 0 {
        collected_group(pid, recorded_start, recorded_ns)
    } else if last_error_is(libc::ESRCH) {
        Ok(false)
    } else {
        Err("fairq may signal none of its members".to_string())
    };
    match verdict {
        Ok(true) => LeftGroup::TheJobs,
        Ok(false) => LeftGroup::Nothing,
        Err(reason) => {
            log(&format!(
                "job {id}: fairq leaves the process group {pid} alone: {reason}"
            ));
            LeftGroup::Unverified
        }
    }
}

/// Holds `kill_what_the_job_left` before its check until this file is there, for at most 60 s.
/// **This variable exists for the tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const HOLD_BEFORE_LEFTOVER_KILL: &str = "FAIRQ_TEST_HOLD_BEFORE_LEFTOVER_KILL";

/// Pauses the time limit's timer before its TERM, in milliseconds. **This variable exists for the
/// tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const PAUSE_BEFORE_TIMER_TERM: &str = "FAIRQ_TEST_PAUSE_BEFORE_TIMER_TERM_MS";

/// Sends SIGKILL to what a job left in its group once its leader ended, when
/// `check_what_the_job_left` finds the group the job's.
pub(crate) fn kill_what_the_job_left(
    id: uuid::Uuid,
    pid: i32,
    recorded_start: Option<u64>,
    recorded_ns: Option<(&str, u64)>,
) {
    // A test holds the check here, as a hung `ps` does on macOS (#164); `fairq kill` runs the
    // check without this function, so its own check is not held.
    #[cfg(debug_assertions)]
    if let Ok(gate) = std::env::var(HOLD_BEFORE_LEFTOVER_KILL) {
        log(&format!(
            "job {id}: fairq holds the check of what the job left until {gate} is there because \
             {HOLD_BEFORE_LEFTOVER_KILL} is set"
        ));
        let end = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < end && !std::path::Path::new(&gate).exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if check_what_the_job_left(id, pid, recorded_start, recorded_ns) == LeftGroup::TheJobs {
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
}

/// Sends `signal` to group `pid` from the time limit's timer, with `released` held and only while
/// it reads false: until then the job's pid is unreaped, so group `pid` is the job's (#171).
fn signal_unless_released(released: &std::sync::Mutex<bool>, pid: i32, signal: i32) {
    // A poisoned lock counts as released.
    if let Ok(done) = released.lock() {
        if !*done {
            unsafe {
                libc::killpg(pid, signal);
            }
        }
    }
}

/// Tells the time limit's timer that the job's pid is no longer proven reserved.
fn mark_released(released: &std::sync::Mutex<bool>) {
    if let Ok(mut done) = released.lock() {
        *done = true;
    }
}

/// Says that group `pid` holds no process, with one call and no member scan, so recovery can
/// fail such a job before it serves; a group it may not probe counts as holding one.
pub(crate) fn group_has_no_process(pid: i32) -> bool {
    pid <= 0 || (unsafe { libc::killpg(pid, 0) } != 0 && last_error_is(libc::ESRCH))
}

/// Checks group N of a collected leader: neither Linux nor macOS gives number N to a new process
/// while group N exists. Ok(false): every member ended; Err: why the group may not be the job's.
fn collected_group(
    pid: i32,
    recorded_start: Option<u64>,
    recorded_ns: Option<(&str, u64)>,
) -> Result<bool, String> {
    let Some(start) = recorded_start else {
        return Err("the record has no start time to compare".to_string());
    };
    // The kernel rule holds within one pid namespace, and a namespace's name is reused once it
    // ends, so the record names the namespace and its pid 1's start; on Linux both must match.
    let here = sys::pid_namespace_identity();
    let here = here.as_ref().map(|(ns, init)| (ns.as_str(), *init));
    if recorded_ns != here || (cfg!(target_os = "linux") && here.is_none()) {
        return Err("the record names no pid namespace or another one".to_string());
    }
    let members = match sys::group_members(pid) {
        Some(members) if !members.is_empty() => members,
        // No member came: only a group that is gone holds nothing, and a list can hide one (#176).
        _ if group_has_no_process(pid) => return Ok(false),
        _ => return Err("fairq cannot list its members".to_string()),
    };
    let user = unsafe { libc::geteuid() };
    let mut verified = false;
    for member in members {
        if unsafe { libc::kill(member, 0) } != 0 {
            if last_error_is(libc::ESRCH) {
                continue;
            }
            return Err(format!("fairq may not signal its member {member}"));
        }
        if sys::process_uids(member) != Some((user, user)) {
            return Err(format!(
                "its member {member} is not a plain process of this user"
            ));
        }
        // `>=`: a leftover can start in the leader's clock tick; on macOS a clock step can make a
        // member look earlier, which only leaves the group alone.
        match sys::process_start_token(member) {
            Some(token) if token >= start => verified = true,
            _ => {
                return Err(format!(
                    "its member {member} may have started before the job"
                ))
            }
        }
    }
    Ok(verified)
}

fn last_error_is(code: i32) -> bool {
    std::io::Error::last_os_error().raw_os_error() == Some(code)
}

/// Runs one job. This function is the body of the `fairq supervise` command.
///
/// The supervisor does not stop when the coordinator stops. It does not use
/// `PR_SET_PDEATHSIG`, because the job must continue in that case.
pub fn main(id: uuid::Uuid) -> Result<i32> {
    let dir = paths::job_dir(&id)?;
    let spec = job::read_spec(&dir).context("reading the job specification")?;
    let mut status = job::read_status(&dir).context("reading the job status")?;

    // The error belongs to one attempt. A failed attempt writes why fairq starts
    // the job again, but that statement stops being true when the next attempt
    // starts. Faults in this attempt add themselves below.
    status.error = None;

    // Take the record, and say which process holds it.
    //
    // The coordinator knows this pid, and it deliberately does not write it:
    // a write from the coordinator would race the writes below. This process
    // writes it instead, before it does anything that can take time, so a
    // coordinator that starts again finds the supervisor of this job.
    status.supervisor_pid = Some(std::process::id() as i32);
    // Record WHICH start of WHICH machine these pids belong to. A pid alone is
    // not a name: the machine uses each number again, and after a restart every
    // number in this record points at nothing or at a stranger. A coordinator
    // that starts again reads these two values before it trusts a pid.
    status.boot_id = Some(sys::boot_id());
    status.supervisor_start_token = sys::process_start_token(std::process::id() as i32);
    // A first attempt tries one time: until this lands, no file may name this supervisor, and a
    // coordinator that starts now would run the job a second time.
    if status.attempts == 0 {
        job::write_status(&dir, &status).context("writing the job status")?;
    } else {
        write_with_patience(id, &dir, &status).context("writing the job status")?;
    }

    // A first attempt deletes the mark of a kill: no command can name its process yet. A later
    // attempt reads it instead, and never deletes it: a kill between two attempts writes it.
    if status.attempts == 0 {
        crate::enforce::clear_user_kill(&dir);
    } else if crate::enforce::was_user_killed(&dir) {
        // A kill between two attempts wrote the mark (#329): no new attempt starts.
        return stop_before_the_next_attempt(id, &dir, status);
    }
    crate::enforce::clear_oom(&dir);

    // Keep what an earlier attempt of this job removed from the output. The
    // limit belongs to the stream and not to one attempt, so the count of the
    // job is the sum of the attempts.
    let earlier_drops = status.logs_dropped.unwrap_or_default();

    // Read the configuration before anything else uses it.
    //
    // A configuration that fairq cannot read must never become the default
    // configuration in silence. The default has no enforcement, so a fault in
    // the file would turn `must enforce` into `no limit`, and the job would run
    // with no limit and no word to anybody.
    //
    // The job continues, because the work of the user is more important than the
    // file. The fault goes into the record of the job, where `fairq status` shows
    // it, and into the log of the supervisor.
    //
    // This message goes into a record, so it takes the SHORT form of the fault.
    // `Config::load` gives a long message about an upgrade of the coordinator,
    // which is correct for a person whose command stopped, and wrong here: it
    // would fill the `error:` field of a job that ran with advice, and it would
    // hide the words that matter — that no limit operates.
    let mut config_fault: Option<String> = None;
    let cfg = match crate::config::Config::load_short() {
        Ok(cfg) => cfg,
        Err(e) => {
            let message = format!(
                "fairq could not read the configuration ({e}). This job uses the default values, \
                 SO NO LIMIT OPERATES. Correct the file, and start the job again with \
                 `fairq rerun {id}`. Run `fairq config show` for the complete message."
            );
            log(&message);
            say(&message);
            config_fault = Some(message);
            crate::config::Config::default()
        }
    };

    // The limit on the output of the job. A fault in this field must not stop
    // the job, so an incorrect value gives the default limit and a warning.
    let log_limit = match cfg.log_max_bytes() {
        Ok(limit) => limit,
        Err(e) => {
            let message = format!("{e}. This job uses the default limit.");
            log(&message);
            say(&format!("fairq: {message}"));
            crate::config::Config::default()
                .log_max_bytes()
                .ok()
                .flatten()
        }
    };

    // The output of a job holds secrets as frequently as its environment, so
    // these files use the same mode as the job specification.
    //
    // A second attempt adds to the file and does not replace it. The output of
    // the attempt that failed is the reason for the retry, and a reader needs
    // it. A mark separates the attempts.
    let again = status.attempts > 0;
    let out_path = dir.join("stdout.log");
    let err_path = dir.join("stderr.log");
    let stdout =
        create_private(&out_path, again).context("opening the standard output file of the job")?;
    let stderr =
        create_private(&err_path, again).context("opening the standard error file of the job")?;

    if again {
        use std::io::Write;
        let mark = format!("\n--- attempt {} ---\n", status.attempts + 1);
        (&stdout).write_all(mark.as_bytes()).ok();
        (&stderr).write_all(mark.as_bytes()).ok();
    }

    let out_len = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    let err_len = std::fs::metadata(&err_path).map(|m| m.len()).unwrap_or(0);
    let (fault_tx, faults) = std::sync::mpsc::channel::<String>();
    let out_cap = crate::logcap::CapWriter::new(&out_path, stdout, out_len, log_limit)
        .telling("stdout.log", fault_tx.clone());
    let err_cap = crate::logcap::CapWriter::new(&err_path, stderr, err_len, log_limit)
        .telling("stderr.log", fault_tx);

    // The environment of THIS attempt. fairq changes no claim, so the environment
    // of the specification is the environment of every attempt.
    let job_env = spec.env.clone();

    let mut cmd = std::process::Command::new(&spec.command[0]);
    cmd.args(&spec.command[1..])
        .current_dir(&spec.cwd)
        .stdin(std::process::Stdio::null())
        // The job writes into a pipe, and this process writes the file. The
        // limit on the output thus operates while the job writes. A job that
        // writes into the file itself can fill the disk before anybody looks,
        // and the same disk holds the record of each job.
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Give the job the environment that the CLI captured. Remove the
        // environment of this process, which came from the coordinator.
        .env_clear()
        .envs(&job_env);

    // Tell the job which devices it received.
    //
    // These values REPLACE the captured environment. The coordinator owns the
    // assignment, so a value that came from the shell of the user would send
    // the job to a device that fairq gave to a different job.
    //
    // The job sees the record as well as the environment. The environment is
    // what a framework reads with no change to its code; the record is what an
    // agent reads AFTERWARDS to explain a failure, and the record survives.
    for (name, given) in &status.assigned {
        let upper = name.to_ascii_uppercase().replace('-', "_");
        if given.devices.is_empty() {
            cmd.env(format!("FAIRQ_CLAIM_{upper}"), given.units.to_string());
            continue;
        }
        let list = given
            .devices
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(",");
        cmd.env(format!("FAIRQ_{upper}_DEVICES"), &list);
        if let Some(pool) = cfg.pool(name) {
            if let Some(var) = &pool.env {
                cmd.env(var, &list);
            }
            // The quantity that the job may use on EACH device. A claim with
            // no size takes the whole device, so the value is the capacity of
            // the smallest device that the job received.
            let size = given.size.or_else(|| {
                given
                    .devices
                    .iter()
                    .filter_map(|i| pool.devices.get(*i as usize).copied())
                    .min()
            });
            if let Some(size) = size {
                let quantity = pool
                    .size_name
                    .as_deref()
                    .unwrap_or("size")
                    .to_ascii_uppercase();
                cmd.env(format!("FAIRQ_{upper}_{quantity}"), size.to_string());
            }
        }
    }

    // The new process group goes in the SAME `pre_exec` as the politeness of
    // the job, below. That call needs the configuration, which this function
    // reads above, so one closure does both and the job forks once.

    // A configuration that fairq could not read is at least as important, and it
    // keeps its own words. It goes after the block above, because a fault in
    // the configuration is the cause of any limit fault that follows it.
    if let Some(fault) = &config_fault {
        status.error = Some(fault.clone());
    }

    // How politely this job uses the machine. See `PolitenessConfig`.
    //
    // THE SUPERVISOR TESTS THESE VALUES AGAIN, and it does not trust the test
    // that `fairq submit` made. `load_short` above parses the file and does not
    // validate it, and the file can change between the submission and the
    // start: `fairq rerun` needs no config file, and a job can wait in the queue
    // while somebody edits the file. Measured with `[politeness] nice = 100` in
    // the file at the start of the job: the job ran at nice 19, because
    // `setpriority` takes 19 for any number above the range and reports
    // success, and nothing said so. The coordinator refuses such a file and
    // keeps the values that it had. The supervisor holds no earlier values, so
    // it takes the DEFAULT values and puts the fault in the record of the job.
    let politeness = match cfg.politeness_values() {
        Ok(()) => cfg.politeness.clone(),
        Err(e) => {
            let message = format!(
                "{e} This job uses the default politeness values, so it gives way as a job \
                 of fairq did before."
            );
            log(&message);
            add_fault(&mut status.error, message);
            crate::config::PolitenessConfig::default()
        }
    };
    let nice = spec.nice.unwrap_or(politeness.nice);
    let io_class = politeness.io.clone();
    let oom_adj = politeness.oom_score_adj;

    unsafe {
        cmd.pre_exec(move || {
            // The supervisor gives the job a process group. `fairq kill` then
            // signals every process of the job with one call to `killpg`.
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }

            // The steps below make the job give way. NOT ONE OF THEM CAN STOP
            // THE JOB: a machine that refuses them gives a job that runs at the
            // usual priority, which is what fairq did before. A failure here must
            // never take the work away from the user.
            apply_politeness(nice, &io_class, oom_adj);
            Ok(())
        });
    }

    // A test holds a first attempt here: the job left the queue and has no pid yet (#360).
    #[cfg(debug_assertions)]
    if status.attempts == 0 {
        hold_before_the_first_process();
    }

    // Read the out-of-memory counts BEFORE this attempt starts its program.
    //
    // A kill in the window between the start of the program and this read would
    // otherwise count as a fact from before the attempt, and the attempt that
    // the kernel stopped would then report no kill at all.
    let oom_watch = crate::enforce::OomWatch::start();

    // `RUSAGE_CHILDREN` accumulates for the lifetime of this supervisor. The
    // same supervisor runs every retry, so take a snapshot for this attempt
    // before its process exists. The difference after `wait` is the CPU time
    // of this attempt alone.
    let usage_before = read_usage();

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            // The usual message says PATH. A list the kernel refuses, a NUL
            // in a value, and a name that is not a program have nothing to
            // do with PATH.
            let message = spawn_fault_message(&spec.command[0], &e);
            say(&message);
            status.state = JobState::Failed;
            status.finished_at = Some(sys::now_secs());
            // Use the error field. A job that failed waits for nothing, so this
            // text does not belong in `blocked_reason`.
            status.error = Some(message);
            status.blocked_reason = None;
            write_with_patience(id, &dir, &status)?;

            crate::hook::fire(crate::hook::Origin::Supervisor, &dir, &status);
            return Ok(1);
        }
    };

    // Copy each stream of the job through the limit, in a thread of its own.
    //
    // The threads report through a channel and not through `join`. A process
    // that left the process group can hold the pipe open, and a `join` would
    // then wait for ever. The supervisor must write the result of a job that
    // stopped, whatever a process of that job still holds.
    let (tx, rx) = std::sync::mpsc::channel::<(bool, crate::logcap::Report)>();
    let mut copies = 0;
    if let Some(pipe) = child.stdout.take() {
        let done = tx.clone();
        let eof = tx.clone();
        copies += 1;
        std::thread::spawn(move || {
            let dropped = crate::logcap::pump(pipe, out_cap, || {
                eof.send((false, crate::logcap::Report::Eof)).ok();
            });
            done.send((false, crate::logcap::Report::Done(dropped)))
                .ok();
        });
    }
    if let Some(pipe) = child.stderr.take() {
        let done = tx.clone();
        let eof = tx.clone();
        copies += 1;
        std::thread::spawn(move || {
            let dropped = crate::logcap::pump(pipe, err_cap, || {
                eof.send((true, crate::logcap::Report::Eof)).ok();
            });
            done.send((true, crate::logcap::Report::Done(dropped))).ok();
        });
    }
    drop(tx);

    let pid = child.id() as i32;
    status.state = JobState::Running;
    status.pid = Some(pid);
    // Say which START of the process the number names. A pid alone is not a
    // name: the machine uses the number again, and a coordinator that starts
    // again must not take the new holder for the job.
    status.pid_start_token = sys::process_start_token(pid);
    let ns = sys::pid_namespace_identity();
    status.pid_ns_init_start = ns.as_ref().map(|(_, init)| *init);
    status.pid_ns = ns.map(|(name, _)| name);
    // Record this process as the supervisor.
    //
    // The coordinator also writes this value, but this process writes the file
    // after that, from a copy that it read before. This process knows its own
    // process id, so it writes the correct value and no race is possible.
    status.supervisor_pid = Some(std::process::id() as i32);
    status.started_at = Some(sys::now_secs());
    status.attempts += 1;
    let written = write_with_patience(id, &dir, &status);
    // No record names a process that still runs here, so no command could stop it (#395).
    let unrecorded = written.err().filter(|_| sys::job_pid_alive(pid)).map(|e| {
        let ns = status.pid_ns.as_deref().zip(status.pid_ns_init_start);
        stop_process_group(id, pid, status.pid_start_token, ns);
        let why = format!(
            "fairq could not write the record of the running job, so fairq stopped the job: \
             {e:#}"
        );
        log(&format!("job {id}: {why}"));
        why
    });

    // The job and the timer race each other. This value records the winner.
    //
    // A simple flag is not sufficient here. The timer can fire in the moment
    // between the exit of the job and the test of the flag. A job that
    // succeeded then gets the state `timeout`, and `fairq wait` reports a failure
    // for a job that succeeded.
    //
    // Each side thus changes the value from RACE_OPEN with one atomic
    // operation. One side only can win.
    let outcome = Arc::new(std::sync::atomic::AtomicU8::new(RACE_OPEN));
    // True once the job's pid is no longer proven reserved; the timer reads it under the lock.
    let released = Arc::new(std::sync::Mutex::new(false));

    if let Some(limit) = spec.timeout {
        let outcome = Arc::clone(&outcome);
        let released = Arc::clone(&released);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(limit));

            // Take the race. If the job already stopped, this operation fails
            // and the timer does nothing.
            if outcome
                .compare_exchange(
                    RACE_OPEN,
                    RACE_TIMER,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_err()
            {
                return;
            }
            // A test holds the timer here, after it took the race and before its TERM.
            #[cfg(debug_assertions)]
            if let Some(ms) = std::env::var(PAUSE_BEFORE_TIMER_TERM)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
            {
                std::thread::sleep(Duration::from_millis(ms));
            }

            // Signal the process group, so each child of the job stops.
            signal_unless_released(&released, pid, libc::SIGTERM);
            std::thread::sleep(Duration::from_secs(10));
            signal_unless_released(&released, pid, libc::SIGKILL);
        });
    }

    // Wait for the job, but do not release its process id yet.
    //
    // `waitid` with `WNOWAIT` reports the result and keeps the process in the
    // table. The process id thus stays reserved, and the process group is still
    // the group of this job. The signals below cannot reach a different process.
    //
    // An error means that the process id is NOT reserved. The signals below
    // must then not go to that process group; see the note on the function.
    let reserved = match wait_without_reaping(pid) {
        Ok(()) => true,
        Err(e) => {
            mark_released(&released);
            log(&format!(
                "the wait for the job {id} (pid {pid}) failed: {e}. fairq sends no signal to that \
                 process group, because the machine can give that pid to another process."
            ));
            false
        }
    };

    // The attempt is over: a mark that comes after this look can stop only the retries (#336).
    let over_before_a_kill = reserved && !crate::enforce::was_user_killed(&dir);

    // Take the race before the last signals. The timer can no longer start.
    let _ = outcome.compare_exchange(
        RACE_OPEN,
        RACE_JOB,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    );

    // Stop each process that the job left. The job process is a zombie now, so
    // its process id is still reserved and this signal is safe.
    if reserved {
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }

    // Ask the watch again. A kill during this attempt, with a SIGKILL that no
    // fairq command sent, is the out-of-memory killer.
    //
    // fairq reads the cgroup of its OWN PROCESS, and that counter counts the
    // kills in each cgroup below it. So a kill in a different program of this
    // user raises the same number, and fairq cannot name the victim: it reports
    // the state and says what it cannot prove.
    oom_watch.record(&dir);

    // Release the process id. Each signal above is complete, and the timer sends no more.
    mark_released(&released);
    let exit = child.wait().context("waiting for the job")?;

    // Complete the copy of each stream. Each process of the job stopped, so
    // the pipes close and each thread writes the last part of its file.
    //
    // The two events have different times, and that difference is deliberate:
    //
    // 1. The END OF THE OUTPUT has a limit of 30 seconds. A process that left
    //    the process group can hold the pipe open for ever, and the record of
    //    a job that stopped must not wait for it.
    // 2. The COPY OF THE TAIL that follows has a long limit. That work is
    //    local, and its time grows with `max_bytes`. A short limit here would
    //    cut the log file of a job that did nothing wrong, on a machine where
    //    the disk is slow or the limit is some gigabytes.
    //
    // The decision itself is in `drain_copies`, so that a test can drive it.
    let mut drops = crate::job::LogsDropped {
        limit: log_limit.unwrap_or(0),
        ..earlier_drops
    };
    let incomplete = drain_copies(
        &rx,
        copies,
        &mut drops,
        std::time::Instant::now() + EOF_LIMIT,
        COPY_LIMIT,
    );

    if incomplete {
        // Something still holds a pipe of this job, or the copy did not
        // complete. Write the result, and say that a log file is not complete.
        // A record that arrives is worth more than a wait that has no end.
        log(&format!(
            "the output of the job {id} did not close; fairq writes the result now, and the \
             last part of a log file can be missing"
        ));
        // The file that holds the tail must not stay. Nothing reads it, and it
        // holds disk space that `fairq du` cannot explain. A copy that continues
        // keeps its open file, so this operation stops no work.
        for log_file in [&out_path, &err_path] {
            std::fs::remove_file(crate::logcap::tail_path(log_file)).ok();
        }
        let note = "the output of this job did not close, so a log file can be missing its \
                    last part. A process of the job kept the pipe open. Read the log file, \
                    and start the job again if you need the full output.";
        add_fault(&mut status.error, note.to_string());
        // Say it in the record as well, and not in the text only.
        //
        // The counts here are the counts that arrived. A copy that did not
        // report can have removed much more, and a field that says `null` tells
        // a program that the file is complete. That is not true, and a program
        // reads this field and not the text.
        drops.incomplete = true;
    }

    // Read the resources that the job used. The values include each child of
    // the job, so a job that forks gives a correct measurement.
    let usage = usage_since(&usage_before);

    let signal = exit_signal(&exit);
    let code = exit.code();
    let timed_out = outcome.load(std::sync::atomic::Ordering::SeqCst) == RACE_TIMER;

    status.state = classify(&spec, code, signal, timed_out, &dir);
    if let Some(why) = &unrecorded {
        status.state = stopped_for_its_record(code, &dir);
        add_fault(&mut status.error, why.clone());
    }
    // Keep an earlier message. Three messages reach this field before this
    // point: fairq could not read the configuration, the politeness values have a
    // fault, or the output of the job did not close. Each of those NAMES a
    // cause. The note below says only that fairq cannot explain the kill, so it
    // must never take the place of a message that explains it.
    if status.error.is_none() {
        if let Some(note) = unexplained_kill_note(status.state, signal, &dir) {
            status.error = Some(note);
        }
    }
    status.exit_code = code;
    status.signal = signal;
    status.finished_at = Some(sys::now_secs());
    status.usage = usage;
    // A write of the output failed. The record says so: the line in `supervisor.log` can be
    // lost the same way, and a record with no mark calls a cut file whole (#166).
    let unsaved: Vec<String> = faults.try_iter().collect();
    if !unsaved.is_empty() {
        let note = format!(
            "fairq could not save all the output of this job, so a log file is not complete. \
             The fault was in {}. Start the job again if you need the full output.",
            unsaved.join("; ")
        );
        add_fault(&mut status.error, note);
        drops.incomplete = true;
    }
    if over_before_a_kill {
        note_a_kill_of_the_retries(&mut status);
    }
    // Say what fairq removed from the output. `fairq status` and `fairq logs` read
    // this value, so a reader never takes a part of the output for the whole.
    status.logs_dropped = drops.any().then_some(drops);
    // The job stopped, so the pid stops being an identity: the machine can
    // give that number to another process at any moment. Keep it as history
    // only, where no code can act on it.
    status.pid = None;
    status.pid_start_token = None;
    status.pid_ns = None;
    status.pid_ns_init_start = None;
    status.last_pid = Some(pid);

    // Report a kill for memory. fairq does not act on one.
    //
    // fairq finds a kill by reading a counter of the cgroup of THIS PROCESS. That
    // counter counts every process below that cgroup, so it also counts a kill
    // in a different program of this user, and a machine that is short of
    // memory is the machine on which a person uses `kill -9`. The two arrive
    // together.
    //
    // So the count says that the kernel stopped something for memory, and it
    // does not say that this job was the victim, and it does not say that the
    // claim was too small: the machine can be full while the claim is correct.
    //
    // fairq therefore names the state and says what the reader can do. It starts
    // no new attempt, and it teaches the learner nothing.
    if status.state == JobState::Oom {
        let note = note_for_a_kill_that_fairq_cannot_act_on(status.mem);
        log(&format!("job {id}: {note}"));
        // JOIN, and do not replace. This field can already hold another fault
        // of this attempt, and the reader needs both.
        add_fault(&mut status.error, note);
        write_with_patience(id, &dir, &status)?;
        // `oom` is a final state, so the stop hook must run. A hook fires one
        // time for each job that STOPS.
        crate::hook::fire(crate::hook::Origin::Supervisor, &dir, &status);
        return Ok(code.unwrap_or(1));
    }

    // Run the job again when it failed and a retry is left.
    //
    // The job keeps one id and one record, so `fairq wait` gives the final result
    // and an agent needs no extra command. A new job for each attempt would
    // give the agent an id that answers only for one attempt.
    //
    // The decision comes BEFORE the write, and the record goes to the disk one
    // time.
    //
    // The job stays `running`. It is still on deck: this supervisor holds the
    // slot until the last attempt stops. `queued` would drop the job from
    // `claimed()` on a coordinator that starts again, and a different job
    // would take the cores while this one continues. `failed` would do the
    // same, and a reader between two writes would see a job that had stopped.
    let retrying =
        status.state == JobState::Failed && status.retries_left > 0 && unrecorded.is_none();
    if retrying {
        status.retries_left -= 1;
        status.state = JobState::Running;
        status.error = Some(format!(
            "attempt {} failed with the exit code {}; fairq starts the job again",
            status.attempts,
            code.unwrap_or(-1)
        ));
        status.finished_at = None;
    }
    write_with_patience(id, &dir, &status)?;

    if retrying {
        log(&format!(
            "job {id} failed and starts again; {} left",
            crate::units::count_of(status.retries_left as usize, "attempt")
        ));
        // Give the machine a moment. A task that fails at once, such as a
        // network that is not ready, needs the time more than the CPU.
        pause_between_two_attempts(&dir);
        // The job already started. A pause stops new work; it does not stop
        // this one. The locks stay with this job until the last attempt ends.
        return main(id);
    }

    // Keep the measurement, so the next job of this command gets an accurate
    // claim with no effort from the agent.
    crate::usage::record(&spec, &status);

    // Tell the person that the job stopped.
    //
    // THE SUPERVISOR RUNS THE HOOK, and it runs it here, at the end.
    //
    // The supervisor is the process that knows the result first, and it exists
    // for each job that ran. The coordinator can stop and start again while a
    // job runs, so a coordinator that ran the hook would miss the jobs of the
    // period in which it did not operate.
    //
    // The record on the disk already says that the job stopped, so this process
    // holds nothing now: `fairq wait` gives its answer, the budget is free, and
    // the next job starts. A hook that hangs thus makes this process live
    // longer and does no other damage.
    crate::hook::fire(crate::hook::Origin::Supervisor, &dir, &status);

    Ok(code.unwrap_or(0))
}

/// Holds a first attempt until this file is there, for at most 60 s. **This variable exists for
/// the tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const HOLD_BEFORE_FIRST_PROCESS: &str = "FAIRQ_TEST_HOLD_BEFORE_FIRST_PROCESS";

/// A test of fairq holds a job here, between the queue and its first process (#360).
#[cfg(debug_assertions)]
fn hold_before_the_first_process() {
    let Ok(gate) = std::env::var(HOLD_BEFORE_FIRST_PROCESS) else {
        return;
    };
    log(&format!(
        "fairq holds the job until {gate} is there because {HOLD_BEFORE_FIRST_PROCESS} is set"
    ));
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < end && !std::path::Path::new(&gate).exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Sets the pause between two attempts, in milliseconds. **This variable exists for the tests of
/// fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const RETRY_PAUSE: &str = "FAIRQ_TEST_RETRY_PAUSE_MS";

/// Waits between two attempts. The mark of a kill ends the wait: the next start reads it (#329).
fn pause_between_two_attempts(dir: &std::path::Path) {
    #[allow(unused_mut)]
    let mut pause = Duration::from_secs(1);
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(RETRY_PAUSE)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        pause = Duration::from_millis(ms);
    }
    let end = std::time::Instant::now() + pause;
    while std::time::Instant::now() < end && !crate::enforce::was_user_killed(dir) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Writes the sentence that the readers know at the END of `error`: another fault stays before it.
fn note_the_stop_after_the_attempt(status: &mut JobStatus) {
    let (n, stopped) = (status.attempts, job::STOPPED_BEFORE_THE_NEXT_ATTEMPT);
    add_fault(
        &mut status.error,
        format!("attempt {n} failed, and {stopped}"),
    );
}

/// The same for a kill that came once the attempt was over, when only its mark made the job
/// `killed`: a retry was left, and the attempt's own TERM or KILL gives that state too (#336).
fn note_a_kill_of_the_retries(status: &mut JobStatus) {
    let its_own = matches!(status.signal, Some(libc::SIGTERM | libc::SIGKILL));
    if status.state == JobState::Killed && status.retries_left > 0 && !its_own {
        note_the_stop_after_the_attempt(status);
    }
}

/// Ends a job that a command stopped between two attempts: the state `killed`, the exit code of
/// the last attempt, and the `--retries` credit of the attempt that did not start given back.
fn stop_before_the_next_attempt(
    id: uuid::Uuid,
    dir: &std::path::Path,
    mut status: JobStatus,
) -> Result<i32> {
    status.state = JobState::Killed;
    status.finished_at = Some(sys::now_secs());
    status.retries_left += 1;
    note_the_stop_after_the_attempt(&mut status);
    write_with_patience(id, dir, &status)?;
    log(&format!(
        "job {id}: a command stopped the job between two attempts; no new attempt starts"
    ));
    crate::hook::fire(crate::hook::Origin::Supervisor, dir, &status);
    Ok(status.exit_code.unwrap_or(1))
}

/// The words that a reader needs after the supervisor could not start the job.
///
/// A missing program is the usual cause, and the PATH is the usual remedy.
/// Other spawn faults have nothing to do with PATH: a list the kernel
/// refuses, a NUL in a value, a name that is not a program. A PATH remedy
/// for those sends the reader to test a name that is correct.
fn spawn_fault_message(program: &str, err: &std::io::Error) -> String {
    let head = format!("fairq could not start `{program}`: {err}.");
    let remedy = match err.raw_os_error() {
        Some(e) if e == libc::E2BIG => {
            " An argument or the environment is larger than the kernel accepts. Shorten the command or the environment, and submit the job again."
        }
        Some(e) if e == libc::EACCES => {
            " The kernel refuses this program. This process does not have permission to start it, or to search a directory on its path. Give the permission, or give a different path, and submit the job again."
        }
        Some(e) if e == libc::EISDIR => {
            " The program name is a directory. Give the name of a file that is a program, and submit the job again."
        }
        Some(e) if e == libc::ENOTDIR => {
            " A name in the program path is not a directory. Give a correct path, and submit the job again."
        }
        Some(e) if e == libc::ENOENT => " Test the program name and the PATH value.",
        _ if is_nul_in_spawn_value(err) => {
            " A value that fairq gave the program holds a NUL character. The kernel cannot start such a program. Remove the NUL from the command, the directory or the environment, and submit the job again."
        }
        _ => {
            " The kernel refused to start the program. Correct the cause that the error names, and submit the job again."
        }
    };
    format!("{head}{remedy}")
}

/// A NUL never reaches the kernel, so this fault has no errno.
///
/// An empty environment key has the same kind and also has no errno. The
/// word `nul` keeps that fault out of this remedy.
fn is_nul_in_spawn_value(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::InvalidInput
        && err.raw_os_error().is_none()
        && err.to_string().to_ascii_lowercase().contains("nul")
}

/// How long the supervisor waits for the output of the job to close.
///
/// A pipe closes when the last process that holds it stops. A job that leaves a
/// process behind (`setsid`, `nohup ... &`, a daemon that a test starts) thus
/// keeps its output open after the job itself ends. The record of a job that
/// stopped must not wait for such a process, so the wait has a limit.
const EOF_LIMIT: Duration = Duration::from_secs(30);

/// How long the supervisor waits for the copy of the last part to complete.
///
/// This work is local and it follows the end of the output. Its time grows with
/// `[logs] max_bytes`, so this limit is long: a short one would cut the log file
/// of a job that did nothing wrong, on a machine where the disk is slow or the
/// limit is some gigabytes.
const COPY_LIMIT: Duration = Duration::from_secs(600);

/// Waits for each copy of a stream to report, and says if one did not.
///
/// The result is `true` when the supervisor gave up waiting. The counts that DID
/// arrive stay in `drops`, because a count that arrived is true even when
/// another one is missing.
///
/// # Why the two limits are different
///
/// The END OF THE OUTPUT has a short limit ([`EOF_LIMIT`]), because a process
/// that left the process group can hold the pipe open for ever. The COPY OF THE
/// LAST PART that follows has a long limit ([`COPY_LIMIT`]), because that work
/// is local. A copy that already reached the end of the output is thus never cut
/// short, and a job that never closes its output never blocks the record.
///
/// # Why this is a function
///
/// A test of the limit through a real job needs a process that holds the pipe
/// after the job stops, and the supervisor stops each such process on purpose:
/// `killpg` reaches the process group of the job, and `kill_cgroup` reaches a
/// process that left that group. A test built on `setsid` passed on one machine
/// and failed on the ubuntu-24.04 runner, where the holder does not survive, and
/// a test that measures nothing on a machine reports a pass there.
///
/// Whether such a process survives is a property of the operating system. The
/// DECISION is the property of fairq, it is this loop, and a test drives it with a
/// channel that it makes itself.
fn drain_copies(
    rx: &std::sync::mpsc::Receiver<(bool, crate::logcap::Report)>,
    copies: usize,
    drops: &mut crate::job::LogsDropped,
    eof_limit: std::time::Instant,
    copy_limit: Duration,
) -> bool {
    let mut open = copies;
    let mut waiting_for_eof = copies;
    while open > 0 {
        let wait = if waiting_for_eof > 0 {
            eof_limit.saturating_duration_since(std::time::Instant::now())
        } else {
            copy_limit
        };
        match rx.recv_timeout(wait) {
            Ok((_, crate::logcap::Report::Eof)) => waiting_for_eof -= 1,
            Ok((is_err, crate::logcap::Report::Done(d))) => {
                open -= 1;
                if is_err {
                    drops.stderr_bytes += d.bytes;
                    drops.stderr_lines += d.lines;
                } else {
                    drops.stdout_bytes += d.bytes;
                    drops.stdout_lines += d.lines;
                }
            }
            Err(_) => return true,
        }
    }
    false
}

/// Makes a file that the other users cannot read, and narrows one that existed.
///
/// The output of a job frequently holds a token or a password, in the same way
/// as its environment.
fn create_private(path: &std::path::Path, append: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .write(true)
        // The limit on the output reads this file to count the lines that it
        // removes. Without this permission, the count of a second attempt is
        // zero, and the file then says that no line went.
        .read(true)
        .create(true)
        .truncate(!append)
        .append(append)
        .mode(0o600)
        // A link planted at this name fails the open: nothing is made or changed through it.
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    paths::make_private(&file);
    Ok(file)
}

/// No side won the race between the job and the timer.
const RACE_OPEN: u8 = 0;
/// The job stopped first.
const RACE_JOB: u8 = 1;
/// The timer fired first, so the job reached its time limit.
const RACE_TIMER: u8 = 2;

/// Adds a fault to the record of a job, and keeps the faults that are there.
///
/// A job can meet more than one fault before it starts: a configuration file
/// that fairq cannot read AND politeness values that it refuses. A writer that
/// REPLACED `error` would give the reader one of them and hide the rest, and
/// the fault that it hid reaches `supervisor.log` only, which no command reads.
/// The user then has a job that ran in a way that nobody asked for, and nothing
/// to read about it.
///
/// The reader needs every fault, so this function joins them.
///
/// The mark between two faults is `; `, which is the mark that the output limit
/// already used for the same purpose. One mark, and one place that joins.
fn add_fault(error: &mut Option<String>, message: String) {
    match error {
        Some(already) => {
            already.push_str("; ");
            already.push_str(&message);
        }
        None => *error = Some(message),
    }
}

/// Makes a job give way to the work of a person.
///
/// This function operates in the child, between the fork and the exec. It must
/// therefore call the system only: no allocation, and no lock. Each step gives
/// up in silence, because a job that runs at the usual priority is the
/// behaviour that fairq had before, and it is far better than no job at all.
fn apply_politeness(nice: i32, io_class: &str, oom_score_adj: i32) {
    // The processor. A larger number gives way to everything else.
    //
    // A user cannot ask for a number below the number that the process has,
    // without privilege. fairq still makes the call: it fails, the job continues
    // at the priority that it had, and no other step is lost. Measured on
    // Linux with the usual `RLIMIT_NICE` of 0: `setpriority(PRIO_PROCESS, 0,
    // -5)` from nice 0 gives EACCES and leaves the process at 0.
    //
    // The call happens for 0 as well. `--nice 0` asks that the job does not
    // give way, so fairq asks for 0 and does not leave the priority that the job
    // received from the supervisor. On a machine with no privilege that ASK
    // frequently gives nothing. Measured with a coordinator started under
    // `nice 5`: `--nice 0` gave a job at nice 5, and `--nice 10` and
    // `--nice 19` gave 10 and 19. fairq makes the call so that it obeys the user
    // where the machine permits it, and the help text and the documentation say
    // that fairq can only make a job give way MORE than the coordinator does.
    //
    // A number ABOVE the range is worse than a number below it. `setpriority`
    // moves such a number INTO the range and reports success, so it never
    // reaches this code as a fault. `Config::validate` and `JobSpec::resolve`
    // refuse it, and the supervisor tests the configuration again above.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, nice);
    }

    // The disk, on Linux. A build that reads the whole source tree makes an
    // editor wait for its own file without this.
    #[cfg(target_os = "linux")]
    {
        // From <linux/ioprio.h>. The class is in the top three bits.
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_CLASS_SHIFT: libc::c_int = 13;
        const CLASS_BEST_EFFORT: libc::c_int = 2;
        const CLASS_IDLE: libc::c_int = 3;

        let value = match io_class {
            // Level 4, the middle of the eight levels of the class.
            //
            // THIS IS NOT NECESSARILY MORE POLITE THAN `none`. The man page of
            // `ionice` gives the level of a process that asked for nothing as
            // `(cpu_nice + 20) / 5`, so a job at the default `nice = 10` gets
            // level 6 with no call at all, and level 4 asks for MORE of the
            // disk than that. `none` is the default of fairq for this reason, and
            // `idle` is the value that makes a job give way.
            "best-effort" => Some((CLASS_BEST_EFFORT << IOPRIO_CLASS_SHIFT) | 4),
            "idle" => Some(CLASS_IDLE << IOPRIO_CLASS_SHIFT),
            _ => None,
        };
        if let Some(value) = value {
            unsafe {
                libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, value);
            }
        }

        // The out-of-memory score. A background job should lose that
        // competition before an editor that holds an hour of work.
        //
        // This writes a file, and a write in a child between the fork and the
        // exec must not allocate. `write` on a fixed buffer is safe here.
        if oom_score_adj != 0 {
            write_oom_score(oom_score_adj);
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        // macOS has no equivalent of either, and `nice` above covers the
        // processor. The values are read and ignored, which the configuration
        // says.
        let _ = (io_class, oom_score_adj);
    }
}

/// Writes the out-of-memory score of this process.
///
/// This operates between the fork and the exec, so it uses the system calls
/// only and it allocates nothing.
#[cfg(target_os = "linux")]
fn write_oom_score(value: i32) {
    let mut out = [0u8; OOM_TEXT];
    let len = write_i32(value, &mut out);

    unsafe {
        let path = c"/proc/self/oom_score_adj";
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY);
        if fd >= 0 {
            libc::write(fd, out.as_ptr() as *const libc::c_void, len);
            libc::close(fd);
        }
    }
}

/// The space that the text of any `i32` needs.
///
/// `-2147483648` is 11 characters: 10 digits and the sign.
#[cfg(target_os = "linux")]
const OOM_TEXT: usize = 11;

/// Writes the text of a whole number into a buffer, and gives its length.
///
/// # Why the buffer holds ANY `i32`
///
/// The kernel takes -1000 to 1000, and `Config::validate` refuses anything
/// else, so a larger number does not arrive here. The buffer still holds one.
///
/// This code runs in the child, between the fork and the exec. An index outside
/// a buffer is a panic; a panic formats a message; and that allocates and takes
/// two locks in a process where no lock is safe. The job would then die. A
/// buffer that fits the values that fairq EXPECTS puts the life of the job behind
/// a test in another file. A buffer that fits every value it can RECEIVE does
/// not.
#[cfg(target_os = "linux")]
fn write_i32(value: i32, out: &mut [u8; OOM_TEXT]) -> usize {
    // The digits, in the wrong order. `unsigned_abs` and not `-value`, because
    // `-i32::MIN` is not an `i32` and it would stop here in a debug build.
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut v = value.unsigned_abs();
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
        if v == 0 {
            break;
        }
    }

    let mut len = 0;
    if value < 0 {
        out[0] = b'-';
        len = 1;
    }
    for i in (0..n).rev() {
        out[len] = digits[i];
        len += 1;
    }
    len
}

/// Gives the last words of the supervisor of a job.
///
/// The supervisor writes its faults to `supervisor.log`, and a supervisor that
/// stops before it writes a result has frequently written the reason there. The
/// coordinator puts this text in the record, so that the reason travels with
/// the job and a reader needs no second file.
///
/// The result holds the last lines only, and it is one line of text, because it
/// goes into a field that `fairq status` shows.
pub(crate) fn supervisor_log_tail(dir: &std::path::Path) -> Option<String> {
    const KEEP: usize = 3;
    const LIMIT: usize = 400;

    let raw = std::fs::read(dir.join("supervisor.log")).ok()?;
    // The log of a job holds the output of a program, which is not always
    // valid text.
    let text = String::from_utf8_lossy(&raw);

    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }

    let start = lines.len().saturating_sub(KEEP);
    let mut joined = lines[start..].join(" / ");
    if joined.chars().count() > LIMIT {
        joined = joined.chars().take(LIMIT).collect::<String>() + "...";
    }
    Some(joined)
}

/// Waits for a process, but keeps its process id reserved.
///
/// The `WNOWAIT` option tells the kernel to report the result and keep the
/// process in the process table. The caller can then signal the process group
/// of that process without a risk: the system cannot give the process id to a
/// different process while the first process stays in the table.
///
/// The caller must call `wait` after this function, or the process stays in the
/// table as a zombie.
///
/// # Why an error here needs an answer
///
/// The caller signals a process group after this function. That is safe ONLY
/// while the process stays in the process table. A call that failed leaves no
/// such promise, and a caller that continues sends a signal to a process id
/// that the machine can have given to somebody else.
///
/// A signal that arrives interrupts this call and gives `EINTR`. That is common
/// in code that controls processes, and it is not an error: the process has not
/// stopped, so the call starts again.
fn wait_without_reaping(pid: i32) -> std::io::Result<()> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // This call blocks until the process stops.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(e);
    }
}

/// Chooses the final state of a job.
fn classify(
    _spec: &crate::spec::JobSpec,
    code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    dir: &std::path::Path,
) -> JobState {
    // A job that stopped with the code 0 succeeded, whatever the timer did.
    //
    // The timer takes the result with one atomic operation, so it can win in
    // the very short moment between the exit of the job and the same operation
    // in the main thread. A record that says `timeout` with the exit code 0
    // contradicts itself, and a reader cannot tell what happened.
    //
    // A job that the timer stopped receives a signal, so it has no exit code.
    if code == Some(0) {
        return JobState::Completed;
    }

    if timed_out {
        return JobState::Timeout;
    }

    // A kill from a command wins against every test below, whatever the exit of the job.
    //
    // `fairq kill` writes a mark before it sends the signal. A job that answers with an exit
    // code of its own is not `failed`: `--retries` would start again what a person stopped
    // (#321). The state `oom` names the memory of the machine as the cause, and the person
    // who sent the kill knows that this cause is false.
    if crate::enforce::was_user_killed(dir) {
        return JobState::Killed;
    }

    // The kernel stops a process with SIGKILL for an out-of-memory event. Read
    // the cgroup record to separate that event from a `fairq kill` command.
    if signal == Some(libc::SIGKILL) && crate::enforce::was_oom_killed(dir) {
        return JobState::Oom;
    }

    match (code, signal) {
        (Some(0), _) => JobState::Completed,
        (Some(_), _) => JobState::Failed,
        (None, Some(libc::SIGTERM)) | (None, Some(libc::SIGKILL)) => JobState::Killed,
        (None, Some(_)) => JobState::Failed,
        (None, None) => JobState::Failed,
    }
}

/// Says what fairq knows after a kill for memory, and what the reader can do.
///
/// This function is separate so that a test reads the answer directly. The
/// state that produces it needs a machine that is short of memory, and a test
/// must not make one.
///
/// The answer names what the reader must DO, because an agent reads the record
/// to decide whether to run the work again.
fn note_for_a_kill_that_fairq_cannot_act_on(claim: u64) -> String {
    // SAY ONLY WHAT THE COUNT PROVED.
    //
    // fairq reads a counter of the cgroup of its own process. That counter counts
    // every process below that cgroup, so a kill in a different program of this
    // user raises it as well. A machine that is short of memory is also the
    // machine on which a person uses `kill -9`, and the two arrive together.
    //
    // So fairq knows that the kernel stopped a process for memory, and that this
    // job stopped with the same signal. It cannot prove that this job was the
    // victim, and it cannot prove that the claim was too small.
    format!(
        "the kernel stopped this job for memory, and its claim was {}. fairq holds no count that belongs to this job alone, so it cannot say that the claim was too small: a machine that is short of memory is also the machine on which a person uses `kill -9`, and the machine can be full while the claim is correct. THE CLAIM CAN BE CORRECT, so fairq started no new attempt and it learned nothing from this attempt. Compare the `usage` field with the claim. Run the same work again when the memory is free, and give a larger `--mem` value if the usage was near the claim.",
        crate::units::format_size(claim)
    )
}

/// Gives a note for a kill that fairq cannot explain.
///
/// The kernel uses `SIGKILL` for an out-of-memory kill, and `fairq kill` uses the
/// same signal. Linux counts the out-of-memory kills in the cgroup, so fairq has
/// evidence there. A machine with no cgroup gives none.
///
/// fairq then gives the state `killed`, which is the safe answer: fairq starts no
/// new attempt for it. The reader must learn that fairq GUESSED, and must not
/// believe that a command stopped the job.
fn unexplained_kill_note(
    state: JobState,
    signal: Option<i32>,
    dir: &std::path::Path,
) -> Option<String> {
    if state != JobState::Killed || signal != Some(libc::SIGKILL) {
        return None;
    }
    if crate::enforce::was_user_killed(dir) || crate::enforce::oom_evidence_is_available() {
        return None;
    }
    Some(
        "the signal KILL stopped this job, and no fairq command sent it. This machine keeps no \
         count of the kills for memory, so fairq cannot say if the kernel stopped the job for \
         memory or if a different program stopped it. fairq gave the state `killed`. Compare the \
         `usage` field with the claim, and give a larger `--mem` value if the two are near."
            .to_string(),
    )
}

fn exit_signal(exit: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    exit.signal()
}

/// Reads the resources that the child processes used.
fn read_usage() -> Usage {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) };
    if rc != 0 {
        return Usage::default();
    }

    // On Linux `ru_maxrss` is in kilobytes. On macOS it is in bytes.
    #[cfg(target_os = "linux")]
    let max_rss = (ru.ru_maxrss as u64).saturating_mul(1024);
    #[cfg(not(target_os = "linux"))]
    let max_rss = ru.ru_maxrss as u64;

    let cpu_secs = ru.ru_utime.tv_sec as f64
        + ru.ru_utime.tv_usec as f64 / 1e6
        + ru.ru_stime.tv_sec as f64
        + ru.ru_stime.tv_usec as f64 / 1e6;

    Usage { max_rss, cpu_secs }
}

/// Reads the use of the children that stopped after `before`.
///
/// `getrusage(RUSAGE_CHILDREN)` belongs to the supervisor process and therefore
/// accumulates across its retries. CPU time is additive, so subtracting the
/// snapshot removes every earlier retry. `ru_maxrss` is a high-water mark and
/// cannot be subtracted: retain the largest resident set seen across the
/// attempts. That remains a true peak of this job and is safe input for the
/// learned memory claim.
fn usage_since(before: &Usage) -> Usage {
    usage_between(before, &read_usage())
}

fn usage_between(before: &Usage, after: &Usage) -> Usage {
    Usage {
        max_rss: after.max_rss,
        cpu_secs: (after.cpu_secs - before.cpu_secs).max(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::JobSpec;

    /// A job that fairq stopped for its record is `failed`, but never with the code 0 (#395). No
    /// e2e row can choose the moment at which the job answers that stop.
    #[test]
    fn a_job_that_fairq_stopped_for_its_record_is_failed_unless_it_ended_with_0() {
        let dir = job_dir("own-stop");
        assert_eq!(stopped_for_its_record(Some(0), &dir), JobState::Completed);
        assert_eq!(stopped_for_its_record(Some(3), &dir), JobState::Failed);
        assert_eq!(stopped_for_its_record(None, &dir), JobState::Failed);
        std::fs::write(dir.join("killed-by-user"), "").unwrap();
        assert_eq!(stopped_for_its_record(None, &dir), JobState::Killed);
        assert_eq!(stopped_for_its_record(Some(0), &dir), JobState::Completed);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The line of a write that waits lands one time, and names disk space only for a fault that
    /// means it (#395). No e2e row can make the log refuse a line and take it later.
    #[test]
    fn the_line_of_a_write_that_waits_lands_one_time() {
        let (mut writes, mut asks, mut lines) = (0, 0, Vec::new());
        let done = try_until(
            Duration::from_secs(30),
            || {
                writes += 1;
                if writes < 4 {
                    anyhow::bail!(std::io::Error::from_raw_os_error(libc::ENOSPC));
                }
                Ok(())
            },
            |fault| {
                asks += 1;
                if asks < 3 {
                    return false;
                }
                let id = uuid::Uuid::nil();
                lines.push(waiting_line(id, "result", RECORD_PATIENCE, fault));
                true
            },
        );
        assert!(done.is_ok(), "the fourth write works");
        assert_eq!((writes, asks, lines.len()), (4, 3, 1), "{lines:?}");
        assert!(lines[0].contains("is waiting for disk space;"), "{lines:?}");
        let other = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EISDIR));
        let line = waiting_line(uuid::Uuid::nil(), "record", RECORD_PATIENCE, &other);
        assert!(line.contains("is waiting; fairq tries"), "{line}");
    }

    #[test]
    fn a_legacy_requeue_clears_the_supervisor_on_disk() {
        let dir = crate::testutil::temp_dir()
            .join(format!("fairq-legacy-requeue-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut status = JobStatus::new(&spec());
        status.state = JobState::Queued;
        status.supervisor_pid = Some(12345);

        persist_legacy_requeue(&dir, &mut status);

        let stored = job::read_status(&dir).unwrap();
        assert_eq!(stored.state, JobState::Queued);
        assert_eq!(stored.supervisor_pid, None);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A zombie leader that left nothing: Linux takes a signal for its group and macOS refuses
    /// it, so there a kill must not write a mark that it takes back (#173).
    #[test]
    fn a_zombie_leader_that_left_nothing_is_the_jobs_only_where_it_takes_a_signal() {
        use std::os::unix::process::CommandExt;
        let mut leader = std::process::Command::new("true");
        let mut leader = leader.process_group(0).spawn().unwrap();
        let pid = leader.id() as i32;
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !sys::process_is_zombie(pid) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        let zombie = sys::process_is_zombie(pid);
        let left = check_what_the_job_left(uuid::Uuid::new_v4(), pid, None, None);
        leader.wait().unwrap();
        assert!(zombie, "the leader ended and is not collected");
        let mac = cfg!(target_os = "macos");
        let want = [LeftGroup::TheJobs, LeftGroup::Nothing];
        assert_eq!(left, want[usize::from(mac)]);
    }

    /// The answer must say what fairq CANNOT prove.
    ///
    /// fairq reads the cgroup of its own process, and that counter holds every
    /// program of this user. So a kill for memory in that counter does not name
    /// the victim, and the claim of this job can be correct. An answer that
    /// said the claim was too small would send a reader to raise a number that
    /// was right.
    #[test]
    fn the_answer_for_a_kill_for_memory_keeps_the_claim() {
        let note = note_for_a_kill_that_fairq_cannot_act_on(2 << 30);
        assert!(
            note.contains("holds no count that belongs to this job alone"),
            "the answer must say what fairq holds: {note}"
        );
        assert!(
            note.contains("THE CLAIM CAN BE CORRECT"),
            "the answer must not send a reader to raise a claim that was right: {note}"
        );
        assert!(
            note.contains("2GB"),
            "the answer must name the claim of the job: {note}"
        );
        assert!(
            note.contains("cannot say that the claim was too small"),
            "the answer must say what fairq cannot prove: {note}"
        );
        assert!(
            !note.contains("[enforce] mode"),
            "no setting gives fairq a count for one job, so the answer must name none: {note}"
        );
    }

    /// No message may hold a run of spaces.
    ///
    /// A message goes into the `error` field of `fairq status --json` and into
    /// the log. A text that keeps the indentation of the source puts that
    /// indentation in front of a reader. `cargo fmt` does not change the text
    /// of a string, so this test is the only guard.
    #[test]
    fn no_message_holds_a_run_of_spaces() {
        let note = note_for_a_kill_that_fairq_cannot_act_on(2 << 30);
        assert!(
            !note.contains("  "),
            "a message must hold one space between two words: {note:?}"
        );
        for err in spawn_faults_for_message_tests() {
            let text = spawn_fault_message("prog", &err);
            assert!(
                !text.contains("  "),
                "a message must hold one space between two words: {text:?}"
            );
        }
    }

    /// A spawn fault must name the remedy that fits the cause.
    ///
    /// The usual message says PATH. That is true for a missing program, and
    /// false for a list the kernel refuses, a NUL in a value, and a name that
    /// is not a program. A reader who obeys the wrong remedy tests a name
    /// that is correct and learns nothing.
    #[test]
    fn a_spawn_fault_names_the_remedy_that_fits() {
        let too_long = spawn_fault_message("prog", &std::io::Error::from_raw_os_error(libc::E2BIG));
        assert!(
            too_long.contains("larger than the kernel accepts"),
            "E2BIG must name the size: {too_long}"
        );
        assert!(
            !too_long.contains("PATH"),
            "E2BIG is not a PATH fault: {too_long}"
        );

        let nul = spawn_fault_message("true", &error_from_a_nul_argument());
        assert!(nul.contains("NUL"), "a NUL must name itself: {nul}");
        assert!(!nul.contains("PATH"), "a NUL is not a PATH fault: {nul}");

        let denied = spawn_fault_message("prog", &std::io::Error::from_raw_os_error(libc::EACCES));
        assert!(
            denied.contains("permission"),
            "EACCES must name the permission: {denied}"
        );
        assert!(
            !denied.contains("PATH"),
            "EACCES is not a PATH fault: {denied}"
        );

        let is_dir = spawn_fault_message("prog", &std::io::Error::from_raw_os_error(libc::EISDIR));
        assert!(
            is_dir.contains("directory"),
            "EISDIR must name the directory: {is_dir}"
        );
        assert!(
            !is_dir.contains("PATH"),
            "EISDIR is not a PATH fault: {is_dir}"
        );

        let not_dir =
            spawn_fault_message("prog", &std::io::Error::from_raw_os_error(libc::ENOTDIR));
        assert!(
            not_dir.contains("not a directory"),
            "ENOTDIR must name the path: {not_dir}"
        );
        assert!(
            !not_dir.contains("PATH"),
            "ENOTDIR is not a PATH fault: {not_dir}"
        );

        let missing =
            spawn_fault_message("no-such", &std::io::Error::from_raw_os_error(libc::ENOENT));
        assert!(
            missing.contains("PATH"),
            "a missing program still names PATH: {missing}"
        );
        assert!(
            missing.contains("no-such"),
            "the message must name the program: {missing}"
        );

        let other = spawn_fault_message("prog", &std::io::Error::from_raw_os_error(libc::EPERM));
        assert!(
            !other.contains("PATH"),
            "a setpgid refusal is not a PATH fault: {other}"
        );
    }

    fn spawn_faults_for_message_tests() -> Vec<std::io::Error> {
        vec![
            std::io::Error::from_raw_os_error(libc::E2BIG),
            error_from_a_nul_argument(),
            std::io::Error::from_raw_os_error(libc::EACCES),
            std::io::Error::from_raw_os_error(libc::EISDIR),
            std::io::Error::from_raw_os_error(libc::ENOTDIR),
            std::io::Error::from_raw_os_error(libc::ENOENT),
            std::io::Error::from_raw_os_error(libc::EPERM),
        ]
    }

    /// The error that `Command::spawn` gives for a NUL, not a constructed string.
    ///
    /// A test that builds the Display text the detector searches for stays
    /// green if std changes that text.
    fn error_from_a_nul_argument() -> std::io::Error {
        std::process::Command::new("true")
            .arg("a\0b")
            .spawn()
            .expect_err("a NUL in an argument must stop spawn")
    }

    /// A second fault must not push the first one out of the record.
    ///
    /// A job can meet a configuration file that fairq cannot read AND politeness
    /// values that it refuses. `fairq status --json` must give both. A fault that
    /// this field loses reaches `supervisor.log` only, which no command reads,
    /// so the user has a job that ran in a way that nobody asked for and
    /// nothing to read about it.
    #[test]
    fn a_job_with_two_faults_keeps_both_of_them() {
        let mut error = None;
        add_fault(&mut error, "fairq could not read the configuration.".into());
        assert_eq!(
            error.as_deref(),
            Some("fairq could not read the configuration.")
        );

        add_fault(&mut error, "the politeness values have a fault.".into());
        let both = error.unwrap();
        assert!(
            both.contains("configuration") && both.contains("politeness"),
            "the record must keep both faults, and it said: {both}"
        );
    }

    /// The text of the OOM score must fit the buffer for EVERY `i32`.
    ///
    /// This code runs in the child, between the fork and the exec. An index
    /// outside the buffer is a panic; a panic formats a message; and that
    /// allocates and takes two locks in a process where no lock is safe. The
    /// job would then die, and this step must never be able to stop a job.
    ///
    /// An earlier form of this code held a buffer for -1000 to 1000 and nothing
    /// held the value inside that range. This test therefore uses the two ends
    /// of the type, and not the two ends of the range that the kernel accepts.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_oom_score_text_fits_the_buffer_for_every_number() {
        for value in [
            i32::MIN,
            i32::MIN + 1,
            -100000,
            -1000,
            -1,
            0,
            1,
            9,
            10,
            500,
            1000,
            999999,
            i32::MAX,
        ] {
            let mut out = [0u8; OOM_TEXT];
            let len = write_i32(value, &mut out);
            assert_eq!(
                std::str::from_utf8(&out[..len]).unwrap(),
                value.to_string(),
                "the text of {value} is wrong"
            );
        }
    }

    /// The words of the supervisor must reach the record of the job.
    ///
    /// A user met "the supervisor stopped without a result", which names no
    /// cause and gives no remedy, while the cause was in `supervisor.log` beside
    /// the record. No command read that file.
    #[test]
    fn the_last_words_of_the_supervisor_reach_the_record() {
        let dir = crate::testutil::temp_dir().join(format!("fairq-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // No file, and an empty file, both give nothing. A note that says
        // "the supervisor said:" and then nothing is worse than no note.
        assert_eq!(supervisor_log_tail(&dir), None);
        std::fs::write(dir.join("supervisor.log"), b"\n  \n").unwrap();
        assert_eq!(supervisor_log_tail(&dir), None);

        // The LAST lines, because the fault that stopped the supervisor is the
        // last thing that it wrote.
        std::fs::write(
            dir.join("supervisor.log"),
            b"one\ntwo\nthree\nfour\nError: renaming status.json into place\n",
        )
        .unwrap();
        let tail = supervisor_log_tail(&dir).unwrap();
        assert!(tail.contains("renaming status.json"), "got: {tail}");
        assert!(!tail.contains("one"), "the oldest lines must go: {tail}");

        // The text goes into a field that `fairq status` shows, so it stays one
        // line and it has a limit.
        std::fs::write(dir.join("supervisor.log"), "x".repeat(5000).as_bytes()).unwrap();
        let tail = supervisor_log_tail(&dir).unwrap();
        assert!(tail.chars().count() <= 405, "the text must have a limit");
        assert!(!tail.contains('\n'), "the text must be one line");

        // Output that is not valid text must not lose the message.
        std::fs::write(dir.join("supervisor.log"), b"bad \xff\xfe byte").unwrap();
        assert!(supervisor_log_tail(&dir).unwrap().contains("bad"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A copy that reports both events gives a complete record and no flag.
    #[test]
    fn a_copy_that_completes_gives_a_complete_record() {
        use crate::logcap::{Dropped, Report};
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((false, Report::Eof)).unwrap();
        tx.send((
            false,
            Report::Done(Dropped {
                bytes: 4096,
                lines: 20,
            }),
        ))
        .unwrap();
        tx.send((true, Report::Eof)).unwrap();
        tx.send((
            true,
            Report::Done(Dropped {
                bytes: 16,
                lines: 1,
            }),
        ))
        .unwrap();

        let mut drops = crate::job::LogsDropped::default();
        let incomplete = drain_copies(
            &rx,
            2,
            &mut drops,
            std::time::Instant::now() + Duration::from_secs(30),
            Duration::from_secs(600),
        );

        assert!(!incomplete, "each copy reported, so the record is complete");
        assert_eq!(drops.stdout_bytes, 4096);
        assert_eq!(drops.stdout_lines, 20);
        assert_eq!(drops.stderr_bytes, 16);
        assert_eq!(drops.stderr_lines, 1);
    }

    /// AN OUTPUT THAT NEVER CLOSES MUST NOT HOLD THE RECORD OF THE JOB.
    ///
    /// A pipe closes when the last process that holds it stops, so a job that
    /// leaves a process behind keeps its output open for as long as that process
    /// lives. Without the limit the supervisor waits with it: `fairq wait` blocks,
    /// and every rule that asks "did this job stop?" receives no answer.
    ///
    /// The counts that DID arrive must stay. A count that arrived is true even
    /// when another one is missing, and `fairq status` shows it.
    #[test]
    fn an_output_that_never_closes_stops_the_wait_and_keeps_what_arrived() {
        use crate::logcap::{Dropped, Report};
        let (tx, rx) = std::sync::mpsc::channel();

        // One stream completed. The other never reports at all, in the same way
        // as a stream that a process of the job still holds.
        tx.send((false, Report::Eof)).unwrap();
        tx.send((
            false,
            Report::Done(Dropped {
                bytes: 1024,
                lines: 8,
            }),
        ))
        .unwrap();
        // The sender stays alive, so the channel does not close and the wait
        // ends because of the limit and not because of a broken channel.

        // The limit for the COPY is 10 seconds here, and not the 600 seconds of
        // the supervisor. A change that uses the copy limit for the end of the
        // output must FAIL this test and not hold it: with 600 seconds such a
        // change gives a test that waits ten minutes and reports nothing, which
        // a reader takes for a machine that stopped.
        let mut drops = crate::job::LogsDropped::default();
        let start = std::time::Instant::now();
        let incomplete = drain_copies(
            &rx,
            2,
            &mut drops,
            start + Duration::from_millis(50),
            Duration::from_secs(10),
        );
        let took = start.elapsed();

        assert!(
            incomplete,
            "the record must say that a log file is not complete"
        );
        assert!(
            took < Duration::from_secs(5),
            "the wait took {took:?}; the limit did not operate"
        );
        assert_eq!(drops.stdout_bytes, 1024, "a count that arrived must stay");
        assert_eq!(drops.stdout_lines, 8, "a count that arrived must stay");
        drop(tx);
    }

    /// A copy that reached the end of the output must never be cut short.
    ///
    /// The limit on the END of the output is short, because a process can hold
    /// the pipe for ever. The copy of the last part that follows is local work,
    /// and its time grows with `[logs] max_bytes`. A limit that used one time
    /// for both would cut the log file of a job that did nothing wrong, on a
    /// machine where the disk is slow or the limit is some gigabytes.
    ///
    /// The deadline for the end of the output is already past here, and the copy
    /// reports after it. The record must still be complete.
    #[test]
    fn a_copy_that_reached_the_end_of_the_output_is_not_cut_short() {
        use crate::logcap::{Dropped, Report};
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((false, Report::Eof)).unwrap();

        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            tx.send((
                false,
                Report::Done(Dropped {
                    bytes: 77,
                    lines: 3,
                }),
            ))
            .ok();
        });

        let mut drops = crate::job::LogsDropped::default();
        let incomplete = drain_copies(
            &rx,
            1,
            &mut drops,
            // The end of the output already arrived, so this deadline is spent.
            std::time::Instant::now(),
            Duration::from_secs(600),
        );

        assert!(
            !incomplete,
            "the copy reached the end of the output, so the long limit applies to it"
        );
        assert_eq!(drops.stdout_bytes, 77);
        assert_eq!(drops.stdout_lines, 3);
    }

    fn spec() -> JobSpec {
        JobSpec {
            id: uuid::Uuid::new_v4(),
            name: "t".into(),
            cwd: "/".into(),
            command: vec!["true".into()],
            env: Default::default(),
            cpu: 1,
            mem: 1 << 30,
            timeout: None,
            max_queue_time: None,
            tags: vec![],
            priority: 0,
            env_capture: crate::config::EnvCapture::None,
            claim_source: "explicit".into(),
            cpu_source: "explicit".into(),
            mem_source: "explicit".into(),
            learn_key: None,
            group: None,
            group_name: None,
            locks: vec![],
            claims: Default::default(),
            retries: 0,
            nice: None,
            needs: vec![],
            after: vec![],
            submitted_at: 0,
            dedupe_key: None,
            dedupe_window: 0,
        }
    }

    #[test]
    fn the_exit_code_gives_the_final_state() {
        let dir = std::path::Path::new("/nonexistent");
        assert_eq!(
            classify(&spec(), Some(0), None, false, dir),
            JobState::Completed
        );
        assert_eq!(
            classify(&spec(), Some(1), None, false, dir),
            JobState::Failed
        );
        assert_eq!(
            classify(&spec(), Some(127), None, false, dir),
            JobState::Failed
        );
    }

    #[test]
    fn a_signal_gives_the_state_killed() {
        let dir = std::path::Path::new("/nonexistent");
        assert_eq!(
            classify(&spec(), None, Some(libc::SIGTERM), false, dir),
            JobState::Killed
        );
        assert_eq!(
            classify(&spec(), None, Some(libc::SIGKILL), false, dir),
            JobState::Killed
        );
    }

    /// A time limit gives the state `timeout`, and not the state `killed`. The
    /// two states need different corrections, so they must stay separate.
    #[test]
    fn a_time_limit_gives_the_state_timeout() {
        let dir = std::path::Path::new("/nonexistent");
        assert_eq!(
            classify(&spec(), None, Some(libc::SIGTERM), true, dir),
            JobState::Timeout
        );
    }

    /// The supervisor writes, and the readers know, the sentence of the records since #329 (#336).
    #[test]
    fn a_stop_between_two_attempts_writes_the_sentence_that_the_readers_know() {
        let _lock = crate::testutil::env_lock();
        let dir = job_dir("between");
        // The writer runs the stop hook of the config: here there is none.
        let _config = crate::testutil::EnvVar::set("XDG_CONFIG_HOME", dir.to_str().unwrap());
        let mut status = JobStatus::new(&spec());
        status.attempts = 1;
        stop_before_the_next_attempt(status.id, &dir, status).unwrap();
        let mut stored = job::read_status(&dir).unwrap();
        let said =
            "attempt 1 failed, and a command stopped the job before the next attempt started";
        assert_eq!(stored.error.as_deref(), Some(said));
        assert!(stored.stopped_between_attempts());
        stored.state = JobState::Failed;
        assert!(!stored.stopped_between_attempts(), "another state");
        stored.state = JobState::Killed;
        for error in [None, Some("the signal KILL stopped this job".to_string())] {
            stored.error = error;
            assert!(!stored.stopped_between_attempts(), "{:?}", stored.error);
        }
        // A kill that came once the attempt was over, beside another fault of that attempt.
        let (usr1, kill) = (libc::SIGUSR1, libc::SIGKILL);
        for (left, signal, noted) in [(1, usr1, true), (0, usr1, false), (1, kill, false)] {
            stored.error = Some("its output stayed open".into());
            (stored.retries_left, stored.signal) = (left, Some(signal));
            note_a_kill_of_the_retries(&mut stored);
            assert_eq!(stored.stopped_between_attempts(), noted, "{left} {signal}");
            let error = stored.error.as_deref().unwrap();
            assert!(error.starts_with("its output stayed open"), "{error}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Makes an empty job directory for a test of the classification.
    fn job_dir(tag: &str) -> std::path::PathBuf {
        let dir = crate::testutil::temp_dir().join(format!(
            "fairq-sv-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A kill for memory gives the state `oom`, and not the state `killed`.
    ///
    /// The kernel and `fairq kill` both use SIGKILL. Without the record in the
    /// job directory, the two causes look the same, and fairq would tell the user
    /// to correct a claim that was correct.
    #[test]
    fn a_kill_for_memory_gives_the_state_oom() {
        let dir = job_dir("oom");
        crate::enforce::mark_oom(&dir);
        assert_eq!(
            classify(&spec(), None, Some(libc::SIGKILL), false, &dir),
            JobState::Oom
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A job that a USER stopped must never look like a kill for memory.
    ///
    /// The state `oom` names the memory of the machine as the cause. A job that
    /// somebody stopped on purpose must not take that state, because the reader
    /// who sent the kill knows the true cause and must not receive a different
    /// one from fairq.
    ///
    /// The two marks can both exist: the out-of-memory count of a session also
    /// counts a kill in a different program of the same user. The mark from the
    /// command wins.
    #[test]
    fn a_job_that_a_user_stopped_is_never_an_out_of_memory_kill() {
        let dir = job_dir("userkill");
        crate::enforce::mark_user_kill(&dir).unwrap();
        assert_eq!(
            classify(&spec(), None, Some(libc::SIGKILL), false, &dir),
            JobState::Killed
        );

        crate::enforce::mark_oom(&dir);
        assert_eq!(
            classify(&spec(), None, Some(libc::SIGKILL), false, &dir),
            JobState::Killed,
            "a kill from a command must win against the count of the session"
        );
        assert_eq!(
            classify(&spec(), None, Some(libc::SIGTERM), false, &dir),
            JobState::Killed
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A kill that fairq cannot explain gives the safe answer, and it says that
    /// fairq could not tell. A machine with no cgroup counts no kill for memory,
    /// so a guess there would send the reader to the wrong correction.
    #[test]
    fn a_kill_that_fairq_cannot_explain_says_so() {
        let dir = job_dir("unexplained");

        // A job that a command stopped needs no note: fairq knows the cause.
        crate::enforce::mark_user_kill(&dir).unwrap();
        assert_eq!(
            unexplained_kill_note(JobState::Killed, Some(libc::SIGKILL), &dir),
            None
        );
        std::fs::remove_file(dir.join("killed-by-user")).unwrap();

        let note = unexplained_kill_note(JobState::Killed, Some(libc::SIGKILL), &dir);
        if crate::enforce::oom_evidence_is_available() {
            // This machine counts the kills for memory, so fairq knows that the
            // kernel did not stop this job.
            assert_eq!(note, None);
        } else {
            let note = note.expect("fairq must say that it could not tell the cause");
            assert!(note.contains("cannot say"), "got: {note}");
            assert!(
                note.contains("--mem"),
                "the note must say what to do: {note}"
            );
        }

        // No note for a state that fairq did not guess.
        assert_eq!(
            unexplained_kill_note(JobState::Completed, Some(libc::SIGKILL), &dir),
            None
        );
        assert_eq!(unexplained_kill_note(JobState::Killed, None, &dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A fault in the program gives the state `failed`.
    #[test]
    fn a_fault_signal_gives_the_state_failed() {
        let dir = std::path::Path::new("/nonexistent");
        assert_eq!(
            classify(&spec(), None, Some(libc::SIGSEGV), false, dir),
            JobState::Failed
        );
    }

    /// The measurement reads `RUSAGE_CHILDREN`, which counts the child
    /// processes that this process waited for. It gives zero before the first
    /// child stops, so the test starts a child first.
    #[test]
    fn the_use_measurement_gives_a_value_after_a_child_stops() {
        std::process::Command::new("sh")
            .args(["-c", "head -c 4000000 /dev/zero > /dev/null"])
            .status()
            .expect("the test could not start a child process");

        let usage = read_usage();
        // A zero value here shows an incorrect call or an incorrect unit.
        assert!(usage.max_rss > 0, "the memory measurement gave zero");
        // The value must be a plausible quantity of memory, and not a value in
        // the wrong unit. Linux gives kilobytes and macOS gives bytes, so an
        // error of 1024 in either direction is possible.
        assert!(
            usage.max_rss > 64 * 1024 && usage.max_rss < 8 * (1 << 30),
            "the memory measurement {} is not plausible; test the unit",
            crate::units::format_size(usage.max_rss)
        );
        assert!(usage.cpu_secs >= 0.0);
    }

    #[test]
    fn the_use_measurement_subtracts_the_earlier_attempts() {
        let before = Usage {
            max_rss: 40 << 20,
            cpu_secs: 12.5,
        };
        let after = Usage {
            max_rss: 60 << 20,
            cpu_secs: 14.0,
        };
        let usage = usage_between(&before, &after);

        assert_eq!(usage.max_rss, 60 << 20, "RSS is the peak over all attempts");
        assert_eq!(usage.cpu_secs, 1.5, "CPU is for the latest attempt only");
    }
}
