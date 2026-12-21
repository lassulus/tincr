//! One-shot timer on a clock that counts suspend, which the poll
//! timeout skips. It does not wake the host.

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use std::os::fd::{AsFd, BorrowedFd};
    use std::time::{Duration, Instant};

    use nix::sys::time::TimeSpec;
    use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};

    use crate::clock;

    pub(crate) struct BootTimer {
        fd: TimerFd,
        /// What it is armed for, to skip the syscall when nothing changed.
        armed: Option<Instant>,
    }

    impl BootTimer {
        pub(crate) fn new() -> Option<Self> {
            let flags = TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC;
            let fd = TimerFd::new(ClockId::CLOCK_BOOTTIME, flags)
                .inspect_err(|e| log::warn!(target: "tincd", "timerfd: {e}"))
                .ok()?;
            Some(Self { fd, armed: None })
        }

        /// Fire at this `clock::now()` time, or never with `None`.
        /// Absolute: a suspend before this call must not push it out.
        pub(crate) fn set(&mut self, at: Option<Instant>) {
            if at == self.armed {
                return;
            }
            let result = match at {
                // A zero expiration would disarm.
                Some(at) => self.fd.set(
                    Expiration::OneShot(TimeSpec::from_duration(
                        clock::boottime_at(at).max(Duration::from_nanos(1)),
                    )),
                    TimerSetTimeFlags::TFD_TIMER_ABSTIME,
                ),
                None => self.fd.unset(),
            };
            match result {
                Ok(()) => self.armed = at,
                Err(e) => log::warn!(target: "tincd", "timerfd_settime: {e}"),
            }
        }

        /// It fired: make the fd quiet again.
        pub(crate) fn drain(&mut self) {
            // Nonblocking: an error only says there was nothing to read.
            let _ = self.fd.wait();
            self.armed = None;
        }
    }

    impl AsFd for BootTimer {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.fd.as_fd()
        }
    }
}

/// No such clock to poll on: a timer that came due during suspend
/// waits for what is left of the poll timeout.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod imp {
    use std::os::fd::{AsFd, BorrowedFd};
    use std::time::Instant;

    pub(crate) enum BootTimer {}

    impl BootTimer {
        pub(crate) const fn new() -> Option<Self> {
            None
        }

        pub(crate) fn set(&mut self, _at: Option<Instant>) {
            match *self {}
        }

        pub(crate) fn drain(&mut self) {
            match *self {}
        }
    }

    impl AsFd for BootTimer {
        fn as_fd(&self) -> BorrowedFd<'_> {
            match *self {}
        }
    }
}

pub(crate) use imp::BootTimer;

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use std::os::fd::AsFd;
    use std::time::Duration;

    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

    use super::BootTimer;
    use crate::clock;

    fn readable(timer: &BootTimer, wait_ms: u16) -> bool {
        let mut fds = [PollFd::new(timer.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, PollTimeout::from(wait_ms)).unwrap() == 1
    }

    #[test]
    fn fires_once_and_can_be_disarmed() {
        let mut timer = BootTimer::new().expect("timerfd");
        let now = clock::now();
        assert!(!readable(&timer, 0));
        timer.set(Some(now + Duration::from_millis(20)));
        assert!(readable(&timer, 2000));
        timer.drain();
        assert!(!readable(&timer, 50));

        // Disarming also forgets an expiration nobody read.
        // An overdue deadline fires too.
        timer.set(Some(now));
        assert!(readable(&timer, 2000));
        timer.set(None);
        assert!(!readable(&timer, 0));
    }
}
