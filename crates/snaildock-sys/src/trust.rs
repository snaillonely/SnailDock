//! Generic cryptographic hash helpers shared across system utilities.
//! All release trust roots, Ed25519 envelope verification, slots, and quarantines live
//! exclusively in `crates/snaildock-update`.

use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

pub use snaildock_domain::encode_hex_lower as encode_hex;

pub fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(encode_hex(&h.finalize()))
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    let exp = encode_hex(
        &snaildock_domain::decode_hex_32(expected_hex)
            .ok_or_else(|| anyhow::anyhow!("invalid expected sha256 hex"))?,
    );
    let actual = sha256_file_hex(path)?;
    ensure!(
        actual == exp,
        "SHA-256 mismatch for {}: expected {exp}, got {actual}",
        path.display()
    );
    Ok(())
}
