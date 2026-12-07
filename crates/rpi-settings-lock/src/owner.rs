//! The lease owner's identity and liveness: the local hostname, whether a
//! pid is alive, and the process start time that tells a reused pid from the
//! recorded owner. Every writer of the protocol resolves these the same way
//! (KI-27): the hostname a writer records in `owner.json` must be the one
//! the other writers compute for this host, or each of them classifies the
//! other's lease as foreign and never reclaims it after a crash.

/// The kernel hostname, with `/etc/hostname` and `$HOSTNAME` as fallbacks;
/// `COMPUTERNAME` on Windows. Empty when nothing is known — a writer then
/// records an empty owner hostname, which every writer treats as "not
/// provably mine, never evicted" rather than as a licence to evict.
pub fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // SAFETY: `gethostname` writes at most `buffer.len()` bytes and does
        // not retain the pointer (POSIX). A truncated name is not
        // NUL-terminated on Linux, hence the explicit length bound.
        if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
            let end = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            let name = String::from_utf8_lossy(&buffer[..end]).trim().to_owned();
            if !name.is_empty() {
                return name;
            }
        }
        if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
            let name = name.trim();
            if !name.is_empty() {
                return name.to_owned();
            }
        }
        std::env::var("HOSTNAME").unwrap_or_default()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

/// Whether `pid` names a live process. `kill(pid, 0)` is an existence and
/// permission probe on Unix (EPERM counts as alive); on other platforms the
/// answer is "unknown, assume alive" — the OS lease lock is the
/// authoritative liveness proof there, this only protects writers from
/// legacy leases without one.
pub(crate) fn pid_alive(pid: u64) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 performs only an existence/permission check.
        let result = unsafe { libc::kill(pid as i32, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The start time of `pid` (field 22 of `/proc/<pid>/stat`), `None` where
/// there is no procfs or the process is gone. A live pid whose recorded
/// start differs is a reused pid: the original owner is dead.
pub(crate) fn process_start(pid: u64) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        raw.rsplit(')')
            .next()?
            .split_whitespace()
            .nth(19)?
            .parse()
            .ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KI-27: the resolver returns the kernel hostname — the identity every
    /// writer records — wherever the kernel has one.
    #[cfg(unix)]
    #[test]
    fn hostname_is_the_kernel_hostname() {
        let mut buffer = [0u8; 256];
        assert_eq!(
            unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) },
            0
        );
        let end = buffer
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(buffer.len());
        let kernel = String::from_utf8_lossy(&buffer[..end]).trim().to_owned();
        if kernel.is_empty() {
            // A host without a kernel hostname falls through to the file.
            return;
        }
        assert_eq!(hostname(), kernel);
    }

    #[test]
    fn this_process_is_alive_and_pid_zero_is_not() {
        assert!(pid_alive(std::process::id() as u64));
        assert!(!pid_alive(0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_start_time_of_this_process_is_readable() {
        assert!(process_start(std::process::id() as u64).is_some());
    }
}
