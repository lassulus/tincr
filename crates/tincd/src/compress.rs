//! Packet compression.
//!
//! Per-packet, hot path. Upstream uses static workspace buffers
//! (`lz4_stream`, `z_stream`); we put them in a struct the daemon
//! owns. Compression level is per-REMOTE-peer (their
//! `Compression = N` config, sent in `ADD_EDGE`), so the struct must
//! handle any level on any call — one workspace per backend.
//!
//! | Level | Backend | C call | Rust |
//! |-------|---------|--------|------|
//! | 0 | none | `memcpy` | `Vec::from` |
//! | 1–9 | zlib | `compress2(..., level)` | `flate2::Compress` (miniz) |
//! | 10 | LZO low | `lzo1x_1_compress` | `lzo1x::compress_fast_into` |
//! | 11 | LZO hi | `lzo1x_999_compress` | `lzo1x::compress` |
//! | 12 | LZ4 | `LZ4_compress_fast_extState` | `lz4rip::block::Compressor` |
//!
//! Wire-level int is the `compression_level_t` enum verbatim.
//!
//! **zlib one-shot vs streaming**: the C reuses a static `z_stream`
//! with `inflateReset` to skip `inflateInit` per packet. We start with
//! the simple one-shot API. PERF(chunk-10): if iperf3 says zlib alloc
//! shows up, switch to a persistent `flate2::Decompress` here.
//!
//! **LZ4 wire compat**: `LZ4_compress_fast_extState` produces RAW LZ4
//! block format — no frame header, no length prefix. `lz4rip::block`
//! writes and reads exactly that; never prepend a size, the C side
//! won't expect one.

#![forbid(unsafe_code)]

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

/// `compression_level_t` (`compression.h`). Wire-level int.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Level {
    None = 0,
    Zlib1 = 1,
    Zlib2 = 2,
    Zlib3 = 3,
    Zlib4 = 4,
    Zlib5 = 5,
    Zlib6 = 6,
    Zlib7 = 7,
    Zlib8 = 8,
    Zlib9 = 9,
    LzoLo = 10,
    LzoHi = 11,
    Lz4 = 12,
}

impl Level {
    /// Parse the wire-level int. >12 → `None` (unknown level silently
    /// degrades to no-op — same as C: the dispatch switch's `default:
    /// return 0` makes the caller log "compression failed" and fall
    /// back to raw, but we map unknown to `None` so it doesn't even
    /// hit the failure path on inbound).
    #[must_use]
    pub(crate) const fn from_wire(n: u8) -> Self {
        match n {
            1 => Self::Zlib1,
            2 => Self::Zlib2,
            3 => Self::Zlib3,
            4 => Self::Zlib4,
            5 => Self::Zlib5,
            6 => Self::Zlib6,
            7 => Self::Zlib7,
            8 => Self::Zlib8,
            9 => Self::Zlib9,
            10 => Self::LzoLo,
            11 => Self::LzoHi,
            12 => Self::Lz4,
            _ => Self::None,
        }
    }

    /// zlib compression level (1–9) if this is a zlib variant.
    const fn zlib_level(self) -> Option<u32> {
        match self {
            Self::Zlib1 => Some(1),
            Self::Zlib2 => Some(2),
            Self::Zlib3 => Some(3),
            Self::Zlib4 => Some(4),
            Self::Zlib5 => Some(5),
            Self::Zlib6 => Some(6),
            Self::Zlib7 => Some(7),
            Self::Zlib8 => Some(8),
            Self::Zlib9 => Some(9),
            _ => None,
        }
    }
}

/// Per-daemon compression workspace.
///
/// LZ4 keeps a hash table, allocated on first use so daemons that never
/// negotiate it pay nothing.
#[derive(Debug, Default)]
pub(crate) struct Compressor {
    /// The C's `lz4_stream`. Packets still decode independently.
    lz4: Option<lz4rip::block::Compressor>,
}

impl Compressor {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Compress a packet. Returns `None` on backend failure (C returns
    /// 0). The caller compares `complen < origlen` and falls back to
    /// uncompressed when compression didn't help. We don't compare
    /// here — that's the caller's job — so this CAN return `Some(v)`
    /// with `v.len() > src.len()` for incompressible input.
    #[must_use]
    pub(crate) fn compress(&mut self, src: &[u8], level: Level) -> Option<Vec<u8>> {
        match level {
            Level::None => Some(src.to_vec()),

            Level::Lz4 => {
                let lz4 = self.lz4.get_or_insert_with(lz4rip::block::Compressor::new);
                Some(lz4.compress(src))
            }

            Level::LzoLo => {
                let mut out = Vec::new();
                lzo1x::compress_fast_into(src, &mut out);
                Some(out)
            }

            Level::LzoHi => Some(lzo1x::compress(src)),

            _ => {
                let zlevel = level.zlib_level()?;
                compress_zlib(src, zlevel)
            }
        }
    }

    /// Decompress a packet. `level` is the sender's (known from their `ADD_EDGE`);
    /// `max_len` caps the output (LZ4's only sizing hint, zlib's inflate bound).
    /// `None` on corrupt input; never panics on garbage.
    #[must_use]
    #[expect(clippy::unused_self)] // becomes &mut when state lands
    pub(crate) fn decompress(
        &mut self,
        src: &[u8],
        level: Level,
        max_len: usize,
    ) -> Option<Vec<u8>> {
        match level {
            Level::None => {
                if src.len() <= max_len {
                    Some(src.to_vec())
                } else {
                    None
                }
            }

            Level::Lz4 => {
                // Raw block decode, no length prefix. Matches
                // LZ4_decompress_safe wire format. Err on corrupt
                // input or output > max_len.
                lz4rip::block::decompress(src, max_len).ok()
            }

            // Both levels share a wire format.
            Level::LzoLo | Level::LzoHi => lzo1x::decompress(src, max_len).ok(),

            _ => {
                // All zlib levels decompress identically — level only
                // affects the encoder.
                decompress_zlib(src, max_len)
            }
        }
    }
}

/// `compress2(dest, &len, src, srclen, level)` — one-shot zlib
/// (deflate + zlib wrapper). `flate2::Compress` with `zlib_header =
/// true` matches the wire format. miniz output bytes differ from real
/// zlib but cross-decompress (both implement RFC 1950).
fn compress_zlib(src: &[u8], level: u32) -> Option<Vec<u8>> {
    let mut c = Compress::new(Compression::new(level), true);
    // compressBound: srclen + srclen/1000 + 12 (zlib manual). flate2
    // has no bound fn; this matches the C's bound + slack.
    let bound = src.len() + src.len() / 1000 + 64;
    let mut out = Vec::with_capacity(bound);
    match c.compress_vec(src, &mut out, FlushCompress::Finish) {
        Ok(Status::StreamEnd) => Some(out),
        _ => None,
    }
}

/// `inflate(..., Z_FINISH)` one-shot. The C uses a static `z_stream`
/// with `inflateReset`; we re-init per call. PERF(chunk-10).
fn decompress_zlib(src: &[u8], max_len: usize) -> Option<Vec<u8>> {
    let mut d = Decompress::new(true);
    let mut out = Vec::with_capacity(max_len);
    // decompress_vec grows up to capacity. One Finish call: the
    // packet is complete or corrupt.
    match d.decompress_vec(src, &mut out, FlushDecompress::Finish) {
        Ok(Status::StreamEnd) => Some(out),
        // BufError / Ok mean "need more output space" or "need more
        // input" — for a one-shot complete packet that's corruption
        // or oversize. C's `inflate(..., Z_FINISH) == Z_STREAM_END`
        // is the same gate.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode `02ab` → `[0x02, 0xab]`. KAT helper.
    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Cheap deterministic "random" — xorshift32. Avoids a dev-dep.
    fn pseudo_random(len: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s & 0xff) as u8
            })
            .collect()
    }

    #[test]
    fn none_is_memcpy() {
        let mut c = Compressor::new();
        let src = b"hello world";
        assert_eq!(c.compress(src, Level::None).unwrap(), src);
        assert_eq!(c.decompress(src, Level::None, 100).unwrap(), src);
    }

    #[test]
    fn none_decompress_respects_max_len() {
        let mut c = Compressor::new();
        let src = b"hello world";
        assert!(c.decompress(src, Level::None, 5).is_none());
        assert_eq!(c.decompress(src, Level::None, 11).unwrap(), src);
    }

    #[test]
    fn zlib_roundtrip_level_6() {
        let mut c = Compressor::new();
        let src = pseudo_random(1024, 0xdead_beef);
        let comp = c.compress(&src, Level::Zlib6).unwrap();
        let dec = c.decompress(&comp, Level::Zlib6, 2048).unwrap();
        assert_eq!(dec, src);
    }

    #[test]
    fn zlib_all_levels() {
        let mut c = Compressor::new();
        // Compressible input: repeated pattern. Higher levels should
        // produce ≤ lower-level output (or equal — small inputs may
        // hit the same encoding).
        let src: Vec<u8> = b"the quick brown fox "
            .iter()
            .copied()
            .cycle()
            .take(1024)
            .collect();
        let mut prev_len = usize::MAX;
        for n in 1u8..=9 {
            let level = Level::from_wire(n);
            let comp = c.compress(&src, level).unwrap();
            assert!(
                comp.len() <= prev_len,
                "level {n} produced {} bytes, prev was {prev_len}",
                comp.len()
            );
            prev_len = comp.len();
            let dec = c.decompress(&comp, level, 2048).unwrap();
            assert_eq!(dec, src, "level {n} round-trip mismatch");
        }
        // Level 9 on 1KB of 20-byte repeats should compress hard.
        assert!(prev_len < 100, "level 9 only got down to {prev_len}");
    }

    #[test]
    fn lz4_roundtrip() {
        let mut c = Compressor::new();
        let src = pseudo_random(1024, 0xcafe_babe);
        let comp = c.compress(&src, Level::Lz4).unwrap();
        let dec = c.decompress(&comp, Level::Lz4, 2048).unwrap();
        assert_eq!(dec, src);
    }

    #[test]
    fn lzo_roundtrip() {
        let mut c = Compressor::new();
        let text = b"the quick brown fox ".repeat(50);
        let random = pseudo_random(1024, 0xfee1_dead);
        for level in [Level::LzoLo, Level::LzoHi] {
            for src in [&text[..], &random, &[]] {
                let comp = c.compress(src, level).unwrap();
                assert_eq!(c.decompress(&comp, level, 2048).unwrap(), src);
            }
            let comp = c.compress(&text, level).unwrap();
            assert!(comp.len() < text.len() / 4, "{level:?}: {}", comp.len());
            assert!(c.decompress(&comp, level, text.len() - 1).is_none());
        }
    }

    /// Output of liblzo2 2.10.
    #[test]
    fn lzo_kat_cross_decompress() {
        let mut c = Compressor::new();
        for (level, kat) in [
            (
                Level::LzoLo,
                "000d74686520717569636b2062726f776e20666f78206a756d7073206f766572207803000b6c617a7920646f672c2074686520717569636b2062726f776e20666f78110000",
            ),
            (
                Level::LzoHi,
                "3074686520717569636b2062726f776e20666f78206a756d7073206f766572207803076c617a7920646f672c2031b000110000",
            ),
        ] {
            assert_eq!(
                c.decompress(&unhex(kat), level, 100).unwrap(),
                b"the quick brown fox jumps over the lazy dog, the quick brown fox"
            );
        }
    }

    #[test]
    fn unknown_level_is_none() {
        assert_eq!(Level::from_wire(99), Level::None);
        assert_eq!(Level::from_wire(13), Level::None);
        assert_eq!(Level::from_wire(255), Level::None);
    }

    #[test]
    fn from_wire_all_known() {
        // Round-trip the enum → u8 → enum for every defined value.
        for n in 0u8..=12 {
            let level = Level::from_wire(n);
            assert_eq!(level as u8, n);
        }
    }

    #[test]
    fn decompress_garbage_is_none() {
        // Corrupt input must return None, not panic. Untrusted data
        // from the network hits this path.
        let mut c = Compressor::new();
        let garbage = [0xffu8; 100];
        assert!(c.decompress(&garbage, Level::Zlib6, 1000).is_none());
        assert!(c.decompress(&garbage, Level::LzoLo, 1000).is_none());
        assert!(c.decompress(&garbage, Level::Lz4, 1000).is_none());
        // Empty input too.
        assert!(c.decompress(&[], Level::Zlib6, 1000).is_none());
        assert!(c.decompress(&[], Level::LzoLo, 1000).is_none());
        assert!(c.decompress(&[], Level::Lz4, 1000).is_none());
    }

    #[test]
    fn compress_incompressible() {
        // Random bytes don't compress. Output may be LARGER than
        // input (deflate/LZ4 add overhead). The C returns the larger
        // size; the CALLER compares `complen < origlen` before using
        // it. We must not return None just because it grew.
        let mut c = Compressor::new();
        let src = pseudo_random(256, 0x1234_5678);
        let z = c.compress(&src, Level::Zlib6).unwrap();
        let l = c.compress(&src, Level::Lz4).unwrap();
        // Don't assert they grew (might get lucky), just that they
        // succeeded and round-trip.
        assert_eq!(c.decompress(&z, Level::Zlib6, 512).unwrap(), src);
        assert_eq!(c.decompress(&l, Level::Lz4, 512).unwrap(), src);
    }

    /// Cross-impl KAT: real zlib's `compress2(..., 6)` output, fed to
    /// our miniz-backed decompressor. Proves wire compat with C tinc
    /// peers. Generated by `/tmp/compress-kat.c` (see task spec).
    ///
    /// miniz and zlib produce DIFFERENT compressed bytes for the same
    /// input (different match-finders), but both decode each other —
    /// deflate is a spec.
    #[test]
    fn zlib_kat_cross_decompress() {
        let mut c = Compressor::new();
        // zlib compress2 level 6 of "the quick brown fox jumps over the lazy dog"
        let kat = unhex(
            "789c2bc94855282ccd4cce56482aca2fcf5348cbaf50c82acd2d2856c82f4b2d5228014ae72456552aa4e4a70300613c0ffa",
        );
        let dec = c.decompress(&kat, Level::Zlib6, 100).unwrap();
        assert_eq!(dec, b"the quick brown fox jumps over the lazy dog");
    }

    /// Cross-impl KAT: liblz4's `LZ4_compress_default` output (raw
    /// block, no frame, no prefix — same as `LZ4_compress_fast_
    /// extState` at accel=0). Proves we read C peers' packets.
    #[test]
    fn lz4_kat_cross_decompress() {
        let mut c = Compressor::new();
        // LZ4_compress_default of "the quick brown fox jumps over the lazy dog"
        let kat = unhex(
            "f01074686520717569636b2062726f776e20666f78206a756d7073206f766572201f00806c617a7920646f67",
        );
        let dec = c.decompress(&kat, Level::Lz4, 100).unwrap();
        assert_eq!(dec, b"the quick brown fox jumps over the lazy dog");
    }

    /// Peers may lose or reorder packets, so the reused table must not
    /// leak into the block.
    #[test]
    fn lz4_packets_decode_on_their_own() {
        let mut c = Compressor::new();
        let page = b"GET /index.html HTTP/1.1\r\nHost: example.com\r\n\r\n".repeat(30);
        let first = c.compress(&page, Level::Lz4).unwrap();
        let second = c.compress(&page, Level::Lz4).unwrap();
        assert!(second.len() < page.len());
        let mut fresh = Compressor::new();
        assert_eq!(fresh.decompress(&second, Level::Lz4, 2048).unwrap(), page);
        assert_eq!(fresh.decompress(&first, Level::Lz4, 2048).unwrap(), page);
    }

    #[test]
    fn compress_empty() {
        // Edge: zero-length packet. C's memcpy(dest, src, 0) is fine;
        // compress2 of 0 bytes produces a valid empty zlib stream.
        let mut c = Compressor::new();
        assert_eq!(c.compress(&[], Level::None).unwrap(), Vec::<u8>::new());
        let z = c.compress(&[], Level::Zlib6).unwrap();
        assert_eq!(
            c.decompress(&z, Level::Zlib6, 10).unwrap(),
            Vec::<u8>::new()
        );
        let l = c.compress(&[], Level::Lz4).unwrap();
        assert_eq!(c.decompress(&l, Level::Lz4, 10).unwrap(), Vec::<u8>::new());
    }
}
