//! Regression: a pre-ACK connect timeout leaked the poll registration
//! and spun the CPU. `ConnectTo` points at a local listener with a
//! saturated accept queue so the connect hangs (TEST-NET-1 gets ICMP
//! unreachable on many networks).

#![cfg(target_os = "linux")]

use std::thread;

#[path = "common/mod.rs"]
#[macro_use]
mod common;

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use common::Node;

/// Loopback listener with backlog 0 and a saturated accept queue.
fn blackhole() -> (socket2::Socket, Vec<TcpStream>, SocketAddr) {
    let listener =
        socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    listener
        .bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    listener.listen(0).unwrap();
    let addr = listener.local_addr().unwrap().as_socket().unwrap();
    let mut held = Vec::new();
    while let Ok(conn) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) {
        held.push(conn);
    }
    (listener, held, addr)
}

/// CPU time a running process has used so far.
fn cpu_time(pid: nix::unistd::Pid) -> Duration {
    let clock = nix::time::clock_getcpuclockid(pid).unwrap();
    clock.now().unwrap().into()
}

#[test]
fn outgoing_timeout_no_busy_loop() {
    let tmp = tmp!("outgoing_timeout");
    let (listener, held, addr) = blackhole();
    let mut blackhole_peer = Node::new(tmp.path(), "blackhole", 0xDE);
    blackhole_peer.port = addr.port();
    let mut node = Node::new(tmp.path(), "testnode", 0x42).with_conf("PingTimeout = 2");
    node.write_config(&blackhole_peer, true);
    node.start();

    let deadline = Instant::now() + Duration::from_secs(15);
    while !node.log().contains("Timeout while connecting to blackhole") {
        assert!(
            Instant::now() < deadline,
            "no connect timeout:\n{}",
            node.log()
        );
        thread::sleep(Duration::from_millis(50));
    }
    // Startup alone can take over a second on a busy builder.
    let before = cpu_time(node.pid());
    // A leaked socket stays silent until its connect fails, so refuse the
    // next SYN. The kernel resends it within 5s; the rest is time to spin.
    drop((listener, held));
    thread::sleep(Duration::from_secs(8));
    let cpu = cpu_time(node.pid()).saturating_sub(before);
    assert!(cpu < Duration::from_secs(1), "{cpu:?} CPU:\n{}", node.log());
    node.signal(nix::sys::signal::Signal::SIGTERM);
    assert!(node.wait_exit().success(), "{}", node.log());
}
