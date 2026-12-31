use std::f32::consts::TAU;

pub(super) type Point = [f32; 2];
pub(super) const NODE_H: f32 = 32.0;

#[derive(Debug)]
pub(super) struct Layout {
    pub centers: Vec<Point>,
    pub width: f32,
    pub height: f32,
    pub node: Point,
    pub rings: Vec<Point>,
    pub max_zoom: u8,
}

pub(super) fn team(n: usize, available: f32, zoom: u8) -> Layout {
    let mut centers = Vec::with_capacity(n);
    let mut rings = 0;
    let mut spacing = 1.0_f32;
    let span = if n <= 3 {
        match n {
            0 => {}
            1 => centers.push([0.0, 0.0]),
            2 => centers.extend([[-0.5, 0.0], [0.5, 0.0]]),
            _ => centers.extend([[0.0, 0.0], [-1.0, 0.0], [1.0, 0.0]]),
        }
        n.max(1) as f32
    } else {
        centers.push([0.0, 0.0]);
        let around = n - 1;
        let counts = match around {
            3..=8 => [around, 0, 0],
            9..=14 => [4, around - 4, 0],
            15..=20 => [6, around - 6, 0],
            21..=26 => [4, 8, around - 12],
            _ => [4, 10, around - 14],
        };
        for count in counts.into_iter().take_while(|&n| n != 0) {
            rings += 1;
            let phase = if rings > 1 && count % 4 != 0 {
                0.5
            } else {
                0.0
            };
            for i in 0..count {
                let (s, c) = ((i as f32 + phase) * TAU / count as f32).sin_cos();
                let point = [s * rings as f32, -c * rings as f32];
                // Rectangular targets separate as soon as either axis clears one cell.
                for &[x, y] in &centers {
                    spacing = spacing.min((point[0] - x).abs().max((point[1] - y).abs()));
                }
                centers.push(point);
            }
        }
        1.0 + 2.0 * rings as f32 / spacing
    };

    let fit = ((available - 8.0) / span).min(184.0);
    let max_zoom = if fit < 64.0 {
        3
    } else if fit < 104.0 {
        2
    } else if fit < 176.0 {
        1
    } else {
        0
    };
    let step = zoom.min(max_zoom);
    let w = if step == max_zoom && step > 0 {
        184.0
    } else {
        fit * 1.6_f32.powi(step as i32)
    };
    let mut h = (w * 0.65 + 36.0).clamp(48.0, 132.0);
    if step == 0 && rings > 0 {
        let room = if rings == 1 {
            (available * 0.86).clamp(312.0, 384.0)
        } else {
            384.0
        };
        h = h.min(room / span);
    }
    let width = available.max(span * w + 8.0);
    let height = if rings == 0 { h + 32.0 } else { span * h + 8.0 };
    for point in &mut centers {
        point[0] = width * 0.5 + point[0] * w / spacing;
        point[1] = height * 0.5 + point[1] * h / spacing;
    }
    Layout {
        centers,
        width,
        height,
        node: [(w - 4.0).max(28.0).min(w - 1.0).floor(), (h - 3.0).floor()],
        rings: (1..=rings)
            .map(|i| [i as f32 * w / spacing, i as f32 * h / spacing])
            .collect(),
        max_zoom,
    }
}

pub(super) fn network(n: usize, width: f32) -> Layout {
    let n = n.max(1);
    let size = (width / (n.div_ceil(2) + 1) as f32 - 8.0).clamp(94.0, 144.0);
    let rx = (width - size - 24.0) * 0.5;
    let ry = if n == 1 {
        0.0
    } else if n == 2 {
        64.0
    } else {
        (n as f32 * 20.0).clamp(98.0, 220.0)
    };
    if n <= 16 {
        let centers = (0..n)
            .map(|i| {
                let angle = TAU * i as f32 / n as f32;
                [
                    width * 0.5 + angle.sin() * rx,
                    ry * (1.0 - angle.cos()) + 32.0,
                ]
            })
            .collect::<Vec<_>>();
        if centers.iter().enumerate().all(|(i, p)| {
            centers[..i]
                .iter()
                .all(|q| (p[0] - q[0]).abs() >= size + 12.0 || (p[1] - q[1]).abs() >= NODE_H + 14.0)
        }) {
            return Layout {
                centers,
                width,
                height: 64.0 + 2.0 * ry,
                node: [size, NODE_H],
                rings: Vec::new(),
                max_zoom: 0,
            };
        }
    }
    let cols = ((width / 112.0) as usize).max(1);
    let cell = width / cols as f32;
    let mut centers = vec![[width * 0.5, 32.0]];
    for i in 0..n - 1 {
        let items = cols.min(n - 1 - i / cols * cols);
        let x = width / 2.0 + (i % cols) as f32 * cell - (items - 1) as f32 * cell / 2.0;
        let y = 110.0 + (i / cols) as f32 * 84.0 + ((i % cols) % 2) as f32 * 22.0;
        centers.push([x, y]);
    }
    let height = centers.iter().map(|p| p[1]).fold(0.0f32, f32::max) + 32.0;
    Layout {
        centers,
        width,
        height,
        node: [(cell - 18.0).min(144.0), NODE_H],
        rings: Vec::new(),
        max_zoom: 0,
    }
}
