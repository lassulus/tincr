# Dev shell: enough to run `make -f kat/Makefile && cargo test`.
# The C toolchain is for KAT regeneration, not for the Rust build.
{
  mkShell,
  lib,
  stdenv,
  cargo,
  cargo-nextest,
  rustc,
  clippy,
  rustfmt,
  gnumake,
  jq,
  pkg-config,
  openssl,
  bubblewrap ? null,
  iproute2 ? null,
  iputils ? null,
  util-linux ? null,
  miniupnpd-nftables ? null,
  nftables ? null,
  iperf3,
  perf ? null,
  # local
  tincd-c,
}:
mkShell {
  # Cross-impl tests (crates/tincd/tests/netns/crossimpl.rs) gate on
  # this env var: unset → SKIP. They are THE wire-compat proof and
  # must run with the rest of the suite, not be opt-in.
  TINC_C_TINCD = "${tincd-c}/sbin/tincd";

  packages = [
    cargo
    cargo-nextest
    rustc
    clippy
    rustfmt
    gnumake
    jq # vectors.json sanity-checking
    pkg-config
    openssl # tinc-crypto ChaPoly backend
    iperf3
  ]
  # Linux-only: netns integration tests need bwrap+userns,
  # throughput bench needs perf.
  ++ lib.optionals stdenv.hostPlatform.isLinux [
    bubblewrap
    iproute2
    iputils # ping
    util-linux # unshare(1), mount(8)
    # portmap netns test: real IGD/NAT-PMP daemon + nft for the
    # DNAT rules it installs. nftables backend specifically — the
    # legacy libiptc build can't init inside an unprivileged
    # userns; nft can (per-netns tables). Test SKIPs if absent.
    miniupnpd-nftables
    nftables
    perf
  ];
}
