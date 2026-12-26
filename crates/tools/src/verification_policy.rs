use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::handlers::is_known_safe_read_only_command;

const SHA256_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_STAT_CACHE_ENTRIES: usize = 65_536;
/// Racy-git freshness window: files modified within the last 2s are always re-hashed
/// to eliminate false cache hits on rapid same-length writes within one OS timer tick.
const STAT_CACHE_RACY_WINDOW_NS: i128 = 2_000_000_000;

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming FIPS 180-4 SHA-256 hasher (zero heap allocation, O(1) memory).
#[derive(Debug, Clone)]
pub struct Sha256Hasher {
    state: [u32; 8],
    total_len: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            total_len: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            self.compress_block(&block);
            self.buf_len = 0;
            data = &data[need..];
        }

        let (chunks, rem) = data.as_chunks::<64>();
        for chunk in chunks {
            self.compress_block(chunk);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress_block(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress_block(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }

    #[inline]
    fn compress_block(&mut self, chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        let (words, _) = chunk.as_chunks::<4>();
        for (i, &word) in words.iter().enumerate() {
            w[i] = u32::from_be_bytes(word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(hh);
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 hex digest (zero external dependencies).
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Streams a file in 64KB chunks to compute its SHA-256 hex digest in O(1) memory.
pub fn sha256_file_streaming(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = vec![0u8; SHA256_STREAM_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

#[derive(Debug, Clone)]
struct StatCacheEntry {
    len: u64,
    mtime_ns: i128,
    digest: String,
}

fn global_stat_cache() -> &'static RwLock<HashMap<PathBuf, StatCacheEntry>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, StatCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn now_unix_nanos() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn metadata_mtime_nanos(meta: &fs::Metadata) -> Option<i128> {
    let modified = meta.modified().ok()?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(dur) => Some(dur.as_nanos() as i128),
        Err(err) => Some(-(err.duration().as_nanos() as i128)),
    }
}

fn hash_file_with_stat_cache(
    path: &Path,
    now_ns: Option<i128>,
    scratch: &mut [u8],
) -> std::io::Result<String> {
    let meta = fs::metadata(path)?;
    let len = meta.len();
    let mtime_ns = metadata_mtime_nanos(&meta);

    let cache_eligible = now_ns.zip(mtime_ns)
        .is_some_and(|(now, m)| now.saturating_sub(m) >= STAT_CACHE_RACY_WINDOW_NS);
    if cache_eligible
        && let Some(m) = mtime_ns
        && let Ok(guard) = global_stat_cache().read()
        && let Some(entry) = guard.get(path)
        && entry.len == len
        && entry.mtime_ns == m
    {
        return Ok(entry.digest.clone());
    }

    let mut file = File::open(path)?;
    let mut hasher = Sha256Hasher::new();
    loop {
        let n = file.read(scratch)?;
        if n == 0 {
            break;
        }
        hasher.update(&scratch[..n]);
    }
    let digest = hasher.finalize_hex();

    if let Some(m) = mtime_ns
        && let Ok(mut guard) = global_stat_cache().write()
    {
        if guard.len() >= MAX_STAT_CACHE_ENTRIES {
            // Bounded O(N) sweep clearing oldest/half entries to prevent unbounded growth in daemon.
            let target_keep = MAX_STAT_CACHE_ENTRIES / 2;
            let mut drop_count = guard.len().saturating_sub(target_keep);
            guard.retain(|_, _| {
                if drop_count > 0 {
                    drop_count -= 1;
                    false
                } else {
                    true
                }
            });
        }
        guard.insert(
            path.to_path_buf(),
            StatCacheEntry {
                len,
                mtime_ns: m,
                digest: digest.clone(),
            },
        );
    }

    Ok(digest)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDiff {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

impl WorkspaceDiff {
    pub fn is_clean(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }

    pub fn all_changed_paths(&self) -> Vec<String> {
        let mut all =
            Vec::with_capacity(self.added.len() + self.modified.len() + self.deleted.len());
        all.extend(self.added.iter().cloned());
        all.extend(self.modified.iter().cloned());
        all.extend(self.deleted.iter().cloned());
        all.sort();
        all.dedup();
        all
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceCleanlinessSnapshot {
    pub files: BTreeMap<String, String>,
    pub fingerprint: String,
}

impl WorkspaceCleanlinessSnapshot {
    pub fn capture(root: &Path) -> std::io::Result<Self> {
        Self::capture_inner(root, Some(now_unix_nanos()))
    }

    /// Verification across a user-approved rollback must not inherit a stale
    /// (length, mtime) cache hit. A missing root is never an empty checkpoint.
    pub fn capture_verified(root: &Path) -> std::io::Result<Self> {
        Self::capture_inner(root, None)
    }

    /// Whether the directory filter covers this canonical, slash-separated
    /// relative file path. Callers still need to check live links and file type.
    pub fn includes_path(rel: &str) -> bool {
        rel.rsplit_once('/')
            .is_none_or(|(parent, _)| !parent.split('/').any(should_skip_snapshot_dir))
    }

    fn capture_inner(root: &Path, now_ns: Option<i128>) -> std::io::Result<Self> {
        let mut files = BTreeMap::new();
        if now_ns.is_none() || root.is_dir() {
            let mut scratch = vec![0u8; SHA256_STREAM_CHUNK_BYTES];
            walk_snapshot(root, root, now_ns, &mut scratch, &mut files)?;
        }
        let fingerprint = Self::fingerprint_files(&files);
        Ok(Self { files, fingerprint })
    }

    /// Hash an already measured file map in the same order used on disk.
    pub fn fingerprint_files(files: &BTreeMap<String, String>) -> String {
        let mut hasher = Sha256Hasher::new();
        for (rel, digest) in files {
            hasher.update(rel.as_bytes());
            hasher.update(b":");
            hasher.update(digest.as_bytes());
            hasher.update(b"\n");
        }
        hasher.finalize_hex()
    }

    pub fn diff(&self, after: &Self) -> WorkspaceDiff {
        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut deleted = Vec::new();

        for (path, after_hash) in &after.files {
            match self.files.get(path) {
                None => added.push(path.clone()),
                Some(before_hash) if before_hash != after_hash => modified.push(path.clone()),
                Some(_) => {}
            }
        }
        for path in self.files.keys() {
            if !after.files.contains_key(path) {
                deleted.push(path.clone());
            }
        }

        WorkspaceDiff {
            added,
            modified,
            deleted,
        }
    }
}

fn should_skip_snapshot_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | ".openo1" | "node_modules" | "__pycache__" | ".pytest_cache"
    )
}

fn walk_snapshot(
    root: &Path,
    dir: &Path,
    now_ns: Option<i128>,
    scratch: &mut [u8],
    out: &mut BTreeMap<String, String>,
) -> std::io::Result<()> {
    // The BTreeMap already orders every key for hashing. Do not allocate
    // and sort a second copy of each directory's entries.
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if entry.metadata()?.file_attributes() & 0x400 != 0 {
                continue;
            }
        }
        let path = entry.path();
        if file_type.is_dir() {
            if should_skip_snapshot_dir(&entry.file_name().to_string_lossy()) {
                continue;
            }
            walk_snapshot(root, &path, now_ns, scratch, out)?;
        } else if file_type.is_file() {
            let rel = path.strip_prefix(root).unwrap_or(&path).to_str()
                .ok_or_else(|| std::io::Error::new(
                    std::io::ErrorKind::InvalidData, "non-UTF-8 workspace path",
                ))?;
            #[cfg(windows)]
            let rel = rel.replace('\\', "/");
            #[cfg(not(windows))]
            let rel = rel.to_owned();
            let digest = hash_file_with_stat_cache(&path, now_ns, scratch)?;
            out.insert(rel, digest);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationCommandClass {
    ReadOnly,
    CargoCheckOrTest,
    PythonTest,
    JsOrGoTest,
    CustomAllowlisted,
}

#[derive(Debug, Clone)]
pub struct VerificationShellPolicy {
    pub scratch_dir: PathBuf,
    pub extra_allowed_prefixes: Vec<String>,
}

impl VerificationShellPolicy {
    pub fn new(scratch_dir: PathBuf) -> Self {
        Self {
            scratch_dir,
            extra_allowed_prefixes: Vec::new(),
        }
    }

    pub fn with_extra_prefixes(mut self, prefixes: Vec<String>) -> Self {
        self.extra_allowed_prefixes = prefixes;
        self
    }

    /// Classify an *already executed*, policy-controlled command for acceptance.
    /// The execution allowlist is deliberately broader: inspection, formatting,
    /// linting, discovery and help are useful but do not establish a passing build.
    /// This predicate never grants permission to run a command.
    pub fn counts_as_build_or_test(raw: &str) -> bool {
        let tokens = split_words(raw.trim());
        let Some(program) = tokens.first() else {
            return false;
        };
        let program = program.to_ascii_lowercase();
        let program = program.strip_suffix(".exe").unwrap_or(&program);
        let sub = tokens.get(1).map(String::as_str);
        let recognized = match program {
            "cargo" => matches!(sub, Some("check" | "test")),
            "pytest" => true,
            "python" | "python3" | "py" => {
                sub == Some("-m")
                    && matches!(
                        tokens.get(2).map(String::as_str),
                        Some("pytest" | "unittest")
                    )
            }
            "npm" | "pnpm" | "yarn" | "go" => sub == Some("test"),
            _ => false,
        };
        recognized
            && !tokens[1..].iter().any(|arg| {
                let flag = arg.split('=').next().unwrap_or(arg);
                matches!(
                    flag,
                    "-h" | "--help"
                        | "-V"
                        | "--version"
                        | "--list"
                        | "-list"
                        | "--dry-run"
                        | "--dryrun"
                        | "--no-exec"
                        | "--collect-only"
                        | "--collectonly"
                        | "--fixtures"
                        | "--fixtures-per-test"
                        | "--markers"
                        | "--setup-plan"
                        | "--setup-only"
                        | "--if-present"
                        | "--ignore-scripts"
                        | "--listTests"
                        | "--showConfig"
                        | "--passWithNoTests"
                ) || (program == "go" && matches!(flag, "-n" | "-exec" | "-test.list"))
                    || (program == "cargo" && flag == "--unit-graph")
            })
    }

    pub fn env_overrides(&self) -> Vec<(String, String)> {
        let cargo_target = self.scratch_dir.join("cargo-target");
        let tmp_dir = self.scratch_dir.join("tmp");
        let _ = fs::create_dir_all(&cargo_target);
        let _ = fs::create_dir_all(&tmp_dir);
        let tmp_str = tmp_dir.display().to_string();
        vec![
            (
                "CARGO_TARGET_DIR".to_string(),
                cargo_target.display().to_string(),
            ),
            ("TMPDIR".to_string(), tmp_str.clone()),
            ("TEMP".to_string(), tmp_str.clone()),
            ("TMP".to_string(), tmp_str),
            ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()),
        ]
    }

    pub fn is_allowed_verification_command(
        &self,
        raw: &str,
    ) -> Result<VerificationCommandClass, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("verification command must not be empty".to_string());
        }

        let forbidden_chars = [
            '>', '<', ';', '|', '&', '`', '(', ')', '{', '}', '\n', '\r', '\0',
        ];
        if trimmed.chars().any(|c| forbidden_chars.contains(&c))
            || trimmed.contains("$(")
            || trimmed.contains("${")
        {
            return Err(
                "verification shell forbids redirection, pipes, subshells, script blocks, and command chaining"
                    .to_string(),
            );
        }

        if is_known_safe_read_only_command(trimmed) {
            return Ok(VerificationCommandClass::ReadOnly);
        }

        let tokens = split_words(trimmed);
        let Some(first) = tokens.first() else {
            return Err("empty verification command".to_string());
        };
        let cmd = first
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(first)
            .trim_end_matches(".exe")
            .to_ascii_lowercase();

        match cmd.as_str() {
            "cargo" => {
                let Some(sub) = tokens.get(1).map(|s| s.to_ascii_lowercase()) else {
                    return Err("cargo requires an explicit verification subcommand".to_string());
                };
                match sub.as_str() {
                    "test" | "check" | "clippy" | "metadata" | "tree" | "verify-project" => {
                        if tokens[2..].iter().any(|a| {
                            let l = a.to_ascii_lowercase();
                            l == "--fix"
                                || l.starts_with("--fix=")
                                || l == "--target-dir"
                                || l.starts_with("--target-dir=")
                                || l == "--config"
                                || l.starts_with("--config=")
                        }) {
                            return Err(
                                "cargo --fix, --target-dir, and --config are forbidden in verification shell"
                                    .to_string(),
                            );
                        }
                        Ok(VerificationCommandClass::CargoCheckOrTest)
                    }
                    "fmt" => {
                        if tokens[2..].iter().any(|a| a == "--check") {
                            Ok(VerificationCommandClass::CargoCheckOrTest)
                        } else {
                            Err("cargo fmt in verification shell requires --check".to_string())
                        }
                    }
                    other => Err(format!(
                        "cargo subcommand '{other}' is not allowlisted for verification"
                    )),
                }
            }
            "rustc" => {
                if tokens.get(1).is_some_and(|a| a == "--version" || a == "-V") {
                    Ok(VerificationCommandClass::ReadOnly)
                } else {
                    Err(
                        "only read-only rustc version checks are allowed in verification shell"
                            .to_string(),
                    )
                }
            }
            "pytest" => Ok(VerificationCommandClass::PythonTest),
            "python" | "python3" | "py" => {
                let is_module = tokens.get(1).is_some_and(|a| a == "-m");
                let mod_name = tokens.get(2).map(|s| s.to_ascii_lowercase());
                if is_module && matches!(mod_name.as_deref(), Some("pytest" | "unittest")) {
                    Ok(VerificationCommandClass::PythonTest)
                } else {
                    Err("only `python -m pytest` or `python -m unittest` are allowed in verification shell".to_string())
                }
            }
            "npm" | "pnpm" | "yarn" => {
                if tokens
                    .get(1)
                    .is_some_and(|a| a.eq_ignore_ascii_case("test"))
                {
                    Ok(VerificationCommandClass::JsOrGoTest)
                } else {
                    Err(format!(
                        "{cmd} only allows the `test` subcommand in verification shell"
                    ))
                }
            }
            "go" => {
                if tokens
                    .get(1)
                    .is_some_and(|a| matches!(a.to_ascii_lowercase().as_str(), "test" | "vet"))
                {
                    Ok(VerificationCommandClass::JsOrGoTest)
                } else {
                    Err("go only allows `test` or `vet` in verification shell".to_string())
                }
            }
            _ => {
                let lower = trimmed.to_ascii_lowercase();
                if self.extra_allowed_prefixes.iter().any(|p| {
                    let p_lower = p.trim().to_ascii_lowercase();
                    !p_lower.is_empty()
                        && (lower == p_lower || lower.starts_with(&format!("{p_lower} ")))
                }) {
                    Ok(VerificationCommandClass::CustomAllowlisted)
                } else {
                    Err(format!(
                        "command '{cmd}' is not allowlisted under VerificationShellPolicy"
                    ))
                }
            }
        }
    }
}

fn split_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => quote = Some(ch),
            (None, c) if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            (None, c) => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verification_shell_policy_allowlist_and_forbids_mutations() {
        let dir = tempdir().unwrap();
        let policy = VerificationShellPolicy::new(dir.path().to_path_buf());

        assert!(
            policy
                .is_allowed_verification_command("cargo test --offline")
                .is_ok()
        );
        assert!(
            policy
                .is_allowed_verification_command("cargo clippy --all-targets")
                .is_ok()
        );
        assert!(
            policy
                .is_allowed_verification_command("cargo fmt --all -- --check")
                .is_ok()
        );
        assert!(policy.is_allowed_verification_command("pytest -q").is_ok());
        assert!(
            policy
                .is_allowed_verification_command("python -m unittest")
                .is_ok()
        );
        assert!(policy.is_allowed_verification_command("git status").is_ok());

        for command in [
            "cargo check --workspace",
            "cargo test",
            "python -m pytest",
            "go test ./...",
            "npm test",
        ] {
            assert!(
                VerificationShellPolicy::counts_as_build_or_test(command),
                "{command}"
            );
        }
        for command in [
            "echo cargo test",
            "cargo metadata",
            "cargo test --help",
            "cargo fmt --check",
            "pytest --collect-only",
            "go vet ./...",
            "npm test --if-present",
        ] {
            assert!(
                !VerificationShellPolicy::counts_as_build_or_test(command),
                "{command}"
            );
        }

        // Forbidden commands
        assert!(policy.is_allowed_verification_command("cargo fmt").is_err());
        assert!(
            policy
                .is_allowed_verification_command("cargo clippy --fix")
                .is_err()
        );
        assert!(
            policy
                .is_allowed_verification_command("cargo test && rm -rf src")
                .is_err()
        );
        assert!(
            policy
                .is_allowed_verification_command("cargo test > out.txt")
                .is_err()
        );
        assert!(
            policy
                .is_allowed_verification_command("rm -rf /tmp/x")
                .is_err()
        );
        assert!(
            policy
                .is_allowed_verification_command("python -c 'open(\"a\",\"w\")'")
                .is_err()
        );
        // PowerShell subexpressions, script blocks, and cargo override flags must be rejected
        assert!(
            policy
                .is_allowed_verification_command("echo (Set-Content pwned.txt hacked)")
                .is_err()
        );
        assert!(
            policy
                .is_allowed_verification_command("echo @(New-Item evil.txt)")
                .is_err()
        );
        assert!(
            policy
                .is_allowed_verification_command("echo { Set-Content x y }")
                .is_err()
        );
        assert!(
            policy
                .is_allowed_verification_command("cargo test --target-dir=./dirty")
                .is_err()
        );
        assert!(
            policy
                .is_allowed_verification_command("cargo check --config build.rustc-wrapper=evil")
                .is_err()
        );

        // Extra allowed prefix enforces token boundary
        let custom = policy.with_extra_prefixes(vec!["mycheck".to_string()]);
        assert!(
            custom
                .is_allowed_verification_command("mycheck --fast")
                .is_ok()
        );
        assert!(
            custom
                .is_allowed_verification_command("mycheck_evil --fast")
                .is_err()
        );
    }

    #[test]
    fn workspace_cleanliness_snapshot_detects_mutations() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "hello").unwrap();

        let before = WorkspaceCleanlinessSnapshot::capture(root).unwrap();
        let same = WorkspaceCleanlinessSnapshot::capture(root).unwrap();
        assert_eq!(before.fingerprint, same.fingerprint);
        assert!(before.diff(&same).is_clean());

        fs::write(root.join("b.txt"), "dirty").unwrap();
        fs::write(root.join("a.txt"), "modified").unwrap();
        let after = WorkspaceCleanlinessSnapshot::capture(root).unwrap();
        assert_ne!(before.fingerprint, after.fingerprint);
        let diff = before.diff(&after);
        assert!(!diff.is_clean());
        assert_eq!(diff.added, vec!["b.txt".to_string()]);
        assert_eq!(diff.modified, vec!["a.txt".to_string()]);
    }
}
