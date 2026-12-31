//! Monochrome, optically aligned line icons. Static paths share Rune's atlas.
use rune::{Color, El, Icon, el};
use rune_kit::glyphs;
use crate::ui::{Root, motion, tokens};

macro_rules! line {
    ($key:literal, $path:literal) => {
        &Icon {
            name: concat!("openo1-", $key), view: 24.0,
            body: concat!(r#"<path fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" d=""#, $path, r#""/>"#),
        }
    };
}

pub(crate) const OPENO1_MARK: &str = r##"<g fill="none" stroke="currentColor" stroke-width="2.75" stroke-linecap="round"><path d="M27.7 10.2A13 13 0 1 0 28.8 18.3"/><path d="M20.6 9.4A8.1 8.1 0 1 0 23.6 18.8"/><path d="M17.4 13.3a3.1 3.1 0 1 0 1.45 4.2"/></g>"##;

pub fn icon(name: &'static str, size: f32, color: Color) -> El {
    let glyph: &'static Icon = match name {
        // The open rings and the three rising contours share a single axis.
        "openo1" => &Icon { name: "openo1-mark", view: 32.0, body: OPENO1_MARK },
        "swarm" => line!("swarm", "M9 5a3 3 0 106 0 3 3 0 10-6 0M2 18a3 3 0 106 0 3 3 0 10-6 0M16 18a3 3 0 106 0 3 3 0 10-6 0M10.5 7.6l-4 7.8M13.5 7.6l4 7.8M8 18h8"),
        "tier-one" => line!("tier-one", "M3 17a9 9 0 0118 0"),
        "tier-two" => line!("tier-two", "M2 17a10 10 0 0120 0M6.5 17a5.5 5.5 0 0111 0"),
        "tier-three" => line!("tier-three", "M1.5 17a10.5 10.5 0 0121 0M5.5 17a6.5 6.5 0 0113 0M9.5 17a2.5 2.5 0 015 0"),
        "layers" => line!("layers", "M2.5 7.5L12 2.8l9.5 4.7-9.5 4.7zM2.5 12l9.5 4.7 9.5-4.7M2.5 16.5l9.5 4.7 9.5-4.7"),
        "canvas" => line!("canvas", "M3.5 4.5h17v15h-17zM3.5 9.5h17M9.5 9.5v10"),
        "database" => line!("database", "M4 6a8 3 0 1016 0a8 3 0 10-16 0M4 6v6a8 3 0 0016 0V6M4 12v6a8 3 0 0016 0v-6"),
        "changes" => line!("changes", "M4 7h11M9.5 2v10M9 17h11"),
        "verify" => line!("verify", "M12 2.4L20 6v6c0 4.4-3.5 7.3-8 9.7C7.5 19.3 4 16.4 4 12V6ZM8.5 11.9l2.4 2.4 4.9-5"),
        "up-right" => line!("up-right", "M5 19L18 6M7 6h11v11"),
        "x" => line!("x", "M6 6l12 12M6 18L18 6"),
        "chevron-left" => line!("left", "M15 5l-7 7 7 7"),
        "chevron-right" => line!("right", "M9 5l7 7-7 7"),
        "chevron-down" => line!("down", "M5 9l7 7 7-7"),
        "chevron-up" => line!("up", "M5 15l7-7 7 7"),
        "arrow-left" => line!("back", "M4 12h16M11 5l-7 7 7 7"),
        "arrow-right" => line!("forward", "M4 12h16M13 5l7 7-7 7"),
        "arrow-up" => line!("send", "M12 20V4M4.5 11.5L12 4l7.5 7.5"),
        "arrow-down" => line!("arrow-down", "M12 4v16M4.5 12.5L12 20l7.5-7.5"),
        "swap" => line!("swap", "M4 8h16m-4-4 4 4-4 4M20 16H4m4-4-4 4 4 4"),
        "check" => line!("check", "M4 12l5 5L20 6"),
        "pin" => line!("pin", "M14 3l7 7-2.5.5-4 4c.4 1.5.2 3.3-1 4.5L5 10.5c1.2-1.2 3-1.4 4.5-1l4-4L14 3ZM9 15l-6 6"),
        "plus" => line!("plus", "M12 4v16M4 12h16"),
        "clock" => &glyphs::CLOCK,
        "lock" => &glyphs::LOCK,
        "copy" => &glyphs::COPY,
        "search" => &glyphs::SEARCH,
        "keyboard" => &glyphs::KEYBOARD,
        "terminal" => line!("terminal", "M4 6l6 6-6 6M12 18h8"),
        "run" => line!("run", "M6 4l13 8-13 8z"),
        "reply" => line!("reply", "M9 5l-6 6 6 6M3 11h9q8 0 8 8"),
        "comment" => line!("comment", "M5 4h14a2 2 0 012 2v10a2 2 0 01-2 2H9l-6 4V6a2 2 0 012-2ZM8 9h8M8 13h5"),
        "quote" => line!("quote", "M4 16v-5q0-5 5-6M4 11h6v6H4zM14 16v-5q0-5 5-6M14 11h6v6h-6z"),
        "browser" => line!("browser", "M5 4h14a2 2 0 012 2v12a2 2 0 01-2 2H5a2 2 0 01-2-2V6a2 2 0 012-2ZM3 9h18M6 6.5h.5M9 6.5h.5"),
        "globe" => line!("globe", "M12 2.5a9.5 9.5 0 100 19 9.5 9.5 0 000-19ZM2.5 12h19M12 2.5c2.6 2.5 4 5.9 4 9.5s-1.4 7-4 9.5c-2.6-2.5-4-5.9-4-9.5s1.4-7 4-9.5Z"),
        "library" => line!("library", "M3.5 4h4v16h-4zM10.5 5v15M14 5l4-1 3 15-4 1zM4 9h3"),
        "folder" => line!("folder", "M3 7a2 2 0 012-2h5l2 2h7a2 2 0 012 2v9a2 2 0 01-2 2H5a2 2 0 01-2-2Z"),
        "folder-plus" => line!("folder-plus", "M3 7a2 2 0 012-2h5l2 2h7a2 2 0 012 2v9a2 2 0 01-2 2H5a2 2 0 01-2-2ZM9 13.5h6M12 10.5v6"),
        "file" => line!("file", "M6 2.5h8l5 5V20a1.5 1.5 0 01-1.5 1.5H6A1.5 1.5 0 014.5 20V4A1.5 1.5 0 016 2.5ZM14 3v5h5M8 13h7M8 17h5"),
        "trash" => line!("trash", "M3 6h18M9 6V3h6v3M6 6l1 15h10l1-15M10 10v7m4-7v7"),
        "pencil" => line!("pencil", "M4 16L16 4a2.83 2.83 0 014 4L8 20l-5 1ZM14 6l4 4"),
        "compose" => line!("compose", "M11 4H6a3 3 0 00-3 3v11a3 3 0 003 3h11a3 3 0 003-3v-5M10 11l8-8a2.12 2.12 0 013 3l-8 8-4 1Z"),
        "panel-left" => line!("panel-left", "M5 3.5h14a2.5 2.5 0 012.5 2.5v12a2.5 2.5 0 01-2.5 2.5H5A2.5 2.5 0 012.5 18V6A2.5 2.5 0 015 3.5ZM9 4v16"),
        "panel-right" => line!("panel-right", "M5 3.5h14a2.5 2.5 0 012.5 2.5v12a2.5 2.5 0 01-2.5 2.5H5A2.5 2.5 0 012.5 18V6A2.5 2.5 0 015 3.5ZM15 4v16"),
        "refresh-cw" => line!("refresh", "M20 9a8.5 8.5 0 00-15-2M20 4v5h-5M4 15a8.5 8.5 0 0015 2M4 20v-5h5"),
        "service" => line!("service", "M2 12h5l3-8 4 16 3-8h5"),
        "hide-to-tray" => line!("hide-to-tray", "M12 3v12m-5-5 5 5 5-5M3 15v3a2 2 0 002 2h14a2 2 0 002-2v-3"),
        "power" => line!("power", "M12 2v10M6.3 5.8a8.5 8.5 0 1011.4 0"),
        "sliders-horizontal" => line!("sliders", "M3 7h4m4 0h10M3 17h10m4 0h4M7 7a2 2 0 104 0 2 2 0 10-4 0M13 17a2 2 0 104 0 2 2 0 10-4 0"),
        "paperclip" => line!("attach", "M20 11L11 20A5.65 5.65 0 013 12L13 2a3.54 3.54 0 015 5L8 17a1.42 1.42 0 01-2-2l9-9"),
        "more" => &Icon { name: "openo1-more", view: 24.0, body: r#"<path fill="currentColor" d="M4 12a1.5 1.5 0 103 0 1.5 1.5 0 10-3 0M10.5 12a1.5 1.5 0 103 0 1.5 1.5 0 10-3 0M17 12a1.5 1.5 0 103 0 1.5 1.5 0 10-3 0"/>"# },
        "settings" => line!("settings", "M9.5 4l.7-2h3.6l.7 2 2 .9 2-.9L21 6.5l-.9 2 .9 2 2 .7v2l-2 .7-.9 2 .9 2-2.5 2.5-2-.9-2 .9-.7 1.6h-3.6l-.7-1.6-2-.9-2 .9L3 17.9l.9-2-.9-2-2-.7v-2l2-.7.9-2-.9-2L5.5 4l2 .9ZM8.5 12a3.5 3.5 0 107 0 3.5 3.5 0 10-7 0"),
        "branch" => line!("branch", "M6 8v8M6 16c0-6 12-1 12-8M3.5 5.5a2.5 2.5 0 105 0 2.5 2.5 0 10-5 0M3.5 18.5a2.5 2.5 0 105 0 2.5 2.5 0 10-5 0M15.5 5.5a2.5 2.5 0 105 0 2.5 2.5 0 10-5 0"),
        "capture" => line!("capture", "M3 8V4h5M16 4h5v4M21 16v4h-5M8 20H3v-4M8 12a4 4 0 108 0 4 4 0 10-8 0"),
        "work" => line!("work", "M5 6h14a2 2 0 012 2v10a2 2 0 01-2 2H5a2 2 0 01-2-2V8a2 2 0 012-2ZM9 6V3h6v3M3 11l9 2 9-2M12 12v3"),
        "memory" => line!("memory", "M5 3h14v18l-7-5-7 5ZM9 8h6"),
        "model" => line!("model", "M12 2l9 5v10l-9 5-9-5V7ZM3 7l9 5 9-5M12 12v10"),
        "chat" => line!("chat", "M4 16a9 9 0 1116.5-1 9 9 0 01-11.5 5l-6 1Z"),
        "archive" => line!("archive", "M3 4h18v4H3ZM5 8v12h14V8M10 12h4"),
        "star" => line!("star", "M12 3.2l2.6 5.3 5.9.9-4.3 4.2 1 5.9-5.2-2.8-5.2 2.8 1-5.9-4.3-4.2 5.9-.9Z"),
        "eye-off" => &glyphs::EYE_OFF,
        "external-link" => line!("external-link", "M14 4h6v6M20 4l-9 9M10 5H6a2 2 0 00-2 2v11a2 2 0 002 2h11a2 2 0 002-2v-4"),
        "stop" => &Icon { name: "openo1-stop", view: 24.0, body: r#"<rect x="6" y="6" width="12" height="12" rx="2.5" fill="currentColor"/>"# },
        "user" => line!("user", "M8 8a4 4 0 108 0 4 4 0 10-8 0M4 21a8 6 0 0116 0"),
        "offline" => line!("offline", "M3 3l18 18M8.5 5.5Q15 4 22 9M2 9q1.5-1.5 3.5-2M6 13q2-2 5-2M15 11.5l3 1.5M10 17q2-2 4 0M12 20v.2"),
        _ => &glyphs::INFO,
    };
    rune::icon(glyph, size).color(color)
}

pub fn control(name: &'static str, label: &str, enabled: bool) -> El {
    let t = tokens::tokens();
    let base = el().role("button").label(label).help(label).focusable(enabled)
        .size(28.0, 28.0).radius(tokens::RADIUS_SM).center()
        .child(icon(name, 16.0, if enabled { t.text } else { t.text.alpha(0.32) }));
    if enabled {
        base.hover(t.text.alpha(0.06)).press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE).motion(motion::indicator())
    } else { base.disabled(true) }
}

pub fn button(name: &'static str, label: &str, action: impl Fn(&mut Root) + 'static) -> El {
    control(name, label, true).on_press(action)
}
