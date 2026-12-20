//! The daemon's only way to the TUN/TAP device. Every frame crosses here,
//! and each method says where the frame came from.

use std::io;

use tinc_device::{Device, DeviceArena, DrainResult, GroBucket};

use super::helpers;

pub(crate) struct DeviceIo {
    dev: Box<dyn Device>,
}

impl DeviceIo {
    pub(crate) fn new(dev: Box<dyn Device>) -> Self {
        Self { dev }
    }

    /// Frames the local kernel wants sent.
    pub(crate) fn drain(&mut self, arena: &mut DeviceArena, cap: usize) -> io::Result<DrainResult> {
        self.dev.drain(arena, cap)
    }

    /// A peer's frame. Coalesced into `gro` when armed, else written now.
    pub(crate) fn deliver(&mut self, gro: &mut Option<GroBucket>, frame: &[u8]) {
        helpers::gro_offer_or_write(self.dev.as_mut(), gro, frame);
    }

    /// A peer's frame, queued until [`Self::flush_staged`].
    pub(crate) fn deliver_staged(&mut self, frame: &[u8]) {
        if let Err(e) = self.dev.write_stage(frame) {
            log::debug!(target: "tincd::net", "Error writing to device: {e}");
        }
    }

    pub(crate) fn flush_staged(&mut self) {
        if let Err(e) = self.dev.write_flush() {
            log::debug!(target: "tincd::net", "device write_flush: {e}");
        }
    }

    /// `Unsupported` means `gro_enabled` let a device without `vnet_hdr`
    /// through at setup.
    pub(crate) fn flush_gro(&mut self, bucket: &mut GroBucket) {
        if let Some(buf) = bucket.flush()
            && let Err(e) = self.dev.write_super(buf)
        {
            log::warn!(target: "tincd::net", "GRO super write failed: {e}");
        }
    }

    /// A frame we made ourselves: ARP, NDP, ICMP or DNS answer.
    pub(crate) fn reply(&mut self, frame: &[u8]) -> io::Result<usize> {
        self.dev.write(frame)
    }
}
