//! The files in `invitations/`, shared by `tinc` and `tincd`. The name of
//! a file is the state of its invitation, so every step is one rename:
//!
//! | File            | State                                              |
//! |-----------------|----------------------------------------------------|
//! | `HASH`          | open, for whoever shows the cookie first           |
//! | `HASH.KEY`      | started by the device that owns `KEY`, only for it |
//! | `HASH.KEY.done` | the inviter has stored that device's node key      |
//!
//! `HASH` is [`tinc_crypto::invite::cookie_filename`]. C tinc and older
//! versions only look for `HASH`: to them the other two are used up. A
//! rename keeps the mtime, which expiry counts from.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tinc_crypto::b64;
use tinc_crypto::invite::COOKIE_LEN;
use tinc_crypto::sign::PUBLIC_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Open,
    Started,
    Done,
}

/// An invitation that belongs to one device.
#[derive(Debug)]
pub struct Claim {
    key: [u8; PUBLIC_LEN],
    started: PathBuf,
    done: PathBuf,
}

impl Claim {
    /// Claim the invitation `hash` for the device that owns `key`, or find
    /// it again. `None`: it does not exist or belongs to another device.
    ///
    /// # Errors
    /// The rename failed.
    pub fn take(dir: &Path, hash: &str, key: [u8; PUBLIC_LEN]) -> io::Result<Option<Self>> {
        let name = format!("{hash}.{}", b64::encode_urlsafe(&key));
        let claim = Self {
            key,
            started: dir.join(&name),
            done: dir.join(format!("{name}.done")),
        };
        match fs::rename(dir.join(hash), &claim.started) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(claim.current().is_some().then_some(claim)),
        }
    }

    /// Whether the device connected with this key.
    #[must_use]
    pub fn belongs_to(&self, key: &[u8; PUBLIC_LEN]) -> bool {
        self.key == *key
    }

    /// Where the invitation is now. `None` once it was removed.
    #[must_use]
    pub fn current(&self) -> Option<(State, &Path)> {
        if self.done.exists() {
            Some((State::Done, &self.done))
        } else if self.started.exists() {
            Some((State::Started, &self.started))
        } else {
            None
        }
    }

    /// Use the invitation up without a new member.
    ///
    /// # Errors
    /// The removal failed.
    pub fn abandon(&self) -> io::Result<()> {
        fs::remove_file(&self.started)
    }

    /// The node key `stored` is in our hosts/. The device can come back for
    /// the confirmation only if it also connected with that key. C tinc
    /// makes a new connection key each time.
    ///
    /// # Errors
    /// The rename or removal failed.
    pub fn finish(&self, stored: &[u8; PUBLIC_LEN]) -> io::Result<()> {
        if self.belongs_to(stored) {
            fs::rename(&self.started, &self.done)
        } else {
            self.abandon()
        }
    }
}

#[derive(Debug)]
pub struct Invitation {
    pub hash: String,
    pub state: State,
    pub path: PathBuf,
}

fn parse_name(name: &str) -> Option<(&str, State)> {
    let is = |s: &str, len| b64::decode(s).is_some_and(|b| b.len() == len);
    let (hash, state) = match name.split('.').collect::<Vec<_>>()[..] {
        [hash] => (hash, State::Open),
        [hash, key] if is(key, PUBLIC_LEN) => (hash, State::Started),
        [hash, key, "done"] if is(key, PUBLIC_LEN) => (hash, State::Done),
        _ => return None,
    };
    is(hash, COOKIE_LEN).then_some((hash, state))
}

/// Every invitation in `dir`. None if the directory does not exist: the
/// first `tinc invite` creates it.
///
/// # Errors
/// `dir` is unreadable.
pub fn list(dir: &Path) -> io::Result<Vec<Invitation>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some((hash, state)) = entry.file_name().to_str().and_then(parse_name) {
            found.push(Invitation {
                hash: hash.to_owned(),
                state,
                path: entry.path(),
            });
        }
    }
    Ok(found)
}

/// How long the invitation at `path` is still good for. `None`: expired.
///
/// # Errors
/// The file has no readable mtime.
pub fn time_left(path: &Path, now: SystemTime, lifetime: Duration) -> io::Result<Option<Duration>> {
    let created = fs::metadata(path)?.modified()?;
    // A clock that was set back makes an invitation younger, not invalid.
    let age = now.duration_since(created).unwrap_or_default();
    Ok(lifetime.checked_sub(age))
}

/// What [`sweep`] left.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Live {
    pub count: usize,
    /// Until the next one expires.
    pub next_expiry: Option<Duration>,
}

/// Delete expired invitations.
///
/// # Errors
/// `dir` is unreadable.
pub fn sweep(dir: &Path, now: SystemTime, lifetime: Duration) -> io::Result<Live> {
    let mut live = Live::default();
    for invitation in list(dir)? {
        match time_left(&invitation.path, now, lifetime) {
            Ok(None) => {
                // The next sweep tries again.
                let _ = fs::remove_file(&invitation.path);
            }
            Ok(Some(left)) => {
                live.count += 1;
                live.next_expiry = Some(live.next_expiry.map_or(left, |n| n.min(left)));
            }
            // Also when it is gone: `Claim::take` may just have renamed it,
            // and `tinc invite` replaces the key when nothing is live.
            Err(_) => live.count += 1,
        }
    }
    Ok(live)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "AAAAAAAAAAAAAAAAAAAAAAAA";
    const WEEK: Duration = Duration::from_hours(168);

    /// Every state counts as live and expires by the mtime. Other files,
    /// first of all the invitation key, are not touched.
    #[test]
    fn sweep_deletes_expired() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let key = b64::encode_urlsafe(&[1; PUBLIC_LEN]);
        let other = ["ed25519_key.priv", &format!("{HASH}.used"), &HASH[1..]];
        for name in other {
            fs::write(dir.join(name), "").unwrap();
        }
        for name in [
            HASH.to_owned(),
            format!("{HASH}.{key}"),
            format!("{HASH}.{key}.done"),
        ] {
            fs::write(dir.join(name), "").unwrap();
        }
        let now = SystemTime::now() + Duration::from_hours(1);
        let live = sweep(dir, now, WEEK).unwrap();
        assert_eq!(live.count, 3);
        let left = live.next_expiry.unwrap();
        assert!(left + Duration::from_mins(59) <= WEEK, "{left:?}");

        let now = SystemTime::now() + WEEK + Duration::from_secs(1);
        assert_eq!(sweep(dir, now, WEEK).unwrap(), Live::default());
        assert_eq!(fs::read_dir(dir).unwrap().count(), other.len());
        assert_eq!(
            sweep(&dir.join("none"), now, WEEK).unwrap(),
            Live::default()
        );
    }
}
