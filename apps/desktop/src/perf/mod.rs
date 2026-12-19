//! Debug-only `--features perf` diagnostics. Runtime observations are the source
//! of timings, including in a single-window headless run. A screenshot or an
//! animation trace by itself has no timing information.

mod frames;
mod report;
mod workload;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rune::{App, FrameObservation, FrameOutcome};
use rune_perf_monitor::{MonitorConfig, WindowMonitor};
use serde::Serialize;

use crate::app::{RightTab, Screen};
use crate::ui::Root;
use report::{Frame, Reporter};
use workload::Run;

#[global_allocator]
static ALLOC: procwatch::alloc::Counting = procwatch::alloc::Counting::system();

// This client has one window. Both the reducer and the frame hooks execute
// on its UI thread. Only numbers and fixed labels leave that thread.
thread_local! {
    static SSE: Cell<SseTotals> = const { Cell::new(SseTotals::ZERO) };
    static VIEW: Cell<Option<View>> = const { Cell::new(None) };
    static VISIBLE: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    static VIEW_BUILDS: Cell<u64> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
struct SseTotals {
    batches: u64,
    events: u64,
    elapsed: Duration,
}

impl SseTotals {
    const ZERO: Self = Self {
        batches: 0,
        events: 0,
        elapsed: Duration::ZERO,
    };
}

/// Scope of one UI drain. Empty polls, stream opens and transport errors
/// alone do not count as event batches. No payload is ever handed to us.
pub(crate) struct SseBatch {
    started: Instant,
    events: u64,
}

impl SseBatch {
    pub(crate) fn start() -> Self {
        Self {
            started: Instant::now(),
            events: 0,
        }
    }

    pub(crate) fn event(&mut self) {
        self.events += 1;
    }
}

impl Drop for SseBatch {
    fn drop(&mut self) {
        if self.events == 0 {
            return;
        }
        let mut totals = SSE.get();
        totals.elapsed += self.started.elapsed();
        totals.batches += 1;
        totals.events += self.events;
        SSE.set(totals);
    }
}

#[derive(Clone, Copy, Serialize)]
struct View {
    screen: &'static str,
    panel: &'static str,
    loaded_nodes: usize,
    live_row: bool,
    preview: bool,
    #[serde(skip)]
    first_message: usize,
    #[serde(skip)]
    chat_open: bool,
}

// Headless runs do not receive on_frame_drawn at this Rune revision.
// Capture state from the view without subscribing it to extra layout reads.
pub(crate) fn record_view(root: &Root, panel_visible: bool) {
    let app = &root.app;
    VIEW_BUILDS.set(VIEW_BUILDS.get() + 1);
    let chat_open = app.nav.screen == Screen::Chat && app.has_chat_surface();
    if !chat_open {
        VISIBLE.set(None);
    }
    VIEW.set(Some(View {
        screen: match app.nav.screen {
            Screen::Chat => "chat",
            Screen::Memory => "memory",
            Screen::Models => "models",
            Screen::Settings => "settings",
        },
        panel: if !panel_visible {
            "closed"
        } else {
            match app.nav.right_tab {
                RightTab::Work => "work",
                RightTab::Diff => "diff",
                RightTab::Approvals => "approvals",
            }
        },
        loaded_nodes: app.visible_nodes().len(),
        live_row: chat_open
            && (app.is_preview() || !app.chat.has_more_after)
            && app.visible_live().is_some(),
        preview: app.is_preview(),
        first_message: usize::from(!app.is_preview() && app.chat.has_more_before),
        chat_open,
    }));
}

// Rune reports the overlapping virtual range, without overscan, on changes.
// Returning false never schedules another view commit for diagnostics.
pub(crate) fn record_visible_rows(_: &mut Root, range: std::ops::Range<usize>) -> bool {
    VISIBLE.set(Some((range.start, range.end)));
    false
}

fn visible_messages(view: View) -> Option<usize> {
    if !view.chat_open {
        return Some(0);
    }
    // Both ends may have pager rows. Re-intersect even if the viewport
    // stayed fixed but the page or live row was replaced.
    let (start, end) = VISIBLE.get()?;
    let end_messages = view.first_message + view.loaded_nodes + usize::from(view.live_row);
    Some(
        end.min(end_messages)
            .saturating_sub(start.max(view.first_message)),
    )
}

pub(crate) fn install(app: App<Root>) -> Result<Option<App<Root>>, String> {
    let mut args = rune::tooling::Args::parse();
    let workload = Run::parse(&mut args)?;
    let config = MonitorConfig::default();
    let mut monitor = WindowMonitor::new(config).expect("valid default Rune monitor configuration");
    monitor.set_visible(true);
    let gate = monitor.gate();
    let reporter = Rc::new(RefCell::new(Reporter::new(
        config.minimum_samples,
        &args,
        workload,
    )));
    let samples = Rc::clone(&reporter);
    let drawn = Rc::clone(&reporter);
    let app = app
        .on_frame_observation_when(gate, move |event| {
            // Keep the many per-frame stage callbacks on the monitor's fast path.
            let encoded = match &event {
                FrameObservation::GpuTime(time) => {
                    samples.borrow_mut().gpu_time(time.seq, time.gpu_us);
                    None
                }
                FrameObservation::Encoded(frame) if frame.outcome() == FrameOutcome::Drawn => {
                    Some(*frame)
                }
                _ => None,
            };
            monitor.observe(event);
            if let Some(encoded) = encoded
                && let Some(sample) = monitor.latest_frame().filter(|s| s.seq == encoded.seq())
            {
                samples.borrow_mut().push(Frame {
                    seq: sample.seq,
                    work_ms: sample.work.map(|d| d.as_secs_f64() * 1_000.0),
                    update_ms: encoded.update_ms(),
                    encode_ms: encoded.encode_ms(),
                    refresh_hz: encoded.refresh_hz(),
                    cache: encoded.cache_counts(),
                    gpu_ms: encoded
                        .gpu_stats()
                        .and_then(|g| g.gpu_us)
                        .map(|us| f64::from(us) / 1000.0),
                    ui_alloc_bytes: sample.ui_alloc.map(|a| a.bytes),
                    stages: sample.stages,
                    visible: VIEW.get().and_then(visible_messages),
                    view: VIEW.get(),
                    view_builds: VIEW_BUILDS.replace(0),
                    animating: None,
                    sse: SSE.replace(SseTotals::ZERO),
                });
            }
        })
        .on_frame_drawn(move |rt| {
            if let Some(frame) = drawn.borrow_mut().last_frame() {
                frame.animating = Some(rt.animating());
            }
        });

    if let Some(workload) = workload {
        let mismatches = workload.run(app, &args, &reporter)?;
        reporter.borrow_mut().publish_workload(mismatches);
        return Ok(None);
    }
    Ok(Some(app))
}
