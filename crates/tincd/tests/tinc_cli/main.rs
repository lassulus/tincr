//! `tinc` as a subprocess. The commands themselves are unit-tested in
//! `tinc-tools`.

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::panic;
use std::path::{Path, PathBuf};
use std::process;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::thread::JoinHandle;

mod argv;
mod config;
mod ctl;
mod dump;
mod edit;
mod export_import;
mod fsck;
mod genkey;
mod info;
mod init;
mod invite_join;
mod sign_verify;
mod top_log_pcap;

pub(crate) struct Run {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub raw_stdout: Vec<u8>,
}

impl Run {
    fn new(out: Output) -> Self {
        Self {
            success: out.status.success(),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            raw_stdout: out.stdout,
        }
    }

    #[track_caller]
    pub fn succeeds(self) -> String {
        assert!(self.success, "failed: {}", self.stderr);
        self.stdout
    }

    #[track_caller]
    pub fn succeeds_stderr(self) -> String {
        assert!(self.success, "failed: {}", self.stderr);
        self.stderr
    }

    #[track_caller]
    pub fn fails(self) -> String {
        assert!(!self.success, "unexpectedly succeeded: {}", self.stdout);
        self.stderr
    }

    #[track_caller]
    pub fn fails_with(self, needle: &str) -> String {
        let stderr = self.fails();
        assert!(stderr.contains(needle), "expected {needle:?} in: {stderr}");
        stderr
    }
}

/// `NETNAME` removed so the caller's shell cannot change confbase.
pub(crate) fn tinc(args: &[&str]) -> Run {
    tinc_stdin(args, b"")
}

pub(crate) fn tinc_stdin(args: &[&str], stdin: &[u8]) -> Run {
    tinc_with(args, stdin, |_| {})
}

pub(crate) fn tinc_with(args: &[&str], stdin: &[u8], tweak: impl FnOnce(&mut Command)) -> Run {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tincd"));
    cmd.arg0("tinc")
        .args(args)
        .env_remove("NETNAME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tweak(&mut cmd);
    let mut child = cmd.spawn().expect("spawn tinc");
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    Run::new(child.wait_with_output().unwrap())
}

/// Temp dir with `vpn/` as confbase and `tinc.pid`/`tinc.socket`.
pub(crate) struct Conf {
    dir: tempfile::TempDir,
}

impl Conf {
    pub fn bare() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("vpn")).unwrap();
        Self { dir }
    }

    pub fn init(name: &str) -> Self {
        let conf = Self::bare();
        conf.tinc(&["init", name]).succeeds();
        conf
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn base(&self) -> PathBuf {
        self.dir.path().join("vpn")
    }

    pub fn arg(&self) -> String {
        self.base().to_str().unwrap().to_owned()
    }

    pub fn pidfile(&self) -> PathBuf {
        self.dir.path().join("tinc.pid")
    }

    pub fn host(&self, name: &str) -> PathBuf {
        self.base().join("hosts").join(name)
    }

    pub fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.base().join(relative)).unwrap_or_else(|e| panic!("{relative}: {e}"))
    }

    pub fn write(&self, relative: &str, contents: &str) {
        fs::write(self.base().join(relative), contents).unwrap();
    }

    /// `tinc -c BASE --pidfile PIDFILE ARGS`.
    pub fn tinc(&self, args: &[&str]) -> Run {
        self.tinc_stdin(args, b"")
    }

    pub fn tinc_stdin(&self, args: &[&str], stdin: &[u8]) -> Run {
        let base = self.arg();
        let pidfile = self.pidfile();
        let mut full = vec!["-c", &base, "--pidfile", pidfile.to_str().unwrap()];
        full.extend_from_slice(args);
        tinc_stdin(&full, stdin)
    }

    /// Pidfile names this process so `kill(pid, 0)` succeeds.
    fn listen(&self) -> (UnixListener, String) {
        let cookie = format!("{:064x}", rand_cookie());
        fs::write(
            self.pidfile(),
            format!("{} {cookie} 127.0.0.1 port 655\n", std::process::id()),
        )
        .unwrap();
        let socket = self.dir.path().join("tinc.socket");
        let _ = fs::remove_file(&socket);
        (UnixListener::bind(socket).unwrap(), cookie)
    }

    /// One scripted control connection; `finish()` propagates panics.
    pub fn serve(&self, script: impl FnOnce(&mut CtlConn) + Send + 'static) -> FakeDaemon {
        let (listener, cookie) = self.listen();
        let thread = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut conn = CtlConn::greet(stream, &cookie);
            script(&mut conn);
        });
        FakeDaemon(Some(thread))
    }
}

fn rand_cookie() -> u128 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(process::id());
    u128::from(hasher.finish())
}

pub(crate) struct FakeDaemon(Option<JoinHandle<()>>);

impl FakeDaemon {
    pub fn finish(mut self) {
        if let Err(panic) = self.0.take().unwrap().join() {
            panic::resume_unwind(panic);
        }
    }
}

pub(crate) struct CtlConn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl CtlConn {
    fn greet(stream: UnixStream, cookie: &str) -> Self {
        let mut conn = Self {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        };
        let id = conn.recv().expect("ID line");
        assert!(id.contains(&format!("^{cookie}")), "bad cookie: {id}");
        conn.send("0 fakedaemon 17.7");
        conn.send("4 0 1");
        conn
    }

    pub fn recv(&mut self) -> Option<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line).unwrap() {
            0 => None,
            _ => Some(line.trim_end_matches('\n').to_owned()),
        }
    }

    #[track_caller]
    pub fn expect(&mut self, line: &str) {
        assert_eq!(self.recv().as_deref(), Some(line));
    }

    #[track_caller]
    pub fn expect_eof(&mut self) {
        let mut rest = String::new();
        self.reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "", "client sent more");
    }

    pub fn send(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
    }

    pub fn send_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
    }

    pub fn close(&mut self) {
        self.writer.shutdown(Shutdown::Write).unwrap();
    }
}
