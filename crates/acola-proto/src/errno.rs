//! Errnos on the wire are Linux's: the host's own, converted both ways (freebsd-host H9).

/// The Linux errno for `host`, an errno of this system; EIO for one Linux has no match for.
pub fn to_wire(host: i32) -> u32 {
    imp::to_wire(host)
}

/// This system's errno for `linux`, a Linux errno from the wire; EIO for one it has no match for.
pub fn from_wire(linux: u32) -> i32 {
    imp::from_wire(linux)
}

#[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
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
    const EIO: i32 = 5;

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
            .map_or(EIO as u32, |&(_, l)| l)
    }

    pub fn from_wire(linux: u32) -> i32 {
        let l = linux as i32;
        if same(l) {
            return l;
        }
        TABLE
            .iter()
            .find(|&&(_, w)| w == linux)
            .map_or(EIO, |&(h, _)| h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
