//! Key generation and PEM I/O. The thin glue between `tinc-crypto::sign`
//! and `tinc-conf::pem` that `tinc` and `tinc-auth` share.
//!
//! ## On-disk layout
//!
//! Private key file: `private[64] || public[32]` = 96 bytes, wrapped in
//! `-----BEGIN ED25519 PRIVATE KEY-----`. See the `tinc-conf::pem`
//! module doc for the struct-overlap layout. `SigningKey::from_blob`
//! expects the same.
//!
//! Public key file: `public[32]`, wrapped in `-----BEGIN ED25519 PUBLIC
//! KEY-----`. One body line (32 bytes → 43 b64 chars).

use std::fs::File;
use std::path::Path;

use rand_core::Rng;
use tinc_crypto::os_rng;
use zeroize::Zeroizing;

use std::io;
use std::path::PathBuf;
use tinc_conf::Config;
use tinc_conf::pem::{PemError, read_pem};
use tinc_crypto::b64;
use tinc_crypto::sign::{PUBLIC_LEN, SigningKey};

/// PEM type strings. "ED25519", not "Ed25519": on-disk format.
pub const TY_PRIVATE: &str = "ED25519 PRIVATE KEY";
pub const TY_PUBLIC: &str = "ED25519 PUBLIC KEY";

/// `sizeof(struct ecdsa)`. The private blob length.
const PRIVATE_BLOB_LEN: usize = 96;

/// 32 bytes of OS entropy → expanded keypair. The seed is zeroized
/// before return.
///
/// # Panics
/// Only if the OS RNG fails (`OsRng::fill_bytes` panics). At that point
/// you have bigger problems than key generation.
#[must_use]
pub fn generate() -> SigningKey {
    let mut seed = Zeroizing::new([0u8; 32]);
    os_rng().fill_bytes(&mut *seed);
    SigningKey::from_seed(&seed)
}

/// open + `read_pem` + length-checked copy into a fixed array.
fn read_blob<const N: usize>(path: &Path, ty: &str) -> Result<[u8; N], LoadError> {
    let f = File::open(path).map_err(|err| LoadError::Io {
        path: path.to_owned(),
        err,
    })?;
    read_blob_from(f, path, ty)
}

fn read_blob_from<const N: usize>(f: File, path: &Path, ty: &str) -> Result<[u8; N], LoadError> {
    let blob = read_pem(f, ty, N).map_err(|err| LoadError::Pem {
        path: path.to_owned(),
        err,
    })?;
    let mut arr = [0u8; N];
    arr.copy_from_slice(&blob);
    Ok(arr)
}

/// `ecdsa_read_pem_private_key`. Loads the full keypair from a private
/// key file (the file holds both halves).
///
/// # Errors
/// `LoadError::Pem` for missing/malformed armor or wrong size,
/// `LoadError::Io` for `fopen` failure.
pub fn read_private(path: &Path) -> Result<SigningKey, LoadError> {
    read_blob::<PRIVATE_BLOB_LEN>(path, TY_PRIVATE).map(|b| SigningKey::from_blob(&b))
}

/// [`read_private`] for a file that is already open. `path` is for errors.
///
/// # Errors
/// `LoadError::Pem` as there.
pub(crate) fn read_private_from(f: File, path: &Path) -> Result<SigningKey, LoadError> {
    read_blob_from::<PRIVATE_BLOB_LEN>(f, path, TY_PRIVATE).map(|b| SigningKey::from_blob(&b))
}

/// `ecdsa_read_pem_public_key`. Just the 32 bytes.
///
/// # Errors
/// Same as [`read_private`].
pub fn read_public(path: &Path) -> Result<[u8; PUBLIC_LEN], LoadError> {
    read_blob(path, TY_PUBLIC)
}

/// Public-key lookup as the daemon does it: `Ed25519PublicKey` config
/// line (tinc-b64), else PEM at `Ed25519PublicKeyFile` or `default_path`.
///
/// Returns `None` for any failure (bad b64, wrong length, file/PEM
/// missing) — callers either treat all as "no usable key" (fsck) or
/// emit one generic message (verify).
#[must_use]
pub fn load_public_from_config(cfg: &Config, default_path: &Path) -> Option<[u8; PUBLIC_LEN]> {
    // Bad b64 is `None`, not a fall-through — a malformed line is a
    // config bug, not a "look elsewhere" hint.
    if let Some(entry) = cfg.lookup("Ed25519PublicKey").next() {
        b64::decode(entry.get_str())?.try_into().ok()
    } else {
        let pem_path = cfg
            .lookup("Ed25519PublicKeyFile")
            .next()
            .map_or_else(|| default_path.to_owned(), |e| e.get_str().into());
        read_public(&pem_path).ok()
    }
}

/// Key file load failure. Wraps the inner errors with the path for
/// diagnostic quality.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("Could not open {}: {err}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        err: io::Error,
    },
    #[error("Could not read key from {}: {err}", path.display())]
    Pem {
        path: PathBuf,
        #[source]
        err: PemError,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;
    use tinc_crypto::sign::verify;

    // Written by `sptps_keypair` of C tinc.
    const C_PRIVATE: &str = "\
-----BEGIN ED25519 PRIVATE KEY-----
QyFRVqXAZX9ZTUJq45bovmapbH2oqIa8EeEEuJpwpTHIng71wh6HlGD/0KjLVngk
D8l/bHLC2YJ5QS/KNkXFZytFLCdsf8L+wSNe4rQTLlkA+tPqKrdPC97jIVCA5R6s
-----END ED25519 PRIVATE KEY-----
";
    const C_PUBLIC: &str = "\
-----BEGIN ED25519 PUBLIC KEY-----
cbxiQH7H/iPsUjH+K00SJJgf7jqya3jQ/+ISlAQekOL
-----END ED25519 PUBLIC KEY-----
";

    /// Covers the layout (private || public) and the type strings.
    #[test]
    fn reads_keys_of_c_tinc() {
        let (_dir, private) = testutil::scratch_file("k.priv", C_PRIVATE);
        let (_dir2, public) = testutil::scratch_file("k.pub", C_PUBLIC);
        let sk = read_private(&private).unwrap();
        let pk = read_public(&public).unwrap();
        assert_eq!(sk.public_key(), &pk);
        verify(&pk, b"msg", &sk.sign(b"msg")).unwrap();
    }

    #[test]
    fn wrong_type_fails() {
        let (_dir, public) = testutil::scratch_file("k.pub", C_PUBLIC);
        assert!(matches!(
            read_private(&public),
            Err(LoadError::Pem {
                err: PemError::NotFound,
                ..
            })
        ));
    }
}
