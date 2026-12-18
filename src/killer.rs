use crate::classifier::{classify, Protection};
use nix::sys::signal::{kill as nix_kill, Signal};
use nix::unistd::Pid;
use std::time::Duration;
use sysinfo::{
    Pid as SysPid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, RefreshKind, System,
};

#[derive(Debug, PartialEq, Eq)]
pub enum KillError {
    Protected,
    PermissionDenied,
    NotFound,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveProc {
    pub pid: u32,
    pub name: String,
    pub start_time: u64,
    pub is_zombie: bool,
}

/// Query the OS for the current identity and state of `pid`.
pub fn probe_live_proc(pid: u32) -> Option<LiveProc> {
    let mut sys = System::new_with_specifics(RefreshKind::nothing());
    let spid = SysPid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[spid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    let proc_ref = sys.process(spid)?;
    Some(LiveProc {
        pid,
        name: proc_ref.name().to_string_lossy().into_owned(),
        start_time: proc_ref.start_time(),
        is_zombie: proc_ref.status() == ProcessStatus::Zombie,
    })
}

/// Returns true if the process exists and is not already a zombie.
pub fn is_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let eperm = match nix_kill(Pid::from_raw(raw), None) {
        Ok(()) => false,
        Err(nix::errno::Errno::EPERM) => true,
        Err(_) => return false,
    };
    match probe_live_proc(pid) {
        Some(live) => !live.is_zombie,
        None => eperm,
    }
}

/// Pure decision helper for deferred `SIGKILL` escalation.
/// Rejects dead/zombie processes, protected live names/pids, and recycled PIDs
/// whose OS `start_time` changed since `SIGTERM` was sent.
pub fn should_sigkill_live(expected_start_time: Option<u64>, live: Option<&LiveProc>) -> bool {
    let Some(proc_info) = live else {
        return false;
    };
    if proc_info.is_zombie {
        return false;
    }
    if classify(&proc_info.name, proc_info.pid) != Protection::Killable {
        return false;
    }
    if let Some(expected) = expected_start_time {
        if proc_info.start_time != expected {
            return false;
        }
    }
    true
}

/// Live OS check called before deferred `SIGKILL` to guard against PID reuse.
pub fn should_sigkill(pid: u32, expected_start_time: Option<u64>) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if nix_kill(Pid::from_raw(raw), None).is_err() {
        return false;
    }
    let live = probe_live_proc(pid);
    should_sigkill_live(expected_start_time, live.as_ref())
}

/// Send SIGTERM; if still alive after 2s, send SIGKILL. Refuses protected pids.
pub fn kill(pid: u32, name: &str) -> Result<(), KillError> {
    if classify(name, pid) == Protection::Protected {
        return Err(KillError::Protected);
    }

    let before = probe_live_proc(pid);
    if let Some(ref live) = before {
        if classify(&live.name, pid) == Protection::Protected {
            return Err(KillError::Protected);
        }
        if live.is_zombie {
            return Err(KillError::NotFound);
        }
    }
    let expected_start_time = before.map(|p| p.start_time);

    let raw = i32::try_from(pid).map_err(|_| KillError::Other)?;
    let target = Pid::from_raw(raw);
    match nix_kill(target, Signal::SIGTERM) {
        Ok(()) => {}
        Err(nix::errno::Errno::ESRCH) => return Err(KillError::NotFound),
        Err(nix::errno::Errno::EPERM) => return Err(KillError::PermissionDenied),
        Err(_) => return Err(KillError::Other),
    }

    // Escalate in the background so the UI never blocks. Re-queries live OS
    // process metadata after 2s so recycled PIDs or zombies are never SIGKILLed.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        if should_sigkill(pid, expected_start_time) {
            let _ = nix_kill(target, Signal::SIGKILL);
        }
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::wait::{waitpid, WaitPidFlag};
    use std::process::Command;
    use std::thread::sleep;

    // --- should_sigkill pure & live logic tests ---

    #[test]
    fn should_sigkill_false_for_protected_name() {
        let launchd = LiveProc {
            pid: 5000,
            name: "launchd".to_string(),
            start_time: 100,
            is_zombie: false,
        };
        let kernel = LiveProc {
            pid: 5000,
            name: "kernel_task".to_string(),
            start_time: 100,
            is_zombie: false,
        };
        assert!(!should_sigkill_live(Some(100), Some(&launchd)));
        assert!(!should_sigkill_live(Some(100), Some(&kernel)));
    }

    #[test]
    fn should_sigkill_false_when_start_time_changed_on_pid_reuse() {
        let recycled = LiveProc {
            pid: 5000,
            name: "innocent_worker".to_string(),
            start_time: 1002,
            is_zombie: false,
        };
        assert!(!should_sigkill_live(Some(1000), Some(&recycled)));
        assert!(should_sigkill_live(Some(1002), Some(&recycled)));
    }

    #[test]
    fn should_sigkill_false_for_zombie() {
        let zombie = LiveProc {
            pid: 5000,
            name: "node".to_string(),
            start_time: 1000,
            is_zombie: true,
        };
        assert!(!should_sigkill_live(Some(1000), Some(&zombie)));
    }

    #[test]
    fn should_sigkill_false_for_dead_pid() {
        assert!(!should_sigkill(999_999, None));
    }

    #[test]
    fn should_sigkill_false_for_low_pid_regardless_of_name() {
        let low = LiveProc {
            pid: 1,
            name: "sleep".to_string(),
            start_time: 100,
            is_zombie: false,
        };
        assert!(!should_sigkill_live(Some(100), Some(&low)));
        assert!(!should_sigkill(1, None));
    }

    fn spawn_sleeper() -> u32 {
        Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep")
            .id()
    }

    /// Reap a child so it leaves zombie state and signal-0 returns ESRCH.
    fn reap(pid: u32) {
        let _ = waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::WNOHANG));
        sleep(Duration::from_millis(50));
        let _ = waitpid(Pid::from_raw(pid as i32), None);
    }

    #[test]
    fn is_alive_false_for_unreaped_zombie_child() {
        let pid = spawn_sleeper();
        assert!(is_alive(pid), "sleeper should start alive");
        nix_kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
        // Wait briefly for kernel to mark child as zombie WITHOUT reaping it yet.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline && is_alive(pid) {
            sleep(Duration::from_millis(25));
        }
        assert!(
            !is_alive(pid),
            "unreaped zombie child must not be reported alive"
        );
        reap(pid);
    }

    #[test]
    fn is_alive_true_for_running_then_false_after_kill() {
        let pid = spawn_sleeper();
        assert!(is_alive(pid), "sleeper should be alive");
        nix_kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
        sleep(Duration::from_millis(300));
        reap(pid);
        assert!(!is_alive(pid), "sleeper should be dead after SIGKILL");
    }

    #[test]
    fn kill_refuses_protected() {
        assert_eq!(kill(1, "launchd"), Err(KillError::Protected));
        assert_eq!(
            kill(std::process::id(), "spoofed_name"),
            Err(KillError::Protected)
        );
    }

    #[test]
    fn kill_terminates_killable_process() {
        let pid = spawn_sleeper();
        assert_eq!(kill(pid, "sleep"), Ok(()));
        sleep(Duration::from_millis(500));
        reap(pid);
        assert!(!is_alive(pid), "sleeper should be terminated by SIGTERM");
    }

    #[test]
    fn kill_not_found_for_dead_pid() {
        let pid = spawn_sleeper();
        nix_kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
        sleep(Duration::from_millis(300));
        reap(pid);
        assert_eq!(kill(999_999, "ghost"), Err(KillError::NotFound));
    }
}
