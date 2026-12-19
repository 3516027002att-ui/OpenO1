//! Reuse one local Git process per scan and necessary path encoding.
//! A dirty file may differ from HEAD. Only an exact digest match can be used.
use super::{ArtifactStore, Path, StoreError, merge_gate};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdout, Stdio};

#[derive(Default)]
pub(super) struct Head {
    // None means untried, Some(None) disables an unusable process for this scan.
    lines: Option<Option<Batch>>,
    nul: Option<Option<Batch>>,
}

impl Head {
    pub(super) fn archive(
        &mut self,
        root: &Path,
        path: &str,
        digest: &str,
        artifacts: &ArtifactStore,
    ) -> Option<String> {
        if path.contains('\0') {
            return None;
        }
        // Ordinary names work on Git versions predating -Z. Never submit a
        // newline in line mode, even if that Git rejects NUL framing.
        let (slot, separator) = if path.contains(['\n', '\r']) {
            (&mut self.nul, 0)
        } else {
            (&mut self.lines, b'\n')
        };
        let process = slot.get_or_insert_with(|| Batch::start(root, separator).ok());
        let batch = process.as_mut()?;
        match batch.fetch(path, digest, artifacts, separator) {
            Ok(id) => id,
            Err(_) => {
                // Don't try to resynchronize after malformed or partial output.
                // Also avoid spawning Git for every path outside a repository.
                let _ = batch.child.kill();
                *process = None;
                None
            }
        }
    }
}

struct Batch {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        // wait() closes the child's stdin before joining it.
        let _ = self.child.wait();
    }
}

impl Batch {
    fn start(root: &Path, separator: u8) -> io::Result<Self> {
        let mut git = merge_gate::git(root);
        git.args(["cat-file", "--batch"]);
        if separator == 0 {
            git.arg("-Z");
        }
        let mut child = git
            .env("GIT_NO_LAZY_FETCH", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let output = BufReader::new(child.stdout.take().expect("piped Git stdout"));
        Ok(Self { child, output })
    }

    fn fetch(
        &mut self,
        path: &str,
        digest: &str,
        artifacts: &ArtifactStore,
        separator: u8,
    ) -> io::Result<Option<String>> {
        // Relative to the bound directory, which may be a repository subfolder.
        let spec = format!("HEAD:./{path}");
        let input = self.child.stdin.as_mut().expect("piped Git stdin");
        write!(input, "{spec}{}", char::from(separator))?;
        input.flush()?;
        read_reply(&mut self.output, &spec, digest, artifacts, separator)
    }
}

fn invalid_reply() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Git cat-file reply")
}

fn read_reply(
    output: &mut impl BufRead,
    spec: &str,
    digest: &str,
    artifacts: &ArtifactStore,
    separator: u8,
) -> io::Result<Option<String>> {
    let mut header = Vec::new();
    output
        .by_ref()
        .take(spec.len() as u64 + 128)
        .read_until(separator, &mut header)?;
    if header.pop() != Some(separator) {
        return Err(invalid_reply());
    }
    let header = std::str::from_utf8(&header).map_err(|_| invalid_reply())?;
    if header.strip_suffix(" missing") == Some(spec) {
        return Ok(None);
    }
    let mut fields = header.split(' ');
    let (Some(_oid), Some(kind), Some(size), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(invalid_reply());
    };
    let size = size.parse::<u64>().map_err(|_| invalid_reply())?;
    let mut body = ObjectBody {
        source: output.take(size),
        separator,
        finished: false,
    };
    if kind != "blob" {
        io::copy(&mut body, &mut io::sink())?;
        return Ok(None);
    }
    match artifacts.put_reader("work_file_before", body, Some(digest)) {
        Ok(artifact) => Ok(Some(artifact.artifact_id)),
        Err(StoreError::IntegrityMismatch { .. }) => Ok(None),
        Err(err) => Err(io::Error::other(err)),
    }
}

/// EOF is only valid after exactly the announced byte count and separator.
/// Validate both before the artifact store can publish even an empty blob.
struct ObjectBody<'a, R> {
    source: io::Take<&'a mut R>,
    separator: u8,
    finished: bool,
}

impl<R: Read> Read for ObjectBody<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.finished || buf.is_empty() {
            return Ok(0);
        }
        if self.source.limit() > 0 {
            let count = self.source.read(buf)?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            return Ok(count);
        }
        let mut end = [0u8];
        self.source.get_mut().read_exact(&mut end)?;
        if end != [self.separator] {
            return Err(invalid_reply());
        }
        self.finished = true;
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openo1_tools::sha256_hex;
    use tempfile::tempdir;

    #[test]
    fn replies_are_exactly_framed_even_after_missing_nonblob_and_dirty_files() {
        let dir = tempdir().unwrap();
        let artifacts = ArtifactStore::new(dir.path().into()).unwrap();
        let mut replies =
            b"HEAD:./absent missing\0a tree 4\0abcd\0b blob 3\0old\0c blob 4\0x\0\ny\0d blob 0\0\0"
                .as_slice();
        for _ in 0..3 {
            assert_eq!(
                read_reply(
                    &mut replies,
                    "HEAD:./absent",
                    &sha256_hex(b"dirty"),
                    &artifacts,
                    0,
                )
                .unwrap(),
                None
            );
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        for expected in [b"x\0\ny".as_slice(), b""] {
            let id = read_reply(
                &mut replies,
                "HEAD:./other",
                &sha256_hex(expected),
                &artifacts,
                0,
            )
            .unwrap()
            .unwrap();
            assert_eq!(artifacts.read_bytes(&id).unwrap(), expected);
        }
        assert!(replies.is_empty());
        let mut lines = b"e blob 4\nx\0\ny\n".as_slice();
        let id = read_reply(
            &mut lines,
            "HEAD:./a",
            &sha256_hex(b"x\0\ny"),
            &artifacts,
            b'\n',
        )
        .unwrap()
        .unwrap();
        assert_eq!(artifacts.read_bytes(&id).unwrap(), b"x\0\ny");
        assert!(lines.is_empty());
    }

    #[test]
    fn malformed_git_body_is_rejected_before_publication_even_when_digest_matches() {
        let dir = tempdir().unwrap();
        let artifacts = ArtifactStore::new(dir.path().into()).unwrap();
        for mut input in [
            b"a blob 4\0abc".as_slice(),
            b"a blob 3\0abc",
            b"a blob 3\0abc!",
            b"a blob 3",
        ] {
            assert!(
                read_reply(&mut input, "HEAD:./a", &sha256_hex(b"abc"), &artifacts, 0).is_err()
            );
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
