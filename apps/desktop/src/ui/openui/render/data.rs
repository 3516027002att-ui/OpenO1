use super::*;

pub(super) type Series = (String, Vec<f32>);
type ChartData = (Vec<String>, Vec<Series>);

pub(super) fn data_section(key: &str, node: &ComponentNode) -> El {
    let mut section = col()
        .key(key.to_owned())
        .w_full()
        .min_w(0.0)
        .gap(tokens::S2);
    if let Some(title) = str_prop(node, "title") {
        section = section.child(
            text(title)
                .font(tokens::section())
                .color(tokens::tokens().text)
                .wrap_anywhere(),
        );
    }
    section
}

pub(super) fn chart_palette(index: usize) -> Color {
    let t = tokens::tokens();
    let palette = [
        t.accent,
        Color::srgb(0xB27343),
        Color::srgb(0x527DA0),
        Color::srgb(0x8B6487),
        Color::srgb(0x8E8739),
        Color::srgb(0x408D92),
    ];
    palette[index % palette.len()]
}

pub(super) fn legend(series: &[Series]) -> El {
    let mut list = row().w_full().min_w(0.0).gap(tokens::S3).flex_wrap();
    for (i, (name, _)) in series.iter().enumerate() {
        list = list.child(
            row()
                .min_w(0.0)
                .gap(tokens::S1)
                .items_center()
                .child(el().size(8.0, 8.0).radius(2.0).fill(chart_palette(i)))
                .child(
                    widgets::caption(name)
                        .min_w(0.0)
                        .shrink()
                        .truncate()
                        .help_when_truncated(name.clone()),
                ),
        );
    }
    list
}

pub(super) fn chart_number(value: &Val) -> Option<f64> {
    match value {
        Val::Num(n) => Some(*n),
        Val::Str(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

pub(super) fn extract_chart_series(node: &ComponentNode) -> Result<ChartData, &'static str> {
    let rows = node
        .props
        .get("data")
        .and_then(Val::as_array)
        .unwrap_or_default();
    if rows.is_empty() {
        return Err("暂无数据");
    }
    let fields = node
        .props
        .get("series")
        .and_then(Val::as_array)
        .unwrap_or_default();
    // A small, sparse input can otherwise allocate the full rows × fields product.
    if rows.len().saturating_mul(fields.len().max(1)) > openo1_openui::MAX_AST_NODES {
        return Err("图表数据过多，请减少类别或序列后查看");
    }
    let mut labels = Vec::with_capacity(rows.len());
    let mut series: Vec<Series> = fields
        .iter()
        .filter_map(Val::as_str)
        .map(|key| (key.to_owned(), Vec::with_capacity(rows.len())))
        .collect();
    let single_value = series.is_empty();
    if single_value {
        series.push(("数值".into(), Vec::with_capacity(rows.len())));
    }
    let mut any = false;
    for (i, row) in rows.iter().enumerate() {
        let get = |key: &str| row.as_obj()?.get(key);
        let label = get("label")
            .or_else(|| get("name"))
            .or_else(|| get("x"))
            .or_else(|| get("category"))
            .filter(|v| !v.is_null())
            .map(to_string_js)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| (i + 1).to_string());
        labels.push(label);
        for (name, values) in &mut series {
            let cell = if single_value {
                get("value").or_else(|| get("y"))
            } else {
                get(name)
            };
            let sample = cell
                .and_then(chart_number)
                .map(|v| v as f32)
                .filter(|v| v.is_finite())
                .unwrap_or(f32::NAN);
            any |= sample.is_finite();
            values.push(sample);
        }
    }
    if !any {
        return Err("没有可绘制的数值，请检查数据列名");
    }
    Ok((labels, series))
}

pub(super) fn update_doc(root: &mut Root, id: &str, update: impl FnOnce(&mut CachedDoc)) {
    let cache = &mut root.ui.openui;
    if let Some(doc) = cache.docs.get_mut(id) {
        update(doc);
    } else if let Ok(mut inline) = cache.inline_docs.lock()
        && let Some(doc) = inline.get_mut(id)
    {
        update(doc);
    }
}

pub(super) fn hover(
    doc_id: &str,
    doc: &CachedDoc,
    key: &str,
) -> (Option<usize>, impl Fn(&mut Root, Option<usize>) + 'static) {
    let hovered = doc
        .chart_hover
        .as_ref()
        .filter(|(id, _)| id == key)
        .map(|(_, i)| *i);
    let (doc_id, key) = (doc_id.to_owned(), key.to_owned());
    (hovered, move |root, index| {
        update_doc(root, &doc_id, |doc| {
            if index.is_some() || doc.chart_hover.as_ref().is_some_and(|(id, _)| id == &key) {
                doc.chart_hover = index.map(|i| (key.clone(), i));
            }
        });
    })
}
