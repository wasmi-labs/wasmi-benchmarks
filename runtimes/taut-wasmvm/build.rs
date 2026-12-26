use std::env;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

const WASMVM_VERSION: &str = "0.1.1";
const EXPECTED_ABI_VERSION_DEFINE: &str = "#define WASMVM_ABI_VERSION 101";

// SHA-256 digests for official `taut-lang/wasmvm` v0.1.1 release archives.
const SHA256_AARCH64_APPLE_DARWIN: &str =
    "34b016c4bcc811f5c3b7f019030a4755b6482703f36b50d61031f0b42c7471f5";
const SHA256_X86_64_UNKNOWN_LINUX_GNU: &str =
    "d9af08c4a03855fd6e4351531b97a3bed11b4fd2efdd57cbeb018661d9676384";
const SHA256_AARCH64_UNKNOWN_LINUX_GNU: &str =
    "bf21db940a81779af1137f4288be35ccccca52eff48a06542800660f861a76e1";

fn main() {
    println!("cargo:rerun-if-env-changed=WASMVM_LIB_DIR");
    println!("cargo:rerun-if-env-changed=WASMVM_INCLUDE_DIR");

    let target = env::var("TARGET").expect("TARGET env var not set by Cargo");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    let (lib_dir, include_dir) = resolve_wasmvm_dirs(&target);

    let static_lib = lib_dir.join("libwasmvm.a");
    if !static_lib.is_file() {
        panic!(
            "rt-taut-wasmvm: expected static library at `{}`.\n\
             Build it from `taut-lang/wasmvm` with:\n\
               taut build --lib static --backend kova --opt O3 vm -o libwasmvm.a\n\
             and point `WASMVM_LIB_DIR` at the containing directory.",
            static_lib.display()
        );
    }

    if let Some(inc_dir) = &include_dir {
        verify_header(inc_dir);
    }

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=wasmvm");

    match target_os.as_str() {
        "macos" => {
            println!("cargo:rustc-link-lib=m");
            println!("cargo:rustc-link-lib=pthread");
        }
        "linux" => {
            println!("cargo:rustc-link-lib=m");
            println!("cargo:rustc-link-lib=pthread");
            println!("cargo:rustc-link-lib=dl");
        }
        other => {
            panic!(
                "rt-taut-wasmvm: unsupported target OS `{other}` \
                 (supported: macos aarch64, linux x86_64/aarch64)"
            );
        }
    }

    // If a companion `libkova.{dylib,so}` sits alongside `libwasmvm.a` (as in official
    // release tarballs), surface its path for Tier-2 Kova JIT discovery and add an rpath.
    let libkova_name = match target_os.as_str() {
        "macos" => "libkova.dylib",
        "linux" => "libkova.so",
        _ => "",
    };
    if !libkova_name.is_empty() {
        let bundled_libkova = lib_dir.join(libkova_name);
        if bundled_libkova.is_file() {
            println!(
                "cargo:rustc-env=WASMVM_BUNDLED_LIBKOVA={}",
                bundled_libkova.display()
            );
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
        }
    }
}

fn resolve_wasmvm_dirs(target: &str) -> (PathBuf, Option<PathBuf>) {
    if let Ok(lib_dir_raw) = env::var("WASMVM_LIB_DIR") {
        let lib_dir = PathBuf::from(lib_dir_raw);
        let lib_path = lib_dir.join("libwasmvm.a");
        println!("cargo:rerun-if-changed={}", lib_path.display());

        let include_dir = env::var("WASMVM_INCLUDE_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let sibling = lib_dir.parent().map(|p| p.join("include"));
                sibling.filter(|p| p.join("wasmvm.h").is_file())
            });
        return (lib_dir, include_dir);
    }

    download_and_extract_release(target)
}

fn verify_header(include_dir: &Path) {
    let header = include_dir.join("wasmvm.h");
    println!("cargo:rerun-if-changed={}", header.display());
    let contents = fs::read_to_string(&header).unwrap_or_else(|err| {
        panic!(
            "rt-taut-wasmvm: failed to read `{}`: {err}",
            header.display()
        )
    });
    if !contents.contains(EXPECTED_ABI_VERSION_DEFINE) {
        panic!(
            "rt-taut-wasmvm: `{}` does not declare `{EXPECTED_ABI_VERSION_DEFINE}`; \
             please use Taut WasmVM C-ABI v101 (v{WASMVM_VERSION}+).",
            header.display()
        );
    }
}

fn release_asset_for_target(target: &str) -> (&'static str, &'static str) {
    match target {
        "aarch64-apple-darwin" => ("aarch64-apple-darwin", SHA256_AARCH64_APPLE_DARWIN),
        "x86_64-unknown-linux-gnu" => ("x86_64-unknown-linux-gnu", SHA256_X86_64_UNKNOWN_LINUX_GNU),
        "aarch64-unknown-linux-gnu" => (
            "aarch64-unknown-linux-gnu",
            SHA256_AARCH64_UNKNOWN_LINUX_GNU,
        ),
        other => panic!(
            "rt-taut-wasmvm: no prebuilt Taut WasmVM v{WASMVM_VERSION} release archive for \
             target `{other}`.\n\
             Supported prebuilt targets: aarch64-apple-darwin, x86_64-unknown-linux-gnu, \
             aarch64-unknown-linux-gnu.\n\
             For custom targets or local builds, set `WASMVM_LIB_DIR` (and optionally \
             `WASMVM_INCLUDE_DIR`)."
        ),
    }
}

fn download_and_extract_release(target: &str) -> (PathBuf, Option<PathBuf>) {
    let (asset_target, expected_sha256) = release_asset_for_target(target);
    if expected_sha256.starts_with("TODO_PIN_") || expected_sha256.len() != 64 {
        panic!(
            "rt-taut-wasmvm: prebuilt release SHA-256 for `v{WASMVM_VERSION}` ({asset_target}) \
             is not pinned yet (`{expected_sha256}`).\n\
             Either pin the SHA-256 digest in `runtimes/taut-wasmvm/build.rs` after publishing \
             `taut-lang/wasmvm` v{WASMVM_VERSION}, or set `WASMVM_LIB_DIR` (and \
             `WASMVM_INCLUDE_DIR`) to use a locally built `libwasmvm.a`."
        );
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set by Cargo"));
    let root_dir = out_dir.join(format!("wasmvm-v{WASMVM_VERSION}-{asset_target}"));
    let lib_dir = root_dir.join("lib");
    let include_dir = root_dir.join("include");
    let stamp_file = root_dir.join(".sha256");

    if lib_dir.join("libwasmvm.a").is_file()
        && include_dir.join("wasmvm.h").is_file()
        && fs::read_to_string(&stamp_file)
            .map(|s| s.trim().eq_ignore_ascii_case(expected_sha256))
            .unwrap_or(false)
    {
        return (lib_dir, Some(include_dir));
    }

    let archive_name = format!("wasmvm-v{WASMVM_VERSION}-{asset_target}.tar.gz");
    let url = format!(
        "https://github.com/taut-lang/wasmvm/releases/download/v{WASMVM_VERSION}/{archive_name}"
    );
    let tmp_archive = out_dir.join(format!("{archive_name}.part"));

    let _ = fs::remove_file(&tmp_archive);
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "--connect-timeout", "30", "-o"])
        .arg(&tmp_archive)
        .arg(&url)
        .status()
        .unwrap_or_else(|err| {
            panic!(
                "rt-taut-wasmvm: failed to invoke `curl` to download `{url}`: {err}.\n\
                 Install `curl` or provide a local build via `WASMVM_LIB_DIR`."
            )
        });
    if !status.success() {
        let _ = fs::remove_file(&tmp_archive);
        panic!(
            "rt-taut-wasmvm: failed to download `{url}` (curl exited with {status}).\n\
             Check network connectivity or provide a local build via `WASMVM_LIB_DIR`."
        );
    }

    let actual_sha256 = sha256_file(&tmp_archive).unwrap_or_else(|err| {
        let _ = fs::remove_file(&tmp_archive);
        panic!("rt-taut-wasmvm: failed to hash downloaded archive: {err}");
    });
    if !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(&tmp_archive);
        panic!(
            "rt-taut-wasmvm: SHA-256 mismatch for `{url}`!\n\
             \texpected: {expected_sha256}\n\
             \tactual:   {actual_sha256}"
        );
    }

    let _ = fs::remove_dir_all(&root_dir);
    fs::create_dir_all(&root_dir).expect("failed to create extraction directory in OUT_DIR");

    let tar_status = Command::new("tar")
        .args(["-xzf"])
        .arg(&tmp_archive)
        .arg("-C")
        .arg(&root_dir)
        .status()
        .unwrap_or_else(|err| {
            let _ = fs::remove_file(&tmp_archive);
            panic!("rt-taut-wasmvm: failed to invoke `tar`: {err}");
        });
    let _ = fs::remove_file(&tmp_archive);
    if !tar_status.success() {
        let _ = fs::remove_dir_all(&root_dir);
        panic!("rt-taut-wasmvm: `tar -xzf` failed with {tar_status}");
    }

    fs::write(&stamp_file, format!("{actual_sha256}\n"))
        .expect("failed to write SHA-256 cache stamp");

    (lib_dir, Some(include_dir))
}

/// Minimal FIPS 180-4 SHA-256 implementation to keep `build.rs` dependency-free.
fn sha256_file(path: &Path) -> io::Result<String> {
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

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        let (words, _) = block.as_chunks::<4>();
        for (i, chunk) in words.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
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

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut reader = BufReader::new(File::open(path)?);
    let mut buf = [0u8; 64 * 1024];
    let mut rem = [0u8; 64];
    let mut rem_len = 0usize;
    let mut total_bytes = 0u64;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.checked_add(n as u64).expect("file too large");
        let mut slice = &buf[..n];
        if rem_len > 0 {
            let take = (64 - rem_len).min(slice.len());
            rem[rem_len..rem_len + take].copy_from_slice(&slice[..take]);
            rem_len += take;
            slice = &slice[take..];
            if rem_len == 64 {
                compress(&mut state, &rem);
                rem_len = 0;
            }
        }
        let (blocks, tail) = slice.as_chunks::<64>();
        for block in blocks {
            compress(&mut state, block);
        }
        if !tail.is_empty() {
            rem[..tail.len()].copy_from_slice(tail);
            rem_len = tail.len();
        }
    }

    let bit_len = total_bytes.checked_mul(8).expect("bit length overflow");
    rem[rem_len] = 0x80;
    rem_len += 1;
    if rem_len > 56 {
        rem[rem_len..64].fill(0);
        compress(&mut state, &rem);
        rem.fill(0);
    } else {
        rem[rem_len..56].fill(0);
    }
    rem[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress(&mut state, &rem);

    let mut hex = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{word:08x}");
    }
    Ok(hex)
}
