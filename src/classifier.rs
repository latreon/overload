#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Protection {
    Killable,
    Protected,
}

/// Names of macOS system processes that must never be killed: doing so
/// crashes the session, the login screen, audio, Spotlight, the keychain, or
/// directory/security services. Matched exactly against the process name.
const PROTECTED_NAMES: &[&str] = &[
    "WindowServer",
    "kernel_task",
    "launchd",
    "loginwindow",
    "WindowManager",
    "coreaudiod",
    "mds",
    "mds_stores",
    "cfprefsd",
    "opendirectoryd",
    "securityd",
    "syspolicyd",
    "trustd",
    "notifyd",
    "distnoted",
    "configd",
    "powerd",
    "UserEventAgent",
    "ControlCenter",
];

pub fn classify(name: &str, pid: u32) -> Protection {
    if pid < 100 || pid == std::process::id() {
        return Protection::Protected;
    }
    if PROTECTED_NAMES.contains(&name) {
        return Protection::Protected;
    }
    Protection::Killable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protects_known_system_names() {
        for name in [
            "WindowServer",
            "kernel_task",
            "launchd",
            "loginwindow",
            "WindowManager",
            "coreaudiod",
            "mds",
            "mds_stores",
            "ControlCenter",
        ] {
            assert_eq!(classify(name, 5000), Protection::Protected, "{name}");
        }
    }

    #[test]
    fn protects_own_pid() {
        assert_eq!(
            classify("overload", std::process::id()),
            Protection::Protected
        );
    }

    #[test]
    fn protects_low_pids() {
        assert_eq!(classify("anything", 1), Protection::Protected);
        assert_eq!(classify("anything", 99), Protection::Protected);
    }

    #[test]
    fn allows_normal_user_process() {
        assert_eq!(classify("python", 8981), Protection::Killable);
        assert_eq!(
            classify("Google Chrome for Testing", 8360),
            Protection::Killable
        );
    }

    #[test]
    fn pid_100_is_killable() {
        assert_eq!(classify("python", 100), Protection::Killable);
    }
}
