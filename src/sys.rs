// Modified by the local-resource-coordinator fork, 2026-10-05: the memory and clock bodies moved to src/os/ unchanged; these functions forward to them (R1 of docs/fork/PORT_PLAN.md).
// Modified by the local-resource-coordinator fork, 2026-10-06: R2a of docs/fork/PORT_PLAN.md, the process identity in src/os/unix.rs.
// Modified by the local-resource-coordinator fork, 2026-10-06: R2b of docs/fork/PORT_PLAN.md, the process inspection in src/os/.
// Modified by the local-resource-coordinator fork, 2026-10-06: R4 of docs/fork/PORT_PLAN.md, stdin_is_terminal and terminal_size in src/os/unix.rs.
// Modified by the local-resource-coordinator fork, 2026-11-02: process_is_zombie forwards to src/os/; a zombie is not an own live process (issue #85).
// Modified by the local-resource-coordinator fork, 2026-11-02: a zombie group leader is no live job; zombie_group_leader forwards to src/os/ (issue #97).
// Modified by the local-resource-coordinator fork, 2026-11-03: group_members and process_uids forward to src/os/ (issue #115).
// Modified by the local-resource-coordinator fork, 2026-11-03: the two forwarders lose their lint expectation, since the fix calls them; pid_namespace_identity forwards to src/os/ (issue #115).
// Modified by the local-resource-coordinator fork, 2026-11-18: the program is named fairq (issue #28).
// Modified by the local-resource-coordinator fork, 2026-12-24: the test module is last, as clippy 1.101 asks; no item changed.
// Modified by the local-resource-coordinator fork, 2026-12-27: a test for the start and the group of a zombie group leader (issue #173).
//! This module reads the machine capacity and the current machine load.
//! It also holds the process functions that fairq needs.
//!
//! Each function has a Linux version and a macOS version. If a load measurement
//! is not available, the function gives a safe default value. It does not give
//! an error. A measurement that fairq cannot read must not stop a job.

use std::time::{SystemTime, UNIX_EPOCH};

/// Gives the number of cores that this machine can use.
pub fn cpu_count() -> u64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1)
}

pub fn total_memory() -> u64 {
    crate::os::total_memory()
}

pub fn available_memory() -> u64 {
    crate::os::available_memory()
}

#[cfg(target_os = "linux")]
pub fn memory_pressure() -> Option<f64> {
    crate::os::memory_pressure()
}

#[cfg(not(target_os = "linux"))]
pub fn memory_pressure() -> Option<f64> {
    None
}

pub fn boot_id() -> String {
    crate::os::boot_id()
}

pub fn boot_time_secs() -> Option<u64> {
    crate::os::boot_time_secs()
}

pub fn pid_alive(pid: i32) -> bool {
    crate::os::pid_alive(pid)
}

pub fn job_pid_alive(pid: i32) -> bool {
    crate::os::job_pid_alive(pid)
}

pub fn own_pid_alive(pid: i32) -> bool {
    crate::os::own_pid_alive(pid)
}

pub fn process_is_zombie(pid: i32) -> bool {
    crate::os::process_is_zombie(pid)
}

pub fn zombie_group_leader(pid: i32) -> bool {
    crate::os::zombie_group_leader(pid)
}

pub fn same_process_start(pid: i32, recorded: Option<u64>) -> bool {
    crate::os::same_process_start(pid, recorded)
}

pub fn process_start_token(pid: i32) -> Option<u64> {
    crate::os::process_start_token(pid)
}

pub fn process_uids(pid: i32) -> Option<(u32, u32)> {
    crate::os::process_uids(pid)
}

pub fn group_members(pgid: i32) -> Option<Vec<i32>> {
    crate::os::group_members(pgid)
}

pub fn pid_namespace() -> Option<String> {
    crate::os::pid_namespace()
}

pub fn pid_namespace_identity() -> Option<(String, u64)> {
    crate::os::pid_namespace_identity()
}

/// What fairq reads about one process for the chain of a submission.
pub struct ProcessInfo {
    pub ppid: i32,
    pub start: Option<u64>,
    /// The name of the program, as the system gives it.
    pub name: String,
    pub cwd: Option<String>,
    pub terminal: bool,
}

pub fn process_info(pid: i32) -> Option<ProcessInfo> {
    crate::os::process_info(pid)
}

pub fn submitter_chain() -> Vec<crate::job::Ancestor> {
    crate::os::submitter_chain()
}

pub fn chain_from(pid: i32) -> Vec<crate::job::Ancestor> {
    crate::os::chain_from(pid)
}

/// Gives the process id at the other end of a socket, as THIS machine
/// numbers it.
///
/// The kernel wrote this number when the caller connected, so a caller cannot
/// choose it, and a caller in a container gets the number that the machine of
/// the coordinator gives it. `None` says that the system gave no number, or
/// gave 0: a process that this pid namespace cannot see.
pub fn peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<i32> {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    let pid = {
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        unsafe { cred.assume_init() }.pid
    };
    #[cfg(target_os = "macos")]
    let pid = {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        pid
    };
    (pid > 0).then_some(pid)
}

pub fn process_exe(pid: i32) -> Option<std::path::PathBuf> {
    crate::os::process_exe(pid)
}

/// Gives the number of seconds after the Unix epoch.
///
/// fairq writes each time value as an integer. A reader can then compare the
/// times in a status file without a date library.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The resources that one process group uses now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GroupUsage {
    /// The memory of every process of the group, in bytes.
    pub rss: u64,
    /// The CPU time of every process of the group, in seconds.
    pub cpu_secs: f64,
    /// The number of processes in the group.
    pub processes: usize,
}

pub fn group_usage(pgid: i32) -> GroupUsage {
    crate::os::group_usage(pgid)
}

pub fn stamp_text(epoch_secs: u64) -> String {
    crate::os::stamp_text(epoch_secs)
}

pub fn near_stamp_text(epoch_secs: u64, now: u64) -> String {
    crate::os::near_stamp_text(epoch_secs, now)
}

pub fn rfc3339(epoch_secs: u64) -> String {
    crate::os::rfc3339(epoch_secs)
}

pub fn clock_text(epoch_secs: u64) -> String {
    crate::os::clock_text(epoch_secs)
}

pub fn stdin_is_terminal() -> bool {
    crate::os::stdin_is_terminal()
}

pub fn terminal_size() -> Option<(usize, usize)> {
    crate::os::terminal_size()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_capacity_is_plausible() {
        assert!(cpu_count() >= 1);
        let total = total_memory();
        assert!(total > 0, "total memory probe returned zero");
        assert!(
            available_memory() <= total,
            "available memory exceeds total"
        );
    }

    #[test]
    fn pressure_is_a_percentage_when_reported() {
        if let Some(p) = memory_pressure() {
            assert!((0.0..=100.0).contains(&p), "pressure {p} out of range");
        }
    }

    #[test]
    fn liveness_check_agrees_about_this_process() {
        assert!(pid_alive(std::process::id() as i32));
        assert!(!pid_alive(-1));
        // For kill(2), the pid 0 means the current process group. fairq must not
        // accept 0 as the pid of a live job.
        assert!(!pid_alive(0));
    }

    #[test]
    fn a_process_that_does_not_lead_its_group_is_not_a_job() {
        // The test process runs inside the group of the test runner, so it is
        // alive and it is not a group leader — exactly the shape of a stranger
        // that took the number of a job.
        let me = std::process::id() as i32;
        if unsafe { libc::getpgid(me) } != me {
            assert!(pid_alive(me));
            assert!(!job_pid_alive(me));
        }
        // A group leader is a job candidate. Make one, and let it wait.
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("starting a group leader");
        let pid = child.id() as i32;
        assert!(job_pid_alive(pid));
        // After the process stops, the number is not a job.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let mut child = child;
        child.wait().ok();
        assert!(!job_pid_alive(pid));
        assert!(!job_pid_alive(-1));
        assert!(!job_pid_alive(0));
    }

    #[test]
    fn the_start_token_names_one_start_of_a_process() {
        let me = std::process::id() as i32;
        let token = process_start_token(me);
        assert!(token.is_some(), "no start token for the test process");
        // The value is stable across two reads of one process.
        assert_eq!(token, process_start_token(me));
        assert!(process_start_token(-1).is_none());
        assert!(process_start_token(0).is_none());

        // A record without a value loses the test only; a record with a value
        // demands that exact value.
        assert!(same_process_start(me, None));
        assert!(same_process_start(me, token));
        assert!(!same_process_start(me, token.map(|t| t + 1)));
        // A process that shows no start time is not proven to be the recorded
        // one. The pid -1 has none, and the answer for a recorded value must
        // be no, not yes.
        assert!(!same_process_start(-1, Some(42)));
        assert!(same_process_start(-1, None));
    }

    #[test]
    fn a_process_of_another_user_is_never_the_supervisor() {
        let me = std::process::id() as i32;
        assert!(own_pid_alive(me));
        assert!(!own_pid_alive(-1));
        assert!(!own_pid_alive(0));
        // The init process belongs to root. `pid_alive` counts the permission
        // refusal as alive, which is correct for a peer of another user;
        // `own_pid_alive` must not, because the supervisor is always this
        // user. (As root there is no refusal, so the test would test nothing.)
        if unsafe { libc::getuid() } != 0 {
            assert!(pid_alive(1));
            assert!(!own_pid_alive(1));
        }
    }

    /// A child that ended and is not collected yet is a zombie, and no live supervisor (#85).
    #[test]
    #[cfg(target_os = "linux")]
    fn a_zombie_is_not_an_own_live_process() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        let state = || {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            stat.rsplit_once(')').unwrap().1.trim_start().chars().next()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state() != Some('Z') && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (zombie, signalled, alive) =
            (state(), unsafe { libc::kill(pid, 0) }, own_pid_alive(pid));
        child.wait().unwrap();
        assert_eq!(zombie, Some('Z'), "the child must be a zombie");
        assert_eq!(signalled, 0, "kill(pid, 0) succeeds on a zombie");
        assert!(!alive, "a zombie is not alive");
    }

    /// `process_is_zombie` sees an uncollected child, and not a running one (#85).
    #[test]
    fn process_is_zombie_sees_an_ended_child_only() {
        let mut running = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = running.id() as i32;
        let (zombie, alive) = (process_is_zombie(pid), own_pid_alive(pid));
        running.kill().unwrap();
        running.wait().unwrap();
        assert!(!zombie && alive, "a running process is no zombie");

        let mut ended = std::process::Command::new("true").spawn().unwrap();
        let pid = ended.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !process_is_zombie(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (zombie, alive) = (process_is_zombie(pid), own_pid_alive(pid));
        ended.wait().unwrap();
        assert!(zombie, "an ended child that is not collected is a zombie");
        assert!(!alive, "a zombie is not alive");
        assert!(!process_is_zombie(-1) && !process_is_zombie(0));
    }

    /// A group leader that ended and is not collected yet is no live job (#97).
    #[test]
    fn a_zombie_group_leader_is_not_a_live_job() {
        use std::os::unix::process::CommandExt;
        let mut ended = std::process::Command::new("true")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = ended.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !process_is_zombie(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (zombie, leads, alive, reserved) = (
            process_is_zombie(pid),
            unsafe { libc::getpgid(pid) } == pid,
            job_pid_alive(pid),
            zombie_group_leader(pid),
        );
        ended.wait().unwrap();
        assert!(zombie, "an ended child that is not collected is a zombie");
        // Linux keeps the group of a zombie; without that, this test tests nothing there.
        #[cfg(target_os = "linux")]
        {
            assert!(leads, "a zombie keeps its process group");
            assert!(reserved, "a zombie that leads its group reserves it");
        }
        let _ = (leads, reserved);
        assert!(!alive, "a zombie is not a live job");
        assert!(!zombie_group_leader(-1) && !zombie_group_leader(0));
    }

    /// A zombie that leads its group shows the start and the group that it had while it ran: a
    /// kill, reap and recovery signal what it left only then (#173).
    #[test]
    fn a_zombie_group_leader_keeps_its_start_and_its_group() {
        use std::os::unix::process::CommandExt;
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & read end"])
            .process_group(0)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = leader.id() as i32;
        let ran = process_start_token(pid);
        drop(leader.stdin.take());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !process_is_zombie(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let said = |rc: i32| match rc {
            -1 => std::io::Error::last_os_error().to_string(),
            rc => rc.to_string(),
        };
        let (zombie, ended) = (process_is_zombie(pid), process_start_token(pid));
        let reserved = zombie_group_leader(pid);
        #[cfg(target_os = "macos")]
        let shown = unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let to = (&raw mut info).cast();
            let rc = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 1, to, size);
            let start = info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec;
            let (status, group) = (info.pbi_status, info.pbi_pgid);
            format!("{rc} of {size} bytes, status {status}, group {group}, start {start}")
        };
        #[cfg(not(target_os = "macos"))]
        let shown = "not asked";
        let facts = format!(
            "pid {pid}, zombie {zombie}, start {ran:?} then {ended:?}, reserved {reserved}, \
             getpgid {}, kill 0 {}, killpg 0 {}, members {:?}, info with arg 1: {shown}, \
             killpg KILL {}",
            said(unsafe { libc::getpgid(pid) }),
            said(unsafe { libc::kill(pid, 0) }),
            said(unsafe { libc::killpg(pid, 0) }),
            group_members(pid),
            said(unsafe { libc::killpg(pid, libc::SIGKILL) }),
        );
        leader.wait().unwrap();
        assert!(ran.is_some() && zombie, "{facts}");
        assert!(ended == ran && reserved, "{facts}");
    }

    #[test]
    fn group_members_lists_the_group_of_a_child() {
        use std::os::unix::process::CommandExt;
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & sleep 30 & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = leader.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut members = group_members(pgid);
        while members.as_ref().map_or(0, Vec::len) < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            members = group_members(pgid);
        }
        let in_group: Vec<bool> = members
            .iter()
            .flatten()
            .map(|&m| unsafe { libc::getpgid(m) } == pgid)
            .collect();
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
        leader.wait().unwrap();
        let members = members.expect("the group of a child can be listed");
        assert_eq!(
            members.len(),
            3,
            "the leader and its two children: {members:?}"
        );
        assert!(
            members.contains(&pgid),
            "the leader is a member: {members:?}"
        );
        assert!(!members.contains(&(std::process::id() as i32)));
        assert!(in_group.iter().all(|&b| b), "every member is in the group");
        assert!(group_members(-1).is_none() && group_members(0).is_none());
    }

    /// Linux puts the command name, which may hold any bytes, in `/proc/<pid>/stat`.
    #[cfg(target_os = "linux")]
    #[test]
    fn group_members_lists_a_member_whose_name_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::process::CommandExt;
        let sleep = ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
            .expect("a sleep program");
        let dir =
            crate::testutil::temp_dir().join(format!("fairq-not-utf8-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join(std::ffi::OsStr::from_bytes(b"sl\xffep"));
        std::os::unix::fs::symlink(sleep, &link).unwrap();
        let mut child = std::process::Command::new(&link)
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let named = || std::fs::read(format!("/proc/{pid}/comm")).is_ok_and(|c| c.contains(&0xff));
        while !named() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (was_named, members) = (named(), group_members(pid));
        child.kill().ok();
        child.wait().unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            was_named,
            "the child runs under the name with the 0xff byte"
        );
        assert_eq!(
            members,
            Some(vec![pid]),
            "a member with that name is listed"
        );
    }

    #[test]
    fn process_uids_of_a_child_are_this_process_uids() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let uids = process_uids(child.id() as i32);
        child.kill().ok();
        child.wait().unwrap();
        let mine = unsafe { (libc::getuid(), libc::geteuid()) };
        assert_eq!(uids, Some(mine), "a child keeps the uids of its parent");
        assert!(process_uids(-1).is_none() && process_uids(0).is_none());
    }
}
