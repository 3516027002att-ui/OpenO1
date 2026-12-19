use std::fs::File;
use std::hint::black_box;
use std::io::Cursor;
use std::io::Read;
use std::io::Write;
use std::time::Duration;
use std::time::Instant;

use openo1_storage::sha256::Sha256;
use openo1_storage::ArtifactStore;

const STREAM_BUF_SIZE: usize = 64 * 1024;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples = std::env::var("OPENO1_ARTIFACT_BENCH_SAMPLES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(5)
        .clamp(3, 100);
    let sizes = [
        64 * 1024,
        64 * 1024 + 1,
        1024 * 1024,
        32 * 1024 * 1024,
        64 * 1024 * 1024,
    ];
    let root = tempfile::tempdir()?;
    let store = ArtifactStore::new(root.path().join("artifacts"))?;
    let stage_dir = root.path().join("stage-probes");
    std::fs::create_dir_all(&stage_dir)?;

    println!(
        "samples={samples}; new_blob includes SHA-256, staging write, flush, sync_all, and commit"
    );
    println!("dedup includes SHA-256, staging write, flush, sync_all, and dedup lookup");
    println!(
        "stage probes run after end-to-end samples and use separate disposable files; reader_copy is Cursor-to-buffer only, write excludes flush/sync_all"
    );
    for size in sizes {
        let mut bytes = make_data(size);
        let hash_samples = measure_hash(&bytes, samples);
        let mut new_blob_samples = Vec::with_capacity(samples);
        let mut dedup_samples = Vec::with_capacity(samples);

        for sample in 0..samples {
            // Keep every new-blob sample content-address distinct without timing data generation.
            let marker = (sample as u64).to_le_bytes();
            let marker_start = bytes.len() - marker.len();
            bytes[marker_start..].copy_from_slice(&marker);

            let started = Instant::now();
            let receipt = store.put_reader(Cursor::new(black_box(bytes.as_slice())))?;
            let elapsed = started.elapsed();
            if receipt.byte_len != size as u64 || receipt.deduplicated {
                return Err("new artifact sample returned unexpected receipt".into());
            }
            new_blob_samples.push(elapsed);

            let started = Instant::now();
            let duplicate = store.put_reader(Cursor::new(black_box(bytes.as_slice())))?;
            let elapsed = started.elapsed();
            if duplicate.artifact_id != receipt.artifact_id || !duplicate.deduplicated {
                return Err("deduplicated artifact sample returned unexpected receipt".into());
            }
            dedup_samples.push(elapsed);
        }

        report("sha256_memory", size, &hash_samples);
        report("put_new", size, &new_blob_samples);
        report("put_deduplicated", size, &dedup_samples);
    }

    // Run stage probes only after the end-to-end series so their writes and syncs do not
    // precondition those measurements. Each probe still shares the process and temp volume.
    for size in sizes {
        let bytes = make_data(size);
        let reader_copy_samples = measure_reader_copy(&bytes, samples)?;
        let (write_samples, flush_samples, sync_all_samples) =
            measure_file_stages(&bytes, samples, &stage_dir, size)?;
        report("reader_copy", size, &reader_copy_samples);
        report("stage_write", size, &write_samples);
        report_latency("stage_flush", size, &flush_samples);
        report_latency("stage_sync_all", size, &sync_all_samples);
    }

    Ok(())
}

fn make_data(size: usize) -> Vec<u8> {
    let mut value = 0x9e37_79b9_7f4a_7c15u64;
    let mut bytes = vec![0u8; size];
    for byte in &mut bytes {
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        *byte = value as u8;
    }
    bytes
}

fn measure_hash(bytes: &[u8], samples: usize) -> Vec<Duration> {
    let mut values = Vec::with_capacity(samples);
    for _ in 0..samples {
        let started = Instant::now();
        let mut hasher = Sha256::new();
        for chunk in bytes.chunks(STREAM_BUF_SIZE) {
            hasher.update(black_box(chunk));
        }
        black_box(hasher.finalize());
        values.push(started.elapsed());
    }
    values
}

fn measure_reader_copy(bytes: &[u8], samples: usize) -> Result<Vec<Duration>, std::io::Error> {
    let mut values = Vec::with_capacity(samples);
    let mut buffer = [0u8; STREAM_BUF_SIZE];
    for _ in 0..samples {
        let mut reader = Cursor::new(black_box(bytes));
        let started = Instant::now();
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            black_box(&buffer[..read]);
        }
        values.push(started.elapsed());
    }
    Ok(values)
}

fn measure_file_stages(
    bytes: &[u8],
    samples: usize,
    stage_dir: &std::path::Path,
    size: usize,
) -> Result<(Vec<Duration>, Vec<Duration>, Vec<Duration>), std::io::Error> {
    let mut write_samples = Vec::with_capacity(samples);
    let mut flush_samples = Vec::with_capacity(samples);
    let mut sync_all_samples = Vec::with_capacity(samples);

    for sample in 0..samples {
        let path = stage_dir.join(format!("stage-{size}-{sample}.tmp"));
        let file = File::create(&path)?;
        let mut writer = std::io::BufWriter::with_capacity(STREAM_BUF_SIZE, file);

        let started = Instant::now();
        // Match put_reader's 64 KiB chunks. Exact full chunks may pass through BufWriter directly.
        for chunk in bytes.chunks(STREAM_BUF_SIZE) {
            writer.write_all(black_box(chunk))?;
        }
        write_samples.push(started.elapsed());

        let started = Instant::now();
        writer.flush()?;
        flush_samples.push(started.elapsed());

        let started = Instant::now();
        writer.get_ref().sync_all()?;
        sync_all_samples.push(started.elapsed());

        drop(writer);
        std::fs::remove_file(path)?;
    }

    Ok((write_samples, flush_samples, sync_all_samples))
}

fn report(name: &str, size: usize, values: &[Duration]) {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let percentile = |p: usize| sorted[(sorted.len() - 1) * p / 100];
    let mib_per_sec = size as f64 / (1024.0 * 1024.0) / percentile(50).as_secs_f64();
    println!(
        "{name:<18} bytes={size:>8} p50={:>9.3}ms p95={:>9.3}ms p50_rate={mib_per_sec:>8.1}MiB/s",
        percentile(50).as_secs_f64() * 1_000.0,
        percentile(95).as_secs_f64() * 1_000.0,
    );
}

fn report_latency(name: &str, size: usize, values: &[Duration]) {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let percentile = |p: usize| sorted[(sorted.len() - 1) * p / 100];
    println!(
        "{name:<18} bytes={size:>8} p50={:>9.3}us p95={:>9.3}us",
        percentile(50).as_secs_f64() * 1_000_000.0,
        percentile(95).as_secs_f64() * 1_000_000.0,
    );
}
