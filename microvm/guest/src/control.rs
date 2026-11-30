//! A dedicated host-to-init stop channel, independent of port traffic.
//!
//! One fixed message per connection. EOF, malformed input and a missing
//! channel never request a stop. The init's result, not a transport ACK,
//! proves that the command ended and writable state was unmounted.

use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Dedicated virtio console port on libkrun.
pub const PORT_NAME: &str = "microvm.control";
/// Dedicated vsock port on Firecracker (outside the TCP port range).
pub const VSOCK_PORT: u32 = 100_000;
/// Exact wire message; deliberately separate from `microvm-ports/1`.
pub const STOP: &[u8] = b"microvm-control/1 stop\n";
/// Time allowed for the command's SIGTERM handlers before SIGKILL.
pub const GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// A stop request shared by the transport reader and command runner.
#[derive(Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    /// Request a clean stop. Repeated requests have no further effect.
    pub fn request(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Whether a valid stop request arrived.
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Read one bounded message. Invalid input is an error, never a stop.
    pub fn receive(&self, mut input: impl Read) -> io::Result<()> {
        let mut message = vec![0; STOP.len()];
        input.read_exact(&mut message)?;
        if message != STOP {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid control message",
            ));
        }
        self.request();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_versioned_stop_requests_shutdown() {
        for input in [
            &b""[..],
            &STOP[..STOP.len() - 1],
            b"microvm-control/2 stop\n",
        ] {
            let stop = Stop::default();
            assert!(stop.receive(input).is_err());
            assert!(!stop.requested());
        }
        let stop = Stop::default();
        stop.receive(STOP).unwrap();
        assert!(stop.requested());
    }
}
