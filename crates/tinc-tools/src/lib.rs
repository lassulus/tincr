//! The `tinc` administration CLI, which ships inside the `tincd` binary,
//! and what it shares with `tinc-auth`.
//!
//! The CLI covers both filesystem-only commands
//! (`init`, `generate-keys`, `export`/`import`, `fsck`, `sign`/`verify`,
//! `invite`/`join`) and daemon-RPC commands (`dump`, `top`, `log`, ...)
//! that talk to a running daemon over its control socket.

// `deny` not `forbid`: `cmd::info::fmt_localtime` needs one `unsafe` block for
// `libc::localtime_r`, which nix doesn't wrap and which isn't worth chrono's
// dependency tree. The wire-safety crates stay `forbid`.
#![deny(unsafe_code)]
#![warn(unreachable_pub)]

// Backticking proper nouns reads like a ransom note. Same allow as
// tinc-crypto/tinc-sptps.

pub mod cli;
pub mod cmd;
pub mod ctl;
pub mod idp;
pub mod keypair;
pub mod names;
#[cfg(test)]
pub mod testutil;
mod tui;
