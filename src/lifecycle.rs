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
// Modified by the local-resource-coordinator fork, 2026-12-26: a kill that fairq refuses leaves no mark of its own and says what it changed; a kill of an attempt that just ended, with a retry left, stops the retries (issue #172).
// Modified by the local-resource-coordinator fork, 2026-12-27: a try of a kill says when the job was over, and not by this kill: fairq kill of a group takes such a stage as one that already stopped, and fairq abort leaves it out of its list (issue #323).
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
    let one = vec![(id, ())];
    signal_each(coord, one, signal, grace_secs, |()| false)
        .remove(0)
        .2
        .answer
}

/// What one try of a kill gives. `ended`: the job is over, and not by this kill, so a stage of a
/// named group needs nothing (#323). The end can be its own, or that of another command.
#[derive(Debug)]
struct Tried {
    answer: Response,
    ended: bool,
}

impl From<Response> for Tried {
    fn from(answer: Response) -> Self {
        let ended = false;
        Tried { answer, ended }
    }
}

/// One try of a kill, with no wait. `again` turns true when this kill wrote its mark for the
/// supervisor to read before the next attempt (#329): the caller waits and gives it back.
fn try_to_kill(
    coord: &Arc<Coordinator>,
    id: uuid::Uuid,
    signal: i32,
    grace_secs: u64,
    again: &mut bool,
) -> Tried {
    let asked = std::mem::take(again);
    let (pid, pid_start, pid_ns, retries_left) = 'record: {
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
                .into()
            }
        };

        match job.status.state {
            JobState::Queued => {
                return Response::error(
                    ErrorKind::WrongState,
                    format!("the job {id} waits in the queue. Use `fairq cancel {id}`."),
                )
                .into()
            }
            s if s.is_terminal() => return stopped(id, s, asked),
            _ => {}
        }

        match job.status.pid {
            Some(p) => {
                break 'record (
                    p,
                    job.status.pid_start_token,
                    job.status.pid_ns.clone().zip(job.status.pid_ns_init_start),
                    job.status.retries_left,
                )
            }
            // The record of a first attempt counts no attempt before it holds a pid.
            None if job.status.attempts == 0 => {
                return Response::error(
                    ErrorKind::WrongState,
                    format!("the job {id} starts now. Try the command again."),
                )
                .into()
            }
            None => {}
        }
        drop(state);

        // Between two attempts of `--retries` there is no process to signal (#329).
        if !asked {
            let _turn = the_turn_of_a_kill(id);
            if let Err(refusal) = record_the_kill(id) {
                return (*refusal).into();
            }
        }
        *again = true;
        return Response::error(
            ErrorKind::WrongState,
            format!(
                "the job {id} is between two attempts, and it did not stop in the time that \
                 fairq waits. fairq recorded the kill. Read `fairq status {id}`, and run the \
                 command again if the job operates."
            ),
        )
        .into();
    };

    let pid_ns = pid_ns.as_ref().map(|(ns, init)| (ns.as_str(), *init));
    // The attempt ended and a retry is left: the kill stops the next attempt, as one that comes
    // between two attempts does (#329). Every other kill refused here writes no mark (#172).
    let stops_the_retries = |why| why != Unsignalled::TheLeaderLeft && retries_left > 0;
    if !asked {
        match refusal_before_the_first_signal(id, pid, pid_start, pid_ns) {
            Some(why) if !stops_the_retries(why) => return refused(id, pid, why, false),
            Some(_) => {}
            None => {
                #[cfg(debug_assertions)]
                hold_before_the_mark(id);
            }
        }
    }

    // Record the cause BEFORE the signal.
    //
    // The kernel uses SIGKILL for an out-of-memory kill, and this command uses
    // the same signal. The state `oom` names the memory of the machine as the
    // cause, so a job that a person stopped must never take it: the reader who
    // sent this command knows the cause, and fairq must not give a different one.
    //
    // The mark goes to the disk first: the supervisor can read it right after the signal.
    // It is written again here after a wait, because an older supervisor deleted it (#329).
    let turn = the_turn_of_a_kill(id);
    let made = match record_the_kill(id) {
        Ok(made) => made,
        Err(refusal) => return (*refusal).into(),
    };
    // The pid was read before the mark, and its attempt can be over: ask the attempt that runs now.
    if !asked && another_attempt_came(id, pid, pid_start) {
        drop(turn);
        *again = true;
        return try_to_kill(coord, id, signal, grace_secs, again);
    }

    // The check sits directly before the signal: a pid in a record is not a name (#163).
    let mut why = refusal_before_the_first_signal(id, pid, pid_start, pid_ns);

    if why.is_none() {
        why = match signal_the_group(id, pid, pid_start, signal) {
            Ok(()) => None,
            Err((None, e)) => {
                let stays = end_with_no_signal(id, made, asked, turn);
                let and = match stays {
                    true => format!(".{RECORDED_BUT_RUNS}"),
                    false => String::new(),
                };
                return Response::error(
                    ErrorKind::Internal,
                    format!("fairq could not signal the job {id}: {e}{and}"),
                )
                .into();
            }
            Err((gone, _)) => gone,
        };
    }
    if let Some(why) = why {
        // The mark of a kill that stops the retries stays: the supervisor reads it (#329).
        let recorded = asked || stops_the_retries(why);
        let stays = end_with_no_signal(id, made, recorded, turn);
        // After this kill's mark, the record says how an attempt that ended did end (#329).
        *again = recorded && why != Unsignalled::TheLeaderLeft;
        return refused(id, pid, why, stays);
    }
    drop(turn);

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

    Response::Ok.into()
}

/// The answer for a job that stopped: after a kill between two attempts, `killed` is `ok`.
fn stopped(id: uuid::Uuid, s: JobState, asked: bool) -> Tried {
    if asked && s == JobState::Killed {
        return Response::Ok.into();
    }
    let said = format!("the job {id} stopped. Its state is `{s}`.");
    let answer = Response::error(ErrorKind::WrongState, said);
    Tried {
        answer,
        ended: true,
    }
}

/// The turns of the kills: each writes its mark, checks and signals in the turn of its job. So a
/// refused kill takes back only the mark that its turn made, never that of a kill that signalled.
static TURNS: [std::sync::Mutex<()>; 256] = [const { std::sync::Mutex::new(()) }; 256];

/// Takes the turn of the job `id` (#172). Jobs whose ids end in the same byte share one turn.
fn the_turn_of_a_kill(id: uuid::Uuid) -> std::sync::MutexGuard<'static, ()> {
    TURNS[usize::from(id.as_bytes()[15])]
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Ends the turn of a kill that sent no signal: the mark that it `made` goes (#172), unless the
/// kill stays `recorded`. Says if a mark of this kill stays, also one that could not go.
fn end_with_no_signal(
    id: uuid::Uuid,
    made: bool,
    recorded: bool,
    turn: std::sync::MutexGuard<'_, ()>,
) -> bool {
    let mut stays = recorded;
    if made && !recorded {
        let gone = paths::job_dir(&id)
            .map_err(|e| format!("{e:#}"))
            .and_then(|dir| crate::enforce::forget_user_kill(&dir).map_err(|e| e.to_string()));
        stays = gone.is_err();
        log(&match gone {
            Ok(()) => format!("job {id}: fairq took back the mark of a kill that sent no signal"),
            Err(why) => format!(
                "job {id}: fairq could not take back the mark of a kill that sent no signal: {why}"
            ),
        });
    }
    drop(turn);
    stays
}

/// Says that the record no longer names the attempt of `pid`. A kill asks this after its mark:
/// each later attempt looks for a mark before it starts, and its record has no pid then (#329).
fn another_attempt_came(id: uuid::Uuid, pid: i32, pid_start: Option<u64>) -> bool {
    let now = paths::job_dir(&id).and_then(|dir| job::read_status(&dir));
    now.is_ok_and(|now| (now.pid, now.pid_start_token) != (Some(pid), pid_start))
}

/// Holds a kill between its first check and its mark until this file is there, for at most 60 s.
/// **This variable exists for the tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const HOLD_A_KILL_BEFORE_ITS_MARK: &str = "FAIRQ_TEST_HOLD_A_KILL_BEFORE_ITS_MARK";

/// A test of fairq holds the kill of job `id` here, with its first check passed and no mark yet.
#[cfg(debug_assertions)]
fn hold_before_the_mark(id: uuid::Uuid) {
    let Ok(gate) = std::env::var(HOLD_A_KILL_BEFORE_ITS_MARK) else {
        return;
    };
    if Path::new(&gate).exists() {
        return;
    }
    log(&format!(
        "job {id}: fairq holds the kill before its mark until {gate} is there because \
         {HOLD_A_KILL_BEFORE_ITS_MARK} is set"
    ));
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < end && !Path::new(&gate).exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Writes the mark of a kill, or gives the refusal: with no mark a job can end as `failed`, and
/// `--retries` then starts again what a command stopped (#328). Says if this call made the mark.
fn record_the_kill(id: uuid::Uuid) -> Result<bool, Box<Response>> {
    let made = paths::job_dir(&id)
        .map_err(|e| format!("{e:#}"))
        .and_then(|dir| {
            crate::enforce::mark_user_kill(&dir)
                .map_err(|e| format!("{}: {e}", dir.join("killed-by-user").display()))
        });
    made.map_err(|why| {
        log(&format!("job {id}: fairq could not record a kill: {why}"));
        Box::new(Response::error(
            ErrorKind::Internal,
            format!(
                "fairq could not record the kill of the job {id}, so it sent no signal: {why}. \
                 Without that record a job that answers the signal with an exit code ends as \
                 `failed`, and `--retries` starts it again. Remove the cause and run the command \
                 again."
            ),
        ))
    })
}

/// The test of both of kill's signals: the job's leader runs, leads its group and has the start
/// time that the record gives.
fn the_job_leads_its_group(pid: i32, pid_start: Option<u64>) -> bool {
    crate::sys::job_pid_alive(pid) && crate::sys::same_process_start(pid, pid_start)
}

/// Why a kill sends no first signal.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unsignalled {
    /// fairq finds no process of the job to signal; another one can hold its number.
    NoProcess,
    /// The leader of the job runs, in another group.
    TheLeaderLeft,
    /// The leader ended, and fairq could not verify what it left.
    Unverified,
}

/// Says why the job's leader is no leader of group `pid`, or `None` while it is: it runs in
/// another group, or it ended (`NoProcess`).
fn why_no_leader(id: uuid::Uuid, pid: i32, pid_start: Option<u64>) -> Option<Unsignalled> {
    if the_job_leads_its_group(pid, pid_start) {
        return None;
    }
    if !the_leader_left_its_group(pid, pid_start) {
        return Some(Unsignalled::NoProcess);
    }
    log(&format!(
        "job {id}: fairq leaves the process group {pid} alone: the job's leader {pid} runs with \
         the recorded start but leads another group"
    ));
    Some(Unsignalled::TheLeaderLeft)
}

/// Sends a signal to the group of the job, and so to each child of it. A signal that failed says
/// what the leader is NOW, whatever the fault: it can leave its group after the last check.
fn signal_the_group(
    id: uuid::Uuid,
    pid: i32,
    pid_start: Option<u64>,
    signal: i32,
) -> Result<(), (Option<Unsignalled>, std::io::Error)> {
    if unsafe { libc::killpg(pid, signal) } == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    Err((why_no_leader(id, pid, pid_start), e))
}

/// Says why group `pid` may not get kill's first signal, or `None`: a leader that is no longer
/// the job leaves a signal only for what the job left, as reap decides it.
fn refusal_before_the_first_signal(
    id: uuid::Uuid,
    pid: i32,
    pid_start: Option<u64>,
    pid_ns: Option<(&str, u64)>,
) -> Option<Unsignalled> {
    let leader = why_no_leader(id, pid, pid_start);
    if leader != Some(Unsignalled::NoProcess) {
        return leader;
    }
    match crate::supervisor::check_what_the_job_left(id, pid, pid_start, pid_ns) {
        LeftGroup::TheJobs => None,
        LeftGroup::Nothing => Some(Unsignalled::NoProcess),
        LeftGroup::Unverified => Some(Unsignalled::Unverified),
    }
}

/// What a kill says when its mark stays and the job runs on (#172).
const RECORDED_BUT_RUNS: &str =
    " The job keeps running. fairq recorded the kill, so no new attempt starts.";

/// The refusal of a kill that sent no signal, with what it changed: nothing, or the retries when
/// it `recorded` itself. Beside the mark of another kill it says nothing of the job (#172).
fn refused(id: uuid::Uuid, pid: i32, why: Unsignalled, recorded: bool) -> Tried {
    let marked = paths::job_dir(&id).is_ok_and(|dir| crate::enforce::was_user_killed(&dir));
    let stays = match why {
        Unsignalled::TheLeaderLeft if recorded => RECORDED_BUT_RUNS,
        _ if recorded => " fairq recorded the kill, so no new attempt starts.",
        _ if marked => "",
        Unsignalled::TheLeaderLeft => " The job keeps running, and its `--retries` still apply.",
        _ => {
            " fairq recorded no kill, so this command changed neither the job's result nor its \
             `--retries`."
        }
    };
    if why == Unsignalled::NoProcess {
        if !recorded {
            log(&format!("job {id} has no process; it stopped already"));
        }
        // A process that holds the number can be the job, with a start that fairq cannot read: only
        // a leader and a group that are both gone leave nothing to stop (#323).
        let gone = !crate::sys::pid_alive(pid) && crate::supervisor::group_has_no_process(pid);
        Tried {
            answer: no_process(id, stays),
            ended: gone && !recorded,
        }
    } else {
        unconfirmed(id, stays).into()
    }
}

/// Says yes for a live process at `pid`, not a zombie, with the recorded start, that leads
/// another group than `pid`: the job's leader left its group.
fn the_leader_left_its_group(pid: i32, pid_start: Option<u64>) -> bool {
    if pid <= 0 || pid_start.is_none() {
        return false;
    }
    let group = unsafe { libc::getpgid(pid) };
    !crate::sys::process_is_zombie(pid)
        && crate::sys::same_process_start(pid, pid_start)
        && group > 0
        && group != pid
}

/// The refusal for a job with no process left in its group.
fn no_process(id: uuid::Uuid, stays: &str) -> Response {
    Response::error(
        ErrorKind::WrongState,
        format!(
            "the job {id} has no process. It stopped in the moment before this \
             command.{stays} Read `fairq status {id}` for the result."
        ),
    )
}

/// The refusal for a group whose members fairq could not verify as the job's.
fn unconfirmed(id: uuid::Uuid, stays: &str) -> Response {
    Response::error(
        ErrorKind::WrongState,
        format!(
            "fairq could not confirm that the processes left in the group of the job {id} are its \
             own, so it sent no signal.{stays} The log of the coordinator says why."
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

/// Gives the last answer of `try_to_kill` for each job. EVERY job has its try before fairq waits
/// for one (#172), and `STARTING_WAIT` begins then. `for_a_pid`: wait for a first process too.
fn signal_each<T>(
    coord: &Arc<Coordinator>,
    jobs: Vec<(uuid::Uuid, T)>,
    signal: i32,
    grace_secs: u64,
    for_a_pid: impl Fn(&T) -> bool,
) -> Vec<(uuid::Uuid, T, Tried)> {
    let mut pending: Vec<_> = jobs.into_iter().map(|(id, t)| (id, t, false)).collect();
    let mut deadline = None;
    let mut answers = Vec::new();
    loop {
        let last = deadline.is_some_and(|end| std::time::Instant::now() >= end);
        let mut later = Vec::new();
        for (id, with, mut again) in pending {
            let answer = try_to_kill(coord, id, signal, grace_secs, &mut again);
            // Only a job with no pid yet is asked again: a fault of fairq is the answer (#328).
            let no_pid = matches!(
                answer.answer,
                Response::Error {
                    kind: ErrorKind::WrongState,
                    ..
                }
            );
            if !last && (again || no_pid && for_a_pid(&with) && starts_now(coord, id)) {
                later.push((id, with, again));
            } else {
                if again {
                    log(&format!(
                        "job {id}: the record did not change in the time of a kill"
                    ));
                }
                answers.push((id, with, answer));
            }
        }
        if later.is_empty() {
            return answers;
        }
        deadline.get_or_insert_with(|| std::time::Instant::now() + STARTING_WAIT);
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
        let term = libc::SIGTERM;
        for (id, name, tried) in signal_each(coord, plan.running, term, grace_secs, |_| true) {
            match tried.answer {
                Response::Ok => signalled.push(id),
                // The job was over before its signal, and not by this abort (#323).
                Response::Error { .. } if tried.ended => {}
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

/// Pauses `kill_many` after the signals of its request, in milliseconds. **This variable exists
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
    let mut operate = Vec::new();
    {
        let mut state = coord.state.lock().unwrap();
        state.refresh_active();
        for (n, (ids, whole)) in targets.iter().enumerate() {
            for &id in *ids {
                if !whole {
                    operate.push((id, (n, false)));
                    continue;
                }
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
                        operate.push((id, (n, true)));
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

    // ONE named job keeps the answer of `kill`, also when it waits or starts.
    let signalled = signal_each(coord, operate, signal, grace_secs, |(_, whole)| *whole);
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
    for (id, (n, whole), tried) in signalled {
        // A stage that was over before its signal is one that already stopped (#323).
        let line = match whole && tried.ended {
            true => stop_line(id, "already-stopped", Response::Ok),
            false => stop_line(id, "signalled", tried.answer),
        };
        lines.insert((n, id), line);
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
        let answer = try_to_kill(&coord, id, libc::SIGTERM, 0, &mut false).answer;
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
        let mut again = false;

        try_to_kill(&coord, id, libc::SIGTERM, 0, &mut again);
        assert!(again, "between two attempts");
        // An older supervisor deleted the mark at the start of its attempt (#329).
        std::fs::remove_file(folder.join("killed-by-user")).unwrap();
        {
            let mut state = coord.state.lock().unwrap();
            let status = &mut state.jobs.get_mut(&id).unwrap().status;
            // A start that no process has: a reused number is never taken for the job.
            (status.pid, status.pid_start_token) = (Some(gone), Some(1));
        }
        try_to_kill(&coord, id, libc::SIGTERM, 0, &mut again);
        assert!(again, "beside the attempt that ended");
        assert!(
            crate::enforce::was_user_killed(&folder),
            "the mark that the kill wrote again stays"
        );
        job::write_status(&folder, &ended).unwrap();
        let answer = try_to_kill(&coord, id, libc::SIGTERM, 0, &mut again).answer;
        assert!(matches!(answer, Response::Ok) && !again, "{answer:?}");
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

    /// A refused kill promises nothing beside a mark, and a mark that cannot go stays (#172). No
    /// row reaches a folder that turns read-only after the mark, so this calls the steps.
    #[test]
    fn a_refusal_promises_nothing_beside_a_mark_that_stays() {
        use std::os::unix::fs::PermissionsExt;
        use Unsignalled::{NoProcess, TheLeaderLeft, Unverified};

        let (_lock, _var, dir) = isolated_state();
        let (_coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);
        let promises = |why| {
            let answer = format!("{:?}", refused(id, 0, why, false));
            answer.contains("its `--retries`")
        };
        let each = [TheLeaderLeft, Unverified, NoProcess];
        assert!(each.into_iter().all(promises));

        let mark = || crate::enforce::mark_user_kill(&folder).unwrap();
        assert!(mark(), "this call made the mark");
        // A mark that is there is enough: a second write could fail and hide that it stays.
        let read_only = std::fs::Permissions::from_mode(0o400);
        std::fs::set_permissions(folder.join("killed-by-user"), read_only).unwrap();
        assert!(!mark(), "the mark was there");
        assert!(!each.into_iter().any(promises), "beside a mark");
        // A kill that recorded itself while the job runs in another group says both facts.
        let both = "The job keeps running. fairq recorded the kill, so no new attempt starts.";
        assert!(format!("{:?}", refused(id, 0, TheLeaderLeft, true)).contains(both));
        // Root may write in a folder with the mode 500, so only another user sees the fault.
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        let told = end_with_no_signal(id, true, false, the_turn_of_a_kill(id));
        let stays = crate::enforce::was_user_killed(&folder);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = unsafe { libc::geteuid() } == 0;
        assert_eq!(stays, !root, "the mark that cannot go stays");
        assert_eq!(told, stays, "the answer must say that the mark stays");
        let told = end_with_no_signal(id, true, false, the_turn_of_a_kill(id));
        let stays = crate::enforce::was_user_killed(&folder);
        assert!(!told && !stays, "the mark went");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Only a job that is over, and not by this kill, counts as ended: every other refusal stays
    /// a refusal for a stage of a named group too (#323).
    #[test]
    fn only_a_job_that_is_over_without_this_kill_counts_as_ended() {
        use std::os::unix::process::CommandExt;
        use Unsignalled::{NoProcess, TheLeaderLeft, Unverified};
        let (_lock, _var, dir) = isolated_state();
        let (_coord, id, _folder) = a_job_with_no_pid(JobState::Running, 1);
        let collected = |script| {
            let mut leader = std::process::Command::new("sh");
            let leader = leader.args(["-c", script]).process_group(0);
            let mut leader = leader.spawn().unwrap();
            leader.wait().unwrap();
            leader.id() as i32
        };
        let (gone, left) = (collected("exit 0"), collected("sleep 30 &"));
        let runs = std::process::id() as i32;
        let each = [
            (refused(id, gone, NoProcess, false), true),
            (refused(id, left, NoProcess, false), false),
            (refused(id, runs, NoProcess, false), false),
            (refused(id, gone, NoProcess, true), false),
            (refused(id, gone, TheLeaderLeft, false), false),
            (refused(id, gone, Unverified, false), false),
        ];
        unsafe { libc::killpg(left, libc::SIGKILL) };
        for (n, (tried, ended)) in each.iter().enumerate() {
            assert_eq!(tried.ended, *ended, "{n}: {tried:?}");
        }
        // Beside the mark of this kill too, only `killed` is its own work.
        for &s in JobState::ALL.iter().filter(|s| s.is_terminal()) {
            let ended = [false, true].map(|asked| stopped(id, s, asked).ended);
            assert_eq!(ended, [true, s != JobState::Killed], "{s}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A signal that failed says what the leader is now: it leads its group, it runs in another
    /// one, or it ended (#172). No row can move a leader between the last check and the signal.
    #[test]
    fn a_kill_whose_signal_failed_says_what_the_leader_is() {
        use std::os::unix::process::CommandExt;

        let (_lock, _var, dir) = isolated_state();
        let id = uuid::Uuid::new_v4();
        let ours = unsafe { libc::getpgrp() };
        // The number 1000 is no signal, so a group that is there gives a fault too.
        for (group, signal, runs) in [
            (0, 1000, None),
            (ours, libc::SIGTERM, Some(Unsignalled::TheLeaderLeft)),
        ] {
            let mut sleep = std::process::Command::new("sleep");
            let mut leader = sleep.arg("30").process_group(group).spawn().unwrap();
            let pid = leader.id() as i32;
            let start = crate::sys::process_start_token(pid);
            let failed = || signal_the_group(id, pid, start, signal).unwrap_err().0;
            let said = failed();
            leader.kill().unwrap();
            leader.wait().unwrap();
            assert!(said == runs, "beside a leader that runs, group {group}");
            assert!(failed() == Some(Unsignalled::NoProcess), "it ended");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A signal that fails while the leader leads its group: the kill takes back its mark and
    /// says the fault alone, or says that the mark of its earlier try stays (#172).
    #[test]
    fn a_kill_that_could_not_signal_says_if_it_recorded_itself() {
        use std::os::unix::process::CommandExt;

        let (_lock, _var, dir) = isolated_state();
        for asked in [false, true] {
            let (coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);
            let mut again = false;
            if asked {
                try_to_kill(&coord, id, libc::SIGTERM, 0, &mut again);
            }
            let mut sleep = std::process::Command::new("sleep");
            let mut leader = sleep.arg("30").process_group(0).spawn().unwrap();
            {
                let mut state = coord.state.lock().unwrap();
                state.jobs.get_mut(&id).unwrap().status.pid = Some(leader.id() as i32);
            }
            let answer = format!("{:?}", try_to_kill(&coord, id, 1000, 0, &mut again));
            leader.kill().unwrap();
            leader.wait().unwrap();
            assert!(answer.contains("could not signal the job"), "{answer}");
            assert_eq!(answer.contains(RECORDED_BUT_RUNS), asked, "{answer}");
            assert_eq!(crate::enforce::was_user_killed(&folder), asked);
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A kill of an attempt that ended, with a retry left, tries again, and says that it recorded
    /// itself when its time ends before the record changes (#172). A row would wait 5 s for that.
    #[test]
    fn a_kill_of_an_attempt_that_ended_says_that_it_recorded_the_kill() {
        use std::os::unix::process::CommandExt;

        let (_lock, _var, dir) = isolated_state();
        for (left, why) in [
            ("exit 3", "has no process"),
            ("sleep 30 & exit 3", "could not confirm"),
        ] {
            let (coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);
            let mut leader = std::process::Command::new("sh")
                .args(["-c", left])
                .process_group(0)
                .spawn()
                .expect("the test cannot start sh");
            let pid = leader.id() as i32;
            leader.wait().expect("the test cannot reap its child");
            {
                // No start time in the record: fairq cannot verify what the leader left.
                let mut state = coord.state.lock().unwrap();
                let status = &mut state.jobs.get_mut(&id).unwrap().status;
                (status.pid, status.retries_left) = (Some(pid), 1);
            }

            let mut again = false;
            let answer = format!("{:?}", try_to_kill(&coord, id, 15, 0, &mut again));
            unsafe { libc::killpg(pid, libc::SIGKILL) };
            assert!(again, "the kill waits for the record: {answer}");

            let says = "fairq recorded the kill, so no new attempt starts.";
            assert!(answer.contains(why) && answer.contains(says), "{answer}");
            assert!(crate::enforce::was_user_killed(&folder), "the mark stays");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A kill waits for the turn of its own job before it writes its mark, between two attempts
    /// and beside a process, and never for the turn of another job (#172). No row holds a turn.
    #[test]
    fn a_kill_waits_for_the_turn_of_its_own_job_alone() {
        use std::os::unix::process::CommandExt;

        let (_lock, _var, dir) = isolated_state();
        for (runs, own) in [(false, false), (false, true), (true, false), (true, true)] {
            let (coord, id, folder) = a_job_with_no_pid(JobState::Running, 1);
            let mut sleep = std::process::Command::new("sleep");
            let mut child = sleep.arg("30").process_group(0).spawn().unwrap();
            let pid = runs.then_some(child.id() as i32);
            coord
                .state
                .lock()
                .unwrap()
                .jobs
                .get_mut(&id)
                .unwrap()
                .status
                .pid = pid;
            let mut whose = id.into_bytes();
            whose[15] ^= u8::from(!own);

            let turn = the_turn_of_a_kill(uuid::Uuid::from_bytes(whose));
            let (done, answer) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                done.send(try_to_kill(&coord, id, libc::SIGTERM, 0, &mut false).answer)
                    .ok()
            });
            let limit = Duration::from_millis(if own { 500 } else { 10_000 });
            let early = answer.recv_timeout(limit);
            assert_eq!(early.is_err(), own, "runs {runs}: {early:?}");
            assert_eq!(
                crate::enforce::was_user_killed(&folder),
                !own,
                "runs {runs}"
            );
            drop(turn);
            let last = early.or_else(|_| answer.recv_timeout(Duration::from_secs(10)));
            assert_eq!(matches!(last, Ok(Response::Ok)), runs, "{last:?}");
            assert!(crate::enforce::was_user_killed(&folder), "the mark came");
            child.kill().ok();
            child.wait().unwrap();
        }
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
