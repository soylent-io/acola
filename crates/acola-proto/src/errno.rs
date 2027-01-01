//! Errnos on the wire are Linux's: the host's own, converted both ways (freebsd-host H9).

/// The Linux errno for `host`, an errno of this system; EIO for one Linux has no match for.
pub fn to_wire(host: i32) -> u32 {
    imp::to_wire(host)
}

/// This system's errno for `linux`, a Linux errno from the wire; EIO for one it has no match for.
pub fn from_wire(linux: u32) -> i32 {
    imp::from_wire(linux)
}

#[cfg(windows)]
use windows as imp;

/// Win32 error codes.
#[cfg(any(windows, test))]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "used on Windows; tested everywhere")
)]
mod windows {
    /// (Win32, Linux). Where several have one Linux number, the first is the one `from_wire` gives.
    pub(super) const TABLE: &[(i32, u32)] = &[
        // ERROR_PRIVILEGE_NOT_HELD.
        (1314, 1),
        // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_INVALID_NAME, ERROR_BAD_PATHNAME,
        // ERROR_DELETE_PENDING.
        (2, 2),
        (3, 2),
        (123, 2),
        (161, 2),
        (303, 2),
        // ERROR_IO_DEVICE, ERROR_CRC, ERROR_GEN_FAILURE.
        (1117, 5),
        (23, 5),
        (31, 5),
        // ERROR_RETRY.
        (1237, 11),
        // ERROR_NOT_ENOUGH_MEMORY, ERROR_OUTOFMEMORY, ERROR_NO_SYSTEM_RESOURCES.
        (8, 12),
        (14, 12),
        (1450, 12),
        // ERROR_ACCESS_DENIED.
        (5, 13),
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_BUSY, ERROR_USER_MAPPED_FILE.
        (32, 16),
        (33, 16),
        (170, 16),
        (1224, 16),
        // ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS.
        (183, 17),
        (80, 17),
        // ERROR_NOT_SAME_DEVICE.
        (17, 18),
        // ERROR_DIRECTORY.
        (267, 20),
        // ERROR_DIRECTORY_NOT_SUPPORTED.
        (336, 21),
        // ERROR_INVALID_PARAMETER.
        (87, 22),
        // ERROR_TOO_MANY_OPEN_FILES.
        (4, 24),
        // ERROR_FILE_TOO_LARGE.
        (223, 27),
        // ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL.
        (112, 28),
        (39, 28),
        // ERROR_WRITE_PROTECT.
        (19, 30),
        // ERROR_TOO_MANY_LINKS.
        (1142, 31),
        // ERROR_NO_DATA, ERROR_BROKEN_PIPE.
        (232, 32),
        (109, 32),
        // ERROR_FILENAME_EXCED_RANGE.
        (206, 36),
        // ERROR_DIR_NOT_EMPTY.
        (145, 39),
        // ERROR_REPARSE_POINT_ENCOUNTERED, ERROR_CANT_RESOLVE_FILENAME.
        (4395, 40),
        (1921, 40),
        // ERROR_ARITHMETIC_OVERFLOW.
        (534, 75),
        // ERROR_NOT_SUPPORTED, ERROR_INVALID_FUNCTION.
        (50, 95),
        (1, 95),
        // ERROR_FILE_INVALID.
        (1006, 116),
        // ERROR_DISK_QUOTA_EXCEEDED.
        (1295, 122),
    ];

    const EIO: (i32, u32) = (1117, 5);

    pub fn to_wire(host: i32) -> u32 {
        let found = TABLE.iter().find(|&&(h, _)| h == host);
        found.unwrap_or(&EIO).1
    }

    pub fn from_wire(linux: u32) -> i32 {
        let found = TABLE.iter().find(|&&(_, l)| l == linux);
        found.unwrap_or(&EIO).0
    }
}

#[cfg(not(any(windows, target_os = "freebsd", target_os = "macos")))]
mod imp {
    pub fn to_wire(host: i32) -> u32 {
        host as u32
    }

    pub fn from_wire(linux: u32) -> i32 {
        linux as i32
    }
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
mod imp {
    /// (host, Linux) for the numbers that differ; 1 to 34 agree but for EDEADLK (11 here) and
    /// EAGAIN (35 here). Where two host errnos have one Linux number, the first is the one
    /// `from_wire` gives.
    pub(super) const TABLE: &[(i32, u32)] = &[
        (libc::EAGAIN, 11),
        (libc::EDEADLK, 35),
        (libc::ENAMETOOLONG, 36),
        (libc::ENOLCK, 37),
        (libc::ENOSYS, 38),
        (libc::ENOTEMPTY, 39),
        (libc::ELOOP, 40),
        (libc::ENOMSG, 42),
        (libc::EIDRM, 43),
        (libc::ENOATTR, 61),
        (libc::ENOLINK, 67),
        (libc::EPROTO, 71),
        (libc::EMULTIHOP, 72),
        (libc::EBADMSG, 74),
        (libc::EOVERFLOW, 75),
        (libc::EILSEQ, 84),
        (libc::ENOTSOCK, 88),
        (libc::EDESTADDRREQ, 89),
        (libc::EMSGSIZE, 90),
        (libc::EPROTOTYPE, 91),
        (libc::ENOPROTOOPT, 92),
        (libc::EPROTONOSUPPORT, 93),
        (libc::ENOTSUP, 95),
        (libc::EOPNOTSUPP, 95),
        (libc::EAFNOSUPPORT, 97),
        (libc::EADDRINUSE, 98),
        (libc::EADDRNOTAVAIL, 99),
        (libc::ENETDOWN, 100),
        (libc::ENETUNREACH, 101),
        (libc::ECONNABORTED, 103),
        (libc::ECONNRESET, 104),
        (libc::ENOBUFS, 105),
        (libc::EISCONN, 106),
        (libc::ENOTCONN, 107),
        (libc::ETIMEDOUT, 110),
        (libc::ECONNREFUSED, 111),
        (libc::EHOSTUNREACH, 113),
        (libc::EALREADY, 114),
        (libc::EINPROGRESS, 115),
        (libc::ESTALE, 116),
        (libc::EDQUOT, 122),
        (libc::ECANCELED, 125),
        (libc::EOWNERDEAD, 130),
        (libc::ENOTRECOVERABLE, 131),
    ];

    fn same(e: i32) -> bool {
        (1..=34).contains(&e) && e != 11
    }

    pub fn to_wire(host: i32) -> u32 {
        if same(host) {
            return host as u32;
        }
        TABLE
            .iter()
            .find(|&&(h, _)| h == host)
            .map_or(libc::EIO as u32, |&(_, l)| l)
    }

    pub fn from_wire(linux: u32) -> i32 {
        let l = linux as i32;
        if same(l) {
            return l;
        }
        TABLE
            .iter()
            .find(|&&(_, w)| w == linux)
            .map_or(libc::EIO, |&(h, _)| h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_codes_convert_both_ways() {
        for &(h, l) in windows::TABLE {
            assert_eq!(windows::to_wire(h), l, "{h}");
            assert_eq!(windows::to_wire(windows::from_wire(l)), l, "{l}");
        }
        assert_eq!(windows::to_wire(9999), 5);
        assert_eq!(windows::from_wire(200), 1117);
    }

    #[cfg(unix)]
    #[test]
    fn low_numbers_are_kept() {
        for e in [1, 2, 13, 17, 20, 21, 22, 28, 34] {
            assert_eq!(to_wire(e), e as u32);
            assert_eq!(from_wire(e as u32), e);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_is_the_wire() {
        // EAGAIN, ENOTEMPTY, EOPNOTSUPP and an unknown one.
        for e in [11, 39, 95, 200] {
            assert_eq!(to_wire(e), e as u32);
            assert_eq!(from_wire(e as u32), e);
        }
    }

    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    #[test]
    fn bsd_numbers_convert_both_ways() {
        assert_eq!(to_wire(libc::EAGAIN), 11);
        assert_eq!(from_wire(11), libc::EAGAIN);
        assert_eq!(to_wire(libc::EDEADLK), 35);
        assert_eq!(from_wire(39), libc::ENOTEMPTY);
        assert_eq!(to_wire(libc::ENOTEMPTY), 39);
        assert_eq!(to_wire(libc::ENOATTR), 61);
        assert_eq!(from_wire(95), libc::ENOTSUP);
        for &(h, l) in imp::TABLE {
            assert_eq!(to_wire(h), l, "{h}");
            assert_eq!(to_wire(from_wire(l)), l, "{l}");
        }
        // No match: EIO.
        assert_eq!(from_wire(200), 5);
        assert_eq!(to_wire(9999), 5);
    }
}
