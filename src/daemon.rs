// Modified by the local-resource-coordinator fork, 2026-10-01: a clock step must not settle a config file that just changed (issue #17).
// Modified by the local-resource-coordinator fork, 2026-10-01: a comment no longer calls `7d` the default (issue #4).
// Modified by the local-resource-coordinator fork, 2026-11-02: recovery skips a job record another user owns; a refused config reload says why; the sandbox link names this fork's page (issue #88).
// Modified by the local-resource-coordinator fork, 2026-11-02: recovery counts a zombie supervisor as gone and keeps a final record written after its first read (issue #85).
// Modified by the local-resource-coordinator fork, 2026-11-03: stop_process_group, reap and recovery count a zombie job process as ended and SIGKILL what its group left (issue #97).
// Modified by the local-resource-coordinator fork, 2026-11-03: recovery skips a symbolic link in jobs/ (issue #129).
// Modified by the local-resource-coordinator fork, 2026-11-03: recovery skips a record whose ids differ from its folder's name, and its second read keeps the checked record when the disk one names another job (issue #135).
// Modified by the local-resource-coordinator fork, 2026-11-03: the start makes the socket directory again when a sweep deleted it after its mkdir or before the pid lock, and a debug-only pause tests it (issue #132).
// Modified by the local-resource-coordinator fork, 2026-11-03: recovery passes the job id and the record's pid namespace to stop_process_group and kill_what_the_job_left, which also handle a collected leader, and clears it with the pid (issue #115).
// Modified by the local-resource-coordinator fork, 2026-11-13: recovery stops a job that lost its supervisor on a thread of its own, so the first answer does not wait for the TERM grace, and writes the failed record when the stop ends; a fault there ends the coordinator with the code 101, and a debug-only switch makes one for the tests (issue #162).
// Modified by the local-resource-coordinator fork, 2026-11-13: recovery kills what a job with an ended leader left in its group on the stop thread, so the first answer does not wait for the member scan; a job whose group holds no process is failed at once, with no call (issue #162).
// Modified by the local-resource-coordinator fork, 2026-11-15: a Submit whose id names a known job, a submission in progress or an entry in jobs/ is refused before anything is written (issue #165).
// Modified by the local-resource-coordinator fork, 2026-11-15: a submission holds its dedupe key beside the entry of an earlier job until its own job exists, so a refused or failed Submit leaves that job the key (issue #188).
// Modified by the local-resource-coordinator fork, 2026-11-16: a keyed Submit that meets a submission in progress under its key waits for it to end, then gets its job or makes its own, so a dedupe answer always names a job (issue #190).
// Modified by the local-resource-coordinator fork, 2026-11-16: a Submit whose record write fails removes its job directory before it frees its id, and names a directory it could not remove in the answer and the log (issue #187).
// Modified by the local-resource-coordinator fork, 2026-11-17: the FreeIds request says which ids no job and no submission in progress holds (issue #200).
// Modified by the local-resource-coordinator fork, 2026-11-18: the program is named fairq (issue #28).
// Modified by the local-resource-coordinator fork, 2026-12-04: a KillMany stops in lifecycle::kill_many: every pipeline or fan-out of the request leaves the queue under one lock before any signal (issue #315).
// Modified by the local-resource-coordinator fork, 2026-12-09: a cancel writes the record first, under the lock, and a record that fairq could not write leaves the job in the queue, with a refusal (issue #322).
// Modified by the local-resource-coordinator fork, 2026-12-10: a CancelMany stops in lifecycle::cancel_many: every job of the request leaves the queue under one lock (issue #339).
// Modified by the local-resource-coordinator fork, 2026-12-14: a Submit that says `owned` gives its job to its connection (issue #347).
// Modified by the local-resource-coordinator fork, 2026-12-23: a line of the log whose write fails is lost and ends nothing, and `say` writes a line to stderr the same way (issue #166).
// Modified by the local-resource-coordinator fork, 2026-12-24: a pause that cannot be saved is refused, and the answer to a resume says when it was not saved (issue #166).
// Modified by the local-resource-coordinator fork, 2026-12-28: recovery gives killed to a job with no result that a kill stopped before its end (issue #334), and `try_log` says if its line landed (issue #395).
// Modified by the local-resource-coordinator fork, 2026-12-29: the state holds the jobs whose record could not be written, so the log names each one once (issue #340).
//! This module holds the coordinator.
//!
//! The coordinator keeps the queue, starts each job when the machine has
//! capacity, and answers the CLI. It uses threads and a mutex. It does not use
//! an async runtime, because the number of jobs is small.
//!
//! The coordinator is not the owner of a job result. The supervisor of each job
//! writes `status.json`. The coordinator keeps a copy in memory only. A
//! coordinator that stops thus loses no result.

use crate::config::{Config, ConfigFile};
use crate::job::{self, JobState, JobStatus};
use crate::paths;
use crate::proto::{ErrorKind, Request, Response};
use crate::spec::JobSpec;
use crate::sys;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The time that the coordinator stays after the last job and the last command.
const IDLE_EXIT: Duration = Duration::from_secs(3600);

/// The name of the variable that changes the idle time. The tests use it.
const IDLE_EXIT_VAR: &str = "FAIRQ_IDLE_EXIT_SECS";

/// The time that this process waits for a socket file that is already present.
///
/// The limit must exist: a connect without a limit waits for ever for a socket
/// that a stuck process holds, and this test comes before the socket of this
/// coordinator exists. Every fairq command on the machine then waits, and each
/// one reports that the coordinator did not start.
///
/// The length of this limit is safe, because the limit gives the answer
/// `Unknown`, and this process stops on that answer. A refusal is the one
/// answer that lets this process delete the socket file.
const OWN_SOCKET_ANSWER_LIMIT: Duration = Duration::from_secs(1);

/// The record of one job, behind a pointer that a reader can copy.
///
/// A request that gives many jobs copies the POINTER of each record while it
/// holds the lock of the state, and it makes the text of its answer after the
/// lock is free. A copy of each record under the lock made every other request
/// wait for a time that grew with the number of jobs.
///
/// A change goes through `DerefMut`, which changes the record in place when no
/// reader holds a pointer, and changes a copy when one does. A reader thus
/// keeps the record of the moment of its request, and it holds no lock for it.
///
/// THIS TYPE HAS NO `Clone`, AND THAT IS DELIBERATE. `job.status.clone()` gives
/// a `JobStatus`, as it did before this type existed, so no caller gets a
/// shared pointer where it expects a record of its own. `share` gives the
/// pointer, by name.
pub struct SharedStatus(Arc<JobStatus>);

impl SharedStatus {
    pub fn share(&self) -> Arc<JobStatus> {
        Arc::clone(&self.0)
    }
}

impl From<JobStatus> for SharedStatus {
    fn from(status: JobStatus) -> Self {
        Self(Arc::new(status))
    }
}

impl std::ops::Deref for SharedStatus {
    type Target = JobStatus;
    fn deref(&self) -> &JobStatus {
        &self.0
    }
}

impl std::ops::DerefMut for SharedStatus {
    fn deref_mut(&mut self) -> &mut JobStatus {
        Arc::make_mut(&mut self.0)
    }
}

/// One job, as the coordinator holds it.
pub struct Job {
    pub spec: JobSpec,
    pub status: SharedStatus,
    /// The process id of the supervisor, while the job operates.
    pub supervisor_pid: Option<i32>,
}

/// What the coordinator keeps in memory about a job that stopped.
///
/// The full record of such a job is on the disk, and a request for it reads it
/// there. This entry holds what the coordinator must answer WITHOUT that read:
/// a line of `fairq list`, the test of a filter, the test of a dependency, the
/// test of a dedupe key, and the rule that keeps a record that a job needs.
#[derive(Debug, Clone)]
pub struct Stopped {
    pub row: crate::proto::JobRow,
    pub group_name: Option<String>,
    pub tags: Vec<String>,
    pub cwd: String,
    pub caused_by: Option<uuid::Uuid>,
    pub needs: Vec<uuid::Uuid>,
    pub after: Vec<uuid::Uuid>,
    /// The dedupe key of the job's spec, as given. Memory only: a key wait reads it.
    pub dedupe_key: Option<String>,
}

impl Stopped {
    pub fn of(s: &JobStatus, dedupe_key: Option<String>) -> Self {
        Self {
            row: crate::proto::JobRow::of(s),
            group_name: s.group_name.clone(),
            tags: s.tags.clone(),
            cwd: s.cwd.clone(),
            caused_by: s.caused_by,
            needs: s.needs.clone(),
            after: s.after.clone(),
            dedupe_key,
        }
    }

    pub fn display_name(&self) -> String {
        job::safe_name(&self.row.name)
    }

    pub fn facts(&self) -> crate::resolve::Facts<'_> {
        crate::resolve::Facts {
            id: self.row.id,
            name: &self.row.name,
            state: self.row.state,
            tags: &self.tags,
            cwd: &self.cwd,
            group: self.row.group,
            group_name: self.group_name.as_deref(),
            finished_at: self.row.finished_at,
        }
    }

    fn candidate(&self) -> crate::resolve::Candidate {
        crate::resolve::Candidate {
            id: self.row.id,
            name: self.row.name.clone(),
            group: self.row.group,
            group_name: self.group_name.clone(),
            state: self.row.state,
            submitted_at: self.row.submitted_at,
            sequence: self.row.sequence,
        }
    }
}

/// What the coordinator knows about a job, in the map that holds it.
pub enum Known<'a> {
    /// The job waits or operates, or it stopped a moment ago.
    Live(&'a Job),
    /// The job stopped, and its full record is on the disk.
    Stopped(&'a Stopped),
}

impl Known<'_> {
    pub fn state(&self) -> JobState {
        match self {
            Known::Live(j) => j.status.state,
            Known::Stopped(s) => s.row.state,
        }
    }

    pub fn display_name(&self) -> String {
        match self {
            Known::Live(j) => j.status.display_name(),
            Known::Stopped(s) => s.display_name(),
        }
    }

    pub fn caused_by(&self) -> Option<uuid::Uuid> {
        match self {
            Known::Live(j) => j.status.caused_by,
            Known::Stopped(s) => s.caused_by,
        }
    }

    /// The dedupe key the job was submitted with, as given.
    pub fn dedupe_key(&self) -> Option<&str> {
        match self {
            Known::Live(j) => j.spec.dedupe_key.as_deref(),
            Known::Stopped(s) => s.dedupe_key.as_deref(),
        }
    }
}

/// One turn of a keyed submission's wait for a submission in progress under its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTurn {
    /// The holder waited on made its job under this key: the answer is that job.
    Answer(uuid::Uuid),
    /// This submission in progress holds the key: wait for it.
    Wait(uuid::Uuid),
    /// No submission in progress holds the key: run the tests of the key.
    Free,
}

/// The data of the coordinator.
pub struct State {
    pub cfg: Config,
    /// The jobs that wait and the jobs that operate, and each job that stopped
    /// until `retire_stopped` moves it to `stopped`.
    ///
    /// The scheduler and every request read this map in each turn, so its size
    /// decides the cost of a turn. A queue that ran ten thousand short jobs
    /// must not pay for them in every turn after that.
    ///
    /// Put a job in with `insert_job` and take it out with `forget_job`, so
    /// that `index` holds the same jobs.
    pub jobs: BTreeMap<uuid::Uuid, Job>,
    /// The jobs that stopped. See `Stopped` and `retire_stopped`.
    pub stopped: BTreeMap<uuid::Uuid, Stopped>,
    /// The jobs of `jobs` and of `stopped`, by id, by name and by group. A
    /// request that names one job reads this and not every job.
    pub index: crate::resolve::Index,
    /// The jobs of `jobs` that reached a final state and that the stream
    /// already reported. `publish_changes` writes this list, and
    /// `retire_stopped` empties it.
    pub retiring: Vec<uuid::Uuid>,
    /// The order of the queue. The scheduler reads this list.
    pub queue: Vec<uuid::Uuid>,
    /// The job that holds each dedupe key.
    ///
    /// The coordinator is the single writer of this map, and it reads the map
    /// and writes it in ONE lock operation. Two agents that run the same script
    /// in the same moment thus cannot both find the key free: the first one
    /// holds the key in `submitting` before it gives the lock back, and the
    /// second one waits for that hold to end, then gets the job it made. The entry changes then.
    ///
    /// A test that read the job list, gave the lock back, and then inserted
    /// would leave a gap between the two steps. Two submissions in that gap
    /// would both start a job, which is the fault that the key removes.
    pub dedupe: BTreeMap<String, uuid::Uuid>,
    /// The submissions between their id test and their insert, each with the dedupe key it
    /// holds. An id and a key are tested and held in ONE lock operation, so two cannot both pass.
    pub submitting: BTreeMap<uuid::Uuid, Option<String>>,
    /// The time of the last command from a CLI process.
    pub last_contact: Instant,
    /// The time when the queue became empty, for the oversized job rule.
    pub idle_since: Option<Instant>,
    /// The number for the next job, to keep the order of submission.
    pub next_sequence: u64,
    /// The time when this coordinator started.
    pub started_at: u64,
    /// A number made from the BYTES of the configuration file that this
    /// coordinator holds.
    ///
    /// The coordinator reads the file again when this value changes, so an
    /// edit reaches a coordinator that already operates.
    pub config_seen: u64,
    /// A number that the file gave, and the time when it FIRST gave it.
    ///
    /// The coordinator takes a change only after every look at the file gave
    /// this same number for `CONFIG_SETTLE`. See `reload_config` for the fault
    /// that this stops, and for the limit of a guard that looks.
    pub config_settling: Option<(u64, Instant)>,
    /// The last look at the file: what it gave, and both clocks then.
    pub config_last_look: Option<ConfigLook>,
    /// The age that the last look gave its content, after `bound_the_age`.
    /// None when that look gave no age.
    pub config_bounded_age: Option<Duration>,
    /// The fault in the configuration file, if the last read gave one.
    ///
    /// The coordinator keeps the values that it had. A file that fairq cannot
    /// read must not become the DEFAULT values in silence: that would turn a
    /// budget of 2 cores into a budget of 12 with no word to anybody.
    pub config_error: Option<String>,
    /// The events that the coordinator holds for the readers of the stream.
    ///
    /// The log is behind the same lock as the jobs. The stream and `fairq list`
    /// thus read one map, and the two can never disagree.
    pub events: crate::events::EventLog,
    /// What a person paused. The file `paused.json` holds the same values.
    pub paused: crate::pause::Paused,
    /// The time when a job last started, in seconds after the Unix epoch.
    pub last_start_at: Option<u64>,
    /// What the last scheduler pass found at the front of the queue.
    pub head: Option<HeadInfo>,
    /// The claims of the other users, from the last scheduler pass.
    ///
    /// `fairq info` reads this copy and does not read the files of the other
    /// users again. The answer then names the same numbers that the scheduler
    /// used for its decision.
    pub peer_claims: crate::peers::Claims,
    /// Each job whose record could not be written, with the state that did not land, once the
    /// log says so (#340): the next pass tries the write again and says nothing.
    pub unwritten: std::collections::BTreeSet<(uuid::Uuid, &'static str)>,
    pub stop: bool,
}

/// The job at the front of the queue that cannot start, for `fairq info`.
#[derive(Debug, Clone)]
pub struct HeadInfo {
    pub id: uuid::Uuid,
    /// The SAFE name. See `job::safe_name`.
    pub name: String,
    /// The word for the class of the cause. See `sched::Blocker`.
    pub blocker: String,
    /// True when fairq keeps the capacity for this job and starts nothing else.
    pub reserved: bool,
    /// The number of jobs that started after this job reached the front.
    pub passed_by: u32,
}

/// How long every look at the configuration file must give the same content
/// before fairq takes it.
///
/// This is a TIME, and not a count of turns of the scheduler. It is also not a
/// promise that the file held that content for the whole of it. See
/// `reload_config` for the measurement that made it a time, and for the limit.
pub const CONFIG_SETTLE: Duration = Duration::from_millis(500);

/// Gives a short number for what one look at the file gave.
///
/// THE CONTENT, AND NOT THE TIME OF THE FILE.
///
/// Linux takes the time of a file from a coarse clock, with the granularity of
/// one tick: 4 milliseconds on a usual machine. Two writes inside one tick give
/// a file the SAME time, so a test of the time misses the second write — and it
/// misses it for ever, because nothing later changes that value. A number made
/// from the bytes has no such window.
///
/// The first byte separates the four answers, so that a file that goes away
/// and a file with content give different numbers.
///
/// This is FNV-1a, which fairq uses in the other places that need a short name
/// for a long value.
fn config_fingerprint(read: &ConfigFile) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |byte: u8| {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    match read {
        ConfigFile::Missing => eat(0),
        ConfigFile::NotRegular => eat(1),
        ConfigFile::Unreadable(_) => eat(3),
        ConfigFile::Text(bytes, _) => {
            eat(2);
            for byte in bytes {
                eat(*byte);
            }
        }
    }
    hash
}

/// Reads the configuration file again when somebody changed it.
///
/// # The fault that this removes
///
/// The coordinator read the file one time, at its start, and it operates for
/// hours. A user who changed `[budget] cpu` then saw `fairq config show` report
/// the NEW value, because that command reads the file, and `fairq info` report
/// the OLD one, because that command asks the coordinator. The two commands of
/// fairq disagreed about the budget of fairq, and neither said that one of them was
/// old.
///
/// The values that this changes are the budget, the reserve and the rules of
/// the queue. They apply to the jobs that START after the change; a job that
/// operates keeps the claim that it made.
///
/// # A file that a writer has not finished
///
/// The caller gives the bytes. This function takes the values from THOSE
/// bytes, and it does not read the file again: a second read can give
/// different bytes, and the coordinator would then hold values that do not
/// belong to the number in `config_seen`.
///
/// THIS FUNCTION LOOKS AT THE FILE, AND IT DOES NOT WATCH IT. The scheduler
/// looks about ten times in `CONFIG_SETTLE`, and this function takes the
/// content when every look gave the same content. Read the limit of that below
/// before you write a sentence about it. A write that does not replace the file
/// in one step — a shell `>`
/// and a redirect, a program that writes one line at a time — leaves a file
/// that stops in the middle, and A FILE THAT STOPS IN THE MIDDLE IS STILL VALID
/// TOML. It parses and it validates, and it is wrong in two ways:
///
/// 1. Every key that the writer did not reach yet takes its DEFAULT value. A
///    review measured a budget of 2 cores that became 12, and 10 jobs that
///    started together in place of 2.
/// 2. A stop in the MIDDLE OF A LINE gives a wrong value that is not a default
///    value. A review measured a file that was becoming `cpu = 16` and that fairq
///    read as `cpu = 1`.
///
/// Both said nothing, because fairq CAN read such a file.
///
/// # The measurement that made this a time and not a count of turns
///
/// This test counted two TURNS of the scheduler before it counted time, and a
/// turn is not half a second. `sched::run` waits on a condition variable with a
/// timeout of 500ms, and every request thread calls `Coordinator::notify`, so a
/// coordinator with work in the queue turns far faster than the timeout. A
/// measurement with a mark on each turn gave a median gap of 500.7ms with
/// nothing to do and 17.0ms with a loop of `fairq submit` running, with a minimum
/// of 1.2ms. A partial write with a pause of 300ms in the middle then installed
/// the DEFAULT budget in 3 trials of 3. The count of turns gave a guard about
/// thirty times shorter than the words promised.
///
/// # THE LIMIT OF A LOOK, WHICH NO NUMBER OF LOOKS REMOVES
///
/// A count of looks is not a promise about the time between them. A writer that
/// puts two whole files at the path in turn, in step with the looks, gives
/// every look the same content while the file was never that content for more
/// than one period. Measured on this branch: a writer that changed the file
/// every 25ms with a rename made the coordinator take a half-written file in 3
/// trials of 5, on a coordinator with nothing to do.
///
/// The first form of this guard looked every 500ms, and a writer with a period
/// near one second walked through it; `a_file_that_goes_back_and_forth_does_not
/// _change_the_budget` holds that case. The 50ms look moved the hole from a
/// period near a second to a period near a tenth of one. IT DID NOT CLOSE IT,
/// AND NO FIXED PERIOD CAN: a sampler always has a frequency that walks past
/// it. Only a message from the file system closes it, and this branch removed
/// that dependency on purpose.
///
/// This is a good trade, and the words must say which trade it is. A writer
/// that changes the file with that regularity, for long enough, is not a shell
/// `>` and is not an editor: those write the file one time. A shell loop with
/// its usual jitter could not do it in 5 trials of 5; only a writer with an
/// exact period could. So: SAY "ABOUT TEN LOOKS, AND EVERY LOOK GAVE THE SAME
/// CONTENT". NEVER SAY "UNCHANGED FOR HALF A SECOND".
///
/// A file that STAYS half-written is a different thing again, and this function
/// takes it. A file that gives the same content at every look for
/// `CONFIG_SETTLE` is the configuration, whatever the user meant.
/// What `config_error` says while a writer holds the configuration file.
///
/// It is a WAIT, and not a fault of the file: the values that the coordinator
/// holds are still the values of the last complete file.
pub(crate) const WAITING_FOR_A_WRITER: &str =
    "a writer changes the configuration file now, so fairq waits for it. The coordinator keeps \
     the values that it had.";

/// One look at the configuration file: what it gave, and both clocks then.
#[derive(Clone, Copy, Debug)]
pub struct ConfigLook {
    pub fingerprint: u64,
    pub mono: Instant,
    pub wall: std::time::SystemTime,
}

impl ConfigLook {
    pub fn at(fingerprint: u64, clocks: LookClocks) -> Self {
        Self {
            fingerprint,
            mono: clocks.mono,
            wall: clocks.wall,
        }
    }
}

pub use crate::config::LookClocks;

/// The forward step of the wall clock between two looks: the wall time that
/// passed beyond the monotonic time. A backward step counts as none.
///
/// It sees only the two ends of the window, so steps INSIDE one window
/// net out: a step back and a step forward between two looks look like no
/// step at all. See the limit in `bound_the_age`.
fn forward_step(from: &ConfigLook, to: &ConfigLook) -> Duration {
    let mono = to.mono.saturating_duration_since(from.mono);
    let wall = to.wall.duration_since(from.wall).unwrap_or(Duration::ZERO);
    wall.saturating_sub(mono)
}

/// Records this look, and bounds the age of the file by what the
/// coordinator itself saw (issue #17).
///
/// The age of a file is wall-clock time minus its mtime, and a wall clock
/// STEPS: WSL2 measured forward steps of 450ms and 407ms within three
/// minutes of a busy build, which made a half file that had been at the path
/// 302ms read 732ms old. So each look takes the smaller of two terms. The
/// first is a LOWER bound on the true age, as long as the wall clock moves
/// one way within each window between two looks (see the limit below) and
/// the mtime is honest; the second caps it:
///
/// - the wall age that this read gives, less the forward step of the wall
///   clock since the last look. If the file was written in that window, no
///   earlier step touched its age, and a step before the write only makes
///   it look younger; if it was older, the step inflated its age by exactly
///   that much. A backward step counts as none.
/// - for the same content as the last look, that look's bound plus the
///   monotonic time since it; for other content, the monotonic time since
///   the last look (the content arrived after it).
///
/// THE SAME BYTES ARE NOT THE SAME FILE: a writer can put the same half file
/// down again between two looks. The first term covers that case, and the
/// second covers an old file whose earlier steps the first does not see; the
/// `min` is at most the first term, so it stays a lower bound whenever that
/// term is one. A step of any size, or a suspend (the
/// monotonic clock of Linux stops in a suspend and the wall clock does
/// not), lowers the bound of ONE look; the bound then grows again on the
/// monotonic clock, so a change waits about `CONFIG_SETTLE`, never the
/// length of the step, and a clock that steps at every look cannot hold it.
///
/// THE LIMIT. `forward_step` sees only the two ends of a window, so steps in
/// opposite directions inside ONE window cancel: the wall clock steps back,
/// a writer puts a file down, the clock steps forward again before the next
/// look. The wall term is then not a lower bound, and if the other term has
/// already passed the settle time (the carried bound for the same bytes put
/// down again and again, the pattern of issue #64; or the monotonic gap for
/// new content, which an idle coordinator, looking about every 500ms, can
/// reach on an ordinary look), the file is judged by its raw wall age:
/// exactly as the code before this change judged it. Two clock samples per
/// look cannot see this, and it needs two opposite steps within one window.
///
/// Every bound is a `min` or a subtraction, so a file only looks younger,
/// never older: it can never be taken where the wall age alone refused it,
/// which keeps the known limit of issue #64 no worse. An age that cannot be
/// computed stays unknown.
fn bound_the_age(
    state: &mut State,
    fingerprint: u64,
    read: ConfigFile,
    clocks: LookClocks,
) -> ConfigFile {
    let look = ConfigLook::at(fingerprint, clocks);
    let last = state.config_last_look.replace(look);
    let carried = state.config_bounded_age.take();

    let ConfigFile::Text(bytes, Some(age)) = read else {
        return read;
    };
    let bounded = match last {
        // The first look of this coordinator: nothing to bound by.
        None => age,
        Some(last) => {
            let gap = look.mono.saturating_duration_since(last.mono);
            let wall = age.saturating_sub(forward_step(&last, &look));
            let since = match carried {
                Some(before) if last.fingerprint == fingerprint => before + gap,
                _ => gap,
            };
            wall.min(since)
        }
    };
    state.config_bounded_age = Some(bounded);
    ConfigFile::Text(bytes, Some(bounded))
}

/// `reload_config_at` with the clocks of now. The scheduler passes the
/// clocks of its read; tests use this.
#[cfg(test)]
fn reload_config(state: &mut State, read: ConfigFile) {
    reload_config_at(state, read, LookClocks::now());
}

/// `reload_config` with the clocks of the read. See `LookClocks`.
pub fn reload_config_at(state: &mut State, read: ConfigFile, clocks: LookClocks) {
    let now = config_fingerprint(&read);
    let read = bound_the_age(state, now, read, clocks);
    if now == state.config_seen {
        state.config_settling = None;
        // The file gives what the coordinator holds, so no writer is in the
        // middle of it now. A message about a wait must not stay after the
        // wait ends: a writer that stops with the content that fairq already has
        // would otherwise leave that sentence in `fairq info` for ever.
        if state.config_error.as_deref() == Some(WAITING_FOR_A_WRITER) {
            state.config_error = None;
        }
        return;
    }

    // THE AGE OF THE FILE DECIDES, AND NOT THE RATE OF THE LOOKS.
    //
    // The test below asks for the same content at two looks that are far
    // enough apart. That test rests on how often this function runs, and a
    // coordinator with 300 queued jobs can take more than a second between two
    // turns. Two looks then land in two different windows of a writer, the
    // whole file between them is never seen, and fairq takes a file that never
    // existed for `CONFIG_SETTLE` at all. Measured: the budget of a person
    // became the budget of the machine, which is the one value that stops
    // several agents from filling it.
    //
    // The age of the file has no such window. A file that a writer changed a
    // moment ago is young, whatever this coordinator is doing, and fairq waits
    // for it to become old. The time of a file is coarse — a few milliseconds
    // on the file systems of Linux and macOS, and as much as two seconds on
    // some others — and it rounds DOWN. A file system with a granularity above
    // `CONFIG_SETTLE` can thus give a young file an age that passes this test,
    // which leaves fairq on the older guard below and no worse than it was.
    //
    // A system that gives no time for the file leaves the test below alone.
    let the_file_says_it_settled = match &read {
        ConfigFile::Text(_, Some(age)) => {
            if *age < CONFIG_SETTLE {
                // A writer touched this file a moment ago. Wait, and hold no
                // candidate: the next look decides.
                //
                // SAY SO. A file that a writer changes for ever — a slow
                // program, a backup tool that touches it, a clock that moves
                // — is refused at every look, and a user who reads `fairq info`
                // would otherwise see the old values with nothing to say why
                // the new ones did not arrive.
                state.config_settling = None;
                // Say it one time for each wait, and not at every look.
                if state.config_error.as_deref() != Some(WAITING_FOR_A_WRITER) {
                    log(WAITING_FOR_A_WRITER);
                }
                state.config_error = Some(WAITING_FOR_A_WRITER.to_string());
                return;
            }
            // The file itself proves that it held this content for long
            // enough, so the coordinator needs no second look to learn what
            // the file already says.
            true
        }
        _ => false,
    };

    if !the_file_says_it_settled {
        match state.config_settling {
            // The same number as before: take it when it is old enough.
            Some((seen, since)) if seen == now => {
                if since.elapsed() < CONFIG_SETTLE {
                    return;
                }
            }
            // A number that this function did not see last time. Start the
            // wait.
            _ => {
                state.config_settling = Some((now, Instant::now()));
                return;
            }
        }
    }
    state.config_settling = None;
    state.config_seen = now;

    let bytes = match read {
        ConfigFile::Text(bytes, _) if !bytes.is_empty() => bytes,
        // A FILE THAT IS GONE OR EMPTY IS NOT A NEW CONFIGURATION.
        //
        // `Config::load` gives the default values for a file that does not
        // exist, which is correct at the start of a coordinator and wrong
        // here: an editor that empties a file before it writes it, and a shell
        // `>` that does the same, would turn a budget of 2 cores into the
        // default budget for as long as that window lasts. Keep the values.
        ConfigFile::Unreadable(e) => {
            let message = format!("fairq cannot read the file: {e}");
            log(&format!(
                "{message}. The coordinator keeps the values that it had."
            ));
            state.config_error = Some(message);
            return;
        }
        ConfigFile::Text(..) | ConfigFile::Missing => {
            // Say WHICH fault this is. The earlier text of `config_error`
            // names a line of a file that no longer holds that line, and a
            // reader who looks for it does not find it.
            let message = "the file is empty, or fairq cannot read it".to_string();
            log(&format!(
                "{message}. The coordinator keeps the values that it had."
            ));
            state.config_error = Some(message);
            return;
        }
        ConfigFile::NotRegular => {
            let message = "the path of the configuration file is not a regular file".to_string();
            log(&format!(
                "{message}. The coordinator keeps the values that it had."
            ));
            state.config_error = Some(message);
            return;
        }
    };

    let path = paths::config_file().unwrap_or_default();
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            let message = "the configuration file is not text".to_string();
            log(&format!(
                "{message}. The coordinator keeps the values that it had."
            ));
            state.config_error = Some(message);
            return;
        }
    };

    // `validate` as well as parse. The start of a coordinator refuses a file
    // that does not validate, and this path installed one: a budget of `two`
    // gave every job a budget of 0 with no word to anybody.
    match Config::parse_short(&path, &text).and_then(|c| c.validate().map(|_| c)) {
        Ok(cfg) => {
            state.config_error = None;
            log("the configuration file changed; the coordinator read it again");
            state.cfg = cfg;
        }
        Err(e) => {
            // Keep the values that this coordinator has. The default values
            // would be a budget that nobody asked for.
            let message = format!("{e:#}");
            log(&format!(
                "the configuration file changed and fairq cannot read it: {message}. \
                 The coordinator keeps the values that it had."
            ));
            state.config_error = Some(message);
        }
    }
}

/// Gives the position of a state in the life of a job.
///
/// A job moves forward only. This function lets the code refuse a record that
/// moves a job back to an earlier state.
fn rank(state: JobState) -> u8 {
    match state {
        JobState::Queued => 0,
        JobState::Starting => 1,
        JobState::Running => 2,
        // Each final state has the same position.
        _ => 3,
    }
}

impl State {
    /// Makes a state for a test of `reload_config`.
    ///
    /// The fields that this function fills are the fields that the reload
    /// reads. A test of the reload must not need a coordinator, a socket or a
    /// directory.
    #[cfg(test)]
    pub(crate) fn for_a_test() -> Self {
        Self {
            cfg: Config::default(),
            jobs: BTreeMap::new(),
            stopped: BTreeMap::new(),
            index: crate::resolve::Index::default(),
            retiring: Vec::new(),
            queue: Vec::new(),
            dedupe: BTreeMap::new(),
            submitting: Default::default(),
            last_contact: Instant::now(),
            idle_since: None,
            next_sequence: 1,
            started_at: 0,
            config_seen: 0,
            config_settling: None,
            config_last_look: None,
            config_bounded_age: None,
            config_error: None,
            events: crate::events::EventLog::new(),
            paused: crate::pause::Paused::default(),
            last_start_at: None,
            head: None,
            peer_claims: crate::peers::Claims::default(),
            unwritten: Default::default(),
            stop: false,
        }
    }

    /// Reads the status file of each job that operates.
    ///
    /// The supervisor owns the result of a job and writes `status.json`. The
    /// coordinator holds a copy in memory. This function makes the copy current.
    ///
    /// Without this function, the coordinator reports `starting` until the
    /// supervisor stops. The command `fairq kill` then has no process id, and it
    /// refuses to stop a job that operates.
    ///
    /// Gives `true` if a job changed.
    pub fn refresh_active(&mut self) -> bool {
        // ONLY THE JOBS THAT A SUPERVISOR CAN WRITE. A job is `queued` in this
        // map exactly while no supervisor of it lives: `start_job` makes it
        // `starting` here BEFORE it writes the record and starts the
        // supervisor, a job goes back to `queued` only after its supervisor
        // stopped, and a coordinator that starts again keeps the state of a
        // record whose supervisor lives. This coordinator is thus the one
        // writer of the record of a queued job, and the disk can tell it
        // nothing.
        //
        // Measured with 3,000 jobs behind a paused queue: a read of every
        // record that waits took three quarters of the time of the scheduler
        // thread, under the lock, in each turn and in each request, and every
        // submission waited for it.
        let ids: Vec<uuid::Uuid> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.status.state.is_active())
            .map(|(id, _)| *id)
            .collect();

        let mut changed = false;
        for id in ids {
            let Ok(dir) = paths::job_dir(&id) else {
                continue;
            };
            let Ok(disk) = job::read_status(&dir) else {
                continue;
            };
            let Some(job) = self.jobs.get_mut(&id) else {
                continue;
            };

            // Never move a job back to an earlier state.
            //
            // The scheduler changes the memory copy to `starting` and then
            // writes the file. A request that arrives between those two steps
            // reads the older file. Without this test, the job returns to the
            // state `queued` while the supervisor already starts it.
            if rank(disk.state) < rank(job.status.state) {
                continue;
            }

            if job.status.state != disk.state
                || job.status.pid != disk.pid
                || job.status.exit_code != disk.exit_code
            {
                changed = true;
            }
            // The supervisor writes the file, and a supervisor from an
            // earlier program does not know the chain of the submitter. The
            // copy in memory keeps it, so `fairq abort` can still read it.
            let submitter = std::mem::take(&mut job.status.submitter);
            job.status = disk.into();
            if job.status.submitter.is_empty() {
                job.status.submitter = submitter;
            }
        }
        changed
    }

    /// Gives the resources that the jobs which operate now have claimed.
    ///
    /// The result holds the cores, the memory, the units of each pool and the
    /// quantity in use on each device. A coordinator that starts again rebuilds
    /// every one of these values from the records on the disk.
    pub fn claimed(&self) -> crate::sched::Held {
        let pools = self.cfg.pools().unwrap_or_default();
        let mut held = crate::sched::Held::default();
        for job in self.jobs.values() {
            if job.status.state.is_active() {
                held.add(&job.status, &pools);
            }
        }
        held
    }

    /// Gives the submission in progress that holds this dedupe key, if one does.
    pub fn key_held_in_progress(&self, key: &str) -> Option<uuid::Uuid> {
        for (id, held) in &self.submitting {
            if held.as_deref() == Some(key) {
                return Some(*id);
            }
        }
        None
    }

    /// Decides one turn of a keyed submission's wait. `waited_on` is the holder it waited for
    /// last; that holder's own job and key decide, since the key's entry can be replaced.
    pub fn key_wait_turn(&self, key: &str, waited_on: Option<uuid::Uuid>) -> KeyTurn {
        if let Some(id) = waited_on {
            if self
                .known(id)
                .is_some_and(|job| job.dedupe_key() == Some(key))
            {
                return KeyTurn::Answer(id);
            }
        }
        match self.key_held_in_progress(key) {
            Some(id) => KeyTurn::Wait(id),
            None => KeyTurn::Free,
        }
    }

    /// Gives the job that holds this dedupe key now.
    ///
    /// `window` comes from the submission that asks, and not from the job that
    /// holds the key. The caller thus says how old an answer it accepts, and
    /// the coordinator keeps no policy of its own.
    ///
    /// The rules, in order:
    ///
    ///   * A submission in progress with this key (`submitting`): it holds the
    ///     key, whatever job the entry names.
    ///   * No entry: the key is free.
    ///   * An entry with no job record: held. `clean` deletes the entry with
    ///     the record, and no other step makes this case.
    ///   * A job that has not stopped: it holds the key. This is the case that
    ///     the option exists for.
    ///   * A job that SUCCEEDED inside the window: it holds the key.
    ///   * Every other job: the key is free.
    pub fn dedupe_holder(&self, key: &str, window: u64) -> Option<uuid::Uuid> {
        if let Some(id) = self.key_held_in_progress(key) {
            return Some(id);
        }
        let id = *self.dedupe.get(key)?;
        let (state, finished_at) = match self.known(id) {
            Some(Known::Live(job)) => (job.status.state, job.status.finished_at),
            Some(Known::Stopped(job)) => (job.row.state, job.row.finished_at),
            None => return Some(id),
        };

        if !state.is_terminal() {
            return Some(id);
        }
        if window > 0 && state == JobState::Completed {
            let finished = finished_at.unwrap_or(0);
            if sys::now_secs().saturating_sub(finished) < window {
                return Some(id);
            }
        }
        None
    }

    pub fn count_state(&self, f: impl Fn(JobState) -> bool) -> usize {
        self.jobs.values().filter(|j| f(j.status.state)).count()
    }

    /// Gives the pid and the start time of the supervisor and of the process of
    /// each job that is active. A command whose chain holds one of them ran
    /// inside a job of this queue. See `runs_inside_a_job`.
    pub fn job_processes(&self) -> Vec<(i32, Option<u64>)> {
        self.jobs
            .values()
            .filter(|j| j.status.state.is_active())
            .flat_map(|j| {
                [
                    (j.status.supervisor_pid, j.status.supervisor_start_token),
                    (j.status.pid, j.status.pid_start_token),
                ]
            })
            .filter_map(|(pid, start)| pid.map(|pid| (pid, start)))
            .collect()
    }

    /// Gives the job that holds one lock now, as `a1b2c3d4 (train)`.
    ///
    /// A person who asks for a lock that a job holds must learn which job, and
    /// must learn that the wait has a known end.
    pub fn lock_holder(&self, name: &str) -> Option<String> {
        self.jobs
            .values()
            .find(|j| j.status.state.is_active() && j.spec.locks.iter().any(|l| l == name))
            .map(|j| {
                format!(
                    "{} ({})",
                    &j.status.id.to_string()[..8],
                    j.status.display_name()
                )
            })
    }

    /// Gives the locks that a person holds, with the job that still holds
    /// each, as the reader with this chain sees them.
    pub fn paused_locks(
        &self,
        reader: Option<&[crate::job::Ancestor]>,
    ) -> Vec<crate::proto::LockPause> {
        self.paused
            .locks
            .iter()
            .filter_map(|(name, records)| {
                Some(crate::proto::LockPause {
                    name: name.clone(),
                    record: crate::pause::for_an_earlier_cli(records)?,
                    pauses: crate::pause::views(records, reader),
                    held_by: self.lock_holder(name),
                })
            })
            .collect()
    }

    /// Gives what is paused now, as the reader with this chain sees it.
    pub fn pause_state(
        &self,
        reader: Option<&[crate::job::Ancestor]>,
        receipt: Option<crate::proto::PauseReceipt>,
        resumed: Option<Vec<crate::pause::PauseView>>,
        not_saved: Option<String>,
    ) -> Response {
        Response::PauseState {
            queue: crate::pause::for_an_earlier_cli(&self.paused.queue),
            locks: self.paused_locks(reader),
            pauses: Some(crate::pause::views(&self.paused.queue, reader)),
            since: self.paused.since(),
            receipt,
            resumed,
            not_saved,
        }
    }

    /// Writes the pause file after a change, and gives the reason when it could not.
    ///
    /// A pause that stays in this process only would go away with the
    /// coordinator, and the queue would start work behind the person who asked
    /// for a quiet machine. See the `pause` module.
    pub fn save_pause(&self) -> Option<String> {
        let why = format!("{:#}", self.paused.write().err()?);
        log(&format!("fairq could not write the pause record: {why}"));
        Some(why)
    }

    /// Says why a submission cannot take this id, or `None` when no job and no submission
    /// in progress holds it. The directory of the id is a separate test, in `handle_submit`.
    pub fn id_in_use(&self, id: uuid::Uuid) -> Option<String> {
        let holder = match self.known(id) {
            Some(job) => format!("a job in the state `{}`", job.state()),
            None if self.submitting.contains_key(&id) => {
                String::from("a submission that is in progress")
            }
            None => return None,
        };
        Some(format!(
            "fairq refuses this submission: the id {id} already names {holder}.\n\
             A job id names one job for ever. Send the work under a new id, as `fairq submit` does."
        ))
    }

    /// Puts a job in the memory of the coordinator, and in the index.
    pub fn insert_job(&mut self, job: Job) {
        let id = job.status.id;
        self.index.insert(
            id,
            crate::resolve::Keys {
                name: job.status.name.clone(),
                group: job.status.group,
                group_name: job.status.group_name.clone(),
            },
        );
        self.stopped.remove(&id);
        // The hold of the submission ends here, and its key names the job from this moment.
        if let Some(Some(key)) = self.submitting.remove(&id) {
            self.dedupe.insert(key, id);
        }
        self.jobs.insert(id, job);
    }

    /// Takes a job out of the memory of the coordinator, and out of the index.
    /// Gives the state that the job had, or `None` when there is no such job.
    pub fn forget_job(&mut self, id: uuid::Uuid) -> Option<JobState> {
        let state = match (self.jobs.remove(&id), self.stopped.remove(&id)) {
            (Some(job), _) => job.status.state,
            (None, Some(job)) => job.row.state,
            (None, None) => return None,
        };
        self.index.remove(id);
        self.events.forget(&id);
        Some(state)
    }

    /// Gives what the coordinator knows about one job.
    pub fn known(&self, id: uuid::Uuid) -> Option<Known<'_>> {
        if let Some(job) = self.jobs.get(&id) {
            return Some(Known::Live(job));
        }
        self.stopped.get(&id).map(Known::Stopped)
    }

    /// Reads the text that a person wrote in place of a job id.
    ///
    /// The index gives the jobs that the text can name, and the rules of
    /// `resolve::targets` decide. The cost is the number of those jobs, and not
    /// the number of jobs that fairq holds.
    ///
    /// This function gives the jobs only. The caller gives them to the rules
    /// AFTER it frees the lock, because a text that names nothing makes the
    /// rules read the history file.
    pub fn candidates(&self, raw: &str) -> Vec<crate::resolve::Candidate> {
        self.index
            .lookup(raw)
            .into_iter()
            .filter_map(|id| match self.known(id)? {
                Known::Live(job) => Some(crate::resolve::Candidate::of(&job.status)),
                Known::Stopped(job) => Some(job.candidate()),
            })
            .collect()
    }

    /// Moves jobs that stopped out of the map that the scheduler reads.
    ///
    /// `verified` holds the jobs whose record ON THE DISK says that they
    /// stopped. The caller read those records with no lock held. That test is
    /// the whole safety of this step: from here a request for such a job reads
    /// the disk, so a job whose final record did not reach the disk must stay
    /// in memory, or `fairq wait` would give the record of a job that waits as a
    /// result. `start_job` has such a case: it fails a job BECAUSE fairq could
    /// not write its record.
    ///
    /// A job is final when it arrives here, and a job moves forward only, so no
    /// later change can miss it. The stream reported its last event before
    /// `publish_changes` named it for this step.
    pub fn retire_stopped(&mut self, verified: &[uuid::Uuid]) {
        for id in verified {
            let Some(job) = self.jobs.get(id) else {
                continue;
            };
            if !job.status.state.is_terminal() {
                continue;
            }
            let entry = Stopped::of(&job.status, job.spec.dedupe_key.clone());
            self.jobs.remove(id);
            self.events.forget(id);
            self.stopped.insert(*id, entry);
        }
    }

    /// Puts a job in the queue, after each job of the same priority or a higher
    /// priority. The queue is thus stable.
    ///
    /// A job can enter the queue more than one time: at the submission, and
    /// again if an older supervisor left a `queued` record after a failure.
    /// A current retry stays `running` and does not come back here. Each entry
    /// must use the same rule as the first, or a job that starts again would
    /// go in front of the jobs that waited for it.
    pub fn enqueue(&mut self, id: uuid::Uuid) {
        if self.queue.contains(&id) {
            return;
        }
        let priority = self.jobs.get(&id).map(|j| j.spec.priority).unwrap_or(0);
        let pos = self
            .queue
            .iter()
            .position(|other| {
                self.jobs
                    .get(other)
                    .map(|j| j.spec.priority < priority)
                    .unwrap_or(false)
            })
            .unwrap_or(self.queue.len());
        self.queue.insert(pos, id);
    }
}

/// Looks for a newer release of fairq, away from the work.
///
/// The interval of the config file is the time between two ASKS. This thread
/// wakes more often than that, because a coordinator stops when the queue is
/// empty and the answer must not need a coordinator that lives for a week.
/// `update::check_if_due` holds the interval, and it reads the time of the
/// last ask from the state directory, so the count survives a coordinator that
/// stops.
#[cfg(unix)]
fn update_watch(coord: Arc<Coordinator>) {
    // The FIRST look comes soon, and the ones after it follow the interval.
    //
    // The first look of a fresh install asks nothing: it writes the time, and
    // that time starts the interval. A long wait here would start the interval
    // a minute after the install for no gain. A coordinator that carries one
    // short job stops before this, and it then writes nothing at all.
    let mut step = Duration::from_secs(2);
    loop {
        std::thread::sleep(step);
        // TAKE THE CONFIGURATION, AND GIVE THE LOCK BACK BEFORE THE ASK.
        // `ask` talks to a web service, and no thread may hold the state of
        // the queue while it waits for one.
        let cfg = {
            let state = match coord.state.lock() {
                Ok(state) => state,
                Err(_) => return,
            };
            if state.stop {
                return;
            }
            state.cfg.clone()
        };
        crate::update::check_if_due(&cfg);

        // THE STEP FOLLOWS THE INTERVAL. A user who asks for `10s` gets a look
        // every 10 seconds, and a long interval such as `7d` costs one look
        // each minute: the limit above holds the cost of a long interval, and the limit
        // below holds the cost of a very small interval.
        //
        // The step comes from the configuration at EVERY turn, so a change to
        // the file reaches this thread in the same way as it reaches the rest
        // of the coordinator.
        step = crate::update::interval(&cfg)
            .ok()
            .flatten()
            .unwrap_or(Duration::from_secs(60))
            .clamp(Duration::from_secs(1), Duration::from_secs(60));
    }
}

/// The coordinator. The threads share this value.
pub struct Coordinator {
    pub state: Mutex<State>,
    /// The coordinator signals this variable when a job changes state.
    ///
    /// A `Wait` request sleeps on this variable. The CLI thus does not poll,
    /// and it learns of the result immediately.
    pub changed: Condvar,
}

impl Coordinator {
    pub(crate) fn new(cfg: Config, config_seen: u64, clocks: LookClocks) -> Self {
        Self {
            state: Mutex::new(State {
                cfg,
                jobs: BTreeMap::new(),
                stopped: Default::default(),
                index: Default::default(),
                retiring: Vec::new(),
                queue: Vec::new(),
                dedupe: BTreeMap::new(),
                submitting: Default::default(),
                last_contact: Instant::now(),
                idle_since: Some(Instant::now()),
                next_sequence: 1,
                started_at: crate::sys::now_secs(),
                // The start of a coordinator already read the file, and it
                // stopped if it could not. Take that value as the one this
                // coordinator holds, so the first turn of the scheduler makes
                // no change.
                config_seen,
                config_settling: None,
                // The read at start is the first look. Start reads the file
                // once, as before, and waits for nothing.
                config_last_look: Some(ConfigLook::at(config_seen, clocks)),
                config_bounded_age: None,
                config_error: None,
                events: crate::events::EventLog::new(),
                paused: crate::pause::Paused::default(),
                last_start_at: None,
                head: None,
                peer_claims: crate::peers::Claims::default(),
                unwritten: Default::default(),
                stop: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// Tells each thread that a job changed state.
    pub fn notify(&self) {
        self.changed.notify_all();
    }
}

/// Parses and fingerprints one read of the configuration at coordinator start.
fn start_config(read: ConfigFile) -> Result<(Config, u64)> {
    let seen = config_fingerprint(&read);
    let cfg = Config::from_file(read)?;
    Ok((cfg, seen))
}

/// Pauses the coordinator before its pid lock, in milliseconds. **This variable
/// exists for the tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const PAUSE_BEFORE_PID_LOCK: &str = "FAIRQ_TEST_PAUSE_BEFORE_PID_LOCK_MS";

/// `paths::socket_path`, tried again when a sweep deleted the new directory between
/// its `mkdir` and its read-back (issue #132); `tries` counts to `PID_LOCK_ATTEMPTS`.
fn socket_path_after_sweeps(tries: &mut u32) -> Result<std::path::PathBuf> {
    loop {
        match paths::socket_path() {
            Err(e) if *tries < paths::PID_LOCK_ATTEMPTS && a_directory_vanished(&e) => *tries += 1,
            found => return found,
        }
    }
}

/// The error comes from a file or directory that is not there (`NotFound`).
fn a_directory_vanished(e: &anyhow::Error) -> bool {
    e.root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Runs the coordinator. This function gives control back when the coordinator
/// stops.
pub fn run() -> Result<()> {
    // The clocks of THIS read: the first look (issue #17).
    let (read, clocks) = crate::config::read_config_file_with_clocks();
    let (cfg, config_seen) = start_config(read)?;
    cfg.validate()?;

    let runtime = paths::runtime_dir()?;
    paths::ensure_dir(&runtime, 0o700)?;
    paths::ensure_dir(&paths::jobs_dir()?, 0o700)?;

    let mut tries = 1;
    let mut socket_path = socket_path_after_sweeps(&mut tries)?;

    // A test pauses here so a sweep can delete the new directory (issue #132); a
    // release build has no such switch, as for `FAIRQ_TEST_CRASH_AFTER_ABORT_PLAN`.
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(PAUSE_BEFORE_PID_LOCK)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        log(&format!(
            "fairq pauses {ms} ms before the pid lock because {PAUSE_BEFORE_PID_LOCK} is set"
        ));
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    // TAKE THE LOCK ON THE PID FILE FIRST, AND BEFORE ANY TEST OF THE SOCKET
    // FILE.
    //
    // The lock says that a different coordinator operates, and the socket file
    // does not. A socket file can go while its coordinator operates: a cleaner
    // of the temporary directory deletes it, or a person deletes it, and the
    // coordinator deletes its own socket file one moment before it stops. A
    // test that starts at the socket file thus tests nothing in each of those
    // states, and this process becomes a second coordinator.
    //
    // Two coordinators on one state directory each hold the full budget, and
    // together they start twice the permitted work. That result is the fault
    // that fairq prevents, and it is worse than a start that does not happen. A
    // lock that a different process holds is therefore an END of this process,
    // and never a warning.
    //
    // The spawn lock does not give this promise. A CLI process holds that lock,
    // and `fairq daemon` is a command that a person or a systemd unit starts
    // directly, with no lock at all.
    let _pid_lock = loop {
        match paths::hold_pid_file(&socket_path, paths::PID_LOCK_PATIENCE) {
            paths::PidHold::Held(lock) => break lock,
            // A sweep deleted the new directory before this lock (issue #132): make it
            // again; no sweep can claim a lock that this process holds.
            paths::PidHold::DirGone(_) if tries < paths::PID_LOCK_ATTEMPTS => {
                tries += 1;
                socket_path = socket_path_after_sweeps(&mut tries)?;
            }
            paths::PidHold::Busy => {
                log("a different coordinator operates; this process stops");
                return Ok(());
            }
            paths::PidHold::Unusable(why) | paths::PidHold::DirGone(why) => {
                log(&format!("{why} This process stops."));
                return Ok(());
            }
        }
    };

    // A socket file can stay after a failure. Delete such a file, and then bind
    // a new socket at the same path.
    //
    // THIS PROCESS MUST DELETE THAT FILE ONLY WITH THE PROOF THAT NO
    // COORDINATOR USES IT. The lock above is the strong proof, and this test
    // covers a coordinator that started before fairq made a pid file.
    // A test of the LINK, and not of the target. A symbolic link with no target
    // occupies the path, and `exists` follows the link and says that the path is
    // free. `bind` then fails, and fairq cannot start at all.
    if std::fs::symlink_metadata(&socket_path).is_ok() {
        match paths::ask_socket(&socket_path, OWN_SOCKET_ANSWER_LIMIT) {
            paths::SocketAnswer::NobodyListens => {
                std::fs::remove_file(&socket_path).ok();
            }
            paths::SocketAnswer::Answers => {
                log("a different coordinator operates; this process stops");
                return Ok(());
            }
            paths::SocketAnswer::Unknown => {
                log(&format!(
                    "the socket {} gives an answer that does not identify the process \
                     that holds it. A different coordinator can operate, so this process \
                     stops. Delete that file if no coordinator operates.",
                    socket_path.display()
                ));
                return Ok(());
            }
        }
    }

    // Set the umask before the socket exists.
    //
    // `bind` makes the socket with the mode of the umask. A change of the mode
    // after `bind` leaves a short time in which a different user can connect
    // and send commands, and a command starts a program as this user.
    let listener = {
        let previous = unsafe { libc::umask(0o177) };
        let result = UnixListener::bind(&socket_path);
        unsafe {
            libc::umask(previous);
        }
        result.map_err(|e| {
            // Name the usual cause. This message goes to the log file of the
            // coordinator, which is where a person looks after the CLI says
            // that the coordinator did not start.
            let note = if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
            ) {
                "\nA sandbox that refuses a Unix socket gives this fault. See \
                 https://github.com/kolla23/local-resource-coordinator/blob/main/docs/sandbox.md"
                    .to_string()
            } else if e.kind() == std::io::ErrorKind::AddrInUse {
                // Something that is not a socket of this coordinator holds
                // this path: a directory, or an entry that arrived after the
                // test above, or an entry that fairq could not test. Name the
                // path, and do not say what holds it: without a remedy, fairq
                // cannot start on this machine again, and a reader must look.
                format!(
                    "\nSomething that is not a socket of fairq holds that path. Look at it, \
                     and remove it if no coordinator uses it: {}",
                    socket_path.display()
                )
            } else {
                String::new()
            };
            anyhow::anyhow!("opening the socket {}: {e}{note}", socket_path.display())
        })?
    };
    restrict_socket(&socket_path)?;

    // Delete the short socket directories of the coordinators that stopped.
    // Without this step, each unusual state directory leaves one in /tmp.
    //
    // THIS STEP COMES AFTER `bind`, AND IT RUNS ON ITS OWN THREAD. The sweep
    // asks each socket in the temporary directory to answer, and a socket that
    // a stuck process holds is slow. Before the socket of this coordinator
    // exists, every fairq command on the machine waits for that sweep, and each
    // command then reports that the coordinator did not start. The sweep
    // touches the directories of other coordinators only, so the start
    // sequence needs no result from it.
    std::thread::spawn(paths::reap_stale_socket_dirs);

    // Delete the old lines of the job history. See `[history] keep`.
    crate::history::prune(&cfg);

    let coord = Arc::new(Coordinator::new(cfg, config_seen, clocks));
    recover(&coord)?;

    log(&format!(
        "the coordinator started; pid {}; socket {}",
        std::process::id(),
        socket_path.display()
    ));

    // The scheduler thread starts the jobs.
    {
        let coord = Arc::clone(&coord);
        std::thread::spawn(move || crate::sched::run(coord));
    }

    // The idle thread stops the coordinator after a quiet period.
    {
        let coord = Arc::clone(&coord);
        let path = socket_path.clone();
        std::thread::spawn(move || idle_watch(coord, path));
    }

    // The thread that looks for a newer release of fairq.
    //
    // IT IS ITS OWN THREAD, AND IT HOLDS NO LOCK WHILE IT ASKS. A web service
    // that answers slowly, or never, must not hold the state of the queue: a
    // job that a user submits in that moment waits for the queue and for
    // nothing else. See `update::check_if_due`.
    {
        let coord = Arc::clone(&coord);
        std::thread::spawn(move || update_watch(coord));
    }

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let coord = Arc::clone(&coord);
                std::thread::spawn(move || {
                    if let Err(e) = serve(coord, stream) {
                        log(&format!("a connection failed: {e:#}"));
                    }
                });
            }
            Err(e) => {
                // A failure to accept one connection must not stop the
                // coordinator. The jobs continue.
                log(&format!(
                    "the coordinator could not accept a connection: {e}"
                ));
            }
        }

        if coord.state.lock().unwrap().stop {
            break;
        }
    }

    // Delete the socket file FIRST, and then do the other work of the stop.
    //
    // This process no longer accepts a connection. While the file stays, a new
    // command connects to it, sends a request, and receives nothing: the
    // command then reports a coordinator with no version and no pid. Without
    // the file, that command starts a coordinator, which is correct.
    std::fs::remove_file(&socket_path).ok();

    // KEEP THE PID FILE, AND KEEP THE LOCK ON IT, UNTIL THIS PROCESS STOPS.
    //
    // This process lives for a moment after it deletes the socket file. A new
    // coordinator that starts in that moment must find the lock and stop, and a
    // file that this process deleted would let that coordinator make a new file,
    // take the lock on it, and operate beside this one.
    //
    // The file stays after this process stops, and that is safe: the kernel
    // gives the lock back, so a later sweep finds the lock free and asks the
    // socket.

    // Let each reader of the event stream receive the goodbye.
    //
    // Without this wait, the process ends while the `bye` line is still in a
    // buffer. Each reader then meets a socket that closed, and it cannot tell
    // an orderly stop from a failure of the machine.
    crate::events::wait_for_readers(&coord, Duration::from_secs(1));

    // Delete the record of this coordinator. Without this step, its claims stop
    // the jobs of a different user until the record becomes stale.
    {
        let cfg = coord.state.lock().unwrap().cfg.clone();
        crate::peers::withdraw(&cfg);
    }

    log("the coordinator stopped");
    Ok(())
}

/// Gives the socket mode 0600, so other users cannot send commands.
fn restrict_socket(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting the mode of {}", path.display()))
}

/// Reads the job directories at the start.
///
/// A coordinator can stop while jobs operate. The supervisors continue. This
/// function reads their records, so the new coordinator knows about them.
fn recover(coord: &Arc<Coordinator>) -> Result<()> {
    let dir = paths::jobs_dir()?;
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };

    let mut state = coord.state.lock().unwrap();
    let mut recovered = 0usize;
    let mut queued = Vec::new();

    // Read the pause before the jobs.
    //
    // A coordinator stops when the program file changes, and fairq itself tells a
    // user to run `kill <pid>` on it. Without this step, a person who follows
    // that instruction loses the pause in silence, and the machine starts work
    // again while that person believes it is quiet.
    state.paused = crate::pause::Paused::read();

    // A pause of the queue can reach its `--for` WHILE NO COORDINATOR OPERATES.
    //
    // That is the third place where a pause of the queue ends, beside
    // `fairq resume queue` and `sched::step`, and it is not a corner case: fairq
    // itself tells a user to run `kill <pid>` on the coordinator, and a reboot
    // or an out-of-memory kill does the same. Measured before this step
    // existed: a `--for 20s` pause, a `kill -9`, and a job with a
    // `--max-queue-time` of 5s came back `expired` with `queue_pause_secs` of
    // 0, blaming the person for a wait that the pause caused.
    //
    // The credit CANNOT go here. The job directories are read below, so
    // `state.jobs` and `state.queue` are still empty and there is nobody to
    // credit. Hold the record, and pay it after the jobs are in the state.
    let now = sys::now_secs();
    let expired = state.paused.expire(now);
    let ended_while_down = expired.queue_end;
    if expired.changed {
        state.save_pause();
    }
    if let Some(record) = state.paused.queue.iter().find(|r| r.fault) {
        // Say this in the log AND keep it in the file. The next command
        // then reads a record that fairq can parse, and the words that a
        // person needs stay with it.
        log(&format!(
            "fairq could not read its pause record, so it holds the queue: {}",
            record.reason.as_deref().unwrap_or("unknown")
        ));
        state.save_pause();
    } else if let Some(since) = state.paused.since() {
        log(&format!(
            "the queue is paused since {}; pause requests that stand: {}",
            sys::clock_text(since),
            state.paused.queue.len()
        ));
    }
    for name in state.paused.locks.keys() {
        log(&format!(
            "a person holds the lock `{}`",
            crate::job::safe_name(name)
        ));
    }

    let current_boot = sys::boot_id();
    let boot_time = sys::boot_time_secs();

    for entry in entries.flatten() {
        let path = entry.path();
        // The entry's own type: a link in jobs/ is no job, so recovery never writes through it.
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }

        let (spec, mut status) = match (job::read_spec(&path), job::read_status(&path)) {
            (Ok(s), Ok(st)) => (s, st),
            (Err(e), _) | (_, Err(e)) if e.is::<job::NotOwned>() => {
                log(&format!(
                    "the job directory {} is skipped: not owned by this user",
                    path.display()
                ));
                continue;
            }
            // A directory without both files is incomplete. `fairq clean` deletes
            // it. It must not stop the start of the coordinator.
            _ => continue,
        };
        // Later lookups rebuild jobs/<id> from the id, so a record elsewhere is no job.
        if !job::names_folder(status.id, &path) || spec.id != status.id {
            log(&format!(
                "the job directory {} is skipped: its status names the job {} and its spec {}",
                path.display(),
                status.id,
                spec.id
            ));
            continue;
        }

        // A job that says "running" can be dead. Its supervisor stopped with
        // the coordinator, or the machine restarted.
        //
        // Test the job process and the supervisor process. A job in the state
        // `starting` has no job process yet, and a test of the job process
        // alone would mark a live job as failed. That job then completes on the
        // disk while the coordinator reports a failure for ever.
        if status.state.is_active() {
            // A pid is not a name, so test the identity of each pid before
            // the life of it. The machine uses each number again; without
            // these tests a recovered record can point at strangers, and the
            // job then says `running` for ever while fairq watches — or signals
            // — processes that have no connection with the job.
            //
            // A record from an EARLIER START OF THE MACHINE is dead, whatever
            // its pids say. The submission writes `boot_id`, so every record
            // of this version has one from its birth. A record WITHOUT the
            // value comes from an earlier version of fairq; date it by the time
            // of its file instead — a status that was written before this
            // machine started belongs to an earlier start. Without that
            // fallback, a reboot with old records on the disk would take a
            // boot-time daemon that reuses a recorded pid for the job.
            let same_boot = match status.boot_id.as_deref() {
                Some(recorded) => recorded == current_boot,
                None => written_this_boot(&path.join("status.json"), boot_time),
            };
            // Two tests for the job pid, because neither alone is a name:
            // the pid must lead its own process group, which the supervisor
            // gave the job at its start, and the process must have the start
            // time that the supervisor recorded beside the pid. A recycled
            // number can lead a group of its own (a shell, a daemon); it
            // cannot also have the recorded start time. A process of another
            // user (which `pid_alive` counts as alive) is never the job.
            let job_alive = |s: &JobStatus| {
                same_boot
                    && s.pid
                        .map(|pid| {
                            sys::job_pid_alive(pid)
                                && sys::same_process_start(pid, s.pid_start_token)
                        })
                        .unwrap_or(false)
            };
            // The pid comes from the record, or from the file that the
            // coordinator wrote at the fork. The second one covers the moment
            // between the fork and the first write of the supervisor: without
            // it, a coordinator that starts again in that moment finds a job
            // with no process and marks it failed, while the job runs. The
            // file also carries the start time of the supervisor, so that
            // moment has an identity too.
            let (supervisor_pid, fork_start) = match status.supervisor_pid {
                Some(pid) => (Some(pid), None),
                None => match crate::supervisor::supervisor_record_of(&path) {
                    Some((pid, start)) => (Some(pid), start),
                    None => (None, None),
                },
            };
            // Any supervisor identity proves that the coordinator reached the
            // spawn path. A dead supervisor with no job pid is not proof that
            // exec never happened: the supervisor writes the job pid only
            // after spawn and after its log-copy threads start.
            let supervisor_was_recorded = status.supervisor_pid.is_some()
                || !matches!(
                    std::fs::symlink_metadata(path.join("supervisor.pid")),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                );
            let supervisor_start = status.supervisor_start_token.or(fork_start);
            // `own_pid_alive`: a pid that refuses the signal belongs to somebody
            // else, and a zombie runs nothing. The recorded start time keeps a
            // stranger with the number from holding the job `running`, and the
            // watch that `reap` starts from following it.
            let supervisor_alive = same_boot
                && supervisor_pid
                    .map(|pid| {
                        sys::own_pid_alive(pid) && sys::same_process_start(pid, supervisor_start)
                    })
                    .unwrap_or(false);

            if !supervisor_alive {
                status = latest_record(&path, status);
            }
            if supervisor_alive {
                // The job continues. Keep its state, and let the supervisor
                // write the result.
                if let Some(pid) = supervisor_pid {
                    // Watch the supervisor again, so the coordinator learns
                    // when the job stops.
                    let coord2 = Arc::clone(coord);
                    let id = status.id;
                    std::thread::spawn(move || crate::supervisor::reap(coord2, id, pid));
                }
            } else if status.state.is_terminal() {
                // The supervisor wrote its result after the read above. Keep it, and run the hook
                // that the supervisor may not have reached, as `reap` does.
                log(&format!(
                    "job {} ended before recovery; its result stays",
                    status.id
                ));
                crate::hook::fire_detached(&path, &status);
            } else if let Some(pid) = status.pid.filter(|_| job_alive(&status)) {
                // The supervisor is gone, and the job process continues. No
                // process will ever write the result: the supervisor was the
                // parent of the job, and the exit code of the job goes to that
                // parent alone.
                //
                // Stop the job, exactly as `supervisor::reap` does when a
                // supervisor stops under a live coordinator. Before this branch
                // existed, the coordinator kept such a job as `running` and
                // watched nothing: the record never changed, the job held its
                // claim and its locks for ever, `fairq wait` on it never
                // returned, and the coordinator never became idle.
                let mut note = String::from(
                    "the coordinator stopped, and the supervisor of this job did not continue",
                );
                if let Some(text) = crate::supervisor::supervisor_log_tail(&path) {
                    note.push_str(&format!(". The supervisor said: {text}"));
                }
                // The stop can take the whole TERM grace, so it runs off the startup path, and
                // the job stays active until it ends (#162).
                let coord2 = Arc::clone(coord);
                let (id, dir, start) = (status.id, path.clone(), status.pid_start_token);
                let ns = status.pid_ns.clone().zip(status.pid_ns_init_start);
                let leader = (pid, start, ns);
                let mode = LostLeader::Runs;
                let end = (JobState::Failed, note);
                std::thread::spawn(move || stop_lost_job(coord2, id, dir, leader, mode, end));
            } else if requeue_unstarted(&mut status, supervisor_was_recorded) {
                // `starting` is written before the supervisor creates the job
                // process. With neither process alive and no job pid ever
                // recorded, no command ran and there is no result to lose.
                // Put the work back where it was instead of inventing a
                // failure for an attempt that never began.
                job::write_status(&path, &status).ok();
                log(&format!(
                    "job {} lost its supervisor before its process started; it is in the queue again",
                    status.id
                ));
            } else if let Some(pid) = status
                .pid
                .filter(|&pid| same_boot && !crate::supervisor::group_has_no_process(pid))
            {
                // The check of what the job left can list every process, so it runs off the
                // startup path, and the job stays active until it ends (#162).
                let note = String::from(
                    "the coordinator stopped, and neither the job nor its supervisor continued",
                );
                let coord2 = Arc::clone(coord);
                let (id, dir, start) = (status.id, path.clone(), status.pid_start_token);
                let ns = status.pid_ns.clone().zip(status.pid_ns_init_start);
                let leader = (pid, start, ns);
                let mode = LostLeader::Ended;
                let end = crate::supervisor::ended_without_a_result(&path, note);
                std::thread::spawn(move || stop_lost_job(coord2, id, dir, leader, mode, end));
            } else {
                status.finished_at = Some(sys::now_secs());
                status.blocked_reason = None;
                let note = if same_boot {
                    "the coordinator stopped, and neither the job nor its supervisor continued"
                        .to_string()
                } else {
                    // Say the true cause. The pids of this record can point at
                    // live processes of the new start of the machine, and a
                    // reader who tests them would call the record a lie.
                    "the machine restarted while the job was active; no process of the job \
                     continued"
                        .to_string()
                };
                let (end, note) = crate::supervisor::ended_without_a_result(&path, note);
                status.state = end;
                status.error = Some(note);
                retire_the_pids(&mut status);
                job::write_status(&path, &status).ok();
                log(&format!(
                    "job {} was active but its processes are gone; the state is now {}",
                    status.id,
                    end.as_str()
                ));
                // This coordinator made the job terminal, so this coordinator
                // tells the person. The supervisor is gone and cannot.
                crate::hook::fire_detached(&path, &status);
            }
        }

        if status.state == JobState::Queued {
            queued.push((status.id, status.submitted_at, spec.priority));
        }

        state.insert_job(Job {
            spec,
            status: status.into(),
            supervisor_pid: None,
        });
        recovered += 1;
    }

    // Continue the counter after the highest number that fairq read. The order
    // of the jobs of a pipeline thus stays correct after a restart.
    state.next_sequence = state
        .jobs
        .values()
        .map(|j| j.status.sequence)
        .max()
        .unwrap_or(0)
        + 1;

    // Put the queue back in its order: the priority first, then the time.
    queued.sort_by(|a, b| b.2.cmp(&a.2).then(a.1.cmp(&b.1)));
    state.queue = queued.into_iter().map(|(id, _, _)| id).collect();

    // Pay the pause that ended while no coordinator operated.
    //
    // The queue exists only now, so this is the first moment that has somebody
    // to credit. `end_queue_pause` is the same function that the other two ends
    // of a pause call, so the three cannot drift.
    //
    // The end of the pause is the moment that the last request gave (see
    // `Paused::expire`), and NOT this moment: the pause stopped at its `--for`, and the time between that end
    // and this restart is time that the queue was free to run. To credit it
    // would give a job more time than the pause took.
    if let Some(end) = ended_while_down {
        crate::pause::end_queue_pause(&mut state, end);
        log("a pause reached its end while no coordinator operated");
    }

    // Give each dedupe key back to a job.
    //
    // Without this step, a coordinator that starts again frees every key, and
    // the next submission starts a second copy of work that already operates.
    // The key comes from `spec.json`, which the CLI wrote at the submission.
    // (`JobStatus` holds the key also, but that copy is for a reader of
    // `fairq status`.)
    //
    // Two jobs can hold one key: the job of yesterday stopped, and the job of
    // today operates. The job that has not stopped wins, and after that the
    // latest job wins. A record of an earlier run must never hide a job that
    // operates now.
    let mut holders: Vec<(String, uuid::Uuid, bool, u64, u64)> = state
        .jobs
        .values()
        .filter_map(|j| {
            let key = j.spec.dedupe_key.clone()?;
            Some((
                key,
                j.status.id,
                j.status.state.is_terminal(),
                j.status.submitted_at,
                j.status.sequence,
            ))
        })
        .collect();
    holders.sort_by(|a, b| {
        // The best holder comes last, so the insert of it replaces the others.
        b.2.cmp(&a.2).then(a.3.cmp(&b.3)).then(a.4.cmp(&b.4))
    });
    for (key, id, ..) in holders {
        state.dedupe.insert(key, id);
    }
    // Give the stream the state of each job that this coordinator read. A
    // reader that connects to a new coordinator thus learns what it holds, and
    // it does not wait for a change that already happened.
    state.publish_changes();

    if recovered > 0 {
        log(&format!(
            "the coordinator read {}",
            crate::units::count_of(recovered, "job record")
        ));
    }
    Ok(())
}

/// Names the variable that makes recovery's signal step fail. **This variable exists for the
/// tests of fairq**, and a release build does not read it.
#[cfg(debug_assertions)]
const PANIC_IN_RECOVERY_SIGNAL_STEP: &str = "FAIRQ_TEST_PANIC_IN_RECOVERY_SIGNAL_STEP";

/// What recovery found of the leader of a job that lost its supervisor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LostLeader {
    /// The leader runs, so its group gets the TERM and the grace.
    Runs,
    /// The leader ended, and its group may hold what the job left.
    Ended,
}

/// Stops the group of a job that recovery found without its supervisor, or kills what it left,
/// then fails the job, as `supervisor::reap` does; on a thread, so the stop holds back no answer.
fn stop_lost_job(
    coord: Arc<Coordinator>,
    id: uuid::Uuid,
    dir: std::path::PathBuf,
    leader: (i32, Option<u64>, Option<(String, u64)>),
    mode: LostLeader,
    (end, note): (JobState, String),
) {
    let outcome = std::panic::catch_unwind(move || {
        let (pid, start, ns) = leader;
        if mode == LostLeader::Runs {
            log(&format!(
                "job {id} lost its supervisor, and the job process {pid} \
                 continues; fairq stops the job now"
            ));
        }
        // A test of fairq makes the signal step fail here; a release build has no switch.
        #[cfg(debug_assertions)]
        if std::env::var_os(PANIC_IN_RECOVERY_SIGNAL_STEP).is_some() {
            panic!("{PANIC_IN_RECOVERY_SIGNAL_STEP} is set: recovery's signal step fails here");
        }
        let ns = ns.as_ref().map(|(ns, init)| (ns.as_str(), *init));
        match mode {
            LostLeader::Runs => {
                crate::supervisor::stop_process_group(id, pid, start, ns);
                note + "; fairq stopped the job process"
            }
            LostLeader::Ended => {
                crate::supervisor::kill_what_the_job_left(id, pid, start, ns);
                note
            }
        }
    });
    let note = match outcome {
        Ok(note) => note,
        // A fault here must not leave the job active with its claim: end the coordinator, so
        // the next recovery fails the job and stops what it left.
        Err(_) => {
            log(&format!(
                "job {id}: a fault in fairq ended recovery's signal step; the coordinator stops \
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
            job.status.blocked_reason = None;
            job.status.error = Some(note);
            retire_the_pids(&mut job.status);
            let status = job.status.clone();
            job::write_status(&dir, &status).ok();
            if mode == LostLeader::Ended {
                log(&format!(
                    "job {id} was active but its processes are gone; the state is now {}",
                    end.as_str()
                ));
            }
            // This coordinator made the job terminal, so this coordinator
            // tells the person. The supervisor is gone and cannot.
            crate::hook::fire_detached(&dir, &status);
            state.publish_changes();
        }
        Some(job) => log(&format!(
            "job {id} is {} once recovery's signal step ended, so recovery leaves its record alone",
            job.status.state.as_str()
        )),
        None => {}
    }
    drop(state);
    coord.notify();
}

/// Tests if a file was written in the current start of the machine.
///
/// Recovery uses this to date a record that has no `boot_id`, which an earlier
/// version of fairq wrote. Without a date, that record would take the process
/// tests after a reboot, and a boot-time process that reuses a recorded pid
/// could pass them.
///
/// When the machine gives no boot time, or the file gives no time, the answer
/// is yes: fairq then loses the restart test for that record only, which is the
/// behavior it had before the test existed.
fn written_this_boot(file: &std::path::Path, boot_time: Option<u64>) -> bool {
    let Some(boot_time) = boot_time else {
        return true;
    };
    let Some(written) = std::fs::metadata(file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
    else {
        return true;
    };
    written.as_secs() >= boot_time
}

/// Moves the pids of a job out of the active fields, for a terminal write.
///
/// The published rule is that a pid in a record exists only while the job
/// operates, and that a reader can act on it. The recovery paths that make a
/// job terminal know that these numbers now point at nothing — or at
/// strangers — so they must not stay where a reader is told to trust them.
/// This mirrors the stop write of the supervisor.
fn retire_the_pids(status: &mut crate::job::JobStatus) {
    if let Some(pid) = status.pid.take() {
        status.last_pid = Some(pid);
    }
    status.pid_start_token = None;
    status.pid_ns = None;
    status.pid_ns_init_start = None;
    status.supervisor_pid = None;
}

/// Gives the record on disk, or `stale` when it cannot be read or names another job (#135).
/// Read it only after the supervisor is known to be gone, so that nothing can write after it.
fn latest_record(dir: &std::path::Path, stale: JobStatus) -> JobStatus {
    job::read_status(dir)
        .ok()
        .filter(|s| s.id == stale.id)
        .unwrap_or(stale)
}

/// Returns an active record to the queue only when it proves that no job
/// process was ever created.
fn requeue_unstarted(status: &mut crate::job::JobStatus, supervisor_was_recorded: bool) -> bool {
    if status.state != JobState::Starting || status.pid.is_some() || supervisor_was_recorded {
        return false;
    }
    status.state = JobState::Queued;
    status.started_at = None;
    status.finished_at = None;
    status.error = None;
    status.blocked_reason = None;
    status.supervisor_start_token = None;
    status.assigned.clear();
    status.forced = false;
    status.forced_reason = None;
    retire_the_pids(status);
    true
}

/// Holds the jobs that one connection owns, and gives them back when it ends.
///
/// The work happens in `Drop`, so every end of a connection reaches it: a
/// request that fairq cannot read, a write that fails, a socket that closes, and
/// a process that a signal stopped. Cleanup that sits after the fallible part
/// of a function runs only when nothing failed, and that is the moment when it
/// is least needed.
struct OwnedJobs {
    coord: Arc<Coordinator>,
    ids: Vec<uuid::Uuid>,
}

impl Drop for OwnedJobs {
    fn drop(&mut self) {
        for id in std::mem::take(&mut self.ids) {
            let reason = String::from(
                "the command that started this job stopped, so the job did not start. \
                 Submit it again with `fairq submit` for work that must live longer than \
                 the command that starts it.",
            );
            match cancel_queued(&self.coord, id, Some(reason)) {
                Ok(true) => log(&format!(
                    "the job {id} is cancelled, because the command that owns it stopped"
                )),
                Ok(false) => {}
                // Nobody reads an answer here, so the log holds the fault (#322).
                Err(why) => log(&format!(
                    "the command that owns the job {id} stopped, and fairq could not write the \
                     record of its cancel, so the job stays in the queue and can start: {why}"
                )),
            }
        }
    }
}

/// Answers the requests of one CLI process.
fn serve(coord: Arc<Coordinator>, stream: UnixStream) -> Result<()> {
    // The kernel wrote this number at the connection, so it is a number of
    // THIS machine whatever the caller says about itself.
    let peer = sys::peer_pid(&stream);
    let mut writer = stream.try_clone().context("copying the socket handle")?;
    let reader = BufReader::new(stream);

    // This guard must live for the whole function. It cancels the jobs of this
    // connection that never started, when the connection ends.
    let mut owned = OwnedJobs {
        coord: Arc::clone(&coord),
        ids: Vec::new(),
    };

    for line in reader.lines() {
        let line = line.context("reading a request")?;
        if line.trim().is_empty() {
            continue;
        }

        coord.state.lock().unwrap().last_contact = Instant::now();

        let parsed = serde_json::from_str::<Request>(&line);

        // The event stream gives many answers to one request, so it takes this
        // connection for the rest of its life. Every other request gives one
        // answer, and the loop continues.
        //
        // A reader that goes away gives a write error here. That is normal, and
        // it must not appear in the log of the coordinator as a failure.
        if let Ok(Request::Events { since }) = parsed {
            crate::events::stream(&coord, &mut writer, since).ok();
            break;
        }

        // A Submit that says `owned` gives its job to THIS connection, below: the job has
        // its owner from the request that makes it, before the answer goes out (#347).
        let owns = matches!(&parsed, Ok(Request::Submit { owned: true, .. }));
        let response = match parsed {
            // The ownership belongs to THIS connection, so this request cannot
            // go to `handle`, which knows nothing about the connection.
            Ok(Request::OwnJob { id }) => {
                if coord.state.lock().unwrap().known(id).is_some() {
                    owned.ids.push(id);
                    Response::Ok
                } else {
                    no_such_job(id)
                }
            }
            Ok(request) => handle(&coord, request, peer),
            Err(e) => Response::error(
                ErrorKind::Internal,
                format!("fairq could not read this request: {e}"),
            ),
        };
        if owns {
            // response-fallback: a refusal, and the job of another command, give no ownership
            if let Response::Submitted {
                id,
                deduplicated: false,
                ..
            } = &response
            {
                owned.ids.push(*id);
            }
        }

        let mut text = serde_json::to_string(&response).context("writing the answer")?;
        text.push('\n');
        if writer.write_all(text.as_bytes()).is_err() {
            // The CLI stopped. This is normal.
            break;
        }
        writer.flush().ok();
    }
    Ok(())
}

fn handle(coord: &Arc<Coordinator>, request: Request, peer: Option<i32>) -> Response {
    match request {
        Request::Ping => Response::Ok,
        // `serve` answers this one, because the ownership belongs to a
        // connection and this function has none. A request that arrives here
        // comes from a caller that fairq does not have, so it gets a refusal and
        // never a silent success.
        Request::OwnJob { .. } => Response::error(
            ErrorKind::Internal,
            String::from("fairq handles the ownership of a job on the connection that asks"),
        ),
        Request::Info => handle_info(coord, peer),
        Request::Capabilities => Response::Capabilities {
            names: crate::capabilities::ALL
                .iter()
                .map(|s| s.to_string())
                .collect(),
        },
        // `serve` reads `owned`: the ownership belongs to a connection.
        Request::Submit {
            spec, submitter, ..
        } => handle_submit(coord, *spec, submitter),
        Request::List => {
            // Every record, as an earlier CLI expects. The jobs that stopped
            // come from the disk, so this answer is slow on a queue with a long
            // history; this program asks for it only where it needs every
            // record.
            let (live, stopped) = {
                let mut state = coord.state.lock().unwrap();
                state.refresh_active();
                // Report each change that this read found. A change that a
                // command sees and the stream does not is a change that an
                // agent that reads the stream never learns.
                state.publish_changes();
                let live: Vec<Arc<JobStatus>> =
                    state.jobs.values().map(|j| j.status.share()).collect();
                let stopped: Vec<uuid::Uuid> = state.stopped.keys().copied().collect();
                (live, stopped)
            };
            let mut jobs: Vec<JobStatus> = live.iter().map(|j| JobStatus::clone(j)).collect();
            jobs.extend(stopped.iter().filter_map(stopped_record));
            // The order of the ids, which is the order that this answer always
            // had.
            jobs.sort_by_key(|j| j.id);
            Response::Jobs { jobs }
        }
        Request::Query { filter } => handle_query(coord, &filter),
        Request::Resolve { handles } => {
            let found = handles
                .into_iter()
                .map(|handle| match resolve_handle(coord, &handle) {
                    Ok(t) => crate::proto::Resolution {
                        handle,
                        jobs: t.jobs,
                        group: t.group,
                        error: None,
                    },
                    Err(e) => crate::proto::Resolution {
                        handle,
                        jobs: Vec::new(),
                        group: None,
                        error: Some(e.to_string()),
                    },
                })
                .collect();
            Response::Resolved { found }
        }
        Request::CancelMany { handles } => handle_stop_many(coord, handles, None),
        Request::KillMany {
            handles,
            signal,
            grace_secs,
        } => handle_stop_many(coord, handles, Some((signal, grace_secs))),
        Request::Status { id } => {
            let mut state = coord.state.lock().unwrap();
            state.refresh_active();
            state.publish_changes();
            match state.known(id) {
                Some(Known::Live(j)) => Response::Status {
                    status: Box::new(j.status.clone()),
                },
                Some(Known::Stopped(_)) => {
                    drop(state);
                    stopped_status(id)
                }
                None => no_such_job(id),
            }
        }
        // `serve` takes the connection for the stream before it calls this
        // function, so this arm never runs. It exists because a request that
        // has no answer must never leave a reader with an open socket and
        // nothing on it.
        Request::Events { .. } => Response::error(
            ErrorKind::Internal,
            "fairq could not open the event stream on this connection. Run `fairq events` again.",
        ),
        Request::Wait { id } => handle_wait(coord, id),
        Request::Cancel { id } => handle_cancel(coord, id),
        Request::Kill {
            id,
            signal,
            grace_secs,
        } => crate::lifecycle::kill(coord, id, signal, grace_secs),
        Request::Clean { id } => crate::lifecycle::clean(coord, id),
        Request::FreeIds { ids } => {
            // One lock for the whole answer: the lock that a Submit tests and holds its id under.
            let state = coord.state.lock().unwrap();
            let free = |id: &uuid::Uuid| state.id_in_use(*id).is_none();
            Response::FreeIds {
                ids: ids.into_iter().filter(free).collect(),
            }
        }
        Request::Pause {
            target,
            reason,
            until,
            by_pid,
        } => handle_pause(coord, target, reason, until, by_pid, peer),
        Request::Resume {
            target,
            pause_id,
            all,
        } => handle_resume(coord, target, pause_id, all, peer),
        Request::PauseState => {
            let reader = issuer_chain(coord, peer);
            let state = coord.state.lock().unwrap();
            state.pause_state(reader.as_deref(), None, None, None)
        }
        Request::Abort {
            scope,
            keep_running,
            grace_secs,
            by_pid,
        } => crate::lifecycle::abort(coord, scope, keep_running, grace_secs, by_pid, peer),
    }
}

/// Tests if the process at the other end of a socket is the fairq command.
///
/// The chain above a process says who asked only when that process IS the
/// command. A socket relay, a forward of a remote shell, or the proxy of a
/// container engine that runs in a virtual machine is a different program, and
/// the chain above it names the relay and not the person.
fn is_the_fairq_command(pid: i32, name: &str) -> bool {
    if crate::job::safe_name(name) == "fairq" {
        return true;
    }
    let same_file = |a: &std::path::Path, b: &std::path::Path| {
        a == b
            || matches!(
                (std::fs::canonicalize(a), std::fs::canonicalize(b)),
                (Ok(a), Ok(b)) if a == b
            )
    };
    match (sys::process_exe(pid), std::env::current_exe()) {
        (Some(theirs), Ok(ours)) => same_file(&theirs, &ours),
        _ => false,
    }
}

/// Gives the chain of processes above the command at the other end of a
/// socket, from its parent upward, or `None` when fairq cannot learn who asked.
///
/// CALL THIS BEFORE THE ANSWER GOES OUT. The command waits for the answer, so
/// it is alive and its parent is still its parent. After the answer the
/// command stops in milliseconds, and the machine can give its number to a
/// stranger.
///
/// `None` is never a refusal: the pause is made, and its issuer is `unknown`.
/// The cases: the system gave no peer (a pid of 0 is a process that this
/// machine cannot see), the peer is not the fairq command, the chain cannot be
/// read, and the chain runs up through this coordinator or through a job of
/// this queue, which is a command inside a job: the coordinator lives as long
/// as the queue, so it says nothing about who asked. See `runs_inside_a_job`.
/// fairq never stores a guess.
///
/// This function takes the lock on the state for a moment, so call it BEFORE
/// you take that lock.
pub fn issuer_chain(coord: &Coordinator, peer: Option<i32>) -> Option<Vec<crate::job::Ancestor>> {
    let peer = peer?;
    let info = sys::process_info(peer)?;
    if !is_the_fairq_command(peer, &info.name) {
        return None;
    }
    let chain = sys::chain_from(info.ppid);
    let me = std::process::id() as i32;
    let jobs = coord.state.lock().unwrap().job_processes();
    if chain.is_empty() || runs_inside_a_job(&chain, me, &jobs) {
        return None;
    }
    Some(chain)
}

/// Tests if a chain runs up through this coordinator or through a job of this
/// queue, which says that the command ran inside a job.
///
/// The number of this coordinator alone is not enough. A coordinator can stop
/// and start again while a job operates. The supervisor of that job is then a
/// child of the first process of the machine, and the chain holds no
/// coordinator at all. The new coordinator still knows the job: the record
/// holds the pid and the start time of its supervisor and of its process, and
/// recovery reads them. `jobs` holds those pairs for each job that is active.
///
/// The name `fairq` is not the test. A job of a DIFFERENT fairq queue is an
/// ordinary session for this coordinator: its processes exist or not, and the
/// state of that session is a fact that this coordinator can read. The test
/// suite of fairq runs as such a job.
///
/// A pair with a start time matches a process with the same pid AND the same
/// start time, because the machine uses each pid again. A pair with no start
/// time matches by the pid alone: the job is active, so a stranger with that
/// number is improbable, and the wrong answer is only `unknown`, which is the
/// cautious side.
fn runs_inside_a_job(
    chain: &[crate::job::Ancestor],
    coordinator: i32,
    jobs: &[(i32, Option<u64>)],
) -> bool {
    chain.iter().any(|p| {
        p.pid == coordinator
            || jobs
                .iter()
                .any(|(pid, start)| *pid == p.pid && (start.is_none() || *start == p.start))
    })
}

/// Makes one pause request, with the issuer that the coordinator read.
pub fn new_request(
    by_pid: i32,
    reason: Option<String>,
    until: Option<u64>,
    issuer: Option<Vec<crate::job::Ancestor>>,
) -> crate::pause::PauseRecord {
    let mut record = crate::pause::PauseRecord::new(by_pid, reason, until);
    record.issuer_ns = issuer.as_ref().and_then(|_| sys::pid_namespace());
    record.issuer_chain = issuer;
    record
}

/// Gives the stored lock name that a pause or a resume should use.
fn resolve_paused_lock(state: &State, word: &str) -> Result<String, String> {
    let known: Vec<&str> = state
        .jobs
        .values()
        .flat_map(|j| j.spec.locks.iter().map(String::as_str))
        .chain(state.paused.locks.keys().map(String::as_str))
        .collect();
    crate::pause::resolve_lock_name(word, known)
}

/// Adds a pause request for the queue or for one lock.
///
/// A pause of a lock is never refused, whatever job holds that lock now. The
/// request is safe to type at any moment: the job that holds the lock keeps it,
/// no other job takes it, and the person receives it when that job stops.
///
/// # Why a second command ADDS a request, and changes nothing
///
/// `fairq pause queue` looks like a command that a person can run twice. With one
/// record for each queue, a second command had to change the first: a rule
/// that replaced the record changed a pause of 30 minutes into a pause with no
/// end, and every rule that merged the two let one session shorten or end
/// what a different session asked for. Each command now adds ITS OWN request,
/// and the answer is the receipt for that request alone.
fn handle_pause(
    coord: &Arc<Coordinator>,
    target: crate::proto::PauseTarget,
    reason: Option<String>,
    until: Option<u64>,
    by_pid: i32,
    peer: Option<i32>,
) -> Response {
    use crate::proto::PauseTarget;

    // Before the lock and before the answer: see `issuer_chain`.
    let issuer = issuer_chain(coord, peer);
    let record = new_request(by_pid, reason, until, issuer.clone());

    let mut state = coord.state.lock().unwrap();

    // The file goes first and the memory follows: a pause that fairq cannot save would go away
    // with this coordinator, so fairq makes none and says so.
    let mut next = state.paused.clone();
    let (created, id, done) = match target {
        PauseTarget::Queue => {
            let created = next.add_queue(record);
            let done = String::from("a person paused the queue; fairq starts no job");
            (created, next.queue.last().map(|r| r.id.clone()), done)
        }
        PauseTarget::Lock { name } => {
            let name = match resolve_paused_lock(&state, &name) {
                Ok(n) => n,
                Err(msg) => return Response::error(ErrorKind::WrongState, msg),
            };
            let created = next.add_lock(&name, record);
            let id = next
                .locks
                .get(&name)
                .and_then(|l| l.last())
                .map(|r| r.id.clone());
            let done = format!(
                "a person asked for the lock `{}`",
                crate::job::safe_name(&name)
            );
            (created, id, done)
        }
    };
    if let Err(e) = next.write() {
        log(&format!(
            "fairq refused a pause that it could not save: {e:#}"
        ));
        return Response::error(
            ErrorKind::Internal,
            format!(
                "fairq made no pause request, because it could not save it: {e:#}\n\
                 A pause that is not on the disk goes away with the coordinator. Nothing \
                 changed: each request that stood before still stands."
            ),
        );
    }
    state.paused = next;
    log(&done);

    let receipt = id.map(|pause_id| crate::proto::PauseReceipt {
        pause_id,
        created,
        until,
    });
    let answer = state.pause_state(issuer.as_deref(), receipt, None, None);
    drop(state);
    // Wake the scheduler, so the jobs of the queue get the new reason at once.
    coord.notify();
    answer
}

/// Ends ONE pause request, or every request of one target.
///
/// # Why a resume with no id removes nothing
///
/// fairq cannot know which request the caller means. "The session of the
/// caller" is not ownership, because sibling agents share one session, and a
/// request of a session that is gone can still matter: its reason can be the
/// standing instruction of the user. A command that removed everything ended
/// the pause of a person who needed the machine, in silence. So the command
/// gives the status lines, which carry the ids, and it says that it removed
/// nothing. An earlier CLI sends exactly this form, and it gets the same
/// refusal as an error, which every CLI prints.
///
/// The refusal never names `--all`. Only the help names it.
fn handle_resume(
    coord: &Arc<Coordinator>,
    target: crate::proto::PauseTarget,
    pause_id: Option<String>,
    all: bool,
    peer: Option<i32>,
) -> Response {
    use crate::proto::PauseTarget;

    let reader = issuer_chain(coord, peer);
    let mut state = coord.state.lock().unwrap();
    let now = crate::sys::now_secs();

    let lock_name = match &target {
        PauseTarget::Queue => Ok(None),
        PauseTarget::Lock { name } => resolve_paused_lock(&state, name).map(Some),
    };

    // An id is unique across the queue and all the locks, so fairq knows where
    // it stands. An id that stands for a DIFFERENT target must not get the
    // answer "does not stand": the reader would believe that the queue runs,
    // or that the lock is free, while the request holds it with no end.
    if let (Some(id), false) = (&pause_id, all) {
        if let Some(home) = state.paused.home_of(id) {
            let named = lock_name.as_ref().ok().map(|n| n.as_deref());
            if named != Some(home.as_deref()) {
                return Response::error(
                    ErrorKind::WrongState,
                    crate::pause::stands_elsewhere(id, home.as_deref()),
                );
            }
        }
    }

    let lock_name = match lock_name {
        Ok(name) => name,
        Err(msg) => return Response::error(ErrorKind::WrongState, msg),
    };
    let standing: Vec<crate::pause::PauseRecord> = match &lock_name {
        None => state.paused.queue.clone(),
        Some(name) => state.paused.locks.get(name).cloned().unwrap_or_default(),
    };

    if pause_id.is_none() && !all {
        if standing.is_empty() {
            return state.pause_state(reader.as_deref(), None, Some(Vec::new()), None);
        }
        let views = crate::pause::views(&standing, reader.as_deref());
        let mut lines = match &lock_name {
            None => crate::pause::queue_lines(&views, state.paused.since(), now),
            Some(name) => {
                crate::pause::lock_lines(name, &views, state.lock_holder(name).as_deref(), now)
            }
        };
        lines.push(if views.len() == 1 {
            "fairq resumed nothing: say which request. 1 request stands; the line above gives \
             its id."
                .to_string()
        } else {
            format!(
                "fairq resumed nothing: say which request. {} requests stand; each line above \
                 gives its id.",
                views.len()
            )
        });
        return Response::error(ErrorKind::WrongState, lines.join("\n"));
    }

    let which = |r: &crate::pause::PauseRecord| all || Some(&r.id) == pause_id.as_ref();
    let leaving: Vec<crate::pause::PauseRecord> =
        standing.iter().filter(|r| which(r)).cloned().collect();
    let resumed = crate::pause::views(&leaving, reader.as_deref());

    match &lock_name {
        None => {
            // A `--for` that reaches its time and this command are the same
            // event. `pause::end_queue_pause` is the one place that says what
            // that event does. See it for both of the things that it does.
            let (_, end) = state.paused.remove_queue(which, now);
            if let Some(end) = end {
                crate::pause::end_queue_pause(&mut state, end);
                log("a person started the queue again");
            }
        }
        Some(name) => {
            state.paused.remove_lock(name, which);
            if !state.paused.locks.contains_key(name) && !resumed.is_empty() {
                log(&format!(
                    "a person gave the lock `{}` back",
                    crate::job::safe_name(name)
                ));
            }
        }
    }
    let not_saved = state.save_pause();

    let answer = state.pause_state(reader.as_deref(), None, Some(resumed), not_saved);
    drop(state);
    coord.notify();
    answer
}

/// The number of jobs that one turn of the scheduler retires. A coordinator
/// that starts on a long history thus never holds a turn for the whole of it.
const RETIRE_BATCH: usize = 512;

/// Moves the jobs that stopped out of the map that the scheduler reads.
///
/// The read of each record happens with NO lock held. See
/// `State::retire_stopped` for why this step reads the disk at all.
pub fn retire(coord: &Arc<Coordinator>) {
    let ids: Vec<uuid::Uuid> = {
        let mut state = coord.state.lock().unwrap();
        let count = state.retiring.len().min(RETIRE_BATCH);
        state.retiring.drain(..count).collect()
    };
    if ids.is_empty() {
        return;
    }

    let (verified, again): (Vec<uuid::Uuid>, Vec<uuid::Uuid>) = ids
        .into_iter()
        .partition(|id| stopped_record(id).is_some_and(|s| s.state.is_terminal()));

    let mut state = coord.state.lock().unwrap();
    state.retire_stopped(&verified);
    // A record that is not final on the disk yet gets a new test in the next
    // turn. A record that `fairq clean` deleted in the meantime needs none.
    for id in again {
        if state.jobs.contains_key(&id) {
            state.retiring.push(id);
        }
    }
}

/// Reads the record of a job that stopped. The caller holds no lock.
fn stopped_record(id: &uuid::Uuid) -> Option<JobStatus> {
    job::read_status(&paths::job_dir(id).ok()?).ok()
}

/// Gives the record of a job that stopped, as the answer to a request.
fn stopped_status(id: uuid::Uuid) -> Response {
    match stopped_record(&id) {
        Some(status) => Response::Status {
            status: Box::new(status),
        },
        // Something deleted the directory, and no command of fairq did. The
        // history says what fairq knows about the job.
        None => Response::error(
            ErrorKind::NoSuchJob,
            format!(
                "fairq cannot read the record of the job {id}. {}",
                crate::history::describe_missing(id)
            ),
        ),
    }
}

/// Reads one text of a person through the index. See `State::candidates`.
fn resolve_handle(coord: &Arc<Coordinator>, raw: &str) -> Result<crate::resolve::Targets> {
    let candidates = coord.state.lock().unwrap().candidates(raw);
    crate::resolve::targets(&candidates, raw)
}

/// Answers a `Query`: the jobs that a filter keeps.
///
/// The lock covers the test of the filter and a copy of one POINTER for each
/// job that the filter keeps. The rows, the reads of the disk and the text of
/// the answer come after the lock is free.
fn handle_query(coord: &Arc<Coordinator>, filter: &crate::proto::JobFilter) -> Response {
    use crate::resolve::Keep;

    let state_filter = match crate::resolve::state_filter(filter) {
        Ok(f) => f,
        Err(e) => return Response::error(ErrorKind::Internal, format!("--state: {e}")),
    };
    let now = sys::now_secs();

    enum Hit {
        Live(Arc<JobStatus>),
        Stopped(crate::proto::JobRow),
    }
    impl Hit {
        fn key(&self) -> (u64, u64, uuid::Uuid) {
            match self {
                Hit::Live(j) => (j.submitted_at, j.sequence, j.id),
                Hit::Stopped(r) => (r.submitted_at, r.sequence, r.id),
            }
        }
    }

    let mut hits: Vec<Hit> = Vec::new();
    let mut older = 0usize;
    {
        let mut state = coord.state.lock().unwrap();
        state.refresh_active();
        state.publish_changes();

        // A group or a name goes through the index, so a reader of one
        // pipeline does not pay for a test of every job.
        let narrowed = match (&filter.group, &filter.name) {
            (Some(group), _) => Some(state.index.lookup_group(group)),
            (None, Some(name)) => Some(state.index.lookup(name)),
            (None, None) => None,
        };
        let mut test = |known: Known<'_>| {
            let keep = match &known {
                Known::Live(j) => crate::resolve::keeps(
                    filter,
                    state_filter.as_ref(),
                    &crate::resolve::Facts::of(&j.status),
                    now,
                ),
                Known::Stopped(j) => {
                    crate::resolve::keeps(filter, state_filter.as_ref(), &j.facts(), now)
                }
            };
            match (keep, known) {
                (Keep::Yes, Known::Live(j)) => hits.push(Hit::Live(j.status.share())),
                (Keep::Yes, Known::Stopped(j)) => hits.push(Hit::Stopped(j.row.clone())),
                (Keep::Older, _) => older += 1,
                (Keep::No, _) => {}
            }
        };
        match narrowed {
            Some(ids) => ids
                .into_iter()
                .filter_map(|id| state.known(id))
                .for_each(test),
            None => {
                state.jobs.values().map(Known::Live).for_each(&mut test);
                state
                    .stopped
                    .values()
                    .map(Known::Stopped)
                    .for_each(&mut test);
            }
        }
    }

    // The order of submission, and the id for two jobs of one moment. This is
    // the order that `fairq list` always gave.
    hits.sort_by_key(Hit::key);
    let over_limit = crate::resolve::apply_limit(&mut hits, filter.limit);

    let mut rows = Vec::new();
    let mut jobs = Vec::new();
    for hit in hits {
        match (filter.full, hit) {
            (false, Hit::Live(j)) => rows.push(crate::proto::JobRow::of(&j)),
            (false, Hit::Stopped(row)) => rows.push(row),
            (true, Hit::Live(j)) => jobs.push(JobStatus::clone(&j)),
            // A record that something deleted from the disk gives no entry. A
            // full record is what this reader asked for, and the entry in
            // memory is not one.
            (true, Hit::Stopped(row)) => jobs.extend(stopped_record(&row.id)),
        }
    }
    Response::Found {
        rows,
        jobs,
        over_limit,
        older,
    }
}

/// Answers a `CancelMany` (`kill` is `None`) or a `KillMany` (the signal and
/// the grace time).
///
/// The rules are the rules that the CLI applied when it sent one request for
/// each job, and the words of each line stay with the CLI:
///
///   * A text that named a PIPELINE asks for the whole of it to stop. A stage
///     that already stopped needs nothing, and a stage that waits leaves the
///     queue, also for `fairq kill`: a stage that fairq left in the queue would
///     START after the command said that it stopped everything.
///   * A text that named ONE job gets the refusal of that job, with its step.
///
/// Each stop reads the state of a job under its lock: a job can start after its name was read.
fn handle_stop_many(
    coord: &Arc<Coordinator>,
    handles: Vec<String>,
    kill: Option<(i32, u64)>,
) -> Response {
    {
        // One read of the records for the whole request. The supervisors
        // write them, so this is how the states below are current.
        let mut state = coord.state.lock().unwrap();
        state.refresh_active();
        state.publish_changes();
    }

    // Every name is read before the one locked pass of a cancel (#339) or a kill (#315). No name
    // reads the state of a job: the pass reads each state under its lock.
    let resolved: Vec<_> = handles
        .into_iter()
        .map(|handle| {
            let found = resolve_handle(coord, &handle);
            (handle, found)
        })
        .collect();
    let found = resolved.iter().filter_map(|(_, found)| found.as_ref().ok());
    let mut stopped = match kill {
        // A KillMany stops in `kill_many`: every pipeline of the request leaves the queue under
        // one lock, before any signal of the request (#315).
        Some((signal, grace_secs)) => {
            let targets: Vec<(&[uuid::Uuid], bool)> = found
                .map(|t| (t.ids.as_slice(), t.group.is_some()))
                .collect();
            crate::lifecycle::kill_many(coord, &targets, signal, grace_secs)
        }
        // A CancelMany stops in `cancel_many`: every job of the request leaves the queue under
        // one lock (#339).
        None => {
            let targets: Vec<(&[crate::proto::NamedJob], bool)> = found
                .map(|t| (t.jobs.as_slice(), t.group.is_some()))
                .collect();
            crate::lifecycle::cancel_many(coord, &targets)
        }
    }
    .into_iter();

    let mut outcomes = Vec::new();
    for (handle, found) in resolved {
        let targets = match found {
            Ok(t) => t,
            Err(e) => {
                outcomes.push(crate::proto::StopOutcome {
                    handle,
                    group: None,
                    lines: Vec::new(),
                    error: Some(e.to_string()),
                });
                continue;
            }
        };
        outcomes.push(crate::proto::StopOutcome {
            handle,
            group: targets.group,
            lines: stopped.next().unwrap_or_default(),
            error: None,
        });
    }
    Response::Stopped { outcomes }
}

pub(crate) fn no_such_job(id: uuid::Uuid) -> Response {
    Response::error(
        ErrorKind::NoSuchJob,
        format!("there is no job with the id {id}"),
    )
}

fn handle_info(coord: &Arc<Coordinator>, peer: Option<i32>) -> Response {
    let reader = issuer_chain(coord, peer);
    let state = coord.state.lock().unwrap();
    // One word that answers "is the queue healthy".
    //
    // A PAUSE COMES FIRST. A paused queue starts no job at all, whatever the
    // front of the queue holds, so a word about the front would name a cause
    // that is not the cause. `paused-by-fault` is a state of its own, and not a
    // flag beside `paused`. Two parallel fields drift, and a reader that learns
    // the pause but not its cause cannot correct the cause.
    //
    // `held` then says that fairq keeps the capacity for the job at the front and
    // starts nothing. Each other word names the holder of the capacity, so a
    // reader learns at once whether the cause is inside this queue or outside.
    let queue_state = match state.paused.queue.as_slice() {
        [] => match &state.head {
            None => "running".to_string(),
            Some(h) if h.reserved => "held".to_string(),
            Some(h) => h.blocker.clone(),
        },
        requests if requests.iter().any(|r| r.fault) => "paused-by-fault".to_string(),
        _ => "paused".to_string(),
    };
    let held = state.claimed();
    let (cpu_claimed, mem_claimed) = (held.cpu, held.mem);

    // Report the pools, and report what the other users hold.
    //
    // This field is an Option, and it is NOT a defaulted number. An older
    // coordinator gives no value, and the reader must see `unknown`. A
    // defaulted `0` would read as "no other user holds anything", which is a
    // lie in the place where the honest answer matters most.
    let peers = if state.cfg.peers_enabled() {
        crate::peers::claims(&state.cfg)
    } else {
        crate::peers::Claims::default()
    };
    let pools: Vec<crate::proto::PoolReport> = state
        .cfg
        .pools()
        .unwrap_or_default()
        .into_iter()
        .map(|p| crate::proto::PoolReport {
            devices: p
                .devices
                .iter()
                .enumerate()
                .map(|(i, capacity)| crate::proto::DeviceReport {
                    index: i as u32,
                    capacity: *capacity,
                    used: held
                        .devices
                        .get(&p.name)
                        .and_then(|m| m.get(&(i as u32)))
                        .copied()
                        .unwrap_or(0),
                    peer: peers
                        .devices
                        .get(&p.name)
                        .map(|s| s.contains(&(i as u32)))
                        .unwrap_or(false),
                })
                .collect(),
            used: held.pools.get(&p.name).copied().unwrap_or(0),
            peer_used: peers.pools.get(&p.name).copied().unwrap_or(0),
            total: p.total,
            size_name: p.size_name,
            name: p.name,
        })
        .collect();

    let earlier = crate::pause::for_an_earlier_cli(&state.paused.queue);
    Response::Info {
        pools: Some(pools),
        pid: std::process::id() as i32,
        version: crate::version::VERSION.to_string(),
        started_at: state.started_at,
        program_replaced: paths::program_file_changed(),
        jobs_running: state.count_state(|s| s.is_active()),
        jobs_queued: state.count_state(|s| s == JobState::Queued),
        cpu_budget: state.cfg.budget_cpu().unwrap_or(0),
        mem_budget: state.cfg.budget_mem().unwrap_or(0),
        config_error: state.config_error.clone(),
        cpu_claimed,
        mem_claimed,
        queue_state: Some(queue_state),
        // The three values below are for a CLI of an earlier version, which
        // reads one record. This CLI reads `pauses`.
        paused_at: state.paused.since(),
        pauses: Some(crate::pause::views(&state.paused.queue, reader.as_deref())),
        paused_reason: earlier.as_ref().and_then(|p| p.reason.clone()),
        paused_until: earlier.as_ref().and_then(|p| p.until),
        paused_locks: Some(state.paused_locks(reader.as_deref())),
        health: Some(Box::new(crate::proto::QueueHealth {
            last_start_at: state.last_start_at,
            peer_count: state.peer_claims.count,
            peer_cpu: state.peer_claims.cpu,
            peer_mem: state.peer_claims.mem,
            head_job: state
                .head
                .as_ref()
                .map(|h| format!("{} ({})", &h.id.to_string()[..8], h.name)),
            head_blocker: state.head.as_ref().map(|h| h.blocker.clone()),
            head_passed_by: state.head.as_ref().map(|h| h.passed_by),
        })),
    }
}

fn handle_submit(
    coord: &Arc<Coordinator>,
    spec: JobSpec,
    submitter: Vec<crate::job::Ancestor>,
) -> Response {
    let id = spec.id;
    let mut status = JobStatus::new(&spec);
    status.submitter = submitter;

    // Test each dependency here as well as in the CLI.
    //
    // The coordinator owns the job list, so this is the only test that cannot
    // be wrong. A dependency that names no job would make the queue start a
    // job in the wrong order, and the user would receive no warning.
    //
    // This one lock operation also holds the dedupe key, the size test and the
    // reservation of the key. See the comment on `State::dedupe`: the test of
    // the key and the reservation of the key must not be two steps.
    // A pause is the true cause of a wait, and it hides the capacity cause.
    // `handle_submit` reads it under the same lock as the dedupe key and the
    // size test, and it uses it after that lock goes.
    let mut pause_warning: Option<String> = None;
    let mut pause_reason: Option<String> = None;

    let (warning, dir) = {
        let mut state = coord.state.lock().unwrap();
        // A submission in progress that holds the key may still fail, so wait for it to end. Its
        // own job and key decide the answer: a later job can replace the key's entry (#190).
        let mut answer: Option<uuid::Uuid> = None;
        if let Some(key) = &spec.dedupe_key {
            let shown = crate::job::safe_name(key);
            let (mut waited, mut woke) = (None, false);
            loop {
                match state.key_wait_turn(key, waited) {
                    KeyTurn::Answer(holder) => {
                        answer = Some(holder);
                        break;
                    }
                    KeyTurn::Free => break,
                    KeyTurn::Wait(holder) => {
                        if waited.is_none() {
                            log(&format!(
                                "a submission with the dedupe key `{shown}` \
                                 waits for the submission {holder}"
                            ));
                        } else if !woke {
                            woke = true;
                            log(&format!(
                                "a submission with the dedupe key `{shown}` \
                                 woke while the submission {holder} held that key, and waits again"
                            ));
                        }
                        waited = Some(holder);
                        let wait = coord.changed.wait_timeout(state, Duration::from_secs(30));
                        state = wait.unwrap().0;
                    }
                }
            }
        }
        for dep in spec.needs.iter().chain(spec.after.iter()) {
            if state.known(*dep).is_none() {
                return Response::error(
                    ErrorKind::NoSuchJob,
                    format!(
                        "the job {dep} does not exist, so this job cannot wait for it.\n\
                         Start that job first, and give the id that `fairq submit` wrote."
                    ),
                );
            }
        }

        // The coordinator receives ids only, so the test above is the test that
        // it can make. An id names one job for ever, so its existence is
        // sufficient.
        //
        // A dependency given by name has one more rule, because a name can give
        // a job of an earlier run. The CLI is the only part that sees a name,
        // so that rule is in `resolve_dependencies`.

        // The dedupe key. Test it and reserve it here, with the lock held.
        if let Some(key) = spec.dedupe_key.clone() {
            // Read the record of each job that operates first. A job that
            // stopped one moment ago must free its key now, and not at the next
            // request.
            state.refresh_active();

            if let Some(other) = answer.or_else(|| state.dedupe_holder(&key, spec.dedupe_window)) {
                let doing = match state.known(other) {
                    Some(j) => format!("is in the state `{}`", j.state()),
                    // Only a map entry with no record reaches this arm: a holder in progress is
                    // waited for above, and a waited answer names a known job.
                    None => String::from("starts now"),
                };
                // Show the SAFE form of the key. The key is text that another
                // agent chose, and this sentence goes to the log of the
                // coordinator and to the terminal of the caller. See
                // `job::safe_name`. The map keeps the key that the user gave.
                let shown = crate::job::safe_name(&key);
                log(&format!(
                    "a submission with the dedupe key `{shown}` gave the job {other}"
                ));
                return Response::Submitted {
                    id: other,
                    warning: Some(format!(
                        "this submission started no job. The dedupe key `{shown}` gives the job \
                         {other}, and that job {doing}.\n\
                         fairq gives you the id of that job, so `fairq wait` and `fairq status` \
                         operate on the work that already exists.\n\
                         A key names the work, and fairq does not compare the command. Run \
                         `fairq status {other}` to see the work that this id names.\n\
                         To run the work a second time, wait for that job to stop, or use a \
                         different key."
                    )),
                    deduplicated: true,
                };
            }
        }

        // An id names one job for ever (#165). This test comes after the dedupe hit, which
        // answers a resend with its job, and before the key is held: a refused id holds no key.
        if let Some(reason) = state.id_in_use(id) {
            return Response::error(ErrorKind::WrongState, reason);
        }

        // The memory is not the whole truth: `fairq clean` or recovery can leave a directory with
        // no job. Tested before the key is held, as the id is; the look does not follow a link.
        let dir = match paths::job_dir(&id) {
            Ok(d) => d,
            Err(e) => return Response::error(ErrorKind::Internal, e.to_string()),
        };
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            found => {
                let (kind, what) = match found {
                    Ok(_) => (ErrorKind::WrongState, String::from("already exists")),
                    Err(e) => (ErrorKind::Internal, format!("cannot be read ({e})")),
                };
                return Response::error(
                    kind,
                    format!(
                        "fairq refuses this submission: {} {what}, and this coordinator \
                         holds no job for the id {id}.\nSend the work under a new id, as \
                         `fairq submit` does.",
                        dir.display()
                    ),
                );
            }
        }

        // Say now that this job waits for a pause, and not for capacity.
        //
        // An agent that submits a job into a paused queue must learn the true
        // cause at the moment of the submission. Without this text the agent
        // reads `queued`, waits, and looks at the budget for a cause that is
        // not there.
        let mut lines = Vec::new();
        if state.paused.queue_paused() {
            pause_reason = Some(crate::pause::queue_reason(&state.paused));
            lines.push(
                "the queue is paused, so this job waits. Run `fairq pause` to read each pause \
                 request, who made it and how it ends."
                    .to_string(),
            );
        }
        for name in &spec.locks {
            if state
                .paused
                .locks
                .keys()
                .any(|k| crate::pause::lock_same(k, name))
            {
                // The lock name is text that a person typed. Show the safe
                // form of it in a sentence that a terminal prints.
                let shown = crate::job::safe_name(name);
                lines.push(format!(
                    "a person holds the lock `{shown}`, so this job waits. Run `fairq pause` to \
                     read each request for it, who made it and how it ends."
                ));
            }
        }
        if !lines.is_empty() {
            pause_warning = Some(lines.join("\n"));
        }

        // Test the size of the job against the budget, and warn now. The agent
        // then learns immediately. It does not wait for the job to start.
        // A claim above the pool total is ALWAYS a refusal, whatever `[queue]
        // oversized` says. This is a change in kind from the cores and the
        // memory: an oversized memory job can run alone and swap, and that
        // result is data. Running alone does not make a fifth device.
        if let Err(reason) = crate::sched::pool_check(&state.cfg, &spec) {
            return Response::error(ErrorKind::WrongState, reason);
        }

        let warning = match crate::sched::size_check(&state.cfg, spec.cpu, spec.mem) {
            crate::sched::Size::Fits => None,
            crate::sched::Size::TooBig(reason) => {
                use crate::config::OversizedPolicy;
                match state.cfg.queue.oversized {
                    OversizedPolicy::Reject => {
                        return Response::error(
                            ErrorKind::WrongState,
                            format!(
                                "{reason}\nThe config file sets [queue] oversized = \"reject\". \
                                 Decrease the claim, or increase [budget]."
                            ),
                        );
                    }
                    OversizedPolicy::Queue => Some(format!(
                        "{reason}\nThe config file sets [queue] oversized = \"queue\". \
                         This job waits until you change the budget."
                    )),
                    OversizedPolicy::RunWhenIdle => {
                        status.blocked_reason = Some(reason.clone());
                        Some(format!(
                            "{reason}\nfairq starts this job alone when no other job operates. \
                             The job can swap, use every core, or stop with an out-of-memory \
                             error. Read `fairq status {id}` for the result."
                        ))
                    }
                }
            }
        };
        // Hold the id and the key after the last refusal of this lock, so only the disk steps
        // free them. A refused job holds no key, and an earlier job keeps its entry (#188).
        state.submitting.insert(id, spec.dedupe_key.clone());
        (warning, dir)
    };

    // The pause REPLACES the capacity reason in the record; it never stands
    // beside one.
    //
    // A record that said "waits for memory" would send the reader to change the
    // budget, and no budget starts a job while the queue is paused. This is one
    // assignment, and it is AFTER the size test above: the oversized branch of
    // that test writes its own reason, and the order of the two decides which
    // reason the reader gets.
    //
    // `sched::choose` writes the same reason on its next pass, so this line
    // covers the window before that pass — the record is correct from the first
    // byte that fairq writes for this job, and not 500ms later.
    if let Some(reason) = &pause_reason {
        status.blocked_reason = Some(reason.clone());
    }

    // The WARNING gives both. The person who typed the command must learn about
    // the claim as well, because that claim is a fault of the command and the
    // pause is not.
    let warning = match (pause_warning, warning) {
        (Some(pause), Some(size)) => Some(format!("{pause}\n{size}")),
        (Some(pause), None) => Some(pause),
        (None, size) => size,
    };

    // Write the record before the answer. If the coordinator stops now, the
    // job is still in the queue after the restart.
    if let Err(e) = (|| -> Result<()> {
        paths::ensure_dir(&dir, 0o700)?;
        job::write_spec(&dir, &spec)?;
        job::write_status(&dir, &status)?;
        Ok(())
    })() {
        // The lock saw no entry at this path and the id is still held, so what is there now is
        // this submission's. It goes before the hold does, or a resend would meet it (#187).
        let kept = match std::fs::remove_dir_all(&dir) {
            Err(r) if r.kind() != std::io::ErrorKind::NotFound => Some(format!(
                "fairq could not remove {} after the failed write: {r}. Delete that directory; \
                 until it goes, fairq refuses the id {id}.",
                dir.display()
            )),
            _ => None,
        };
        // This job does not exist, so it must not hold its key. Without this
        // step, the key would name a job with no record for ever, and each
        // later submission with that key would give an id that answers nothing.
        release_submission(&mut coord.state.lock().unwrap(), id);
        coord.notify();
        let mut message = format!("fairq could not write the job record: {e:#}");
        if let Some(kept) = kept {
            log(&kept);
            message = format!("{message}\n{kept}");
        }
        return Response::error(ErrorKind::Internal, message);
    }

    let name_for_history = spec.name.clone();
    let submitted_at = spec.submitted_at;

    {
        let mut state = coord.state.lock().unwrap();
        status.sequence = state.next_sequence;
        state.next_sequence += 1;
        state.insert_job(Job {
            spec,
            status: status.into(),
            supervisor_pid: None,
        });

        state.enqueue(id);
        // The admission of a job is the first event of that job.
        state.publish_changes();
    }

    // Keep a short record of this job, so a reader can tell "the record was
    // deleted" from "this job never existed" if the record disappears.
    crate::history::record_submit_for(&id, &name_for_history, submitted_at);

    coord.notify();
    Response::Submitted {
        id,
        warning,
        deduplicated: false,
    }
}

/// Frees each dedupe key that names this job.
///
/// The map holds one id for each key, so this function reads every entry. The
/// number of keys is the number of jobs, and a submission is not frequent, so
/// the cost is not important.
pub fn release_dedupe(state: &mut State, id: uuid::Uuid) {
    state.dedupe.retain(|_, holder| *holder != id);
}

/// Frees what a submission that made no job held: its id and, with it, its dedupe key.
fn release_submission(state: &mut State, id: uuid::Uuid) {
    state.submitting.remove(&id);
}

fn handle_wait(coord: &Arc<Coordinator>, id: uuid::Uuid) -> Response {
    let mut state = coord.state.lock().unwrap();

    // Sleep until the job reaches a final state. The condition variable wakes
    // this thread. This thread uses no CPU time while it waits.
    loop {
        match state.known(id) {
            Some(Known::Live(j)) if j.status.state.is_terminal() => {
                return Response::Status {
                    status: Box::new(j.status.clone()),
                }
            }
            Some(Known::Live(_)) => {}
            // The job stopped, and its record left the memory of the
            // coordinator. The disk holds the result.
            Some(Known::Stopped(_)) => {
                drop(state);
                return stopped_status(id);
            }
            None => return no_such_job(id),
        }

        let (guard, _) = coord
            .changed
            .wait_timeout(state, Duration::from_secs(30))
            .unwrap();
        state = guard;
    }
}

/// Cancels a job that still waits in the queue.
///
/// Gives `Ok(true)` when this call cancelled the job. A job that started or stopped keeps its
/// state and gives `Ok(false)`: it holds a claim, and its output stays for a reader. `Err` says
/// why the record could not be written, and the job then stays in the queue (#322).
///
/// `reason` says WHY fairq cancelled the job, for a cancel that no person asked
/// for. The state stays `cancelled`, so it never reads as a failure of the
/// work, and the reason separates it from a cancel that a person typed.
///
/// THE REASON REPLACES THE ERROR OF THE JOB, AND `None` CLEARS IT. The error
/// field of a cancelled job says why FAIRQ cancelled it, and nothing else. A
/// queued job can carry the error of an earlier attempt: a job with `--retries`
/// goes back to the queue and keeps the text of the attempt that failed. That
/// text on a cancelled record tells a reader that the job failed and starts
/// again, and both of those are then false.
fn cancel_queued(
    coord: &Arc<Coordinator>,
    id: uuid::Uuid,
    reason: Option<String>,
) -> Result<bool, String> {
    let mut state = coord.state.lock().unwrap();

    let Some(job) = state.jobs.get_mut(&id) else {
        return Ok(false);
    };
    if job.status.state != JobState::Queued {
        return Ok(false);
    }

    // The record first, under the lock, and the memory after it: see `plan_abort` (#322).
    crate::lifecycle::cancel_under_the_lock(job, sys::now_secs(), reason)?;
    let status = job.status.clone();
    state.queue.retain(|q| *q != id);
    state.publish_changes();
    drop(state);

    if let Ok(dir) = paths::job_dir(&id) {
        // The write that waits for the disk. The record already says `cancelled`.
        if let Err(e) = job::write_status(&dir, &status) {
            log(&format!(
                "the cancelled record of the job {id} did not reach the disk: {e:#}"
            ));
        }
        // A cancelled job is not in the default filter. A user who asks
        // for `cancelled` gets it here.
        crate::hook::fire_detached(&dir, &status);
    }
    coord.notify();
    Ok(true)
}

fn handle_cancel(coord: &Arc<Coordinator>, id: uuid::Uuid) -> Response {
    // Try the cancel FIRST, and read the state only to explain a refusal. A job
    // can start between a look and an action, so an answer that comes from a
    // look can say that fairq cancelled a job that now operates.
    match cancel_queued(coord, id, None) {
        Ok(true) => return Response::Ok,
        Ok(false) => {}
        Err(why) => return crate::lifecycle::not_written(id, &why),
    }

    let state = coord.state.lock().unwrap();
    let Some(job) = state.known(id) else {
        return no_such_job(id);
    };
    let state_now = job.state();
    drop(state);

    refusal_for_a_cancel(id, state_now)
}

/// Says why a cancel did not happen, for the state that the job holds now.
///
/// Each state gets the step that fits it. A job that went back to the queue
/// takes the SAME command again, and a message that names `fairq kill` for such
/// a job sends the reader to a command that refuses it.
///
/// This function is separate because the states that reach it need a race, and
/// a race is not a test. The words are the part that a reader acts on, and
/// they are testable here.
pub(crate) fn refusal_for_a_cancel(id: uuid::Uuid, state: JobState) -> Response {
    match state {
        // The job went back to the queue in the moment between the two steps
        // of the cancel. The cancel did not happen, and the remedy is the same
        // command.
        JobState::Queued => Response::error(
            ErrorKind::WrongState,
            format!("the job {id} went back to the queue. Run `fairq cancel {id}` again."),
        ),
        // The job started in the moment between those two steps.
        JobState::Starting | JobState::Running => Response::error(
            ErrorKind::WrongState,
            format!("the job {id} operates now. Use `fairq kill {id}` to stop it."),
        ),
        other => Response::error(
            ErrorKind::WrongState,
            format!("the job {id} is in the state `{other}`, so fairq cannot cancel it"),
        ),
    }
}

/// Stops the coordinator after a quiet period.
///
/// The coordinator stops when two conditions are true: no job is in the queue
/// or operates, and no CLI process has connected for the idle time. The
/// coordinator thus uses no memory between the tasks of an agent.
fn idle_watch(coord: Arc<Coordinator>, socket: std::path::PathBuf) {
    let idle_limit = std::env::var(IDLE_EXIT_VAR)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(IDLE_EXIT);

    loop {
        std::thread::sleep(Duration::from_secs(1).min(idle_limit));

        // Decide and set the flag with one lock only.
        //
        // With two lock operations, a `Submit` request can arrive between them.
        // fairq would accept that job, write its record, give the id to the user,
        // and then stop. The job would never start, and `fairq wait` would block
        // with no end.
        // Stop when something replaced the fairq program file.
        //
        // A coordinator can operate for hours. During development, a new build
        // replaces the program file, and this process then holds the old code.
        // A stop when no job operates lets the next command start a coordinator
        // with the new program. No job is lost: the next command starts a new
        // coordinator, which reads the same job records.
        let replaced = paths::program_file_changed();

        let should_stop = {
            let mut state = coord.state.lock().unwrap();
            let active = state.count_state(|s| !s.is_terminal());
            let idle = active == 0 && (replaced || state.last_contact.elapsed() >= idle_limit);
            if idle {
                state.stop = true;
            }
            idle
        };

        if should_stop && replaced {
            log(
                "the fairq program file changed; this coordinator stops so that the next \
                 command starts one with the new program",
            );
        }

        if should_stop {
            log("the coordinator is idle and stops");
            // Open one connection, so the accept loop wakes and reads the flag.
            UnixStream::connect(&socket).ok();
            return;
        }
    }
}

/// Writes one line to the log file of the coordinator, which is its stdout. A write that fails
/// loses the line and ends nothing: `println!` panics then, also under the queue's lock (#166).
pub fn log(message: &str) {
    use std::io::Write as _;
    let mut out = std::io::stdout();
    let _ = writeln!(out, "[{}] {message}", sys::now_secs());
    let _ = out.flush();
}

/// Writes one line as `log` does, and says if it landed. It passes by the buffer of stdout, which
/// keeps a line that failed: a caller that tries again would then write it twice.
pub fn try_log(message: &str) -> bool {
    use std::io::Write as _;
    use std::os::fd::AsFd as _;
    let line = format!("[{}] {message}\n", sys::now_secs());
    std::io::stdout()
        .as_fd()
        .try_clone_to_owned()
        .and_then(|fd| std::fs::File::from(fd).write_all(line.as_bytes()))
        .is_ok()
}

/// Writes one line to stderr, which is the log file of a supervisor, with no time before it. A
/// write that fails loses the line and stops nothing, as in `log` (#166).
pub fn say(message: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "{message}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::JobSpec;

    /// A coordinator can stop and start again while a job operates. The
    /// supervisor of the job is then a child of the first process, and the
    /// chain of a command inside the job holds no coordinator. The chain must
    /// still read as "inside a job", or the pause of a job would get a
    /// session, and later "gone" with a command that is ready to run.
    #[test]
    fn a_chain_through_a_job_of_an_earlier_coordinator_is_inside_a_job() {
        let process = |pid: i32, ppid: i32, name: &str| crate::job::Ancestor {
            pid,
            ppid,
            start: Some(pid as u64),
            name: name.into(),
            cwd: None,
            terminal: false,
        };
        // The coordinator that started the job still operates.
        let fresh = [
            process(30, 20, "sh"),
            process(20, 10, "fairq"),
            process(10, 1, "fairq"),
        ];
        assert!(runs_inside_a_job(&fresh, 10, &[]));

        // A new coordinator, number 99: the supervisor hangs below pid 1, and
        // the record of the job names it.
        let after = [process(30, 20, "sh"), process(20, 1, "fairq")];
        assert!(!runs_inside_a_job(&after, 99, &[]), "the fault");
        assert!(runs_inside_a_job(&after, 99, &[(20, Some(20))]));
        assert!(runs_inside_a_job(&after, 99, &[(20, None)]));
        // A stranger took the number of a supervisor that stopped.
        assert!(!runs_inside_a_job(&after, 99, &[(20, Some(7))]));

        // A job of a DIFFERENT queue is a session like every other, whatever
        // the name of the process above it.
        assert!(!runs_inside_a_job(&after, 99, &[(55, Some(55))]));

        // The shell of a person holds no job.
        let person = [process(30, 20, "zsh"), process(20, 1, "tmux")];
        assert!(!runs_inside_a_job(&person, 99, &[(55, Some(55))]));
    }

    #[test]
    fn a_starting_record_with_no_job_process_returns_to_the_queue() {
        let spec = spec_with_key("unstarted");
        let mut status = JobStatus::new(&spec);
        status.state = JobState::Starting;
        status.started_at = Some(crate::sys::now_secs());
        status.error = Some("stale".into());
        status.assigned.insert(
            "gpu".into(),
            crate::job::Assignment {
                units: 1,
                devices: vec![0],
                size: None,
            },
        );
        status.forced = true;
        status.forced_reason = Some("too large".into());

        assert!(requeue_unstarted(&mut status, false));
        assert_eq!(status.state, JobState::Queued);
        assert_eq!(status.started_at, None);
        assert_eq!(status.supervisor_pid, None);
        assert_eq!(status.error, None);
        assert!(status.assigned.is_empty());
        assert!(!status.forced);
        assert_eq!(status.forced_reason, None);

        status.state = JobState::Running;
        assert!(!requeue_unstarted(&mut status, false));
        status.state = JobState::Starting;
        status.pid = Some(12345);
        assert!(!requeue_unstarted(&mut status, false));
        status.pid = None;
        assert!(
            !requeue_unstarted(&mut status, true),
            "a supervisor identity means that the spawn path began"
        );
    }

    /// Recovery must keep what the supervisor wrote after the first read (#85).
    #[test]
    fn the_record_on_disk_wins_over_the_stale_copy() {
        let dir = crate::testutil::temp_dir().join(format!("qx-final-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut stale = JobStatus::new(&spec_with_key("final"));
        stale.state = JobState::Starting;
        let found = latest_record(&dir, stale.clone());
        assert_eq!(
            (found.state, found.pid),
            (JobState::Starting, None),
            "no record"
        );
        for (state, pid) in [
            (JobState::Running, Some(4242)),
            (JobState::Completed, None),
            (JobState::Failed, None),
        ] {
            let mut disk = stale.clone();
            disk.state = state;
            disk.pid = pid;
            job::write_status(&dir, &disk).unwrap();
            let found = latest_record(&dir, stale.clone());
            assert_eq!((found.state, found.pid), (state, pid), "{state:?}");
        }
        // A record rewritten to name another job between recovery's two reads (#135).
        let mut other = stale.clone();
        other.id = uuid::Uuid::new_v4();
        other.state = JobState::Completed;
        job::write_status(&dir, &other).unwrap();
        let found = latest_record(&dir, stale.clone());
        assert_eq!(
            (found.id, found.state),
            (stale.id, JobState::Starting),
            "another job's record"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn startup_parses_and_fingerprints_the_same_config_value() {
        let read = ConfigFile::Text(b"[budget]\ncpu = \"1\"\n".to_vec(), None);
        let expected = config_fingerprint(&read);

        let (cfg, seen) = start_config(read).unwrap();

        assert_eq!(seen, expected);
        assert_eq!(cfg.budget.cpu, "1");
    }

    /// A cancel must leave no error text from an earlier attempt on the record.
    ///
    /// WHAT THIS TEST OBSERVES: the field, in the function that writes it. A
    /// job that waits again after a failed attempt carries the text of that
    /// attempt, and a cancel that keeps the text gives a record with the state
    /// `cancelled` and a sentence that says the job failed and starts again.
    ///
    /// WHAT IT DOES NOT OBSERVE: the way that a coordinator reaches that state.
    /// The supervisor writes `queued` with the text for about one second before
    /// it starts the attempt again, and a coordinator that recovers in that
    /// second reads both from the disk. A test cannot hold that window open, so
    /// this test makes the state instead of racing for it.
    #[test]
    fn a_cancel_leaves_no_error_text_from_an_earlier_attempt() {
        // The cancel writes the record first, so the job needs its directory. The state and the
        // config come from a directory of this test, not from the environment of its reader.
        let _lock = crate::testutil::env_lock();
        let home =
            crate::testutil::temp_dir().join(format!("fairq-cancel-{}", uuid::Uuid::new_v4()));
        let _var = crate::testutil::EnvVar::set("XDG_STATE_HOME", home.to_str().unwrap());
        let _cfg = crate::testutil::EnvVar::set("XDG_CONFIG_HOME", home.to_str().unwrap());
        let coord = Arc::new(Coordinator::new(Config::default(), 0, LookClocks::now()));
        let id = uuid::Uuid::new_v4();
        std::fs::create_dir_all(paths::job_dir(&id).unwrap()).unwrap();

        {
            let mut state = coord.state.lock().unwrap();
            let mut spec = spec_with_key("retried");
            spec.id = id;
            let mut status = JobStatus::new(&spec);
            status.state = JobState::Queued;
            // The exact text that the supervisor writes for a job that waits
            // again after a failed attempt.
            status.error = Some(String::from(
                "attempt 1 failed with the exit code 3; fairq starts the job again",
            ));
            state.jobs.insert(
                id,
                Job {
                    spec,
                    status: status.into(),
                    supervisor_pid: None,
                },
            );
            state.queue.push(id);
        }

        assert_eq!(
            cancel_queued(&coord, id, None),
            Ok(true),
            "a job that waits must cancel"
        );

        let state = coord.state.lock().unwrap();
        let status = &state.jobs.get(&id).unwrap().status;
        assert_eq!(status.state, JobState::Cancelled);
        assert!(
            status.error.is_none(),
            "a cancel that a person typed leaves no error on the record: {:?}",
            status.error
        );
        drop(state);
        std::fs::remove_dir_all(home).ok();
    }

    /// A cancel that did not happen must name the step that fits the state.
    ///
    /// The job that went back to the QUEUE is the case that matters. A message
    /// that names `fairq kill` for such a job sends the reader to a command that
    /// refuses it, and the reader then has no step that works.
    #[test]
    fn a_refused_cancel_names_the_step_for_the_state_of_the_job() {
        let id = uuid::Uuid::new_v4();

        let message = |state| match refusal_for_a_cancel(id, state) {
            Response::Error { message, .. } => message,
            other => panic!("a refusal must give an error, and it gave {other:?}"),
        };

        let queued = message(JobState::Queued);
        assert!(
            queued.contains("went back to the queue") && queued.contains("fairq cancel"),
            "a job that waits again takes the same command: {queued}"
        );
        assert!(
            !queued.contains("fairq kill"),
            "a job that waits has no process, so `fairq kill` refuses it: {queued}"
        );

        for state in [JobState::Starting, JobState::Running] {
            let text = message(state);
            assert!(
                text.contains("operates now") && text.contains("fairq kill"),
                "a job that operates takes `fairq kill`: {text}"
            );
        }

        let done = message(JobState::Completed);
        assert!(
            done.contains("completed") && !done.contains("fairq kill"),
            "a job that stopped names its state and no step: {done}"
        );
    }

    /// A file that a writer changed a moment ago is not a configuration.
    ///
    /// The rule cannot rest on the rate of the looks: a coordinator that
    /// carries 300 jobs takes more than a second between two turns, and two
    /// looks then land in two windows of a writer with the whole file between
    /// them unseen. The AGE of the file has no such window.
    #[test]
    fn a_file_that_a_writer_changed_a_moment_ago_is_not_taken() {
        let young = ConfigFile::Text(b"[budget]\ncpu = \"1\"\n".to_vec(), Some(Duration::ZERO));
        let mut state = State::for_a_test();
        let before = state.config_seen;

        // Every look gives the same young file, and no look may take it. Ten
        // turns cover any settle time that the coordinator uses.
        for _ in 0..10 {
            reload_config(&mut state, clone_of(&young));
        }
        assert_eq!(
            state.config_seen, before,
            "a file that is younger than the settle time must not become the configuration"
        );

        // The same content, once the file is old enough. ONE look is enough:
        // the file itself proves that it held this content.
        //
        // Fork (issue #17): the settle time must also PASS for the
        // coordinator. A file seen young cannot be old an instant later
        // unless the wall clock stepped, so the age is bounded by the
        // monotonic time since that look.
        time_passes(&mut state, CONFIG_SETTLE * 2);
        let old = ConfigFile::Text(b"[budget]\ncpu = \"1\"\n".to_vec(), Some(CONFIG_SETTLE * 2));
        reload_config(&mut state, clone_of(&old));
        assert_ne!(
            state.config_seen, before,
            "a file that settled must become the configuration"
        );
    }

    /// The fault of issue #64, in the shape that it really had.
    ///
    /// Two looks give the SAME half-written file, and `CONFIG_SETTLE` of wall
    /// time passes between them, because the coordinator was busy and the
    /// whole file between the two writes was never seen. The older test takes
    /// that file. The age refuses it.
    #[test]
    fn two_looks_at_one_young_file_far_apart_still_do_not_take_it() {
        let young = ConfigFile::Text(b"[budget]\ncpu = \"1\"\n".to_vec(), Some(Duration::ZERO));
        let mut state = State::for_a_test();
        let before = state.config_seen;

        reload_config(&mut state, clone_of(&young));
        // The coordinator did not look again for longer than the settle time.
        if let Some((_, since)) = &mut state.config_settling {
            *since = Instant::now() - CONFIG_SETTLE * 2;
        }
        reload_config(&mut state, clone_of(&young));

        assert_eq!(
            state.config_seen, before,
            "a file that a writer touched a moment ago must not become the configuration, \
             whatever time passed between two looks"
        );
        // The user must be able to see why the new values did not arrive.
        assert!(
            state.config_error.is_some(),
            "fairq must say that it waits for a writer"
        );
    }

    /// A system that gives no time for a file leaves the older test alone.
    #[test]
    fn a_file_with_no_time_still_settles_by_its_content() {
        let file = ConfigFile::Text(b"[budget]\ncpu = \"1\"\n".to_vec(), None);
        let mut state = State::for_a_test();
        let before = state.config_seen;

        reload_config(&mut state, clone_of(&file));
        // The first look starts the wait, and the settle time has not passed.
        assert_eq!(state.config_seen, before);
        if let Some((_, since)) = &mut state.config_settling {
            *since = Instant::now() - CONFIG_SETTLE * 2;
        }
        reload_config(&mut state, clone_of(&file));
        assert_ne!(
            state.config_seen, before,
            "a file with no time must still reach the coordinator"
        );
    }

    /// A forward step of the wall clock must not make a file that just
    /// changed look settled (issue #17).
    ///
    /// The age of a file is wall-clock time minus its mtime. WSL2 measured
    /// forward steps of 450ms and 407ms within three minutes of a busy build,
    /// and the coordinator then took a half file that had been at the path
    /// 302ms because its age read 732ms. Here the coordinator saw one content
    /// a moment ago, and the next look gives OTHER content with an age of a
    /// minute: the content cannot be older than the look that did not see it.
    #[test]
    fn a_clock_step_does_not_settle_a_file_that_just_changed() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));
        let taken = state.config_seen;
        assert_eq!(
            taken,
            config_fingerprint(&whole),
            "an old file is the configuration"
        );

        // The very next look: different bytes, and an age that a clock step
        // made a minute long.
        let half = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\n".to_vec(),
            Some(Duration::from_secs(60)),
        );
        reload_config(&mut state, clone_of(&half));
        assert_eq!(
            state.config_seen, taken,
            "content that the last look did not see cannot have settled, whatever its age says"
        );
    }

    /// A coordinator that STALLS past the settle time while the wall clock
    /// steps forward: the gap since the last look is then large, so it does
    /// not bound the age. The step in that window comes off the wall age,
    /// and that keeps the half file out.
    #[test]
    fn a_stall_and_a_clock_step_together_do_not_settle_a_new_file() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));
        let taken = state.config_seen;

        // The last look was 2s ago by the monotonic clock, and the wall clock
        // moved 600ms more than that: a stall and a step in one window.
        let last = state.config_last_look.as_mut().unwrap();
        last.mono = Instant::now() - Duration::from_secs(2);
        last.wall = std::time::SystemTime::now() - Duration::from_millis(2600);

        // A half file that is really 150ms old, and reads 750ms.
        let half = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\n".to_vec(),
            Some(Duration::from_millis(750)),
        );
        reload_config(&mut state, clone_of(&half));
        assert_eq!(
            state.config_seen, taken,
            "the step must come off the wall age, even after a stall"
        );
    }

    /// The bounds must not cost a busy coordinator its single look: a file
    /// that really settled while the coordinator did not look, with no clock
    /// step, is taken at once.
    #[test]
    fn a_file_that_settled_during_a_stall_is_taken_on_one_look() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));

        let last = state.config_last_look.as_mut().unwrap();
        last.mono = Instant::now() - Duration::from_secs(2);
        last.wall = std::time::SystemTime::now() - Duration::from_secs(2);

        let next = ConfigFile::Text(
            b"[budget]\ncpu = \"3\"\n".to_vec(),
            Some(Duration::from_secs(1)),
        );
        reload_config(&mut state, clone_of(&next));
        assert_eq!(
            state.config_seen,
            config_fingerprint(&next),
            "a file that settled while the coordinator was busy is taken on one look"
        );
    }

    /// Moves every time the coordinator recorded back by `d`, on both clocks:
    /// `d` passes with no clock step.
    fn time_passes(state: &mut State, d: Duration) {
        if let Some(look) = state.config_last_look.as_mut() {
            look.mono -= d;
            look.wall -= d;
        }
        if let Some((_, since)) = state.config_settling.as_mut() {
            *since -= d;
        }
    }

    /// A LARGE forward step must not hold a change back for its length. A
    /// 10-minute clock correction, or a laptop that slept 10 minutes (the
    /// monotonic clock stops in a suspend on Linux, and the wall clock does
    /// not), gives a step of 10 minutes. A file written after it must still
    /// settle by the monotonic clock, in about the settle time.
    #[test]
    fn a_large_clock_step_does_not_hold_a_change_for_its_length() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));

        // The last look was 1s ago by the monotonic clock, and the wall clock
        // moved 10 minutes more than that.
        let last = state.config_last_look.as_mut().unwrap();
        last.mono = Instant::now() - Duration::from_secs(1);
        last.wall = std::time::SystemTime::now() - Duration::from_secs(601);

        // A change written after the step: its wall age is true.
        let next = |age| ConfigFile::Text(b"[budget]\ncpu = \"3\"\n".to_vec(), Some(age));
        reload_config(&mut state, next(Duration::from_millis(100)));
        assert_ne!(state.config_seen, config_fingerprint(&next(Duration::ZERO)));

        // The settle time and a little more pass, with no further step.
        time_passes(&mut state, CONFIG_SETTLE + Duration::from_millis(100));
        reload_config(&mut state, next(Duration::from_millis(700)));
        assert_eq!(
            state.config_seen,
            config_fingerprint(&next(Duration::ZERO)),
            "a change after a large step must settle in about the settle time, not the step"
        );
    }

    /// A step AFTER the content was first seen must not age it: it comes off
    /// the wall age of that look, and the bound carried from the last look
    /// plus the monotonic gap keeps the file young. It matters after a
    /// stall, when the gap before the first look is large.
    #[test]
    fn a_clock_step_after_the_first_look_does_not_age_the_file() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));
        let taken = state.config_seen;

        // A stall of 2s with no step, then the half file is first seen.
        time_passes(&mut state, Duration::from_secs(2));
        let half = |age| ConfigFile::Text(b"[budget]\ncpu = \"2\"\n".to_vec(), Some(age));
        reload_config(&mut state, half(Duration::from_millis(100)));
        assert_eq!(state.config_seen, taken);

        // 100ms pass, and the wall clock steps 600ms forward: the file is
        // really 200ms old and reads 800ms.
        time_passes(&mut state, Duration::from_millis(100));
        state.config_last_look.as_mut().unwrap().wall -= Duration::from_millis(600);
        reload_config(&mut state, half(Duration::from_millis(800)));
        assert_eq!(
            state.config_seen, taken,
            "a step after the first look must not age the file"
        );
    }

    /// Sets up a coordinator that took the whole file, then stalled 2s while
    /// the wall clock stepped `step` forward, so the next look sees content
    /// first with a step of `step` in the window before it.
    fn after_a_stall_with_a_step(step: Duration) -> State {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));
        time_passes(&mut state, Duration::from_secs(2));
        state.config_last_look.as_mut().unwrap().wall -= step;
        state
    }

    fn half_file(age: Duration) -> ConfigFile {
        ConfigFile::Text(b"[budget]\ncpu = \"2\"\n".to_vec(), Some(age))
    }

    /// THE KNOWN LIMIT OF ISSUE #64 MUST NOT GET WORSE. A writer that puts
    /// a half file down again and again, a coordinator that looks 600ms
    /// apart, and a clock step in the window: every look gives the same half
    /// content, and every half file is young by its own wall age. The old
    /// code refused it on that age. The new code must refuse it too, and
    /// never take a file that the wall age alone would have refused.
    #[test]
    fn a_young_wall_age_is_never_overruled() {
        let mut state = after_a_stall_with_a_step(Duration::from_millis(100));
        let taken = state.config_seen;

        reload_config(&mut state, half_file(Duration::from_millis(200)));
        time_passes(&mut state, Duration::from_millis(600));
        reload_config(&mut state, half_file(Duration::from_millis(200)));
        assert_eq!(
            state.config_seen, taken,
            "a file whose wall age says young must not be taken, as the old code did not"
        );
    }

    /// A step of ANY size in the window comes off the wall age, and no more.
    /// A file that the age less the step still proves settled is taken on
    /// one look; one that it proves young is not.
    #[test]
    fn a_step_of_any_size_comes_off_the_wall_age_and_no_more() {
        for step in [
            Duration::from_millis(49),
            Duration::from_millis(51),
            Duration::from_millis(400),
        ] {
            // Settled: the age less the step is still over the settle time.
            let mut state = after_a_stall_with_a_step(step);
            let age = CONFIG_SETTLE + step + Duration::from_millis(20);
            reload_config(&mut state, half_file(age));
            assert_eq!(
                state.config_seen,
                config_fingerprint(&half_file(Duration::ZERO)),
                "after a step of {step:?}, a file of age {age:?} has settled"
            );

            // Young: the age less the step is under it.
            let mut state = after_a_stall_with_a_step(step);
            let taken = state.config_seen;
            let age = CONFIG_SETTLE + step - Duration::from_millis(20);
            reload_config(&mut state, half_file(age));
            assert_eq!(
                state.config_seen, taken,
                "after a step of {step:?}, a file of age {age:?} is young"
            );
        }
    }

    /// A file seen at many quick looks settles as the monotonic time adds up
    /// across them: the bound is carried from look to look, so no single gap
    /// has to reach the settle time.
    #[test]
    fn a_file_settles_over_many_quick_looks() {
        let mut state = State::for_a_test();
        let before = state.config_seen;
        let file = |age| ConfigFile::Text(b"[budget]\ncpu = \"1\"\n".to_vec(), Some(age));
        reload_config(&mut state, file(Duration::ZERO));
        for i in 1..=10u32 {
            time_passes(&mut state, Duration::from_millis(100));
            reload_config(&mut state, file(Duration::from_millis(100) * i));
        }
        assert_ne!(
            state.config_seen, before,
            "ten looks 100ms apart add up past the settle time"
        );
    }

    /// The clocks of a look are the clocks of its READ, which the scheduler
    /// takes before it waits for the mutex. A step that the read's clocks
    /// show must count, whatever the time is when the lock is taken.
    #[test]
    fn a_look_uses_the_clocks_of_its_read() {
        let whole = ConfigFile::Text(
            b"[budget]
cpu = \"2\"
mem = \"1GB\"
"
            .to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        let read_then = LookClocks {
            mono: Instant::now() - Duration::from_secs(1),
            wall: std::time::SystemTime::now() - Duration::from_secs(1),
        };
        reload_config_at(&mut state, clone_of(&whole), read_then);
        let taken = state.config_seen;

        // The next read: 1s later on the monotonic clock, and the wall
        // clock 600ms further. Measured at the lock instead, there is no step.
        let read_now = LookClocks {
            mono: read_then.mono + Duration::from_secs(1),
            wall: read_then.wall + Duration::from_millis(1600),
        };
        reload_config_at(&mut state, half_file(Duration::from_millis(750)), read_now);
        assert_eq!(
            state.config_seen, taken,
            "the step that the read's clocks show must count"
        );
    }

    /// Startup records the clocks of ITS read as the first look, not a time
    /// taken later, after the lock, the socket and the pruning.
    #[test]
    fn the_first_look_has_the_clocks_of_the_start_read() {
        let read_at = LookClocks {
            mono: Instant::now() - Duration::from_secs(3),
            wall: std::time::SystemTime::now() - Duration::from_secs(3),
        };
        let coord = Coordinator::new(Config::default(), 7, read_at);
        let state = coord.state.lock().unwrap();
        let first = state.config_last_look.expect("startup is the first look");
        assert_eq!(first.fingerprint, 7);
        assert_eq!(first.mono, read_at.mono);
        assert_eq!(first.wall, read_at.wall);
    }

    /// THE SAME BYTES ARE NOT THE SAME FILE. A writer can put the same half
    /// file down again between two looks (half, whole, half), so content
    /// that matches the last look may be a new file. With a step in that gap
    /// the wall age is inflated, and the carried bound is no bound for a
    /// file that may be new: the step must come off the wall age. Traced on WSL2
    /// (issue #17): looks 500ms apart, a half file seen young at 283ms, the
    /// next look the same bytes with raw age 603ms after a 425ms step, and
    /// the coordinator took it; the file was about 180ms old.
    #[test]
    fn the_same_bytes_after_a_large_step_are_not_carried() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));
        let taken = state.config_seen;

        // The half file is first seen 500ms later, 283ms old.
        time_passes(&mut state, CONFIG_SETTLE);
        reload_config(&mut state, half_file(Duration::from_millis(283)));
        assert_eq!(state.config_seen, taken);

        // 500ms later: the same bytes (a new half file), and the wall clock
        // stepped 425ms forward in the gap, so the raw age reads 603ms.
        time_passes(&mut state, CONFIG_SETTLE);
        state.config_last_look.as_mut().unwrap().wall -= Duration::from_millis(425);
        reload_config(&mut state, half_file(Duration::from_millis(603)));
        assert_eq!(
            state.config_seen, taken,
            "the same bytes after a large step may be a new file and must not be carried"
        );
    }

    /// A clock that steps at EVERY look must not hold a change for ever. A
    /// VM whose wall clock gains 60ms in each 100ms window still applies a
    /// change once it has been seen unchanged for about the settle time.
    #[test]
    fn a_clock_that_steps_at_every_look_still_settles_a_change() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));

        // A new file, written at the start, read every 100ms of monotonic
        // time; the wall clock gains 60ms more in every window.
        let mut wall_age = Duration::ZERO;
        let file = |age| ConfigFile::Text(b"[budget]\ncpu = \"3\"\n".to_vec(), Some(age));
        for _ in 0..12 {
            time_passes(&mut state, Duration::from_millis(100));
            state.config_last_look.as_mut().unwrap().wall -= Duration::from_millis(60);
            wall_age += Duration::from_millis(160);
            reload_config(&mut state, file(wall_age));
        }
        assert_eq!(
            state.config_seen,
            config_fingerprint(&file(Duration::ZERO)),
            "1.2s of looks with a step in each must still settle the change"
        );
    }

    /// Content that the last look did not see is no older than the time
    /// since that look, whatever its mtime says. A file with an old mtime
    /// moved into place (`cp -p`, a temp file renamed in) is new at the path.
    /// It waits the settle time from the look before it, not more, not less.
    #[test]
    fn new_content_is_no_older_than_the_time_since_the_last_look() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));
        let taken = state.config_seen;

        // 300ms later, with no clock step: other content with an mtime of 2s.
        time_passes(&mut state, Duration::from_millis(300));
        reload_config(&mut state, half_file(Duration::from_secs(2)));
        assert_eq!(
            state.config_seen, taken,
            "content seen for the first time 300ms after the last look is at most 300ms old"
        );

        // 300ms more: 600ms since the last look that did not see it.
        time_passes(&mut state, Duration::from_millis(300));
        reload_config(&mut state, half_file(Duration::from_millis(2300)));
        assert_eq!(
            state.config_seen,
            config_fingerprint(&half_file(Duration::ZERO)),
            "and it settles once the settle time has passed"
        );
    }

    /// A BACKWARD step counts as no step. The wall time since the last look
    /// is then less than the monotonic time, and a bound that read that as a
    /// large step would treat a settled file as one it cannot place, and hold
    /// it. A file that settled during the gap must still be taken at once.
    #[test]
    fn a_backward_clock_step_counts_as_no_step() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));

        // The wall clock went back 10 minutes since the last look, 1s ago.
        let last = state.config_last_look.as_mut().unwrap();
        last.mono = Instant::now() - Duration::from_secs(1);
        last.wall = std::time::SystemTime::now() + Duration::from_secs(599);

        // A file 600ms old, written during that 1s gap, has settled.
        reload_config(&mut state, half_file(Duration::from_millis(600)));
        assert_eq!(
            state.config_seen,
            config_fingerprint(&half_file(Duration::ZERO)),
            "a backward step must count as no step"
        );
    }

    /// A REWRITE of the same bytes after a step must settle from the rewrite,
    /// and not wait for the length of the step. An editor that saves twice,
    /// a format-on-save, or a sync tool that touches the file after a wake
    /// gives the same content a new mtime after the step.
    #[test]
    fn a_rewrite_after_a_step_settles_from_the_rewrite() {
        let whole = ConfigFile::Text(
            b"[budget]\ncpu = \"2\"\nmem = \"1GB\"\n".to_vec(),
            Some(CONFIG_SETTLE * 4),
        );
        let mut state = State::for_a_test();
        reload_config(&mut state, clone_of(&whole));
        let taken = state.config_seen;

        // B is first seen young.
        time_passes(&mut state, CONFIG_SETTLE);
        reload_config(&mut state, half_file(Duration::from_millis(490)));
        assert_eq!(state.config_seen, taken);

        // A suspend: the wall clock steps 10 minutes, the monotonic one not.
        state.config_last_look.as_mut().unwrap().wall -= Duration::from_secs(600);

        // On the wake, B is written again with the same bytes.
        reload_config(&mut state, half_file(Duration::from_millis(100)));
        assert_eq!(state.config_seen, taken, "the rewrite is young");

        // The settle time passes with no further step.
        time_passes(&mut state, CONFIG_SETTLE + Duration::from_millis(100));
        reload_config(&mut state, half_file(Duration::from_millis(700)));
        assert_eq!(
            state.config_seen,
            config_fingerprint(&half_file(Duration::ZERO)),
            "a rewrite after a step must settle in about the settle time, not the step"
        );
    }

    /// An age that cannot be computed is never settled. A wall clock that
    /// went BACK gives a file a time in the future, so `read_config_file`
    /// gives no age, and no number of quick looks may take that file: only
    /// the monotonic wait of the older test can.
    #[test]
    fn a_file_with_no_age_is_not_settled_by_quick_looks() {
        let file = ConfigFile::Text(b"[budget]\ncpu = \"1\"\n".to_vec(), None);
        let mut state = State::for_a_test();
        let before = state.config_seen;
        for _ in 0..10 {
            reload_config(&mut state, clone_of(&file));
        }
        assert_eq!(
            state.config_seen, before,
            "a file whose age cannot be computed must not settle on quick looks"
        );
    }

    fn clone_of(file: &ConfigFile) -> ConfigFile {
        match file {
            ConfigFile::Text(bytes, age) => ConfigFile::Text(bytes.clone(), *age),
            ConfigFile::Missing => ConfigFile::Missing,
            ConfigFile::NotRegular => ConfigFile::NotRegular,
            ConfigFile::Unreadable(_) => ConfigFile::NotRegular,
        }
    }

    fn spec_with_key(key: &str) -> JobSpec {
        JobSpec {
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
            dedupe_key: Some(key.to_string()),
            dedupe_window: 0,
            learn_key: None,
            submitted_at: 0,
        }
    }

    fn empty_state() -> State {
        State::for_a_test()
    }

    /// Puts one job with a key in the state, and gives its id.
    fn add(
        state: &mut State,
        key: &str,
        job_state: JobState,
        finished_at: Option<u64>,
    ) -> uuid::Uuid {
        let spec = spec_with_key(key);
        let id = spec.id;
        let mut status = JobStatus::new(&spec);
        status.state = job_state;
        status.finished_at = finished_at;
        state.insert_job(Job {
            spec,
            status: status.into(),
            supervisor_pid: None,
        });
        state.dedupe.insert(key.to_string(), id);
        id
    }

    /// The rules of a dedupe key must not change when the job that holds the
    /// key leaves the map that the scheduler reads. A job with no entry in
    /// that map reads as "a submission in progress", which holds the key for
    /// ever.
    #[test]
    fn a_job_that_left_the_memory_keeps_the_rules_of_its_key() {
        let now = sys::now_secs();
        let mut state = empty_state();
        let done = add(&mut state, "k", JobState::Completed, Some(now - 10));
        state.publish_changes();
        state.retire_stopped(&[done]);
        assert!(state.jobs.is_empty() && state.stopped.contains_key(&done));

        assert_eq!(
            state.dedupe_holder("k", 0),
            None,
            "no window: the key is free"
        );
        assert_eq!(
            state.dedupe_holder("k", 3600),
            Some(done),
            "inside the window"
        );
        assert_eq!(state.dedupe_holder("k", 5), None, "after the window");
    }

    /// Only a job that stopped leaves the map, and the index still finds it.
    #[test]
    fn only_a_job_that_stopped_leaves_the_map_and_a_name_still_finds_it() {
        let mut state = empty_state();
        let waits = add(&mut state, "a", JobState::Queued, None);
        let done = add(&mut state, "b", JobState::Failed, Some(1));
        state.publish_changes();
        assert_eq!(
            state.retiring,
            vec![done],
            "the stream names the job that stopped"
        );

        state.retire_stopped(&[waits, done]);
        assert!(
            state.jobs.contains_key(&waits),
            "a job that waits must stay"
        );
        assert!(!state.jobs.contains_key(&done));

        // Both jobs carry the name `t`, from `spec_with_key`.
        let name = state.jobs[&waits].status.name.clone();
        let found = state.candidates(&name);
        assert_eq!(found.len(), 2, "the index must give the job in each map");
        let by_id = state.candidates(&done.to_string()[..8]);
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].state, JobState::Failed);

        // A second report must not name the job again: it is not in the map.
        state.retiring.clear();
        state.publish_changes();
        assert!(state.retiring.is_empty());

        assert_eq!(state.forget_job(done), Some(JobState::Failed));
        assert!(state.candidates(&done.to_string()).is_empty());
        assert!(state.known(done).is_none());
    }

    /// A reader that holds the pointer of a record keeps the record of its
    /// moment, and a change after that does not reach it.
    #[test]
    fn a_shared_record_does_not_change_under_its_reader() {
        let mut state = empty_state();
        let id = add(&mut state, "k", JobState::Queued, None);
        let seen = state.jobs[&id].status.share();
        state.jobs.get_mut(&id).unwrap().status.state = JobState::Running;
        assert_eq!(seen.state, JobState::Queued);
        assert_eq!(state.jobs[&id].status.state, JobState::Running);
    }

    /// A key holds the job that waits or operates. This is the rule that stops
    /// a second copy of a four-hour run.
    #[test]
    fn a_key_holds_a_job_that_waits_or_operates() {
        for job_state in [JobState::Queued, JobState::Starting, JobState::Running] {
            let mut state = empty_state();
            let id = add(&mut state, "build:/x", job_state, None);
            assert_eq!(
                state.dedupe_holder("build:/x", 0),
                Some(id),
                "a job in the state `{job_state}` must hold its key"
            );
        }
    }

    /// A key that is free gives nothing. A different key gives nothing also: a
    /// key must name the work AND the place, and two places must not meet.
    #[test]
    fn a_key_with_no_job_is_free() {
        let mut state = empty_state();
        add(&mut state, "build:/x", JobState::Running, None);
        assert_eq!(state.dedupe_holder("build:/y", 0), None);
        assert_eq!(state.dedupe_holder("", 0), None);
    }

    /// A job that stopped frees its key.
    ///
    /// A key that held a job for ever would give an agent the id of a job of
    /// yesterday, and that answer would look like a success.
    #[test]
    fn a_job_that_stopped_frees_its_key() {
        for job_state in [
            JobState::Completed,
            JobState::Failed,
            JobState::Killed,
            JobState::Timeout,
            JobState::Oom,
            JobState::Cancelled,
            JobState::Skipped,
        ] {
            let mut state = empty_state();
            add(&mut state, "build:/x", job_state, Some(sys::now_secs()));
            assert_eq!(
                state.dedupe_holder("build:/x", 0),
                None,
                "a job in the state `{job_state}` must free its key"
            );
        }
    }

    /// The window keeps the key of a job that SUCCEEDED, and of no other job.
    ///
    /// A window that held the key of a job that failed would be dangerous: the
    /// one remedy for a failure is another run, and the option would stop it.
    #[test]
    fn the_window_keeps_the_key_of_a_job_that_succeeded_only() {
        let now = sys::now_secs();

        let mut state = empty_state();
        let id = add(&mut state, "k", JobState::Completed, Some(now));
        assert_eq!(state.dedupe_holder("k", 3600), Some(id));

        // A job that succeeded before the window gives the key back.
        let mut state = empty_state();
        add(&mut state, "k", JobState::Completed, Some(now - 7200));
        assert_eq!(state.dedupe_holder("k", 3600), None);

        // A job that failed inside the window gives the key back.
        for job_state in [JobState::Failed, JobState::Timeout, JobState::Oom] {
            let mut state = empty_state();
            add(&mut state, "k", job_state, Some(now));
            assert_eq!(
                state.dedupe_holder("k", 3600),
                None,
                "a job in the state `{job_state}` must free its key inside the window"
            );
        }
    }

    /// The key goes AT the end of the window, and not one second after it.
    ///
    /// This is the edge of the rule, and the only place where a window of this
    /// shape goes wrong. `<` and `<=` differ for one whole second, and a caller
    /// that met that second would be given the job of the earlier run.
    ///
    /// The test reads the clock twice and repeats if the second changed while
    /// it worked. The elapsed time is then EXACTLY the window, with no race and
    /// no wait. An end-to-end test of this edge has to wait for a whole second
    /// and can be pushed past it by the load of the machine; this one cannot.
    #[test]
    fn a_key_goes_at_the_end_of_the_window_and_not_after_it() {
        const WINDOW: u64 = 600;

        for _ in 0..100 {
            let now = sys::now_secs();
            let mut state = empty_state();
            add(&mut state, "k", JobState::Completed, Some(now - WINDOW));
            let answer = state.dedupe_holder("k", WINDOW);
            // Repeat if the clock moved on while the test worked. The elapsed
            // time was then not the window, and the answer says nothing.
            if sys::now_secs() != now {
                continue;
            }
            assert_eq!(
                answer, None,
                "a job that succeeded exactly one window ago must give the key back"
            );

            // One second inside the window, the key stays. The two together
            // pin the comparison from both sides.
            let mut state = empty_state();
            let id = add(&mut state, "k", JobState::Completed, Some(now - WINDOW + 1));
            let answer = state.dedupe_holder("k", WINDOW);
            if sys::now_secs() != now {
                continue;
            }
            assert_eq!(
                answer,
                Some(id),
                "a job that succeeded inside the window must keep the key"
            );
            return;
        }
        panic!("the clock moved on every attempt, so the edge was never tested");
    }

    /// The hold on an id ends when its job enters the memory, and the key it held names the job.
    /// No command shows the set of held ids, so this test reads it.
    #[test]
    fn a_job_that_enters_the_memory_frees_the_hold_on_its_id() {
        let mut state = empty_state();
        let spec = spec_with_key("k");
        let id = spec.id;
        state.submitting.insert(id, Some("k".into()));
        assert!(state
            .id_in_use(id)
            .is_some_and(|why| why.contains("in progress")));
        let status = JobStatus::new(&spec);
        state.insert_job(Job {
            spec,
            status: status.into(),
            supervisor_pid: None,
        });
        assert!(state.submitting.is_empty());
        assert_eq!(state.dedupe.get("k"), Some(&id));
        assert!(state
            .id_in_use(id)
            .is_some_and(|why| why.contains("the state `queued`")));
    }

    /// A submission that holds the key writes its record after it takes the
    /// key. A second submission in that moment must find the key TAKEN.
    ///
    /// Without this rule, two submissions in the same moment would both start a
    /// job, which is the fault that the key removes.
    #[test]
    fn a_key_that_a_submission_reserved_is_taken_before_the_record_exists() {
        let mut state = empty_state();
        let done = add(&mut state, "k", JobState::Completed, Some(sys::now_secs()));
        let id = uuid::Uuid::new_v4();
        state.submitting.insert(id, Some("k".into()));
        assert_eq!(state.dedupe_holder("k", 0), Some(id));
        assert_eq!(state.dedupe_holder("k", 3600), Some(id));

        // The submission made no job (#188): the earlier job still has the key.
        release_submission(&mut state, id);
        assert_eq!(state.dedupe_holder("k", 0), None);
        assert_eq!(state.dedupe_holder("k", 3600), Some(done));

        // An entry that names no job still reads as held.
        state.dedupe.insert("gone".into(), id);
        assert_eq!(state.dedupe_holder("gone", 0), Some(id));
    }

    /// `fairq clean` of the earlier job while a submission holds the key frees the entry, so a
    /// submission that then fails leaves no key that names a job with no record (#188).
    #[test]
    fn a_clean_under_a_held_key_leaves_no_entry_when_the_submission_fails() {
        let mut state = empty_state();
        let done = add(&mut state, "k", JobState::Completed, Some(sys::now_secs()));
        let id = uuid::Uuid::new_v4();
        state.submitting.insert(id, Some("k".into()));
        state.forget_job(done);
        release_dedupe(&mut state, done);
        assert_eq!(state.dedupe_holder("k", 3600), Some(id));
        release_submission(&mut state, id);
        assert!(state.dedupe.is_empty());
        assert_eq!(state.dedupe_holder("k", 3600), None);
    }

    /// The record and the key go together. A key that named a job with no
    /// record would give an id that `fairq status` cannot answer.
    #[test]
    fn the_key_goes_when_the_record_goes() {
        let mut state = empty_state();
        let id = add(&mut state, "k", JobState::Completed, Some(sys::now_secs()));
        state.jobs.remove(&id);
        release_dedupe(&mut state, id);
        assert!(state.dedupe.is_empty());
        assert_eq!(state.dedupe_holder("k", 3600), None);
    }

    /// Ends the hold of the spec's id by putting its job in the memory, in `job_state`.
    fn insert_held(state: &mut State, spec: JobSpec, job_state: JobState, finished: Option<u64>) {
        let mut status = JobStatus::new(&spec);
        status.state = job_state;
        status.finished_at = finished;
        state.insert_job(Job {
            spec,
            status: status.into(),
            supervisor_pid: None,
        });
    }

    /// A waiter gets its holder's job after another submission under the key took the key's
    /// entry, and after that job left `jobs` for `stopped` (#190).
    #[test]
    fn a_waiter_gets_the_job_of_its_holder_after_another_submission_took_the_key() {
        let mut state = empty_state();
        let spec = spec_with_key("k");
        let holder = spec.id;
        state.submitting.insert(holder, Some("k".into()));
        assert_eq!(state.key_wait_turn("k", None), KeyTurn::Wait(holder));
        let ten_back = sys::now_secs() - 10;
        insert_held(&mut state, spec, JobState::Completed, Some(ten_back));
        assert_eq!(state.dedupe_holder("k", 0), None);

        // A later submission passes the zero window and takes the key's entry.
        let later = spec_with_key("k");
        let taker = later.id;
        state.submitting.insert(taker, Some("k".into()));
        insert_held(&mut state, later, JobState::Queued, None);
        assert_eq!(state.dedupe_holder("k", 0), Some(taker));
        assert_eq!(
            state.key_wait_turn("k", Some(holder)),
            KeyTurn::Answer(holder)
        );
        assert_eq!(state.key_wait_turn("k", None), KeyTurn::Free);

        state.publish_changes();
        state.retire_stopped(&[holder]);
        assert!(state.stopped.contains_key(&holder) && !state.jobs.contains_key(&holder));
        assert_eq!(
            state.key_wait_turn("k", Some(holder)),
            KeyTurn::Answer(holder)
        );
    }

    /// A waiter is not given its failed holder's id when that id names no job, or a job made
    /// under another key (#190).
    #[test]
    fn a_waiter_is_not_given_its_failed_holders_id_under_another_key() {
        let mut state = empty_state();
        let holder = uuid::Uuid::new_v4();
        state.submitting.insert(holder, Some("k".into()));
        assert_eq!(state.key_wait_turn("k", None), KeyTurn::Wait(holder));
        release_submission(&mut state, holder);
        assert_eq!(state.key_wait_turn("k", Some(holder)), KeyTurn::Free);

        let mut spec = spec_with_key("other");
        spec.id = holder;
        state.submitting.insert(holder, Some("other".into()));
        insert_held(&mut state, spec, JobState::Queued, None);
        assert_eq!(state.key_wait_turn("k", Some(holder)), KeyTurn::Free);
        // The job is known and only its key differs, so the `Free` above is the key compare.
        assert_eq!(
            state.key_wait_turn("other", Some(holder)),
            KeyTurn::Answer(holder)
        );
    }
}
