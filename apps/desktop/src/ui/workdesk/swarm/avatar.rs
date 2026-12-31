use crate::ui::{icons, tokens};
use openo1_protocol::{SWARM_MAX_MEMBERS, SwarmMemberStatus as Status, SwarmState};
use rune::{Color, El, Pixels, el};
use std::sync::OnceLock;

// Sky, ink, sun. Keep the small status marks independent of the landscape.
const TONES: [(&str, &str, &str); 8] = [
    ("#bedacf", "#245b50", "#d77c46"),
    ("#f1cfaa", "#955037", "#d45933"),
    ("#b9d4ed", "#365779", "#f8f5d9"),
    ("#e3cddb", "#78415c", "#bd5f54"),
    ("#d6dfb7", "#50673a", "#d38432"),
    ("#cecbe9", "#554d80", "#fdf4da"),
    ("#b0d9de", "#206171", "#de8550"),
    ("#ebd9b0", "#765a32", "#c36b37"),
];
const SCENES: [&str; 4] = ["#east", "#lake", "#valley", "#west"];
const NIGHT: usize = TONES.len() * SCENES.len();
const LEAD: usize = NIGHT + 1;
const _: () = assert!(NIGHT >= SWARM_MAX_MEMBERS);

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Avatar(usize);

#[derive(Default, Debug, Clone)]
pub(super) struct Palette([Avatar; SWARM_MAX_MEMBERS]);

fn identity(id: &str) -> usize {
    match id {
        "coordinator" => LEAD,
        "verifier" => NIGHT,
        _ => {
            id.bytes()
                .fold(7u32, |v, b| v.wrapping_mul(31).wrapping_add(u32::from(b)))
                as usize
                % NIGHT
        }
    }
}

impl Palette {
    pub(super) fn assign(&mut self, state: &SwarmState) {
        // Resolve collisions in append-only roster order, before any view sorts by status.
        let mut tones = [false; TONES.len()];
        let mut used = [false; NIGHT];
        for (slot, member) in self.0.iter_mut().zip(&state.members) {
            let mut index = identity(&member.name);
            if index < NIGHT {
                if tones.iter().all(|&taken| taken) {
                    tones.fill(false);
                }
                while tones[index % TONES.len()] {
                    index = (index + 1) % NIGHT;
                }
                tones[index % TONES.len()] = true;
                while used[index] {
                    index = (index + TONES.len()) % NIGHT;
                }
                used[index] = true;
            }
            *slot = Avatar(index);
        }
    }

    pub(super) fn lookup(&self, state: &SwarmState, id: &str) -> Avatar {
        state
            .members
            .iter()
            .position(|m| m.name == id)
            .and_then(|i| self.0.get(i).copied())
            .unwrap_or_else(|| Avatar(identity(id)))
    }
}

fn landscape(index: usize) -> Option<&'static Pixels> {
    static CACHE: [OnceLock<Option<Pixels>>; NIGHT + 1] = [const { OnceLock::new() }; NIGHT + 1];
    CACHE[index]
        .get_or_init(|| {
            let (scene, (sky, ink, sun)) = if index == NIGHT {
                ("#night", ("#284663", "#2c4f63", "#ffedbf"))
            } else {
                (SCENES[index / TONES.len()], TONES[index % TONES.len()])
            };
            let svg = include_str!("avatar.svg")
                .replace("#valley", scene)
                .replace("#c1dace", sky)
                .replace("#26594c", ink)
                .replace("#d6814e", sun);
            let (w, h, rgba) = rune::image::svg_rgba(svg.as_bytes(), 128).ok()?;
            Some(Pixels::from_rgba(w, h, rgba))
        })
        .as_ref()
}

impl Avatar {
    pub(super) fn portrait(self, size: f32) -> El {
        let t = tokens::tokens();
        let circle = el().size(size, size).radius(tokens::RADIUS_PILL).center();
        if self.0 == LEAD {
            circle
                .fill(t.accent_text)
                .child(icons::icon("openo1", (size * 0.76).round(), t.bg).a11y_hidden())
        } else if let Some(image) = landscape(self.0) {
            circle.pixels(image)
        } else {
            circle
                .fill(t.sidebar_bg)
                .child(icons::icon("swarm", size * 0.6, t.accent))
        }
    }

    pub(super) fn view(self, status: Status, size: f32) -> El {
        let t = tokens::tokens();
        let face = self.portrait(size);
        let color = match status {
            Status::Working => t.success,
            Status::Waiting | Status::Blocked | Status::Paused => Color::srgb(0xc88a20),
            Status::Failed => t.error,
            Status::Cancelled => return face.opacity(0.55),
            _ => return face,
        };
        let dot = (size * 0.28).round().clamp(6.0, 14.0);
        let inset = (size * 0.15 - dot * 0.5).round().max(0.0);
        face.child(
            el().size(dot, dot)
                .radius(tokens::RADIUS_PILL)
                .fill(color)
                .border(if dot >= 9.0 { 2.0 } else { 1.0 }, t.card)
                .pin(None, None, Some(inset), Some(inset))
                .a11y_hidden(),
        )
    }
}
