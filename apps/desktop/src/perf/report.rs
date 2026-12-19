//! Non-overlapping batches of drawn frames. Sorting and stderr stay off the
//! UI thread. Leave a short tail for asynchronous GPU results across batches.

use std::io::Write;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

use rune::FrameStage;
use rune_perf_monitor::StageTimes;
use serde_json::{Value, json};

use super::{Run, SseTotals, View};

pub(super) const BATCH: usize = 240;
const GPU_TAIL: usize = 16;

pub(super) struct Frame {
    pub seq: u64,
    pub work_ms: Option<f64>,
    pub update_ms: Option<f64>,
    pub encode_ms: Option<f64>,
    pub refresh_hz: Option<f64>,
    pub cache: Option<rune::FrameCacheCounts>,
    pub gpu_ms: Option<f64>,
    pub ui_alloc_bytes: Option<u64>,
    pub stages: Option<StageTimes>,
    pub visible: Option<usize>,
    pub view: Option<View>,
    pub view_builds: u64,
    pub animating: Option<bool>,
    pub sse: SseTotals,
}

impl Frame {
    pub fn over_budget(&self, hz: f64) -> Option<bool> {
        self.work_ms.map(|ms| ms > 1000.0 / hz)
    }

    pub fn exclusive_ms(&self, stage: FrameStage) -> Option<f64> {
        self.stages.map(|t| t.get(stage).as_secs_f64() * 1000.0)
    }
}

struct Batch {
    frames: Vec<Frame>,
    first: bool,
    dropped: usize,
    trailing_sse: SseTotals,
    mismatches: Option<usize>,
}

pub(super) struct Reporter {
    frames: Vec<Frame>,
    first: bool,
    dropped: usize,
    sender: Option<SyncSender<Batch>>,
    worker: Option<JoinHandle<()>>,
    publish: bool,
    mismatches: Option<usize>,
}

impl Reporter {
    pub fn new(minimum: u16, args: &rune::tooling::Args, workload: Option<Run>) -> Self {
        // Never echo arbitrary arguments, input paths, IDs, or content.
        let scene = crate::scenes()
            .iter()
            .find(|(name, _)| Some(*name) == args.scene.as_deref())
            .map_or("default", |(name, _)| *name);
        let metadata = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "debug_assertions": true,
            "counting_allocator": true,
            "headless": args.headless() || workload.is_some(),
            "workload": workload.map(|w| w.workload),
            "paint_keep": workload.map(|w| w.paint),
            "virtual_fps": (args.headless() || workload.is_some()).then_some(args.fps),
            "scripted": args.script.is_some(),
            "scene": scene,
            "requested_size": args.size,
            "requested_scale": args.scale,
        });
        let (sender, rx) = sync_channel::<Batch>(2);
        let worker = thread::Builder::new()
            .name("openo1-perf".into())
            .spawn(move || {
                for batch in rx {
                    let report = batch.summary(&metadata, minimum as usize);
                    let _ = writeln!(std::io::stderr().lock(), "openo1-perf {report}");
                }
            })
            .expect("start development metrics writer");
        Self {
            frames: Vec::with_capacity(BATCH + GPU_TAIL + 1),
            first: true,
            dropped: 0,
            sender: Some(sender),
            worker: Some(worker),
            // A failed fixed run is never a baseline, even after 200 frames.
            publish: workload.is_none(),
            mismatches: None,
        }
    }

    pub fn publish_workload(&mut self, mismatches: Option<usize>) {
        self.mismatches = mismatches;
        self.publish = true;
    }

    pub fn push(&mut self, frame: Frame) {
        let count = BATCH + usize::from(self.first);
        if self.frames.len() == count + GPU_TAIL {
            let batch = Batch {
                frames: self.frames.drain(..count).collect(),
                first: self.first,
                dropped: self.dropped,
                trailing_sse: SseTotals::ZERO,
                mismatches: None,
            };
            self.first = false;
            // A stalled log consumer must not back-pressure rendering or
            // make the queue grow unbounded. Report any loss explicitly.
            if self.sender.as_ref().unwrap().try_send(batch).is_err() {
                self.dropped += count;
            } else {
                self.dropped = 0;
            }
        }
        self.frames.push(frame);
    }

    pub fn last_frame(&mut self) -> Option<&mut Frame> {
        self.frames.last_mut()
    }

    pub fn stepped_frame(&mut self, index: usize) -> Option<&mut Frame> {
        // A fixed step must emit exactly one drawn frame. Never silently
        // pair runtime counters with an older observation after a gap.
        if self.frames.len() != index + 1 {
            return None;
        }
        self.frames.last_mut()
    }

    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }

    pub fn gpu_time(&mut self, seq: u64, gpu_us: u32) {
        if let Ok(i) = self.frames.binary_search_by_key(&seq, |f| f.seq) {
            self.frames[i].gpu_ms = Some(f64::from(gpu_us) / 1000.0);
        }
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        // Drain the last, possibly incomplete, sample when the window or
        // the headless runner tears down. No worker survives the run.
        let sender = self.sender.take().unwrap();
        if self.publish && !self.frames.is_empty() {
            let _ = sender.send(Batch {
                frames: std::mem::take(&mut self.frames),
                first: self.first,
                dropped: self.dropped,
                trailing_sse: super::SSE.replace(SseTotals::ZERO),
                mismatches: self.mismatches,
            });
        }
        drop(sender);
        let _ = self.worker.take().unwrap().join();
    }
}

// Exact nearest-rank percentiles on bounded batches. Missing telemetry
// stays null and every metric has its own denominator.
fn distribution(values: impl Iterator<Item = f64>) -> Value {
    let mut v: Vec<_> = values.filter(|x| x.is_finite() && *x >= 0.0).collect();
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_unstable_by(f64::total_cmp);
    let n = v.len();
    json!({"n": n, "p50": v[n.div_ceil(2) - 1], "p95": v[(95 * n).div_ceil(100) - 1]})
}

impl Batch {
    fn summary(&self, metadata: &Value, minimum: usize) -> Value {
        let all = &self.frames;
        let frames = &all[usize::from(self.first)..];
        let measured = frames.iter().filter(|f| f.work_ms.is_some()).count();
        let metric = |read: fn(&Frame) -> Option<f64>| {
            distribution(
                frames
                    .iter()
                    .filter(|f| f.work_ms.is_some())
                    .filter_map(read),
            )
        };
        let stage = |s: FrameStage| {
            distribution(
                frames
                    .iter()
                    .filter(|f| f.work_ms.is_some())
                    .filter_map(|f| f.exclusive_ms(s)),
            )
        };
        // WindowMonitor's work is CPU update + encode. A frame exactly at
        // the budget is on time. Neither GPU time nor the cold frame enters.
        let over_budget = |hz: f64| {
            let n = frames
                .iter()
                .filter(|f| f.over_budget(hz) == Some(true))
                .count();
            (measured != 0).then(|| n as f64 / measured as f64)
        };
        let mut sse = self.trailing_sse;
        for f in all {
            sse.events += f.sse.events;
            sse.batches += f.sse.batches;
            sse.elapsed += f.sse.elapsed;
        }
        let first = &all[0];
        let last = all.last().unwrap();
        json!({
            "run": metadata,
            "seq": [first.seq, last.seq],
            "view_start": first.view,
            "view_end": last.view,
            "drawn": all.len(),
            "dropped_before": self.dropped,
            "first_drawn_work_ms": self.first.then_some(first.work_ms),
            "measured_after_first": measured,
            "minimum_samples": minimum,
            "sufficient_samples": measured >= minimum,
            "refresh_hz": metric(|f| f.refresh_hz),
            "cpu_work_ms": metric(|f| f.work_ms),
            "cpu_work_while_animating_ms": metric(|f| f.work_ms.filter(|_| f.animating == Some(true))),
            "cpu_work_without_animation_ms": metric(|f| f.work_ms.filter(|_| f.animating == Some(false))),
            "view_builds": all.iter().map(|f| f.view_builds).sum::<u64>(),
            "ui_update_ms": metric(|f| f.update_ms),
            "cpu_encode_ms": metric(|f| f.encode_ms),
            "over_60hz_ratio": over_budget(60.0),
            "over_120hz_ratio": over_budget(120.0),
            "paint_keep_mismatches": self.mismatches,
            "memo_hits": metric(|f| f.cache.map(|c| f64::from(c.memo_hits))),
            "memo_misses": metric(|f| f.cache.map(|c| f64::from(c.memo_misses))),
            "paint_hits": metric(|f| f.cache.map(|c| f64::from(c.paint_hits))),
            "paint_misses": metric(|f| f.cache.map(|c| f64::from(c.paint_misses))),
            "exclusive_ms": {
                "view": stage(FrameStage::View),
                "layout": stage(FrameStage::Layout),
                "text": stage(FrameStage::Text),
                "paint": stage(FrameStage::Paint),
                "motion": stage(FrameStage::Motion),
            },
            "gpu_ms": metric(|f| f.gpu_ms),
            "ui_alloc_bytes": metric(|f| f.ui_alloc_bytes.map(|n| n as f64)),
            "visible_messages": distribution(all.iter().filter_map(|f| f.visible.map(|n| n as f64))),
            "sse": {
                "batches": sse.batches,
                "events": sse.events,
                "drain_ms": sse.elapsed.as_secs_f64() * 1000.0,
            }
        })
    }
}

#[test]
fn frame_budget_uses_only_measured_cpu_work_after_first_draw() {
    let mut batch = Batch {
        first: true,
        dropped: 0,
        trailing_sse: SseTotals::ZERO,
        mismatches: None,
        frames: [
            Some(500.0),
            None,
            Some(1000.0 / 120.0),
            Some(1000.0 / 60.0),
            Some(17.0),
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, work_ms)| Frame {
            seq: seq as u64,
            work_ms,
            gpu_ms: Some(40.0),
            update_ms: None,
            encode_ms: None,
            refresh_hz: None,
            cache: None,
            ui_alloc_bytes: None,
            stages: None,
            visible: None,
            view: None,
            view_builds: 0,
            animating: None,
            sse: SseTotals::ZERO,
        })
        .collect(),
    };
    let report = batch.summary(&Value::Null, 3);
    assert_eq!(report["measured_after_first"], 3);
    assert_eq!(report["over_60hz_ratio"], 1.0 / 3.0);
    assert_eq!(report["over_120hz_ratio"], 2.0 / 3.0);
    batch.frames.truncate(2);
    let empty = batch.summary(&Value::Null, 3);
    assert!(empty["over_60hz_ratio"].is_null());
    assert!(empty["over_120hz_ratio"].is_null());
}
