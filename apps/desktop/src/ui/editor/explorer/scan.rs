//! Ordered, resumable local search. At most one file, one line and a page of
//! hits are in flight. The worker checks its ticket between files and lines.
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::features::artifacts::MAX_UPLOAD_BYTES;
use ignore::{Walk, WalkBuilder};
use regex::{Regex, RegexBuilder};

use super::super::file;
use super::linked;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Mode {
    #[default]
    Both,
    Names,
    Text,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Options {
    pub mode: Mode,
    pub case: bool,
    pub ignored: bool,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Stats {
    pub files: usize,
    pub unreadable: usize,
    pub skipped: usize,
}

pub(super) struct Hit {
    pub path: Arc<Path>,
    pub line: Option<usize>,
    pub excerpt: String,
    pub mark: Range<usize>,
}

impl Hit {
    fn new(path: Arc<Path>, line: Option<usize>, text: &str, found: regex::Match<'_>) -> Self {
        // Limit only the context displayed around the match. Keep exact source
        // spelling and byte boundaries even for case folds with unequal lengths.
        let before = &text[..found.start()];
        let after = &text[found.end()..];
        let left = before.char_indices().rev().nth(11).map_or(0, |(n, _)| n);
        let right = after.char_indices().nth(65).map_or(after.len(), |(n, _)| n);
        let mut excerpt = String::new();
        if left > 0 {
            excerpt.push('…');
        }
        excerpt.push_str(before[left..].trim_start());
        let start = excerpt.len();
        excerpt.push_str(found.as_str());
        let mark = start..excerpt.len();
        excerpt.push_str(&after[..right]);
        if right < after.len() {
            excerpt.push('…');
        }
        Self {
            path,
            line,
            excerpt,
            mark,
        }
    }
}

struct Source {
    path: Arc<Path>,
    reader: Box<dyn BufRead + Send>,
    line: usize,
}

fn open_text(path: Arc<Path>) -> io::Result<Option<Source>> {
    let input = File::open(&path)?;
    let meta = input.metadata()?;
    if !meta.is_file() || meta.len() > MAX_UPLOAD_BYTES {
        return Ok(None);
    }
    // Bound the read if another program keeps appending while we scan.
    let mut reader = BufReader::new(input.take(meta.len()));
    let prefix = reader.fill_buf()?;
    let reader: Box<dyn BufRead + Send> = match prefix {
        [255, 254, ..] | [254, 255, ..] => {
            // Decode uncommon UTF-16 with the same BOM and surrogate rules as
            // the editor. Ordinary UTF-8 never needs a whole-file allocation.
            let Ok(file::Loaded::Text(_, text)) = file::load(&path) else {
                return Ok(None);
            };
            Box::new(Cursor::new(text))
        }
        _ if prefix.starts_with(b"%PDF-") || prefix.contains(&0) => return Ok(None),
        _ => Box::new(reader),
    };
    Ok(Some(Source {
        reader,
        path,
        line: 0,
    }))
}

pub(super) struct Scan {
    walk: Walk,
    regex: Regex,
    mode: Mode,
    current: Option<Source>,
    stats: Stats,
}

impl Scan {
    pub(super) fn new(root: &Path, query: &str, opts: Options) -> Result<Self, String> {
        if root.as_os_str().is_empty() || !root.is_absolute() {
            return Err("请选择本地目录。".into());
        }
        let meta = fs::symlink_metadata(root).map_err(|e| format!("无法读取目录。{e}"))?;
        if !meta.is_dir() || linked(&meta) {
            return Err("请打开原始目录，链接或重解析点不会自动展开。".into());
        }
        fs::read_dir(root).map_err(|e| format!("无法打开目录。{e}"))?;
        let regex = RegexBuilder::new(&regex::escape(query))
            .case_insensitive(!opts.case)
            .build()
            .map_err(|_| "无法处理此搜索，请缩短关键词。".to_owned())?;
        let walk = WalkBuilder::new(root)
            .follow_links(false)
            .parents(false)
            .git_global(false)
            .git_exclude(false)
            .require_git(false)
            .git_ignore(!opts.ignored)
            .ignore(!opts.ignored)
            .hidden(!opts.ignored)
            .sort_by_file_name(std::ffi::OsStr::cmp)
            .filter_entry(|e| {
                if e.path_is_symlink() {
                    return false;
                }
                #[cfg(windows)]
                if !e.metadata().is_ok_and(|m| !linked(&m)) {
                    return false;
                }
                true
            })
            .build();
        Ok(Self {
            walk,
            regex,
            mode: opts.mode,
            current: None,
            stats: Stats::default(),
        })
    }

    fn next_file(&mut self, hits: &mut Vec<Hit>) -> bool {
        let Some(entry) = self.walk.next() else {
            return false;
        };
        let Ok(entry) = entry else {
            self.stats.unreadable += 1;
            return true;
        };
        if !entry.file_type().is_some_and(|ty| ty.is_file()) {
            return true;
        }
        self.stats.files += 1;
        let name = entry.file_name().to_string_lossy();
        let found = (self.mode != Mode::Text)
            .then(|| self.regex.find(&name))
            .flatten();
        if found.is_none() && self.mode == Mode::Names {
            return true;
        }
        let path = Arc::<Path>::from(entry.path());
        if let Some(m) = found {
            hits.push(Hit::new(path.clone(), None, &name, m));
        }
        if self.mode != Mode::Names {
            match open_text(path) {
                Ok(Some(file)) => self.current = Some(file),
                Ok(None) => self.stats.skipped += 1,
                Err(_) => self.stats.unreadable += 1,
            }
        }
        true
    }

    fn next_line(&mut self, line: &mut String, hits: &mut Vec<Hit>) {
        let Some(source) = self.current.as_mut() else {
            return;
        };
        line.clear();
        match source.reader.read_line(line) {
            Ok(0) => self.current = None,
            Err(e) => {
                if e.kind() == io::ErrorKind::InvalidData {
                    self.stats.skipped += 1;
                } else {
                    self.stats.unreadable += 1;
                }
                self.current = None;
            }
            Ok(_) => {
                source.line += 1;
                let raw = line.strip_suffix('\n').unwrap_or(line);
                let raw = raw.strip_suffix('\r').unwrap_or(raw);
                let raw = if source.line == 1 {
                    raw.strip_prefix('\u{feff}').unwrap_or(raw)
                } else {
                    raw
                };
                if raw
                    .chars()
                    .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\r' | '\u{c}'))
                {
                    self.current = None;
                    self.stats.skipped += 1;
                } else if let Some(m) = self.regex.find(raw) {
                    hits.push(Hit::new(source.path.clone(), Some(source.line), raw, m));
                }
            }
        }
    }

    /// Pause the walker after each page and resume it on demand. Never tie up
    /// a task thread waiting for a user, nor rescan a prefix to fetch more.
    pub(super) fn page(
        mut self: Box<Self>,
        ticket: &Weak<()>,
        mut publish: impl FnMut(Vec<Hit>, Stats),
    ) -> Option<Box<Self>> {
        const PAGE: usize = 256;
        const BATCH: usize = 48;
        let mut hits = Vec::new();
        let mut emitted = 0;
        let mut line = String::new();
        let mut next = Instant::now() + Duration::from_millis(75);
        let mut iterations = 0u32;
        while ticket.strong_count() != 0 {
            if self.current.is_some() {
                self.next_line(&mut line, &mut hits);
            } else if !self.next_file(&mut hits) {
                publish(hits, self.stats);
                return None;
            }
            iterations = iterations.wrapping_add(1);
            let full = emitted + hits.len() >= PAGE;
            if full
                || hits.len() >= BATCH
                || ((self.current.is_none() || iterations.is_multiple_of(128))
                    && Instant::now() >= next)
            {
                emitted += hits.len();
                publish(std::mem::take(&mut hits), self.stats);
                if full {
                    return Some(self);
                }
                next = Instant::now() + Duration::from_millis(75);
            }
        }
        None
    }
}
