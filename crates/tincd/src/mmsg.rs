//! `recvmmsg(2)` for UDP sockets.

#![cfg(any(target_os = "linux", target_os = "android"))]
#![expect(unsafe_code)]

use std::array;
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr;

use socket2::{SockAddr, SockAddrStorage};

use crate::listen::unmap;
use crate::packet::len_u16;

/// Length and sender of a datagram.
pub(crate) type Meta = (u16, Option<SocketAddr>);

/// Receives what is there, up to one datagram per buffer, and returns how
/// many. Does not block.
///
/// The headers are built anew each time because the kernel overwrites the
/// address length in them.
pub(crate) fn recv<const LEN: usize, const N: usize>(
    fd: BorrowedFd<'_>,
    bufs: &mut [[u8; LEN]; N],
    meta: &mut [Meta; N],
) -> io::Result<usize> {
    let mut addrs: [SockAddrStorage; N] = array::from_fn(|_| SockAddrStorage::zeroed());
    let mut iovs = bufs.each_mut().map(|buf| libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: LEN,
    });
    // SAFETY: null pointers and zero lengths are a valid `mmsghdr`.
    let mut hdrs: [libc::mmsghdr; N] = unsafe { mem::zeroed() };
    for ((hdr, iov), addr) in hdrs.iter_mut().zip(&mut iovs).zip(&mut addrs) {
        hdr.msg_hdr.msg_namelen = addr.size_of();
        hdr.msg_hdr.msg_name = ptr::from_mut(addr).cast();
        hdr.msg_hdr.msg_iov = iov;
        hdr.msg_hdr.msg_iovlen = 1;
    }

    #[expect(clippy::cast_possible_truncation, reason = "callers use 64")]
    let vlen = N as libc::c_uint;
    // SAFETY: each header points to an address, an iovec and a buffer of the
    // given lengths, all of which outlive the call.
    let ret = unsafe {
        libc::recvmmsg(
            fd.as_raw_fd(),
            hdrs.as_mut_ptr(),
            vlen,
            libc::MSG_DONTWAIT as _,
            ptr::null_mut(),
        )
    };
    let Ok(count) = usize::try_from(ret) else {
        let err = io::Error::last_os_error();
        return match err.kind() {
            io::ErrorKind::WouldBlock => Ok(0),
            _ => Err(err),
        };
    };
    for ((m, hdr), addr) in meta.iter_mut().zip(&hdrs).zip(addrs).take(count) {
        // SAFETY: the kernel wrote an address of this length.
        let addr = unsafe { SockAddr::new(addr, hdr.msg_hdr.msg_namelen) };
        let len = len_u16(LEN.min(hdr.msg_len as usize));
        *m = (len, addr.as_socket().map(unmap));
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::os::fd::AsFd;

    #[test]
    fn length_and_sender_of_each_datagram() {
        let mut bufs = [[0; 16]; 4];
        for ip in ["127.0.0.1", "::1"] {
            let sock = UdpSocket::bind((ip, 0)).unwrap();
            let addr = sock.local_addr().unwrap();
            sock.send_to(b"alpha", addr).unwrap();
            sock.send_to(b"b", addr).unwrap();
            let mut meta = [(0, None); 4];
            assert_eq!(recv(sock.as_fd(), &mut bufs, &mut meta).unwrap(), 2);
            assert_eq!(meta[..2], [(5, Some(addr)), (1, Some(addr))]);
            assert_eq!((&bufs[0][..5], &bufs[1][..1]), (&b"alpha"[..], &b"b"[..]));
            assert_eq!(recv(sock.as_fd(), &mut bufs, &mut meta).unwrap(), 0);
        }
    }
}
