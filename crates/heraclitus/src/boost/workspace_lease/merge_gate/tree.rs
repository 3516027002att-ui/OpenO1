use super::*;
use std::io::Seek;

pub(super) struct Delta {
    pub rel: String,
    pub base: Option<String>,
    pub desired: Option<String>,
}

struct BaselineFile {
    digest: String,
    permissions: fs::Permissions,
}

pub(in crate::boost::workspace_lease) struct Baseline {
    repo: PathBuf,
    scratch: PathBuf,
    prefix: PathBuf,
    head: String,
    bytes: TempDir,
    files: BTreeMap<String, BaselineFile>,
}

pub(in crate::boost::workspace_lease) struct RegisteredTree {
    pub(super) request: LeaseRequest,
    base: Arc<Baseline>,
    checkout: TempDir,
    effective_root: PathBuf,
    git_link: Vec<u8>,
    allowed: Vec<PathBuf>,
}

fn validate_name(raw: &str) -> Result<(), LeaseError> {
    // Git -z always uses '/' separators, even on Windows.
    if raw.is_empty()
        || cfg!(windows) && raw.contains('\\')
        || raw.split('/').any(|part| {
            matches!(part, "" | "." | "..")
                || part.eq_ignore_ascii_case(".git")
                || cfg!(windows) && (part.contains(':') || part.ends_with(['.', ' ']))
        })
    {
        return Err(conflict(format!("unsupported Git path {raw:?}")));
    }
    Ok(())
}

fn utf8(bytes: &[u8]) -> Result<&str, LeaseError> {
    std::str::from_utf8(bytes).map_err(|_| conflict("non-UTF-8 Git path cannot be recorded"))
}

fn list_files(dir: &Path) -> Result<BTreeSet<String>, LeaseError> {
    let mut command = git(dir);
    // Git for Windows normally hides the new spelling of a case-only rename.
    // Expose both aliases so the gate can reject an unrepresentable change.
    #[cfg(windows)]
    command.args(["-c", "core.ignorecase=false"]);
    let bytes = checked(
        command.args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "--deduplicate",
            "-z",
            "--",
            ".",
        ]),
        "enumerate workspace files",
    )?;
    collect_paths(&bytes, "")
}

#[cfg(windows)]
fn check_aliases(names: &BTreeSet<String>) -> Result<(), LeaseError> {
    let mut folded = BTreeSet::new();
    for rel in names {
        if !folded.insert(rel.to_lowercase()) {
            return Err(conflict(format!("ambiguous target {rel:?}")));
        }
    }
    Ok(())
}

fn collect_paths(bytes: &[u8], prefix: &str) -> Result<BTreeSet<String>, LeaseError> {
    let mut files = BTreeSet::new();
    if !bytes.is_empty() && bytes.last() != Some(&0) {
        return Err(conflict("incomplete Git pathname list"));
    }
    for raw in bytes.split_inclusive(|b| *b == 0) {
        let path = utf8(&raw[..raw.len() - 1])?
            .strip_prefix(prefix)
            .ok_or_else(|| conflict("unexpected Git pathname prefix"))?;
        validate_name(path)?;
        files.insert(path.to_owned());
    }
    Ok(files)
}

fn git_link(checkout: &Path) -> Result<Vec<u8>, LeaseError> {
    let file = checkout.join(".git");
    let meta = fs::symlink_metadata(&file)?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return Err(conflict("invalid private worktree metadata"));
    }
    let link = fs::read(&file)?;
    if !link.starts_with(b"gitdir: ") {
        return Err(conflict("missing gitdir in private worktree"));
    }
    Ok(link)
}

pub(super) fn check_root(dir: &Path) -> Result<(), LeaseError> {
    let meta = fs::symlink_metadata(dir)?;
    #[cfg(windows)]
    let link = {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let link = meta.file_type().is_symlink();
    if link || !meta.is_dir() {
        return Err(conflict(format!(
            "invalid workspace directory {}",
            dir.display()
        )));
    }
    Ok(())
}

pub(super) fn copy_plain(source: &Path, dest: &Path, rel: &str) -> Result<String, LeaseError> {
    let meta = check_plain_path(source, rel)?
        .ok_or_else(|| conflict(format!("workspace file disappeared: {rel:?}")))?;
    copy_checked(source, dest, rel, meta.permissions())
}

fn copy_checked(
    source: &Path,
    dest: &Path,
    rel: &str,
    permissions: fs::Permissions,
) -> Result<String, LeaseError> {
    let target = dest.join(rel);
    let parent = target
        .parent()
        .ok_or_else(|| conflict("missing file parent"))?;
    fs::create_dir_all(parent)?;
    let mut input = fs::File::open(source.join(rel))?;
    let mut output = fs::File::create_new(&target)?;
    let mut buffer = [0_u8; 64 * 1024];
    let mut hash = Sha256Hasher::new();
    loop {
        let n = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        output.write_all(&buffer[..n])?;
        hash.update(&buffer[..n]);
    }
    output.set_permissions(permissions)?;
    Ok(hash.finalize_hex())
}

impl Baseline {
    pub(in crate::boost::workspace_lease) fn capture(
        root: &Path,
        scratch: &Path,
    ) -> Result<Option<Arc<Self>>, LeaseError> {
        check_root(root)?;
        let inside = git(root)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output();
        let marker = root.ancestors().any(|path| path.join(".git").exists());
        let inside = match inside {
            Ok(o) if o.status.success() && o.stdout.starts_with(b"true") => true,
            Ok(_) if !marker => false,
            Ok(o) => return Err(git_error("inspect workspace repository", &o)),
            Err(e) if !marker && e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        if !inside {
            return Ok(None);
        }
        let repo = std::path::absolute(root)?;
        let rev = git(root)
            .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .output()?;
        if rev.status.code() == Some(1) {
            return Ok(None);
        }
        if !rev.status.success() {
            return Err(git_error("resolve HEAD", &rev));
        }
        let head = utf8(&rev.stdout)?.trim().to_string();
        if !matches!(head.len(), 40 | 64) || !head.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return Err(conflict("invalid Git baseline"));
        }
        let output = checked(
            git(root).args(["rev-parse", "--show-prefix"]),
            "resolve project prefix",
        )?;
        let raw = utf8(&output)?
            .strip_suffix('\n')
            .ok_or_else(|| conflict("invalid Git project prefix"))?;
        let prefix = raw.strip_suffix('/').unwrap_or(raw);
        if !prefix.is_empty() {
            validate_name(prefix)?;
        }
        let files = list_files(root)?;
        #[cfg(windows)]
        check_aliases(&files)?;
        let mut scratch = std::path::absolute(scratch)?.join("worktrees");
        if scratch.starts_with(&repo) {
            scratch = std::env::temp_dir()
                .join("openo1-heraclitus")
                .join("worktrees");
        }
        fs::create_dir_all(&scratch)?;
        check_root(&scratch)?;
        if fs::canonicalize(&scratch)?.starts_with(fs::canonicalize(&repo)?) {
            return Err(conflict(
                "Git scratch directory must be outside the project",
            ));
        }
        let bytes = tempfile::Builder::new()
            .prefix("base-")
            .tempdir_in(&scratch)?;
        let mut captured = BTreeMap::new();
        for rel in files {
            // An unstaged deletion is part of the user's current baseline.
            if let Some(meta) = check_plain_path(root, &rel)? {
                let permissions = meta.permissions();
                let digest = copy_checked(root, bytes.path(), &rel, permissions.clone())?;
                captured.insert(
                    rel,
                    BaselineFile {
                        digest,
                        permissions,
                    },
                );
            }
        }
        Ok(Some(Arc::new(Self {
            repo,
            scratch,
            prefix: prefix.split('/').filter(|part| !part.is_empty()).collect(),
            head,
            bytes,
            files: captured,
        })))
    }

    pub(in crate::boost::workspace_lease) fn checkout(
        self: &Arc<Self>,
        request: &LeaseRequest,
        lease_id: &str,
    ) -> Result<RegisteredTree, LeaseError> {
        let mut allowed = Vec::new();
        for raw in &request.writable_paths {
            let rel = if raw.is_absolute() {
                raw.strip_prefix(&self.repo)
                    .map_err(|_| conflict("lease path outside project"))?
            } else {
                raw.as_path()
            };
            if rel == Path::new(".") || raw.is_absolute() && rel.as_os_str().is_empty() {
                allowed.push(PathBuf::new());
                continue;
            }
            let raw = rel
                .to_str()
                .ok_or_else(|| conflict("non-UTF-8 lease path"))?;
            let normalized = normalize_rel_path(&self.repo, raw)?;
            validate_name(&normalized)?;
            allowed.push(PathBuf::from(normalized));
        }
        let checkout = tempfile::Builder::new()
            .prefix(&format!(
                "wt-{}-{}-",
                sanitize_id(&request.worker_id),
                &lease_id[6..14]
            ))
            .tempdir_in(&self.scratch)?;
        let mut tree = RegisteredTree {
            request: request.clone(),
            base: Arc::clone(self),
            effective_root: checkout.path().join(&self.prefix),
            git_link: Vec::new(),
            checkout,
            allowed,
        };
        // Populate from real workspace bytes without a hook, smudge filter,
        // temporary commit, or edits to the user's index. In a subdirectory
        // project, only materialize the bound subtree.
        checked(
            git(&self.repo)
                .args(["worktree", "add", "--detach", "--no-checkout"])
                .arg(tree.checkout.path())
                .arg(&self.head),
            "create detached worktree",
        )?;
        tree.git_link = git_link(tree.checkout.path())?;
        checked(
            git(tree.checkout.path()).arg("read-tree").arg(&self.head),
            "initialize private index",
        )?;
        if !self.prefix.as_os_str().is_empty() {
            tree.skip_unbound_paths()?;
        }
        fs::create_dir_all(tree.effective_root())?;
        for (rel, expected) in &self.files {
            let digest = copy_plain(self.bytes.path(), tree.effective_root(), rel)?;
            if digest != expected.digest {
                return Err(conflict(format!("shared baseline changed: {rel:?}")));
            }
        }
        Ok(tree)
    }
}

impl RegisteredTree {
    // A detached index covers the entire repository. A worker running git
    // status or git add -A must not see a mass deletion outside the project.
    fn skip_unbound_paths(&self) -> Result<(), LeaseError> {
        let prefix = self.base.prefix.to_string_lossy();
        #[cfg(windows)]
        let prefix = prefix.replace('\\', "/");
        // Stream through a temporary file, not a Vec of every other project
        // in a monorepo. Both ends accept NUL-delimited pathnames.
        let mut input = tempfile::tempfile_in(&self.base.scratch)?;
        checked(
            git(self.checkout.path())
                .args(["ls-files", "-z", "--", "."])
                .arg(format!(":(exclude,top,literal){prefix}"))
                .stdout(Stdio::from(input.try_clone()?)),
            "find unbound index entries",
        )?;
        if input.metadata()?.len() > 0 {
            input.rewind()?;
            checked(
                git(self.checkout.path())
                    .args(["update-index", "--skip-worktree", "-z", "--stdin"])
                    .stdin(Stdio::from(input)),
                "exclude unbound paths from the private checkout",
            )?;
        }
        Ok(())
    }

    // ls-files --others can miss parent .gitignore rules in a sparse index.
    // check-ignore resolves these from the skip-worktree index entries.
    fn filter_ignored(&self, names: &mut BTreeSet<String>) -> Result<(), LeaseError> {
        let mut input = tempfile::tempfile_in(&self.base.scratch)?;
        for name in names
            .iter()
            .filter(|name| !self.base.files.contains_key(*name))
        {
            // check-ignore rejects --literal-pathspecs. Prefixing "./"
            // prevents a leading colon from becoming a pathspec directive.
            input.write_all(b"./")?;
            input.write_all(name.as_bytes())?;
            input.write_all(&[0])?;
        }
        if input.metadata()?.len() == 0 {
            return Ok(());
        }
        input.rewind()?;
        let out = git(self.effective_root())
            .args(["check-ignore", "-z", "--stdin"])
            .stdin(Stdio::from(input))
            .output()?;
        if !matches!(out.status.code(), Some(0 | 1)) {
            return Err(git_error("check inherited ignore rules", &out));
        }
        for ignored in collect_paths(&out.stdout, "./")? {
            names.remove(&ignored);
        }
        Ok(())
    }

    pub(in crate::boost::workspace_lease) fn effective_root(&self) -> &Path {
        &self.effective_root
    }

    pub(super) fn baseline_root(&self) -> &Path {
        self.base.bytes.path()
    }

    pub(super) fn changes(
        &self,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<Vec<Delta>, LeaseError> {
        check_root(root)?;
        check_root(self.checkout.path())?;
        check_root(self.effective_root())?;
        check_root(self.baseline_root())?;
        if self.git_link != git_link(self.checkout.path())?
            || fs::canonicalize(self.effective_root())?
                != fs::canonicalize(self.checkout.path())?.join(&self.base.prefix)
        {
            return Err(conflict("worktree was redirected"));
        }
        let mut ancestor = self.checkout.path().to_owned();
        for component in self.base.prefix.components() {
            ancestor.push(component);
            check_root(&ancestor)?;
            if ancestor.join(".git").try_exists()? {
                return Err(conflict("unexpected nested worktree metadata"));
            }
        }
        let mut names = list_files(self.effective_root())?;
        if !self.base.prefix.as_os_str().is_empty() {
            self.filter_ignored(&mut names)?;
        }
        names.extend(self.base.files.keys().cloned());
        #[cfg(windows)]
        check_aliases(&names)?;
        let mut changed = Vec::new();
        for rel in names {
            check_cancel(cancel)?;
            let before = self.base.files.get(&rel);
            let file = check_plain_path(self.effective_root(), &rel)?;
            if let (Some(original), Some(meta)) = (before, &file) {
                #[cfg(windows)]
                {
                    if original.permissions.readonly() != meta.permissions().readonly() {
                        return Err(conflict(format!("file read-only state changed: {rel:?}")));
                    }
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if original.permissions.mode() != meta.permissions().mode() {
                        return Err(conflict(format!("file mode changed: {rel:?}")));
                    }
                }
            }
            let after = file
                .map(|_| sha256_file_streaming(&self.effective_root().join(&rel)))
                .transpose()?;
            let before = before.map(|file| &file.digest);
            if before == after.as_ref() {
                continue;
            }
            if !self.allowed.is_empty()
                && !self.allowed.iter().any(|p| Path::new(&rel).starts_with(p))
            {
                return Err(conflict(format!(
                    "outside the leased writable paths: {rel:?}"
                )));
            }
            changed.push(Delta {
                rel,
                base: before.cloned(),
                desired: after,
            });
        }
        Ok(changed)
    }
}

impl Drop for RegisteredTree {
    fn drop(&mut self) {
        // TempDir only cleans this lease's directory. Avoid pruning unrelated
        // worktrees in the user's repository.
        if let Err(err) = checked(
            git(&self.base.repo)
                .args(["worktree", "remove", "--force"])
                .arg(self.checkout.path()),
            "remove worktree",
        ) {
            tracing::warn!(%err, "worktree metadata cleanup failed");
        }
    }
}
