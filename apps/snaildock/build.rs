use std::fs;
use std::path::{Path, PathBuf};

/// Compute a deterministic SHA-256 functional code fingerprint over the unified GPUI App's
/// actual source files, workspace crates, dependency lockfile, Cargo features/profile, full
/// vendored GPUI sources, and embedded assets (`B5`).
///
/// Intentionally EXCLUDES `SNAILDOCK_BUILD_NUMBER`, `SNAILDOCK_RELEASE_VERSION`,
/// `SNAILDOCK_COMMIT_SHA`, `Info.plist`, timestamps, Apple `codesign`, and `snaildock-muxd`
/// so pure build/signature or muxd-only releases can swap on disk (`InstallOnly`) without
/// restarting the running GPUI App window.
fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(&manifest_dir)
        .to_path_buf();

    let watch_entries: &[&str] = &[
        "Cargo.lock",
        "apps/snaildock/Cargo.toml",
        "apps/snaildock/src",
        "assets",
        "crates/snaildock-adapters/Cargo.toml",
        "crates/snaildock-adapters/src",
        "crates/snaildock-code/Cargo.toml",
        "crates/snaildock-code/src",
        "crates/snaildock-code-gpui/Cargo.toml",
        "crates/snaildock-code-gpui/src",
        "crates/snaildock-document/Cargo.toml",
        "crates/snaildock-document/src",
        "crates/snaildock-domain/Cargo.toml",
        "crates/snaildock-domain/src",
        "crates/snaildock-markdown/Cargo.toml",
        "crates/snaildock-markdown/src",
        "crates/snaildock-markdown-gpui/Cargo.toml",
        "crates/snaildock-markdown-gpui/src",
        "crates/snaildock-platform/Cargo.toml",
        "crates/snaildock-platform/src",
        "crates/snaildock-runtime/Cargo.toml",
        "crates/snaildock-runtime/src",
        "crates/snaildock-storage/Cargo.toml",
        "crates/snaildock-storage/src",
        "crates/snaildock-sys/Cargo.toml",
        "crates/snaildock-sys/src",
        "crates/snaildock-terminal/Cargo.toml",
        "crates/snaildock-terminal/src",
        "crates/snaildock-ui/Cargo.toml",
        "crates/snaildock-ui/src",
        "crates/snaildock-update/Cargo.toml",
        "crates/snaildock-update/src",
        "vendor/gpui/Cargo.toml",
        "vendor/gpui/src",
    ];

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for rel in watch_entries {
        let abs = repo_root.join(rel);
        println!("cargo:rerun-if-changed={}", abs.display());
        collect_files(&repo_root, &abs, &mut files);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(b"SnailDock.AppCodeFp.v2\0");
    let mut build_knobs: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k == "PROFILE" || k == "TARGET" || k.starts_with("CARGO_FEATURE_"))
        .collect();
    build_knobs.sort_by(|a, b| a.0.cmp(&b.0));
    for (k, v) in &build_knobs {
        hasher.update(&(k.len() as u64).to_be_bytes());
        hasher.update(k.as_bytes());
        hasher.update(&(v.len() as u64).to_be_bytes());
        hasher.update(v.as_bytes());
    }
    for (rel_key, path) in &files {
        hasher.update(&(rel_key.len() as u64).to_be_bytes());
        hasher.update(rel_key.as_bytes());
        if let Ok(bytes) = fs::read(path) {
            hasher.update(&(bytes.len() as u64).to_be_bytes());
            hasher.update(&bytes);
        }
    }
    let digest = hasher.finalize();
    let hex = encode_hex_lower(&digest);
    println!("cargo:rustc-env=SNAILDOCK_APP_CODE_FP={hex}");
}

fn collect_files(root: &Path, path: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.is_file() {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        out.push((rel, path.to_path_buf()));
        return;
    }
    if meta.is_dir() {
        let Ok(rd) = fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
        children.sort();
        for child in children {
            if child
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            collect_files(root, &child, out);
        }
    }
}

fn encode_hex_lower(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Minimal pure-Rust FIPS 180-4 SHA-256 so `build.rs` needs zero build-dependencies.
struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(h);
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            self.update(&pad[..64 - self.buf_len]);
        }
        let pad = [0u8; 56];
        self.update(&pad[..56 - self.buf_len]);
        self.update(&bit_len.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}
