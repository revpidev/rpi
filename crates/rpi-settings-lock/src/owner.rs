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

/// Whether `pid` names a live process: `kill(pid, 0)` on Unix (EPERM counts
/// as alive), `OpenProcess` on Windows (`ERROR_INVALID_PARAMETER` means the
/// pid is gone, `ERROR_ACCESS_DENIED` means it exists but is not ours).
/// The OS lease lock is the authoritative liveness proof for every lease
/// that has one; this only protects writers from legacy leases without
/// one, which would otherwise never be reclaimed after a crash.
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
    #[cfg(windows)]
    {
        // A live process owned by another user answers ERROR_ACCESS_DENIED;
        // that is "alive". Every other failure is "no such process": on the
        // Windows runners a pid that cannot exist does not report the
        // documented ERROR_INVALID_PARAMETER (rc.5 Windows run 47752309350
        // failed the dead-owner test under that rule), and treating those
        // as "alive" left the legacy lease of a crashed writer behind
        // forever — the Windows half of KI-27. The OS lease lock, not this
        // probe, is the liveness proof for every lease that has one.
        match open_process_error(pid) {
            None | Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED) => true,
            Some(_) => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

/// `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` on `pid`: `None` when
/// the handle was obtained (and closed again), `Some(error)` otherwise.
#[cfg(windows)]
fn open_process_error(pid: u64) -> Option<u32> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    if pid > u32::MAX as u64 {
        return Some(u32::MAX);
    }
    // SAFETY: plain Win32 calls with documented semantics; the handle
    // returned on success is closed again at once.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
    if !handle.is_null() {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
        return None;
    }
    // SAFETY: `GetLastError` reads the calling thread's last error.
    Some(unsafe { GetLastError() })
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

    /// A pid that cannot exist is dead on Windows too. The message carries
    /// the raw `OpenProcess` error so the record shows which code the
    /// platform reports (not the documented ERROR_INVALID_PARAMETER, 87 —
    /// see the note in `pid_alive`).
    #[cfg(windows)]
    #[test]
    fn a_pid_that_cannot_exist_is_dead_on_windows() {
        assert!(!pid_alive(0));
        assert!(
            !pid_alive(4_000_000_000),
            "OpenProcess error for a non-existent pid: {:?}",
            open_process_error(4_000_000_000)
        );
        assert!(pid_alive(std::process::id() as u64));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_start_time_of_this_process_is_readable() {
        assert!(process_start(std::process::id() as u64).is_some());
    }
}
