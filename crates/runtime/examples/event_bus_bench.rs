use std::hint::black_box;
use std::sync::Arc;
use std::sync::Barrier;
use std::time::Instant;

use openo1_protocol::{EventMsg, EventScope};
use openo1_runtime::{EventBus, EventFilter};
use openo1_storage::{Storage, StorageConfig};

const RING_CAPACITY: usize = 8_192;
const SAMPLES: usize = 1_000;

fn make_scope(index: usize) -> EventScope {
    EventScope {
        project_id: Some(format!("project-{}", index % 16)),
        chat_id: Some(format!("chat-{}", index % 8)),
        work_id: Some(format!("work-{}", index % 4)),
        worker_id: None,
    }
}

fn delta(payload: &str) -> EventMsg {
    EventMsg::AgentMessageDelta {
        delta: payload.to_owned(),
    }
}

fn report(name: &str, values: &mut [u64]) {
    values.sort_unstable();
    let percentile = |p: usize| values[(values.len() - 1) * p / 100];
    let total: u128 = values.iter().map(|&v| u128::from(v)).sum();
    let mean = total / values.len() as u128;
    println!(
        "{name:<45} p50={:>8} ns p95={:>8} ns p99={:>8} ns mean={:>8} ns",
        percentile(50),
        percentile(95),
        percentile(99),
        mean,
    );
}

fn make_storage(root: &std::path::Path, label: &str) -> Storage {
    let dir = root.join(label);
    std::fs::create_dir_all(&dir).expect("create benchmark data directory");
    Storage::open(StorageConfig::in_dir(dir)).expect("open benchmark storage")
}

/// Compare both public consumers on the same pre-filled ring. Alternate the
/// order each round. Exclude publishing, HTTP framing and socket transport.
async fn delivery_comparison(root: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    const READERS: usize = 8;
    const BURST: usize = 16;
    const REPLAY: usize = 128;
    const ROUNDS: usize = 100;
    for size in [64, 16_384] {
        let storage = make_storage(root, &format!("delivery-{size}"));
        let bus = EventBus::new(storage, 512).await?;
        let payload = "x".repeat(size);
        for i in 0..512 {
            bus.publish_ephemeral(make_scope(i), delta(&payload));
        }
        let mut live = [Vec::with_capacity(ROUNDS), Vec::with_capacity(ROUNDS)];
        let mut replay = [Vec::with_capacity(ROUNDS), Vec::with_capacity(ROUNDS)];
        for round in 0..ROUNDS {
            for mode in [round % 2, 1 - round % 2] {
                let mut subs: Vec<_> = (0..READERS)
                    .map(|_| bus.subscribe(EventFilter::default()))
                    .collect();
                let head = bus.latest_seq();
                for i in 0..BURST {
                    bus.publish_ephemeral(make_scope(i), delta(&payload));
                }
                let start = Instant::now();
                for sub in &mut subs {
                    for i in 1..=BURST {
                        let seq = if mode == 0 {
                            black_box(sub.recv().await.unwrap()).seq
                        } else {
                            black_box(sub.recv_shared().await.unwrap()).seq
                        };
                        assert_eq!(seq, head + i as u64);
                    }
                }
                live[mode].push(start.elapsed().as_nanos() as u64);
                drop(subs);

                let cursor = bus.latest_seq() - REPLAY as u64;
                let start = Instant::now();
                for _ in 0..READERS {
                    let mut count = 0;
                    let mut check = |seq| {
                        count += 1;
                        assert_eq!(seq, cursor + count as u64);
                    };
                    if mode == 0 {
                        let (batch, _sub) = bus
                            .open_stream_with_epoch(
                                Some(cursor),
                                Some(bus.epoch()),
                                EventFilter::default(),
                            )
                            .await?;
                        for env in batch.events {
                            check(black_box(env).seq);
                        }
                    } else {
                        let (batch, _sub) = bus
                            .open_shared_stream_with_epoch(
                                Some(cursor),
                                Some(bus.epoch()),
                                EventFilter::default(),
                            )
                            .await?;
                        for env in batch.into_events() {
                            check(black_box(env).seq);
                        }
                    }
                    assert_eq!(count, REPLAY);
                }
                replay[mode].push(start.elapsed().as_nanos() as u64);
            }
        }
        for (mode, kind) in ["owned", "shared"].iter().enumerate() {
            report(
                &format!("live {kind} {READERS}x{BURST} payload={size}B"),
                &mut live[mode],
            );
            report(
                &format!("replay {kind} {READERS}x{REPLAY} payload={size}B"),
                &mut replay[mode],
            );
        }
    }
    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    if std::env::args().any(|arg| arg == "--delivery") {
        return delivery_comparison(root.path()).await;
    }

    println!("EventBus release microbench, ring capacity {RING_CAPACITY}");
    println!("Times are per operation. Run with --release on an otherwise idle machine.\n");

    for payload_size in [64, 1_024, 16_384] {
        let payload = "x".repeat(payload_size);
        let storage = make_storage(root.path(), &format!("publish-{payload_size}"));
        let bus = EventBus::new(storage, RING_CAPACITY).await?;

        for writers in [1, 2, 4, 8] {
            let mut threads = Vec::with_capacity(writers);
            for writer in 0..writers {
                let bus = Arc::clone(&bus);
                let payload = payload.clone();
                threads.push(std::thread::spawn(move || {
                    let mut durations = Vec::with_capacity(SAMPLES);
                    for sample in 0..SAMPLES {
                        let started = Instant::now();
                        let env = bus.publish_ephemeral(
                            make_scope(writer * SAMPLES + sample),
                            delta(&payload),
                        );
                        black_box(env);
                        durations.push(started.elapsed().as_nanos() as u64);
                    }
                    durations
                }));
            }
            let started = Instant::now();
            let mut all = Vec::with_capacity(writers * SAMPLES);
            for thread in threads {
                all.extend(thread.join().expect("publisher thread"));
            }
            let elapsed = started.elapsed();
            let mops = (writers * SAMPLES) as f64 / elapsed.as_secs_f64() / 1_000_000.0;
            let label = format!(
                "publish ephemeral payload={payload_size}B writers={writers} ({mops:.3} M/s)"
            );
            report(&label, &mut all);
        }
    }

    for payload_size in [64, 16_384] {
        let payload = "x".repeat(payload_size);
        for subscriber_count in [0, 1, 8, 32] {
            let storage = make_storage(
                root.path(),
                &format!("subscribers-{payload_size}-{subscriber_count}"),
            );
            let bus = EventBus::new(storage, RING_CAPACITY).await?;
            let mut subscribers: Vec<_> = (0..subscriber_count)
                .map(|_| bus.subscribe(EventFilter::default()))
                .collect();
            let publish_started = Instant::now();
            for i in 0..256 {
                black_box(bus.publish_ephemeral(make_scope(i), delta(&payload)));
            }
            let publish_elapsed = publish_started.elapsed();
            let delivery_started = Instant::now();
            for subscriber in &mut subscribers {
                for _ in 0..256 {
                    black_box(subscriber.recv().await.expect("subscriber remains open"));
                }
            }
            println!(
                "subscriber fanout payload={payload_size}B subscribers={subscriber_count} published=256 publish={publish_elapsed:?} queued_delivery={:?}",
                delivery_started.elapsed()
            );
        }
    }

    for payload_size in [64, 1_024, 16_384] {
        let payload = "x".repeat(payload_size);
        let storage = make_storage(root.path(), &format!("durable-{payload_size}"));
        let bus = EventBus::new(storage, RING_CAPACITY).await?;
        let mut durations = Vec::with_capacity(200);
        for i in 0..200 {
            let started = Instant::now();
            let env = bus
                .publish(
                    make_scope(i),
                    EventMsg::Warning {
                        message: payload.clone(),
                    },
                )
                .await;
            black_box(env);
            durations.push(started.elapsed().as_nanos() as u64);
        }
        report(
            &format!("publish durable payload={payload_size}B"),
            &mut durations,
        );
    }

    for payload_size in [64, 1_024, 16_384] {
        let payload = "x".repeat(payload_size);
        let storage = make_storage(root.path(), &format!("replay-{payload_size}"));
        let bus = EventBus::new(storage, RING_CAPACITY).await?;
        for i in 0..RING_CAPACITY {
            bus.publish_ephemeral(make_scope(i), delta(&payload));
        }

        let latest = bus.latest_seq();
        let cursor = latest - 512;
        for (filter_name, filter) in [
            ("unfiltered", EventFilter::default()),
            (
                "scope-match-1-of-16",
                EventFilter {
                    project_id: Some("project-3".to_owned()),
                    ..EventFilter::default()
                },
            ),
        ] {
            let mut durations = Vec::with_capacity(100);
            for _ in 0..100 {
                let started = Instant::now();
                let batch = bus
                    .replay_since(
                        cursor,
                        EventFilter {
                            limit: Some(512),
                            ..filter.clone()
                        },
                    )
                    .await?;
                black_box(batch);
                durations.push(started.elapsed().as_nanos() as u64);
            }
            report(
                &format!("replay payload={payload_size}B {filter_name} window=512"),
                &mut durations,
            );
        }
    }

    {
        let payload = "x".repeat(16_384);
        let storage = make_storage(root.path(), "replay-publisher-contention");
        let bus = EventBus::new(storage, RING_CAPACITY).await?;
        for i in 0..RING_CAPACITY {
            bus.publish_ephemeral(make_scope(i), delta(&payload));
        }

        let replayer_count = 4;
        let barrier = Arc::new(Barrier::new(replayer_count + 1));
        let runtime = tokio::runtime::Handle::current();
        let replay_threads: Vec<_> = (0..replayer_count)
            .map(|_| {
                let replay_bus = Arc::clone(&bus);
                let replay_barrier = Arc::clone(&barrier);
                let runtime = runtime.clone();
                std::thread::spawn(move || {
                    replay_barrier.wait();
                    let started = Instant::now();
                    for _ in 0..40 {
                        let latest = replay_bus.latest_seq();
                        let batch = runtime
                            .block_on(replay_bus.replay_since(
                                latest.saturating_sub(512),
                                EventFilter {
                                    limit: Some(512),
                                    ..EventFilter::default()
                                },
                            ))
                            .expect("replay ring window");
                        black_box(batch);
                    }
                    started.elapsed()
                })
            })
            .collect();

        let publisher_bus = Arc::clone(&bus);
        let publisher_thread = std::thread::spawn(move || {
            let mut durations = Vec::with_capacity(SAMPLES * 20);
            barrier.wait();
            std::thread::sleep(std::time::Duration::from_millis(1));
            for i in 0..SAMPLES * 20 {
                let started = Instant::now();
                let env = publisher_bus.publish_ephemeral(make_scope(i), delta(&payload));
                black_box(env);
                durations.push(started.elapsed().as_nanos() as u64);
            }
            durations
        });
        let mut durations = publisher_thread.join().expect("publisher thread");
        let publisher_elapsed = durations
            .iter()
            .map(|&duration| u128::from(duration))
            .sum::<u128>();
        let mut replay_elapsed = std::time::Duration::ZERO;
        for replay_thread in replay_threads {
            replay_elapsed += replay_thread.join().expect("replay thread");
        }
        report(
            "publish ephemeral 16KiB during 160 concurrent ring replays",
            &mut durations,
        );
        println!(
            "contention workload publisher_sample_sum={:?} replay_thread_sum={replay_elapsed:?}",
            std::time::Duration::from_nanos(publisher_elapsed as u64)
        );
    }

    for payload_size in [1_024, 16_384] {
        let payload = "x".repeat(payload_size);
        let storage = make_storage(root.path(), &format!("live-filter-{payload_size}"));
        let bus = EventBus::new(storage, RING_CAPACITY).await?;
        let mut subscription = bus.subscribe(EventFilter {
            project_id: Some("project-3".to_owned()),
            ..EventFilter::default()
        });
        for i in 0..512 {
            bus.publish_ephemeral(make_scope(i), delta(&payload));
        }
        let started = Instant::now();
        let mut received = 0;
        while received < 32 {
            let env = subscription.recv().await.expect("live event channel open");
            black_box(env);
            received += 1;
        }
        println!(
            "live filtered receive payload={payload_size}B scanned=512 matched={received} elapsed={:?}",
            started.elapsed()
        );
    }

    Ok(())
}
