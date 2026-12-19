use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::hint::black_box;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use openo1_storage::FtsMatchMode;
use openo1_storage::compile_fts_query;
use openo1_storage::normalize_for_fts_index;

static ALLOCATION_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOCATION_BYTES: AtomicUsize = AtomicUsize::new(0);

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            ALLOCATION_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOCATION_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            ALLOCATION_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOCATION_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn realloc(&self, pointer: *mut u8, old_layout: Layout, new_size: usize) -> *mut u8 {
        let resized = unsafe { System.realloc(pointer, old_layout, new_size) };
        if !resized.is_null() {
            ALLOCATION_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOCATION_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        resized
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Clone, Copy)]
struct Sample {
    elapsed: Duration,
    allocations: usize,
    allocated_bytes: usize,
}

fn main() {
    let sample_count = std::env::var("OPENO1_FTS_BENCH_SAMPLES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(30)
        .max(1);
    let sizes = [64usize, 1_024, 16_384, 131_072];
    let corpora = [
        ("cjk", "知识表示与检索性能优化"),
        (
            "code",
            "fn processChatMessage(value: Option<String>) -> Result<bool> { HttpClient.parse_json_value(); }",
        ),
        (
            "mixed",
            "检索ChatNode和ThinkingEntry的性能优化，处理snake_case与camelCase标识符。",
        ),
        ("unicode", "CAFÉ naïve résumé Ελληνικά Straße Журнал"),
    ];

    println!("fts_tokenizer_bench samples={sample_count} warmups=3 sizes_bytes={sizes:?}");
    for (corpus_name, pattern) in corpora {
        for target_bytes in sizes {
            let input = repeat_to_bytes(pattern, target_bytes);
            measure(
                corpus_name,
                "normalize_index",
                &input,
                sample_count,
                normalize_for_fts_index,
            );
            if target_bytes <= 16_384 {
                measure(
                    corpus_name,
                    "compile_strict_and",
                    &input,
                    sample_count,
                    |text| compile_fts_query(text, FtsMatchMode::StrictAnd),
                );
                measure(
                    corpus_name,
                    "compile_relaxed_or",
                    &input,
                    sample_count,
                    |text| compile_fts_query(text, FtsMatchMode::RelaxedOr),
                );
            }
        }
    }
}

fn repeat_to_bytes(pattern: &str, target_bytes: usize) -> String {
    let repetitions = target_bytes.div_ceil(pattern.len()).max(1);
    pattern.repeat(repetitions)
}

fn measure<T, F>(corpus: &str, operation: &str, input: &str, sample_count: usize, mut run: F)
where
    T: Send,
    F: FnMut(&str) -> T,
{
    for _ in 0..3 {
        black_box(run(input));
    }

    let mut samples = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        ALLOCATION_COUNT.store(0, Ordering::Relaxed);
        ALLOCATION_BYTES.store(0, Ordering::Relaxed);
        let started = Instant::now();
        let output = run(input);
        let elapsed = started.elapsed();
        let allocations = ALLOCATION_COUNT.load(Ordering::Relaxed);
        let allocated_bytes = ALLOCATION_BYTES.load(Ordering::Relaxed);
        black_box(&output);
        samples.push(Sample {
            elapsed,
            allocations,
            allocated_bytes,
        });
        drop(output);
    }
    samples.sort_unstable_by_key(|sample| sample.elapsed);
    let p50 = percentile(&samples, 50);
    let p95 = percentile(&samples, 95);
    let mib_per_second = input.len() as f64 / p50.elapsed.as_secs_f64() / (1024.0 * 1024.0);
    println!(
        "corpus={corpus} bytes={} operation={operation} p50_us={:.3} p95_us={:.3} p50_allocs={} p50_allocated_bytes={} throughput_mib_s={:.2}",
        input.len(),
        p50.elapsed.as_secs_f64() * 1_000_000.0,
        p95.elapsed.as_secs_f64() * 1_000_000.0,
        p50.allocations,
        p50.allocated_bytes,
        mib_per_second,
    );
}

fn percentile(samples: &[Sample], percentile: usize) -> Sample {
    let index = samples
        .len()
        .saturating_mul(percentile)
        .div_ceil(100)
        .saturating_sub(1)
        .min(samples.len().saturating_sub(1));
    samples[index]
}
