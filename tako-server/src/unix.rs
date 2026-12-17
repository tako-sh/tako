use std::ffi::CString;
use std::io;
#[cfg(not(target_os = "linux"))]
use std::os::unix::ffi::OsStrExt;
#[cfg(not(target_os = "linux"))]
use std::path::Path;
use std::time::Duration;

pub(crate) fn is_root() -> bool {
    effective_uid() == 0
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and returns the effective user id
    // for the current process.
    unsafe { libc::geteuid() as u32 }
}

pub(crate) fn lookup_user_ids(name: &str) -> io::Result<Option<(u32, u32)>> {
    let name = CString::new(name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "user name contains interior NUL byte",
        )
    })?;
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buf = vec![0u8; passwd_buffer_size()];

    loop {
        // SAFETY: name is a valid NUL-terminated C string. entry points to
        // writable passwd storage, buf is a writable byte buffer of length
        // buf.len(), and result points to writable pointer storage. getpwnam_r
        // initializes entry before setting result to it.
        let rc = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                entry.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };

        if rc == 0 {
            if result.is_null() {
                return Ok(None);
            }
            // SAFETY: getpwnam_r returned success and result points at entry.
            let entry = unsafe { entry.assume_init() };
            return Ok(Some((entry.pw_uid, entry.pw_gid)));
        }

        if rc == libc::ERANGE {
            buf.resize(buf.len() * 2, 0);
            continue;
        }

        return Err(io::Error::from_raw_os_error(rc));
    }
}

pub(crate) fn lookup_group_id(name: &str) -> io::Result<Option<u32>> {
    let name = CString::new(name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "group name contains interior NUL byte",
        )
    })?;
    let mut entry = std::mem::MaybeUninit::<libc::group>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buf = vec![0u8; group_buffer_size()];

    loop {
        // SAFETY: name is a valid NUL-terminated C string. entry points to
        // writable group storage, buf is a writable byte buffer, and result
        // points to writable pointer storage.
        let rc = unsafe {
            libc::getgrnam_r(
                name.as_ptr(),
                entry.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };

        if rc == 0 {
            if result.is_null() {
                return Ok(None);
            }
            // SAFETY: getgrnam_r returned success and result points at entry.
            let entry = unsafe { entry.assume_init() };
            return Ok(Some(entry.gr_gid));
        }

        if rc == libc::ERANGE {
            buf.resize(buf.len() * 2, 0);
            continue;
        }

        return Err(io::Error::from_raw_os_error(rc));
    }
}

fn passwd_buffer_size() -> usize {
    // SAFETY: sysconf has no preconditions for _SC_GETPW_R_SIZE_MAX.
    let size = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    if size > 0 { size as usize } else { 16 * 1024 }
}

fn group_buffer_size() -> usize {
    // SAFETY: sysconf has no preconditions for _SC_GETGR_R_SIZE_MAX.
    let size = unsafe { libc::sysconf(libc::_SC_GETGR_R_SIZE_MAX) };
    if size > 0 { size as usize } else { 16 * 1024 }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn chown_path(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })?;
    // SAFETY: path is a valid NUL-terminated C string. uid and gid are plain
    // integer identifiers from the OS user database.
    let rc = unsafe { libc::chown(path.as_ptr(), uid as libc::uid_t, gid as libc::gid_t) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn lchown_path(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })?;
    // SAFETY: path is a valid NUL-terminated C string. uid and gid are plain
    // integer identifiers from the OS user database.
    let rc = unsafe { libc::lchown(path.as_ptr(), uid as libc::uid_t, gid as libc::gid_t) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Bounded exponential backoff for listener accept loops. Transient accept
/// failures are retried after a delay; permanent socket/fd errors surface so
/// the loop can stop instead of spinning or silently dying.
#[derive(Debug, Default)]
pub(crate) struct AcceptBackoff {
    failures: u32,
    deadline: Option<tokio::time::Instant>,
}

impl AcceptBackoff {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn waiting(&self) -> bool {
        self.deadline.is_some()
    }

    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.deadline.unwrap_or_else(tokio::time::Instant::now)
    }

    pub(crate) fn expired(&mut self) {
        self.deadline = None;
    }

    pub(crate) fn reset(&mut self) {
        self.failures = 0;
        self.deadline = None;
    }

    pub(crate) fn failures(&self) -> u32 {
        self.failures
    }

    /// Returns the retry delay for a transient error, or `None` if the error
    /// indicates a permanently closed or invalid listener.
    pub(crate) fn record_error(&mut self, error: &io::Error) -> Option<Duration> {
        if is_permanent_accept_error(error) {
            return None;
        }
        self.failures = self.failures.saturating_add(1);
        let exponent = (self.failures.saturating_sub(1)).min(7);
        let delay = Duration::from_millis(10u64.saturating_mul(1u64 << exponent))
            .min(Duration::from_secs(1));
        self.deadline = Some(tokio::time::Instant::now() + delay);
        Some(delay)
    }
}

pub(crate) fn is_permanent_accept_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::InvalidInput
            | io::ErrorKind::NotConnected
            | io::ErrorKind::AddrNotAvailable
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Unsupported
    ) {
        return true;
    }
    matches!(
        error.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP | libc::EACCES)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_user_ids_returns_none_for_missing_user() {
        assert!(
            lookup_user_ids("this-user-definitely-does-not-exist-tako-test")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn lookup_user_ids_rejects_invalid_user_name() {
        assert_eq!(
            lookup_user_ids("bad\0name").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn lookup_group_id_returns_none_for_missing_group() {
        assert!(
            lookup_group_id("this-group-definitely-does-not-exist-tako-test")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn accept_backoff_is_bounded_and_resets() {
        let transient = io::Error::new(io::ErrorKind::ConnectionAborted, "reset");
        let mut backoff = AcceptBackoff::new();
        let mut delays = Vec::new();
        for _ in 0..20 {
            let delay = backoff.record_error(&transient).unwrap();
            assert!(delay <= Duration::from_secs(1));
            assert!(backoff.waiting());
            delays.push(delay);
            backoff.expired();
        }
        assert_eq!(delays[0], Duration::from_millis(10));
        assert_eq!(delays[5], Duration::from_millis(320));
        assert_eq!(*delays.last().unwrap(), Duration::from_secs(1));
        backoff.reset();
        assert!(!backoff.waiting());
        assert_eq!(backoff.failures(), 0);
    }

    #[test]
    fn accept_backoff_refuses_permanent_errors() {
        for error in [
            io::Error::new(io::ErrorKind::InvalidInput, "closed"),
            io::Error::from_raw_os_error(libc::EBADF),
            io::Error::from_raw_os_error(libc::ENOTSOCK),
        ] {
            assert!(is_permanent_accept_error(&error), "{error:?}");
            let mut backoff = AcceptBackoff::new();
            assert!(backoff.record_error(&error).is_none());
            assert!(!backoff.waiting());
        }
        assert!(!is_permanent_accept_error(&io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "transient"
        )));
    }
}
