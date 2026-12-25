//! `tinc-auth` as a subprocess, against a fake daemon.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::thread;

mod argv;
mod auth_http;
mod idp_http;

const COOKIE: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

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

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    fn base(&self) -> PathBuf {
        self.dir.path().join("vpn")
    }

    fn pidfile(&self) -> PathBuf {
        self.dir.path().join("tinc.pid")
    }

    pub fn write(&self, relative: &str, contents: &str) {
        fs::write(self.base().join(relative), contents).unwrap();
    }

    /// A daemon answering `REQ_LOOKUP_ADDR` from `table` (address →
    /// `SUBNET OWNER`), the way it routes. Detached. The pidfile names
    /// this process so `kill(pid, 0)` succeeds.
    pub fn serve_lookup(&self, table: &'static [(&'static str, &'static str)]) {
        fs::write(
            self.pidfile(),
            format!("{} {COOKIE} 127.0.0.1 port 655\n", process::id()),
        )
        .unwrap();
        let listener = UnixListener::bind(self.dir.path().join("tinc.socket")).unwrap();
        thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                thread::spawn(move || {
                    let mut ctl = CtlConn::greet(stream);
                    let line = ctl.recv().unwrap();
                    let addr = line.strip_prefix("18 16 ").expect("REQ_LOOKUP_ADDR");
                    if let Some((_, row)) = table.iter().find(|(a, _)| *a == addr) {
                        ctl.send(&format!("18 16 {row}"));
                    }
                    ctl.send("18 16");
                });
            }
        });
    }
}

struct CtlConn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl CtlConn {
    fn greet(stream: UnixStream) -> Self {
        let mut conn = Self {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        };
        let id = conn.recv().expect("ID line");
        assert!(id.contains(&format!("^{COOKIE}")), "bad cookie: {id}");
        conn.send("0 fakedaemon 17.7");
        conn.send("4 0 1");
        conn
    }

    fn recv(&mut self) -> Option<String> {
        self.reader.by_ref().lines().next().map(Result::unwrap)
    }

    fn send(&mut self, line: &str) {
        writeln!(self.writer, "{line}").unwrap();
    }
}

/// `tinc-auth` child, killed on drop.
pub(crate) struct AuthDaemon(Child);

impl Drop for AuthDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl AuthDaemon {
    pub fn spawn(conf: &Conf, args: &[&str]) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_tinc-auth"))
            .arg("-c")
            .arg(conf.base())
            .args(["-n", "mesh", "--pidfile"])
            .arg(conf.pidfile())
            .args(args)
            .env_remove("LISTEN_PID")
            .env_remove("LISTEN_FDS")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    /// Blocks until `listening`; the `IdP` port if one was announced.
    pub fn wait_ready(&mut self) -> Option<u16> {
        let stderr = self.0.stderr.take().unwrap();
        let mut idp_port = None;
        let mut seen = String::new();
        for line in BufReader::new(stderr).lines() {
            let line = line.unwrap();
            seen.push_str(&line);
            seen.push('\n');
            if let Some(addr) = line.strip_prefix("tinc-auth: IdP listening on ") {
                idp_port = Some(addr.rsplit_once(':').unwrap().1.parse().unwrap());
            }
            if line.starts_with("tinc-auth: listening") {
                return idp_port;
            }
        }
        panic!("tinc-auth exited: {seen}");
    }

    /// Expects it to exit with an error that contains `needle`.
    #[track_caller]
    pub fn fails_with(mut self, needle: &str) {
        let mut stderr = String::new();
        let mut pipe = self.0.stderr.take().unwrap();
        pipe.read_to_string(&mut stderr).unwrap();
        assert!(!self.0.wait().unwrap().success(), "{stderr}");
        assert!(stderr.contains(needle), "expected {needle:?} in: {stderr}");
    }
}

pub(crate) struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn read(stream: impl Read) -> Self {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut headers = Vec::new();
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line.trim_end().is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
        let mut body = Vec::new();
        reader.read_to_end(&mut body).unwrap();
        Self {
            status,
            headers,
            body,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
}
