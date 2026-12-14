//! Passing file descriptors over a UNIX socket (`SCM_RIGHTS`).
//!
//! The stage inside the box opens listening sockets in the box's network
//! namespace (the proxy's, and one per `net.loopback` port) and hands them
//! out to fence, which accepts on them from the machine's namespace: the
//! box needs no route, and no helper process runs inside it. Linux only,
//! as the box is; [`MAX_FDS`] bounds a policy everywhere.

#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::RawFd;

/// At most this many descriptors go in one message.
pub const MAX_FDS: usize = 16;

#[cfg(target_os = "linux")]
const CBUF_WORDS: usize = 12;

/// Sends `data` with `fds` attached.
#[cfg(target_os = "linux")]
pub fn send(sock: RawFd, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
    assert!(!fds.is_empty() && fds.len() <= MAX_FDS);
    let mut cbuf = [0u64; CBUF_WORDS];
    let bytes = std::mem::size_of_val(fds) as u32;
    // SAFETY: the message points at `data` and at `cbuf`, which is aligned
    // for cmsghdr and large enough for one header with MAX_FDS fds.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: data.as_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        let space = libc::CMSG_SPACE(bytes) as usize;
        assert!(space <= std::mem::size_of_val(&cbuf));
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = space as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(bytes) as _;
        let data_ptr = libc::CMSG_DATA(cmsg) as *mut RawFd;
        for (i, fd) in fds.iter().enumerate() {
            std::ptr::write_unaligned(data_ptr.add(i), *fd);
        }
        if libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Receives into `buf`; returns the bytes read and the attached fds
/// (close-on-exec).
#[cfg(target_os = "linux")]
pub fn recv(sock: RawFd, buf: &mut [u8]) -> io::Result<(usize, Vec<RawFd>)> {
    let mut cbuf = [0u64; CBUF_WORDS];
    // SAFETY: as in `send`; the kernel writes at most `msg_controllen`
    // bytes into `cbuf` and at most `buf.len()` into `buf`.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = std::mem::size_of_val(&cbuf) as _;
        let n = libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fds = Vec::new();
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let header = libc::CMSG_LEN(0) as usize;
                let count = ((*cmsg).cmsg_len as usize - header) / std::mem::size_of::<RawFd>();
                let p = libc::CMSG_DATA(cmsg) as *const RawFd;
                for i in 0..count {
                    fds.push(std::ptr::read_unaligned(p.add(i)));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
        Ok((n as usize, fds))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::net::UnixStream;

    #[test]
    fn passes_descriptors() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut r1, w1) = UnixStream::pair().unwrap();
        let (mut r2, w2) = UnixStream::pair().unwrap();
        send(a.as_raw_fd(), b"hello\n", &[w1.as_raw_fd(), w2.as_raw_fd()]).unwrap();
        drop((w1, w2));
        let mut buf = [0u8; 16];
        let (n, fds) = recv(b.as_raw_fd(), &mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello\n");
        assert_eq!(fds.len(), 2);
        for (fd, text) in fds.into_iter().zip(["one", "two"]) {
            // SAFETY: the fd was just received and is owned here.
            let mut passed = unsafe { UnixStream::from_raw_fd(fd) };
            std::io::Write::write_all(&mut passed, text.as_bytes()).unwrap();
        }
        let (mut g1, mut g2) = (String::new(), String::new());
        r1.read_to_string(&mut g1).unwrap();
        r2.read_to_string(&mut g2).unwrap();
        assert_eq!((g1.as_str(), g2.as_str()), ("one", "two"));
    }
}
