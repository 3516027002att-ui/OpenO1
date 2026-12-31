use super::data::Series;
use super::*;
use rune_kit::BarChart;

#[derive(Default)]
struct Extents {
    negative: f64,
    positive: f64,
}

impl Extents {
    fn segment(&mut self, value: f32, stacked: bool) -> Option<(f64, f64)> {
        if !value.is_finite() {
            return None;
        }
        let total = if value < 0.0 {
            &mut self.negative
        } else {
            &mut self.positive
        };
        let start = if stacked { *total } else { 0.0 };
        let end = start + f64::from(value);
        if end.abs() > total.abs() {
            *total = end;
        }
        Some((start, end))
    }

    fn domain(series: &[Series], count: usize, stacked: bool) -> Self {
        let mut domain = Self::default();
        for i in 0..count {
            let mut group = Self::default();
            for (_, values) in series {
                group.segment(values[i], stacked);
            }
            domain.negative = domain.negative.min(group.negative);
            domain.positive = domain.positive.max(group.positive);
        }
        domain
    }

    fn position(&self, value: f64) -> f32 {
        let range = self.positive - self.negative;
        if range == 0.0 {
            return 50.0;
        }
        (1.0 + (value - self.negative) / range * 98.0) as f32
    }
}

pub(super) fn render(
    doc_id: &str,
    cached: &CachedDoc,
    key: &str,
    node: &ComponentNode,
    width: f32,
) -> El {
    let t = tokens::tokens();
    let mode = str_prop(node, "mode").unwrap_or_else(|| "vertical".into());
    let mut wrap = data_section(key, node);
    let (labels, series) = match extract_chart_series(node) {
        Ok(data) => data,
        Err(reason) => return wrap.child(widgets::caption(reason)),
    };
    if series.len() == 1 && !matches!(mode.as_str(), "grouped" | "stacked") {
        let (hovered, on_hover) = data::hover(doc_id, cached, key);
        let mut chart = BarChart::new(format!("{key}-rk-bar"))
            .color(t.accent)
            .label(str_prop(node, "title").unwrap_or_else(|| series[0].0.clone()))
            .height(160.0)
            .hovered(hovered)
            .on_hover(on_hover);
        if mode == "horizontal" {
            chart = chart.horizontal();
        }
        for (label, &value) in labels.into_iter().zip(&series[0].1) {
            chart = chart.bar(label, value);
        }
        return wrap.child(chart.build(kit::neutral_kit()));
    }

    let stacked = mode == "stacked";
    let domain = Extents::domain(&series, labels.len(), stacked);
    let zero = domain.position(0.0);
    wrap = wrap.child(data::legend(&series));
    let height = if stacked {
        20.0
    } else {
        (series.len() as f32 * 12.0).max(20.0)
    };
    let columns: Vec<f32> = series
        .iter()
        .map(|(_, values)| {
            let digits = values
                .iter()
                .filter(|v| v.is_finite())
                .map(|v| v.to_string().len())
                .max()
                .unwrap_or(0);
            (digits.max(3) * 8 + 4) as f32
        })
        .collect();
    let numbers_width = columns.iter().sum::<f32>() + tokens::S3 * (columns.len() - 1) as f32;
    let separate = numbers_width > width * 0.4;
    for (i, label) in labels.into_iter().enumerate() {
        let mut totals = Extents::default();
        let mut shape = Shape::new();
        let mut summary = Vec::with_capacity(series.len());
        let mut readout = Vec::with_capacity(series.len());
        for (si, (name, values)) in series.iter().enumerate() {
            let value = values[i];
            let Some((from, to)) = totals.segment(value, stacked) else {
                summary.push(format!("{name} 缺失"));
                readout.push("—".to_owned());
                continue;
            };
            summary.push(format!("{name} {value}"));
            readout.push(value.to_string());
            if from == to {
                continue;
            }
            let (x0, x1) = (domain.position(from), domain.position(to));
            let y = if stacked { 4.0 } else { si as f32 * 12.0 + 2.0 };
            let bottom = y + if stacked { 12.0 } else { 8.0 };
            shape = shape.fill(
                vec![[x0, y], [x1, y], [x1, bottom], [x0, bottom]],
                chart_palette(si),
            );
        }
        shape = shape.line(
            [zero, 0.0],
            [zero, height],
            1.0,
            LineCap::Butt,
            t.text_secondary,
        );
        let numbers = summary.join("，");
        let description = format!("{label}，{numbers}");
        let mut line = row()
            .w_full()
            .min_w(0.0)
            .items_center()
            .gap(tokens::S2)
            .child(
                text(label)
                    .font(tokens::caption())
                    .color(t.text_secondary)
                    .w(64.0)
                    .truncate_middle_with(rune::MiddleTruncate::tail(2)),
            )
            .child(
                canvas(shape.view_box(100.0, height))
                    .grow(1.0)
                    .min_w(0.0)
                    .h(height),
            );
        let mut group = col()
            .key(format!("{key}-mb-{i}"))
            .w_full()
            .min_w(0.0)
            .role("group")
            .label(&description)
            .help(description);
        let font = tokens::tabular(tokens::caption());
        if separate {
            group = group.child(line).child(
                text(numbers)
                    .font(font)
                    .color(t.text_secondary)
                    .wrap_anywhere(),
            );
        } else {
            let mut values = row().gap(tokens::S3);
            for (value, &w) in readout.into_iter().zip(&columns) {
                values = values.child(
                    row()
                        .w(w)
                        .justify_end()
                        .child(text(value).font(font.clone()).color(t.text)),
                );
            }
            line = line.child(values);
            group = group.child(line);
        }
        wrap = wrap.child(group);
    }
    wrap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divergent_stacks_share_zero_and_accumulate_each_sign_separately() {
        let series = vec![
            ("a".into(), vec![-2.0, 3.0]),
            ("b".into(), vec![4.0, f32::NAN]),
            ("c".into(), vec![-5.0, 6.0]),
        ];
        let grouped = Extents::domain(&series, 2, false);
        assert_eq!((grouped.negative, grouped.positive), (-5.0, 6.0));
        let stacked = Extents::domain(&series, 2, true);
        assert_eq!((stacked.negative, stacked.positive), (-7.0, 9.0));
        let mut cursor = Extents::default();
        assert_eq!(cursor.segment(-2.0, true), Some((0.0, -2.0)));
        assert_eq!(cursor.segment(4.0, true), Some((0.0, 4.0)));
        assert_eq!(cursor.segment(f32::NAN, true), None);
        assert_eq!(cursor.segment(-5.0, true), Some((-2.0, -7.0)));
        let negative = Extents::domain(&[("a".into(), vec![-0.5])], 1, true);
        assert!(negative.position(-0.5) < negative.position(0.0));
        assert_eq!(Extents::default().position(0.0), 50.0);
    }
}
