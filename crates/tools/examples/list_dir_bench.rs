//! OPENO1_BENCH_OFFSETS=1,9951,10001 reuses one fixture in the given order
//! and takes precedence over OPENO1_BENCH_OFFSET. OPENO1_BENCH_ALLOC=1 adds
//! one separately verified allocation pass per page after latency sampling.
//! It covers ToolCall construction through ToolRouter completion, with the
//! result still live. Fixture creation, verification and printing are outside.
//! The process-wide Rust allocator sees spawn_blocking and unrelated Tokio
//! activity. Peak and end are changes in outstanding requested bytes relative
//! to the start, including any releases of previously allocated buffers.
//! They exclude allocator overhead, native allocations and transient scratch
//! space inside the system allocator. They do not measure process RSS.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use openo1_tools::ApplyPatchMode;
use openo1_tools::ToolCall;
use openo1_tools::ToolContext;
use openo1_tools::ToolPayload;
use openo1_tools::ToolResult;
use openo1_tools::ToolRouter;
use openo1_tools::build_default_registry;

mod allocations {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
    use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize};

    // High bit opens the window. The remaining bits count callbacks updating
    // the counters, so finishing a sample cannot observe a partial update.
    const OPEN: usize = 1 << (usize::BITS - 1);
    static WINDOW: AtomicUsize = AtomicUsize::new(0);
    static CALLS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    static LIVE: AtomicI64 = AtomicI64::new(0);
    static PEAK: AtomicI64 = AtomicI64::new(0);

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;
    struct CountingAllocator;

    #[inline]
    fn record(old: usize, new: usize) {
        if WINDOW.load(Relaxed) & OPEN == 0 {
            return;
        }
        if WINDOW.fetch_add(1, Acquire) & OPEN != 0 {
            // Match fts_tokenizer_bench for allocation traffic. A successful
            // realloc requests its full new size but changes live bytes by
            // the difference only. Frees of older allocations can go negative.
            if new != 0 {
                CALLS.fetch_add(1, Relaxed);
                BYTES.fetch_add(new as u64, Relaxed);
            }
            let change = (new as i64).wrapping_sub(old as i64);
            let previous = LIVE.fetch_add(change, Relaxed);
            if change > 0 {
                PEAK.fetch_max(previous.wrapping_add(change), Relaxed);
            }
        }
        WINDOW.fetch_sub(1, Release);
    }

    // SAFETY: forward the original pointers, layouts and sizes to System
    // unchanged. The hooks use only non-allocating, non-panicking atomics.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                record(0, layout.size());
            }
            ptr
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc_zeroed(layout) };
            if !ptr.is_null() {
                record(0, layout.size());
            }
            ptr
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let resized = unsafe { System.realloc(ptr, layout, size) };
            if !resized.is_null() {
                record(layout.size(), size);
            }
            resized
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            record(layout.size(), 0);
            unsafe { System.dealloc(ptr, layout) };
        }
    }

    pub(super) fn start() {
        CALLS.store(0, Relaxed);
        BYTES.store(0, Relaxed);
        LIVE.store(0, Relaxed);
        PEAK.store(0, Relaxed);
        WINDOW.fetch_or(OPEN, Release);
    }

    pub(super) fn finish() -> String {
        WINDOW.fetch_and(!OPEN, AcqRel);
        while WINDOW.load(Acquire) != 0 {
            std::hint::spin_loop();
        }
        format!(
            " alloc_samples=1 alloc_scope=process alloc_calls={} allocated_bytes={} peak_live_delta_bytes={} end_live_delta_bytes={}",
            CALLS.load(Relaxed),
            BYTES.load(Relaxed),
            PEAK.load(Relaxed),
            LIVE.load(Relaxed),
        )
    }
}

fn setting(key: &str, default: usize) -> Result<usize, Box<dyn std::error::Error>> {
    Ok(match std::env::var(key) {
        Ok(raw) => raw.parse()?,
        Err(std::env::VarError::NotPresent) => default,
        Err(err) => return Err(err.into()),
    })
}

fn offsets() -> Result<Vec<usize>, Box<dyn std::error::Error>> {
    match std::env::var("OPENO1_BENCH_OFFSETS") {
        Ok(raw) => Ok(raw
            .split(',')
            .map(|part| part.trim().parse::<usize>().map(|offset| offset.max(1)))
            .collect::<Result<_, _>>()?),
        Err(std::env::VarError::NotPresent) => Ok(vec![setting("OPENO1_BENCH_OFFSET", 1)?.max(1)]),
        Err(err) => Err(err.into()),
    }
}

fn excluded_directory(path: &Path, count: usize) -> std::io::Result<()> {
    fs::create_dir(path)?;
    for index in 0..count {
        fs::File::create(path.join(format!("hidden-{index}")))?;
    }
    Ok(())
}

// Generate in known traversal order, with only the requested pages kept as
// an oracle. The second branch exercises count-only descent on early pages.
fn fixture(
    root: &Path,
    files: usize,
    depth: usize,
    offsets: &[usize],
    limit: usize,
    excluded: usize,
    nested_excluded: usize,
) -> Result<(usize, Vec<ToolResult>), Box<dyn std::error::Error>> {
    if nested_excluded > 0 && depth < 3 {
        return Err("OPENO1_BENCH_NESTED_EXCLUDED requires OPENO1_BENCH_DEPTH >= 3".into());
    }
    let mut total = 0usize;
    let mut pages = vec![String::new(); offsets.len()];
    let mut row = |prefix: &str, name: &str| {
        total += 1;
        for (&offset, page) in offsets.iter().zip(&mut pages) {
            if total >= offset && total - offset < limit {
                page.push('\n');
                page.push_str(prefix);
                page.push_str(name);
            }
        }
    };
    if excluded > 0 {
        excluded_directory(&root.join(".git"), excluded)?;
        row("", ".git/");
    }
    let width = (files - 1).to_string().len().max(6);
    let branches = if depth == 1 { 1 } else { 2 };
    for branch in 0..branches {
        let mut dir = root.to_path_buf();
        let mut prefix = String::new();
        for level in 1..depth {
            let name = if branch == 0 { "a" } else { "z" };
            dir.push(name);
            fs::create_dir(&dir)?;
            prefix.push_str(name);
            prefix.push('/');
            row(&prefix, "");
            if nested_excluded > 0 && branch == 1 && level == 1 {
                // At depth >= 3 both names sort before the next z/ component.
                // Only the two directory rows belong to the visible total.
                for ignored in ["node_modules", "target"] {
                    excluded_directory(&dir.join(ignored), nested_excluded)?;
                    row(&prefix, &format!("{ignored}/"));
                }
            }
        }
        let start = if branch == 0 { 0 } else { files / 2 };
        let end = if branch + 1 == branches {
            files
        } else {
            files / 2
        };
        for index in start..end {
            let name = format!("entry-{index:0width$}.txt");
            fs::File::create(dir.join(&name))?;
            row(&prefix, &name);
        }
    }
    let expected = offsets
        .iter()
        .zip(pages)
        .map(|(&offset, page)| {
            if offset > total {
                return ToolResult::err(format!(
                    "offset {offset} exceeds total entry count {total}"
                ));
            }
            let end = (offset - 1).saturating_add(limit).min(total);
            ToolResult::ok(format!(
                "Directory: . (entries {offset}-{end} of {total}){page}"
            ))
        })
        .collect();
    Ok((total, expected))
}

fn verify(
    phase: &str,
    expected: &ToolResult,
    result: &ToolResult,
) -> Result<(), Box<dyn std::error::Error>> {
    if result.success != expected.success || result.content != expected.content {
        return Err(format!(
            "{phase} list_dir mismatch\nexpected success={} {:?}\nreceived success={} {:?}",
            expected.success, expected.content, result.success, result.content
        )
        .into());
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let entry_count = setting("OPENO1_BENCH_ENTRIES", 10_000)?.max(1);
    let sample_count = setting("OPENO1_BENCH_SAMPLES", 15)?.max(1);
    let depth = setting("OPENO1_BENCH_DEPTH", 1)?.clamp(1, 8);
    let offsets = offsets()?;
    let measure_allocations = match setting("OPENO1_BENCH_ALLOC", 0)? {
        0 => false,
        1 => true,
        _ => return Err("OPENO1_BENCH_ALLOC must be 0 or 1".into()),
    };
    let limit = setting("OPENO1_BENCH_LIMIT", 50)?.clamp(1, 500);
    let excluded = setting("OPENO1_BENCH_EXCLUDED", 0)?;
    let nested_excluded = setting("OPENO1_BENCH_NESTED_EXCLUDED", 0)?;

    let temp = tempfile::tempdir()?;
    let (total, pages) = fixture(
        temp.path(),
        entry_count,
        depth,
        &offsets,
        limit,
        excluded,
        nested_excluded,
    )?;

    let root = temp.path().to_path_buf();
    let context = Arc::new(ToolContext::new(root.clone(), root));
    let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Freeform));
    let mut samples = Vec::new();
    samples.try_reserve_exact(sample_count)?;
    for (offset, expected) in offsets.into_iter().zip(pages) {
        let arguments = serde_json::json!({
            "dir_path": ".",
            "depth": depth,
            "offset": offset,
            "limit": limit,
        })
        .to_string();
        let dispatch = |call_id: String| {
            router.dispatch(
                ToolCall {
                    call_id,
                    name: "list_dir".to_string(),
                    payload: ToolPayload::Function {
                        arguments: arguments.clone(),
                    },
                },
                Arc::clone(&context),
            )
        };

        for _ in 0..2 {
            let result = dispatch("warmup".to_string()).await;
            verify("warm-up", &expected, &result)?;
        }
        samples.clear();
        for index in 0..sample_count {
            let started = Instant::now();
            let result = dispatch(format!("sample-{index}")).await;
            let elapsed = started.elapsed();
            verify("sample", &expected, &result)?;
            samples.push(elapsed);
        }

        let memory = if measure_allocations {
            allocations::start();
            let result = dispatch(format!("sample-{sample_count}")).await;
            let memory = allocations::finish();
            verify("allocation", &expected, &result)?;
            memory
        } else {
            String::new()
        };
        samples.sort_unstable();
        let p50 = percentile(&samples, 50);
        let p95 = percentile(&samples, 95);
        println!(
            "list_dir files={entry_count} depth={depth} excluded_files={excluded} nested_excluded_per_dir={nested_excluded} total={total} offset={offset} output_limit={limit} success={} samples={sample_count} p50={:.3}ms p95={:.3}ms{memory}",
            expected.success,
            p50.as_secs_f64() * 1_000.0,
            p95.as_secs_f64() * 1_000.0,
        );
    }
    Ok(())
}

fn percentile(samples: &[Duration], percentile: usize) -> Duration {
    let index = samples
        .len()
        .saturating_mul(percentile)
        .div_ceil(100)
        .saturating_sub(1)
        .min(samples.len().saturating_sub(1));
    samples[index]
}
