//! Optional diagnostics for one fixed replay. The existing monitor owns CPU
//! work, exclusive stages, cache counts and allocations. Only keep the extra
//! stepper counters here, then join by validated step index after finish().

use std::io::{self, BufWriter, Write};

use rune::FrameStage;
use rune::runtime::FrameStats;
use rune::tooling::PassTimings;

use super::report::{BATCH, Frame};

pub(super) struct FrameCsv {
    initial: FrameStats,
    steps: Vec<Step>,
}

struct Step {
    stats: FrameStats,
    offset: Option<f64>,
    time_s: f64,
    settle_passes: u32,
    instances: u32,
}

impl FrameCsv {
    pub fn new(initial: FrameStats) -> Self {
        Self {
            initial,
            steps: Vec::with_capacity(BATCH + 1),
        }
    }

    pub fn push(&mut self, stats: FrameStats, timing: &PassTimings, offset: Option<f64>) {
        self.steps.push(Step {
            stats,
            offset,
            time_s: timing.time_s,
            settle_passes: timing.settle_passes,
            instances: timing.instance_count,
        });
    }

    pub fn write(self, frames: &[Frame], sink: impl Write) -> io::Result<()> {
        if self.steps.len() != frames.len() {
            return Err(io::Error::other("frame and step counts differ"));
        }
        let mut out = BufWriter::new(sink);
        let mut previous = &self.initial;
        for (index, (step, frame)) in self.steps.iter().zip(frames).enumerate() {
            step.write_row(&mut out, index, frame, previous)?;
            previous = &step.stats;
        }
        out.flush()
    }
}

impl Step {
    fn write_row(
        &self,
        out: &mut impl Write,
        index: usize,
        frame: &Frame,
        previous: &FrameStats,
    ) -> io::Result<()> {
        let s = &self.stats;
        // Rune's counters are cumulative, including any setup before step 0.
        // A reset leaves the affected deltas unknown instead of wrapping.
        macro_rules! delta {
            ($field:ident) => {
                s.$field.checked_sub(previous.$field)
            };
        }
        // A commit can span multiple solver passes. These counters cover
        // only the last commit, and would otherwise repeat on idle frames.
        let last = delta!(commits).filter(|&n| n > 0).map(|_| s);
        let stage = |stage| frame.exclusive_ms(stage);
        let over = |hz| frame.over_budget(hz).filter(|_| index != 0).map(u8::from);

        // Keep headers and values together. Only numbers and Rune's fixed
        // layout labels are exported. Empty cells mean unavailable, while
        // zero hits plus zero misses means that cache was not exercised.
        macro_rules! columns {
            ($($name:literal => $value:expr),+ $(,)?) => {{
                if index == 0 {
                    writeln!(out, concat!("frame_index", $(",", $name),+))?;
                }
                write!(out, "{index}")?;
                $(
                    out.write_all(b",")?;
                    if let Some(value) = $value {
                        write!(out, "{value}")?;
                    }
                )+
                writeln!(out)
            }};
        }
        columns! {
            "seq" => Some(frame.seq),
            "first_drawn" => Some(u8::from(index == 0)),
            "time_s" => Some(self.time_s),
            "scroll_y" => self.offset,
            "cpu_work_ms" => frame.work_ms,
            "over_60hz" => over(60.0),
            "over_120hz" => over(120.0),
            "ui_update_ms" => frame.update_ms,
            "cpu_encode_ms" => frame.encode_ms,
            "gpu_ms" => frame.gpu_ms,
            "ui_alloc_bytes" => frame.ui_alloc_bytes,
            "visible_messages" => frame.visible,
            "view_builds" => Some(frame.view_builds),
            "animating" => frame.animating.map(u8::from),
            "settle_passes" => Some(self.settle_passes),
            "instances" => Some(self.instances),
            "commits" => delta!(commits),
            "rebuilds" => delta!(rebuilds),
            "relayouts" => delta!(relayouts),
            "remounts" => delta!(remounts),
            "bounded_remounts" => delta!(bounded_remounts),
            // Blockers count attempts, including work that fell back to a rebuild.
            "blocked_multi_or_items" => delta!(remount_blocked_multi_or_items),
            "blocked_sizing_or_epoch" => delta!(remount_blocked_sizing_or_epoch),
            "blocked_scrollport" => delta!(remount_blocked_scrollport),
            "blocked_boundary_style" => delta!(remount_blocked_boundary_style),
            "blocked_interior_hazard" => delta!(remount_blocked_interior_hazard),
            "blocked_cross_boundary" => delta!(remount_blocked_cross_boundary),
            "blocked_post_check" => delta!(remount_blocked_post_check),
            "last_layout_commit_kind" => last.and_then(|s| s.layout_commit_kind),
            "last_layout_total_nodes" => last.map(|s| s.layout_total_nodes),
            "last_layout_solver_visits" => last.map(|s| s.layout_solver_visits),
            "last_layout_placed_nodes" => last.map(|s| s.layout_placed_nodes),
            "last_layout_text_visited_nodes" => last.map(|s| s.layout_text_visited_nodes),
            "memo_hits" => frame.cache.map(|c| c.memo_hits),
            "memo_misses" => frame.cache.map(|c| c.memo_misses),
            "paint_hits" => frame.cache.map(|c| c.paint_hits),
            "paint_misses" => frame.cache.map(|c| c.paint_misses),
            "exclusive_input_ms" => stage(FrameStage::Input),
            "exclusive_view_ms" => stage(FrameStage::View),
            "exclusive_commit_ms" => stage(FrameStage::Commit),
            "exclusive_layout_ms" => stage(FrameStage::Layout),
            "exclusive_text_ms" => stage(FrameStage::Text),
            "exclusive_apply_ms" => stage(FrameStage::Apply),
            "exclusive_motion_ms" => stage(FrameStage::Motion),
            "exclusive_paint_ms" => stage(FrameStage::Paint),
            "exclusive_glyph_atlas_ms" => stage(FrameStage::GlyphAtlas),
            "exclusive_upload_ms" => stage(FrameStage::Upload),
            "exclusive_encode_ms" => stage(FrameStage::Encode),
            "exclusive_submit_ms" => stage(FrameStage::Submit),
        }
    }
}

#[test]
fn csv_keeps_commit_deltas_and_last_layout_on_the_correct_frame() {
    use std::collections::HashMap;

    let mut stats = FrameStats {
        commits: 10,
        rebuilds: 10,
        ..Default::default()
    };
    let mut csv = FrameCsv::new(stats);
    let timing = PassTimings::default();
    stats.commits += 1;
    stats.rebuilds += 1;
    stats.layout_commit_kind = Some("rebuild");
    stats.layout_solver_visits = 35;
    csv.push(stats, &timing, Some(0.0));
    csv.push(stats, &timing, Some(12.0));
    stats.commits += 2;
    stats.relayouts += 1;
    stats.remounts += 1;
    stats.layout_commit_kind = Some("remount_full");
    stats.layout_solver_visits = 17;
    csv.push(stats, &timing, Some(48.0));
    let frames = [500.0, 1000.0 / 60.0, 20.0].map(|ms| Frame {
        seq: 0,
        work_ms: Some(ms),
        update_ms: None,
        encode_ms: None,
        refresh_hz: None,
        cache: None,
        gpu_ms: None,
        ui_alloc_bytes: None,
        stages: None,
        visible: None,
        view: None,
        view_builds: 0,
        animating: None,
        sse: super::SseTotals::ZERO,
    });
    let mut bytes = Vec::new();
    csv.write(&frames, &mut bytes).unwrap();
    let output = String::from_utf8(bytes).unwrap();
    let mut lines = output.lines();
    let header = lines.next().unwrap();
    let rows: Vec<_> = lines
        .map(|line| {
            assert_eq!(header.split(',').count(), line.split(',').count());
            header
                .split(',')
                .zip(line.split(','))
                .collect::<HashMap<_, _>>()
        })
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["commits"], "1");
    assert_eq!(rows[0]["over_60hz"], "");
    assert_eq!(rows[1]["over_60hz"], "0");
    assert_eq!(rows[1]["over_120hz"], "1");
    assert_eq!(rows[1]["commits"], "0");
    assert_eq!(rows[1]["last_layout_commit_kind"], "");
    assert_eq!(rows[1]["last_layout_solver_visits"], "");
    assert_eq!(rows[1]["paint_misses"], "");
    assert_eq!(rows[2]["over_60hz"], "1");
    assert_eq!(rows[2]["commits"], "2");
    assert_eq!(rows[2]["remounts"], "1");
    assert_eq!(rows[2]["last_layout_commit_kind"], "remount_full");
    assert_eq!(rows[2]["last_layout_solver_visits"], "17");
}
