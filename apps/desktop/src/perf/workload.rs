//! Fixed preview workloads. These use real offscreen rendering and synthetic
//! text updates, with no daemon or SSE traffic. Invoked before app.on_ready.
//! `--openo1-perf=idle|scroll|stream|diff [--openo1-paint=check|copy] [--openo1-frames]`
//! The optional frame CSV goes to stdout after success. Summary JSON stays on stderr.

use std::cell::RefCell;

use rune::App;
use rune::tooling::{Args, HeadlessStepperConfig};
use serde::Serialize;

use super::frames::FrameCsv;
use super::report::{BATCH, Reporter};
use crate::api::dto::{WorkDiffFile, WorkDiffFileKind, WorkDiffSummary};
use crate::app::RightTab;
use crate::ui::{Root, tokens};

const SCROLL: &str = "messages-scroll";
const DELTA: &str = "核对预览。";

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Workload {
    Idle,
    Scroll,
    Stream,
    Diff,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum PaintMode {
    Check,
    Copy,
}

#[derive(Clone, Copy)]
pub(super) struct Run {
    pub workload: Workload,
    pub paint: PaintMode,
    frames: bool,
}

impl Run {
    pub fn parse(args: &mut Args) -> Result<Option<Self>, String> {
        let mut choice = None;
        let mut paint = None;
        let mut frames = false;
        for arg in rune::extra_args() {
            let workload = match arg.as_str() {
                "--openo1-perf=idle" => Workload::Idle,
                "--openo1-perf=scroll" => Workload::Scroll,
                "--openo1-perf=stream" => Workload::Stream,
                "--openo1-perf=diff" => Workload::Diff,
                "--openo1-frames" if !frames => {
                    frames = true;
                    continue;
                }
                s if s.starts_with("--openo1-frames") => {
                    return Err("use --openo1-frames at most once, without a value".into());
                }
                s if s.starts_with("--openo1-paint") => {
                    paint = Some(match s {
                        "--openo1-paint=check" if paint.is_none() => PaintMode::Check,
                        "--openo1-paint=copy" if paint.is_none() => PaintMode::Copy,
                        _ => return Err("use --openo1-paint=check|copy at most once".into()),
                    });
                    continue;
                }
                s if s.starts_with("--openo1-perf") => {
                    return Err("use --openo1-perf=idle|scroll|stream|diff".into());
                }
                _ => continue,
            };
            if choice.is_some() || args.headless() || args.native || args.scene.is_some() {
                return Err(
                    "use one --openo1-perf workload with optional --size, --scale and --fps".into(),
                );
            }
            choice = Some(workload);
        }
        let Some(workload) = choice else {
            if frames {
                return Err("--openo1-frames requires a fixed --openo1-perf workload".into());
            }
            if paint.is_some() {
                return Err("--openo1-paint requires --openo1-perf=idle|scroll|stream|diff".into());
            }
            return Ok(None);
        };
        // Rune leaves e.g. --fps=120 unparsed and consumes other flags
        // (such as --theme) that this dedicated stepper does not apply.
        // Never report a baseline under silently ignored run conditions.
        let mut argv = std::env::args_os().skip(1);
        let mut seen = [false; 3];
        while let Some(arg) = argv.next() {
            let slot = match arg.to_string_lossy().as_ref() {
                s if s.starts_with("--openo1-perf=") || s.starts_with("--openo1-paint=") => continue,
                "--openo1-frames" => continue,
                "--size" => 0,
                "--scale" => 1,
                "--fps" => 2,
                _ => return Err("fixed workloads accept only --openo1-paint=check|copy, --openo1-frames, --size WxH, --scale N and --fps N".into()),
            };
            if seen[slot] || argv.next().is_none() {
                return Err(
                    "supply each of --size, --scale and --fps at most once with a separate value"
                        .into(),
                );
            }
            seen[slot] = true;
        }
        if std::env::var_os("RUNE_PAINT_KEEP").is_some_and(|v| v == "0") {
            return Err("RUNE_PAINT_KEEP=0 disables both fixed workload paint modes".into());
        }
        args.scene = Some("chat-long".into());
        args.size.get_or_insert(tokens::WINDOW_SIZE);
        args.scale.get_or_insert(1.0);
        Ok(Some(Self {
            workload,
            paint: paint.unwrap_or(PaintMode::Check),
            frames,
        }))
    }

    pub fn run(
        self,
        app: App<Root>,
        args: &Args,
        samples: &RefCell<Reporter>,
    ) -> Result<Option<usize>, String> {
        let handle = app.handle();
        let mut stepper = app.headless_stepper(HeadlessStepperConfig {
            scene: args.scene.clone(),
            fps: args.fps,
            size: args.size,
            scale: args.scale.unwrap_or(1.0),
            run_on_ready: false,
            ..Default::default()
        })?;
        // Debug Rune normally repaints retained nodes to check equality.
        // Only this dedicated stepper can opt into release-like copies.
        stepper
            .runtime_mut()
            .set_paint_keep_copies(self.paint == PaintMode::Copy);
        if self.workload == Workload::Diff {
            handle.update(|root, tx| {
                root.app.nav.right_tab = RightTab::Diff;
                // The same synthetic workload must show the file below the drawer breakpoint.
                root.ui.right_drawer_open = true;
                root.app.works.diff = Some(preview_diff());
                tx.instant();
            });
        }
        let mut moved = 0;
        let mut last_offset = 0.0;
        let mut expected_bytes = 0;
        let mut csv = self.frames.then(|| FrameCsv::new(stepper.runtime().stats));
        for index in 0..=BATCH {
            if index > 0 {
                match self.workload {
                    Workload::Idle => {}
                    Workload::Scroll => {
                        let (x, y) = stepper
                            .runtime()
                            .find(SCROLL)
                            .ok_or("message list missing")?;
                        let dy = if index <= BATCH / 2 { 64.0 } else { -64.0 };
                        stepper.runtime_mut().wheel(x, y, dy);
                    }
                    Workload::Stream | Workload::Diff => {
                        // Queue the edit inside the next timed update. The SSE
                        // counters deliberately remain untouched.
                        handle.update(|root, _| {
                            if let Some(live) =
                                root.app.preview.as_mut().and_then(|p| p.live.as_mut())
                            {
                                live.message.push_str(DELTA);
                            }
                        });
                        expected_bytes += DELTA.len();
                    }
                }
            }
            let timing = stepper.step_frame()?;
            let mut report = samples.borrow_mut();
            let frame = report
                .stepped_frame(index)
                .ok_or("expected one drawn frame per step")?;
            if timing.frame_index != index as u64 {
                return Err("unexpected headless frame index".into());
            }
            frame.gpu_ms = timing.gpu_ms;
            frame.animating = Some(stepper.runtime().animating());
            let state = &stepper.state().app;
            if !state.is_preview() || frame.visible.unwrap_or(0) == 0 || frame.work_ms.is_none() {
                return Err("missing preview, visible messages or CPU timings".into());
            }
            if self.workload == Workload::Scroll {
                let (_, offset) = stepper
                    .runtime()
                    .scroll_offset_f64(SCROLL)
                    .ok_or("missing scroll offset")?;
                if index > 0 && (offset - last_offset).abs() > 0.01 {
                    moved += 1;
                }
                last_offset = offset;
            } else if matches!(self.workload, Workload::Stream | Workload::Diff) {
                let live = state.visible_live().ok_or("missing preview live turn")?;
                if index == 0 {
                    expected_bytes = live.message.len();
                    if self.workload == Workload::Diff
                        && stepper.runtime().find("diff-preview.rs").is_none()
                    {
                        return Err("missing preview diff".into());
                    }
                }
                if live.message.len() != expected_bytes
                    || !stepper
                        .state()
                        .ui
                        .visible_message_rows
                        .contains(&state.visible_nodes().len())
                {
                    return Err("streaming row did not update or is offscreen".into());
                }
            }
            if let Some(csv) = &mut csv {
                csv.push(
                    stepper.runtime().stats,
                    &timing,
                    (self.workload == Workload::Scroll).then_some(last_offset),
                );
            }
        }
        if self.workload == Workload::Scroll && moved < BATCH * 9 / 10 {
            return Err(format!("only {moved} of {BATCH} frames scrolled"));
        }
        let mismatches =
            (self.paint == PaintMode::Check).then(|| stepper.runtime().paint_keep_mismatches());
        stepper.finish()?;
        if let Some(csv) = csv {
            csv.write(samples.borrow().frames(), std::io::stdout().lock())
                .map_err(|err| format!("frame CSV export failed: {err}"))?;
        }
        Ok(mismatches)
    }
}

fn preview_diff() -> WorkDiffSummary {
    WorkDiffSummary {
        work_id: "work_preview".into(),
        checkpoint_seq: Some(1),
        checkpoint_sha256: None,
        workspace_review_required: false,
        files: vec![WorkDiffFile {
            rel_path: "preview.rs".into(),
            kind: WorkDiffFileKind::Modified,
            rollback_eligible: true,
            before_artifact_id: None,
            after_artifact_id: None,
            before_sha256: None,
            after_sha256: None,
            additions: 1,
            deletions: 1,
            is_binary: false,
            unified_diff:
                "--- a/preview.rs\n+++ b/preview.rs\n@@ -1 +1 @@\n-let n = 1;\n+let n = 2;\n".into(),
        }],
        total_additions: 1,
        total_deletions: 1,
    }
}
