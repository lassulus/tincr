use std::process::Command;

/// `--config=DIR` glued form must parse in `tinc-auth` like in
/// `tincd` and `tinc`. Without a listener it then fails for that reason.
#[test]
fn tinc_auth_glued_long_opts() {
    let out = Command::new(env!("CARGO_BIN_EXE_tinc-auth"))
        .args(["--config=/tmp", "--net=mesh", "--pidfile=/tmp/p"])
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDS")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(!stderr.contains("unknown argument"), "{stderr}");
    assert!(stderr.contains("no listener"), "{stderr}");
}

/// `--sockpath` stays as an alias for `--listen-socket` so existing
/// unit files keep working. Binding under /dev/null fails; the point
/// is that the flag was recognised.
#[test]
fn tinc_auth_sockpath_alias() {
    for flag in ["--sockpath=/dev/null/x", "--listen-socket=/dev/null/x"] {
        let out = Command::new(env!("CARGO_BIN_EXE_tinc-auth"))
            .arg(flag)
            .env_remove("LISTEN_PID")
            .env_remove("LISTEN_FDS")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("unknown argument"), "{flag}: {stderr}");
        assert!(stderr.contains("bind"), "{flag}: {stderr}");
    }
}
