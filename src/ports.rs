//! Listening-TCP-port discovery via `lsof`.
//!
//! Used both to annotate the process list with the ports each process listens
//! on, and to drive the `--port` / `--kill-port` command-line helpers.

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Absolute path to `lsof` on macOS. Hardcoded (rather than resolved via
/// `PATH`) so a poisoned `PATH` can't trick us into running a rogue binary
/// whose output we then feed straight into process-killing.
const LSOF_PATH: &str = "/usr/sbin/lsof";

/// Hard cap on how long we wait for `lsof`. `lsof` is a notorious hang
/// offender (stale NFS/FUSE mounts, slow name resolution); without a timeout a
/// single stall would freeze the whole TUI on every refresh tick.
const LSOF_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub pid: u32,
    pub command: String,
    pub port: u16,
}

/// Extract the port from an lsof address field such as `*:3000`,
/// `127.0.0.1:8080`, or `[::1]:5432`.
fn port_from_addr(addr: &str) -> Option<u16> {
    // LISTEN sockets have no "->peer" part, but guard against it anyway.
    let local = addr.split("->").next().unwrap_or(addr);
    local.rsplit(':').next()?.parse().ok()
}

/// Parse `lsof -F pcn` output into one [`Listener`] per (pid, port).
///
/// Records are field-per-line: `p<pid>`, `c<command>`, `f<fd>`, `n<addr>`.
/// A `p` line starts a new process; each `n` line is one listening address.
pub fn parse_lsof(out: &str) -> Vec<Listener> {
    let mut listeners = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pid = 0u32;
    let mut command = String::new();

    for line in out.lines() {
        let Some(tag) = line.chars().next() else {
            continue;
        };
        let val = &line[1..];
        match tag {
            'p' => pid = val.parse().unwrap_or(0),
            'c' => command = val.to_string(),
            'n' => {
                if let Some(port) = port_from_addr(val) {
                    if seen.insert((pid, port)) {
                        listeners.push(Listener {
                            pid,
                            command: command.clone(),
                            port,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    listeners
}

/// Run a binary with a hard timeout, draining stdout/stderr concurrently and
/// explicitly killing + reaping the child on timeout so hung mounts never leak
/// orphaned `lsof` processes.
fn run_cmd_bounded(bin: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout_pipe = child.stdout.take()?;
    let mut stderr_pipe = child.stderr.take()?;

    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_reader.join();
                    let _ = err_reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return None;
            }
        }
    };

    let stdout = out_reader.join().ok()?;
    let stderr = err_reader.join().ok()?;
    // `lsof` exits 1 with empty stderr when no sockets match; non-empty stderr
    // with empty stdout indicates an actual `lsof` failure.
    if !status.success() && !stderr.is_empty() && stdout.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&stdout).into_owned())
}

fn run_lsof(args: &[&str]) -> Option<String> {
    run_cmd_bounded(LSOF_PATH, args, LSOF_TIMEOUT)
}

/// True if `port` cannot be bound on localhost/unspecified because another
/// socket already holds it (detects root/other-user listeners invisible to
/// unprivileged `lsof`).
pub fn is_port_bound_locally(port: u16) -> bool {
    let v4_loop = TcpListener::bind((Ipv4Addr::LOCALHOST, port));
    let v4_any = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port));
    let v6_loop = TcpListener::bind((Ipv6Addr::LOCALHOST, port));
    let v6_any = TcpListener::bind((Ipv6Addr::UNSPECIFIED, port));
    [v4_loop, v4_any, v6_loop, v6_any]
        .into_iter()
        .any(|res| matches!(res, Err(ref e) if e.kind() == ErrorKind::AddrInUse))
}

fn try_ports_by_pid() -> Option<HashMap<u32, Vec<u16>>> {
    let out = run_lsof(&["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"])?;
    let mut map: HashMap<u32, Vec<u16>> = HashMap::new();
    for listener in parse_lsof(&out) {
        map.entry(listener.pid).or_default().push(listener.port);
    }
    for list in map.values_mut() {
        list.sort_unstable();
    }
    Some(map)
}

/// Map of pid → sorted listening ports for every listening TCP socket.
pub fn ports_by_pid() -> HashMap<u32, Vec<u16>> {
    try_ports_by_pid().unwrap_or_default()
}

/// Non-blocking background `lsof` poller for the TUI: runs at most one `lsof`
/// child at a time so slow or hung mounts never stall keyboard input.
pub struct PortWatcher {
    latest: Arc<Mutex<HashMap<u32, Vec<u16>>>>,
    trigger: mpsc::SyncSender<()>,
}

impl PortWatcher {
    pub fn new() -> Self {
        let latest = Arc::new(Mutex::new(HashMap::new()));
        let worker_latest = Arc::clone(&latest);
        let (trigger, rx) = mpsc::sync_channel::<()>(1);
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                if let Some(map) = try_ports_by_pid() {
                    if let Ok(mut guard) = worker_latest.lock() {
                        *guard = map;
                    }
                }
            }
        });
        let _ = trigger.try_send(());
        PortWatcher { latest, trigger }
    }

    /// Return the most recent port map immediately and trigger a background refresh.
    pub fn latest_and_refresh(&self) -> HashMap<u32, Vec<u16>> {
        let snapshot = self.latest.lock().map(|g| g.clone()).unwrap_or_default();
        let _ = self.trigger.try_send(());
        snapshot
    }
}

/// Processes listening on a specific TCP port.
/// `None` when `lsof` failed or timed out, so "no answer" is not read as "nothing listens".
pub fn on_port(port: u16) -> Option<Vec<Listener>> {
    let arg = format!("-iTCP:{port}");
    run_lsof(&["-nP", &arg, "-sTCP:LISTEN", "-Fpcn"]).map(|out| parse_lsof(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pid_command_and_port() {
        let out = "p1234\ncnode\nf10\nn*:3000\n";
        let l = parse_lsof(out);
        assert_eq!(
            l,
            vec![Listener {
                pid: 1234,
                command: "node".into(),
                port: 3000
            }]
        );
    }

    #[test]
    fn handles_multiple_ports_and_processes() {
        let out = "p1\ncnode\nf3\nn*:3000\nf4\nn127.0.0.1:8080\np2\ncpostgres\nf5\nn[::1]:5432\n";
        let l = parse_lsof(out);
        assert_eq!(l.len(), 3);
        assert!(l.contains(&Listener {
            pid: 1,
            command: "node".into(),
            port: 3000
        }));
        assert!(l.contains(&Listener {
            pid: 1,
            command: "node".into(),
            port: 8080
        }));
        assert!(l.contains(&Listener {
            pid: 2,
            command: "postgres".into(),
            port: 5432
        }));
    }

    #[test]
    fn dedupes_repeated_pid_port_pairs() {
        // lsof prints the same listening socket once per fd (IPv4/IPv6).
        let out = "p596\ncrapportd\nf10\nn*:54801\nf11\nn*:54801\n";
        let l = parse_lsof(out);
        assert_eq!(
            l,
            vec![Listener {
                pid: 596,
                command: "rapportd".into(),
                port: 54801
            }]
        );
    }

    #[test]
    fn ignores_unparseable_addresses() {
        let out = "p1\ncweird\nf3\nn*:notaport\n";
        assert!(parse_lsof(out).is_empty());
    }

    #[test]
    fn bounded_runner_kills_hung_child_and_returns_none() {
        let started = Instant::now();
        let res = run_cmd_bounded("/bin/sleep", &["10"], Duration::from_millis(60));
        assert_eq!(res, None);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "hung child must be killed promptly"
        );
    }

    #[test]
    fn bounded_runner_distinguishes_empty_match_from_stderr_failure() {
        // Exit 1 with empty stderr (lsof "nothing listening") → Some("")
        let empty = run_cmd_bounded("/bin/sh", &["-c", "exit 1"], Duration::from_secs(1));
        assert_eq!(empty, Some(String::new()));

        // Exit 1 with stderr and no stdout → None
        let failed = run_cmd_bounded(
            "/bin/sh",
            &["-c", "echo 'fatal error' >&2; exit 1"],
            Duration::from_secs(1),
        );
        assert_eq!(failed, None);
    }

    #[test]
    fn detects_locally_bound_tcp_port() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(is_port_bound_locally(port));
        drop(listener);
    }
}
