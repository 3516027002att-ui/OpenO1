//! Ground Truth motion tokens.
//!
//! This is the ONLY module allowed to name version-sensitive Rune motion APIs.
//! Views reference semantic roles; the numbers come from the OpenO1 fluid-motion
//! skill (`openo1-fluid-motion`), calibrated to 60fps frame-by-frame measurement:
//!
//! | role              | perceptual duration | bounce | feel |
//! |-------------------|---------------------|--------|------|
//! | `IndicatorSpring` | 290 ms              | 0.12   | pills, tab indicators, compression bar |
//! | `ContainerSpring` | 300 ms              | 0.00   | containers, accordions (zero text wobble) |
//! | `ImpactSpring`    | 390 ms              | 0.32   | physical stack compression / card impact |
//! | `FailureShake`    | 7.32 Hz, ζ≈0.19     | —      | decaying horizontal validation shake |
//!
//! Rune's `Spring::new(duration, bounce)` uses the same WWDC23 parameterization
//! (ω₀ = 2π/duration, ζ = 1 − bounce), so the semantic roles map onto Rune's
//! retained springs directly. The shake is an impulse, not a retarget, so it is
//! expressed as a `Sequence` of beats instead.

use rune::{Beat, Cx, El, Sequence, Spring, SpringPair, Transition};

use crate::ui::{Root, tokens};

/// Rune snaps travel (including press scale and virtual-row growth) and keeps
/// short colour/opacity feedback. A local setting can only add OS reductions.
pub fn apply_preferences(root: &Root, cx: &mut Cx<Root>) -> tokens::Display {
    // Be conservative until the asynchronous local read completes. Reading
    // must never briefly expose motion or translucent surfaces at startup.
    let mut local = root.app.prefs.display;
    if root.app.prefs.display_loading {
        local.reduce_motion = true;
        local.reduce_transparency = true;
    }
    let display = tokens::Display {
        local,
        system_reduced_motion: cx.system_reduced_motion(),
        system_reduced_transparency: cx.system_reduced_transparency(),
    };
    cx.reduced_motion(display.reduced_motion());
    display
}

/// Semantic motion role. Views never construct springs themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionRole {
    IndicatorSpring,
    ContainerSpring,
    ImpactSpring,
    FailureShake,
}

impl MotionRole {
    /// Retained spring for this role.
    pub const fn spring(self) -> Spring {
        match self {
            Self::IndicatorSpring => Spring::new(INDICATOR_DURATION_S, INDICATOR_BOUNCE),
            Self::ContainerSpring => Spring::new(CONTAINER_DURATION_S, CONTAINER_BOUNCE),
            Self::ImpactSpring => Spring::new(IMPACT_DURATION_S, IMPACT_BOUNCE),
            // Impulse response of k=2200, c=18, m=1: ω₀≈46.9 rad/s, ζ≈0.192.
            Self::FailureShake => Spring::new(SHAKE_PERIOD_S, 1.0 - SHAKE_ZETA),
        }
    }
}

pub const INDICATOR_DURATION_S: f32 = 0.290;
pub const INDICATOR_BOUNCE: f32 = 0.12;
pub const CONTAINER_DURATION_S: f32 = 0.300;
pub const CONTAINER_BOUNCE: f32 = 0.0;
pub const IMPACT_DURATION_S: f32 = 0.390;
pub const IMPACT_BOUNCE: f32 = 0.32;

/// Fast-shell popover: shell opens in 50–67 ms, children stagger 25–33 ms,
/// total reveal ≤ 200 ms.
pub const FAST_SHELL_OPEN_S: f32 = 0.060;
pub const FAST_SHELL_CHILD_STAGGER_S: f32 = 0.030;
pub const FAST_SHELL_MAX_TOTAL_S: f32 = 0.200;

/// Press feedback: `scale(0.97)` on pointer-down.
pub const PRESS_SCALE: f32 = 0.97;

/// Optical text swap: `blur(4px)` out 130 ms, incoming text delayed +65 ms,
/// in 150 ms. Small areas only, never a layout container.
pub const BLUR_SWAP_RADIUS_PX: f32 = 4.0;
pub const BLUR_SWAP_OUT_S: f32 = 0.130;
pub const BLUR_SWAP_IN_DELAY_S: f32 = 0.065;
pub const BLUR_SWAP_IN_S: f32 = 0.150;

/// Collapse order: blur-clear outgoing body (67 ms) BEFORE collapsing height.
pub const ACCORDION_BLUR_CLEAR_S: f32 = 0.067;

const SHAKE_HZ: f32 = 7.32;
const SHAKE_PERIOD_S: f32 = 1.0 / SHAKE_HZ;
const SHAKE_ZETA: f32 = 0.192;
/// Half-cycle amplitude decay of the impulse response.
const SHAKE_HALF_CYCLE_DECAY: f32 = 0.54;
/// Amplitude is the tunable part; frequency and decay are Ground Truth.
pub const SHAKE_AMPLITUDE_PT: f32 = 6.0;

pub fn indicator() -> Spring {
    MotionRole::IndicatorSpring.spring()
}

pub fn container() -> Spring {
    MotionRole::ContainerSpring.spring()
}

pub fn impact() -> Spring {
    MotionRole::ImpactSpring.spring()
}

/// An entering page can contain a long document, never blur or scale it.
/// Its controls become available on the first frame, including stop actions.
pub fn page(body: El) -> El {
    let fade = rune::Curve::tween(0.120, rune::Easing::LINEAR);
    body.transition(Transition::opacity()).transition_motion(fade, fade)
}

/// A form-bearing surface stays critically damped so its edge never bounces
/// away from the side of the window. Rune owns retargeting and hit testing.
pub fn drawer(panel: El) -> El {
    if tokens::display_preferences().reduced_motion() {
        let fade = rune::Curve::tween(0.120, rune::Easing::LINEAR);
        return panel.transition(Transition::opacity()).transition_motion(fade, fade);
    }
    panel.transition(
        Transition::move_edge(rune::Edge::Trailing)
            .springs(SpringPair::new(container(), container())),
    )
}

/// Shell spring for popovers and menus (60 ms, no overshoot).
pub fn popover_shell() -> Spring {
    Spring::new(FAST_SHELL_OPEN_S, 0.0)
}

/// Stagger delay for the n-th popover child, capped so the whole reveal stays
/// inside `FAST_SHELL_MAX_TOTAL_S`.
pub fn stagger_delay(index: usize) -> f64 {
    // Rune otherwise retains explicit delays even under Reduce Motion.
    if tokens::display_preferences().reduced_motion() {
        return 0.0;
    }
    let raw = FAST_SHELL_CHILD_STAGGER_S as f64 * index as f64;
    let budget = (FAST_SHELL_MAX_TOTAL_S - FAST_SHELL_OPEN_S) as f64;
    raw.min(budget.max(0.0))
}

/// Centralise presence so a popover never animates an entire text container
/// through a blur and reduced motion never delays its controls.
pub fn popover(panel: El) -> El {
    let spring = popover_shell();
    let transition = if tokens::display_preferences().reduced_motion() {
        Transition::opacity()
    } else {
        Transition::scale(0.96)
    };
    panel.transition(transition.springs(SpringPair::new(spring, spring)))
}

/// Accordion disclosure for structured containers/forms/diffs: critically
/// damped `ContainerSpring` opacity transition without blurring controls.
pub fn accordion_body(body: El) -> El {
    let display = tokens::display_preferences();
    if display.reduced_motion() {
        let fade = rune::Curve::tween(0.120, rune::Easing::LINEAR);
        return body.transition(Transition::opacity()).transition_motion(fade, fade);
    }
    let s = container();
    body.transition(Transition::opacity().springs(SpringPair::new(s, s)))
}

/// Text-only accordion body (thinking/reasoning archives): blur-clear outgoing
/// body within `ACCORDION_BLUR_CLEAR_S` before collapsing on `ContainerSpring`.
pub fn text_accordion_body(body: El) -> El {
    let display = tokens::display_preferences();
    if display.reduced_motion() {
        let fade = rune::Curve::tween(0.120, rune::Easing::LINEAR);
        return body.transition(Transition::opacity()).transition_motion(fade, fade);
    }
    if display.reduced_transparency() {
        let s = container();
        return body.transition(Transition::opacity().springs(SpringPair::new(s, s)));
    }
    let springs = SpringPair::new(
        container(),
        Spring::new(ACCORDION_BLUR_CLEAR_S, 0.0),
    );
    body.transition(Transition::blur(BLUR_SWAP_RADIUS_PX).springs(springs))
}

pub fn popover_item(item: El, index: usize) -> El {
    let spring = popover_shell();
    item.transition(Transition::opacity().springs(SpringPair::new(spring, spring)))
        .enter_delay(stagger_delay(index) as f32)
}

/// Only for short labels. Never place a layout container or a control on this
/// path; the stable control must remain interactive during a label change.
pub fn status_text(label: El) -> El {
    let display = tokens::display_preferences();
    if display.reduced_motion() || display.reduced_transparency() {
        return label.transition(Transition::none());
    }
    let springs = SpringPair::new(
        Spring::new(BLUR_SWAP_IN_S, 0.0),
        Spring::new(BLUR_SWAP_OUT_S, 0.0),
    );
    label
        .transition(Transition::blur(BLUR_SWAP_RADIUS_PX).springs(springs))
        .enter_delay(BLUR_SWAP_IN_DELAY_S)
}

/// Decaying horizontal shake as a beat sequence (impulse, not a retarget).
pub fn failure_feedback(item: El) -> El {
    if tokens::display_preferences().reduced_motion() {
        return item;
    }
    static BEATS: [Beat; 8] = shake_beats();
    item.sequence(Sequence::new(&BEATS))
}

const fn shake_beats() -> [Beat; 8] {
    // Rune requires an initial rest pose at t=0. Adjacent extrema are half
    // a period apart, with the first peak at T/4 and rest after three cycles.
    let mut beats = [Beat::new(0.0); 8];
    let mut amplitude = -SHAKE_AMPLITUDE_PT;
    let mut i = 0;
    while i < 6 {
        let at = (i as f64 * 0.5 + 0.25) * SHAKE_PERIOD_S as f64;
        beats[i + 1] = Beat::new(at).translate(amplitude, 0.0);
        amplitude *= -SHAKE_HALF_CYCLE_DECAY;
        i += 1;
    }
    beats[7] = Beat::new(3.0 * SHAKE_PERIOD_S as f64);
    beats
}
