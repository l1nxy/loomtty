//! Platform helpers: UDP socket setup and Windows timer resolution.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

/// A UDP socket used from two places: a non-blocking std handle for
/// immediate sends from the driver, and a tokio handle for receiving.
pub struct UdpPair {
    pub send: Arc<std::net::UdpSocket>,
    pub recv: tokio::net::UdpSocket,
}

/// Bind a UDP socket with ICMP port-unreachable resets disabled (Windows)
/// and split it into a send handle and a tokio receive handle. Must be
/// called inside a tokio runtime.
pub fn bind_udp(addr: SocketAddr) -> io::Result<UdpPair> {
    let sock = std::net::UdpSocket::bind(addr)?;
    disable_udp_connreset(&sock)?;
    sock.set_nonblocking(true)?;
    let send = sock.try_clone()?;
    let recv = tokio::net::UdpSocket::from_std(sock)?;
    Ok(UdpPair {
        send: Arc::new(send),
        recv,
    })
}

/// On Windows a `send_to` toward an unreachable port makes a later
/// `recv_from` fail with WSAECONNRESET; turn that behaviour off. Receive
/// loops must still treat `ConnectionReset` as "continue".
#[cfg(windows)]
pub fn disable_udp_connreset(sock: &std::net::UdpSocket) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    // _WSAIOW(IOC_VENDOR, 12)
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAIoctl(
            s: usize,
            code: u32,
            in_buf: *const std::ffi::c_void,
            in_len: u32,
            out_buf: *mut std::ffi::c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut std::ffi::c_void,
            completion: *mut std::ffi::c_void,
        ) -> i32;
    }
    let enable: u32 = 0;
    let mut returned: u32 = 0;
    // SAFETY: valid socket handle owned by `sock`; buffers outlive the call.
    let rc = unsafe {
        WSAIoctl(
            sock.as_raw_socket() as usize,
            SIO_UDP_CONNRESET,
            &enable as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn disable_udp_connreset(_sock: &std::net::UdpSocket) -> io::Result<()> {
    Ok(())
}

/// True for receive errors a UDP loop should ignore (ICMP-triggered resets
/// and spurious wakeups), false for real failures.
pub fn is_transient_recv_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
    ) || e.raw_os_error() == Some(10040) // WSAEMSGSIZE: oversized datagram
}

static TIMER_USERS: Mutex<usize> = Mutex::new(0);

/// While at least one guard is alive the process asks Windows for 1 ms
/// timer resolution (the default ~15.6 ms would stretch the 10 ms KCP
/// interval and the 15 ms duplication delay). No-op elsewhere.
pub struct TimerResolutionGuard(());

impl TimerResolutionGuard {
    pub fn acquire() -> TimerResolutionGuard {
        let mut users = TIMER_USERS.lock().unwrap_or_else(|e| e.into_inner());
        if *users == 0 {
            set_timer_resolution(true);
        }
        *users += 1;
        TimerResolutionGuard(())
    }
}

impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        let mut users = TIMER_USERS.lock().unwrap_or_else(|e| e.into_inner());
        *users = users.saturating_sub(1);
        if *users == 0 {
            set_timer_resolution(false);
        }
    }
}

#[cfg(windows)]
fn set_timer_resolution(fine: bool) {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(period: u32) -> u32;
        fn timeEndPeriod(period: u32) -> u32;
    }
    // SAFETY: plain Win32 calls with a constant argument.
    unsafe {
        if fine {
            timeBeginPeriod(1);
        } else {
            timeEndPeriod(1);
        }
    }
}

#[cfg(not(windows))]
fn set_timer_resolution(_fine: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bind_udp_round_trip_on_loopback() {
        let a = bind_udp("127.0.0.1:0".parse().unwrap()).unwrap();
        let b = bind_udp("127.0.0.1:0".parse().unwrap()).unwrap();
        let b_addr = b.recv.local_addr().unwrap();
        a.send.send_to(b"ping", b_addr).unwrap();
        let mut buf = [0u8; 16];
        let (n, from) = b.recv.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"ping");
        assert_eq!(from, a.recv.local_addr().unwrap());
    }

    #[tokio::test]
    async fn send_to_closed_port_does_not_break_receive() {
        let a = bind_udp("127.0.0.1:0".parse().unwrap()).unwrap();
        let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let _ = a.send.send_to(b"x", dead_addr);
        let b = bind_udp("127.0.0.1:0".parse().unwrap()).unwrap();
        b.send.send_to(b"ok", a.recv.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 16];
        loop {
            match a.recv.recv_from(&mut buf).await {
                Ok((n, _)) => {
                    assert_eq!(&buf[..n], b"ok");
                    break;
                }
                Err(e) => assert!(is_transient_recv_error(&e), "{e}"),
            }
        }
    }

    #[test]
    fn timer_guards_nest() {
        let a = TimerResolutionGuard::acquire();
        let b = TimerResolutionGuard::acquire();
        drop(a);
        assert!(*TIMER_USERS.lock().unwrap() >= 1);
        drop(b);
    }
}
