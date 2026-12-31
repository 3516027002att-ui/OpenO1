use super::*;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

const PAGE_SIZE: usize = 12;
const LEADING: f32 = 20.0;

#[derive(Default)]
pub(in crate::ui::openui) struct Cache(RefCell<HashMap<String, State>>);

impl Cache {
    pub(in crate::ui::openui) fn clear(&mut self) {
        self.0.get_mut().clear();
    }
}

struct Column {
    field: String,
    title: String,
    numeric: bool,
    width: f32,
}

fn field<'a>(row: &'a Val, name: &str) -> Option<&'a Val> {
    row.as_obj()?.get(name).filter(|v| !v.is_null())
}

fn display(value: &Val) -> String {
    match value {
        Val::Obj(_) | Val::Arr(_) => value.to_json().to_string(),
        _ => to_string_js(value),
    }
}

fn estimate(text: &str) -> f32 {
    text.chars()
        .take(36)
        .map(|c| if c.is_ascii() { 7.5 } else { 14.0 })
        .sum()
}

fn plan(columns: &[Val], rows: &[Val]) -> Vec<Column> {
    let mut plan = Vec::new();
    let mut fields = HashMap::new();
    for column in columns {
        let Some(name) = field(column, "key")
            .or_else(|| field(column, "field"))
            .and_then(Val::as_str)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        if fields.insert(name, plan.len()).is_some() {
            return Vec::new();
        }
        let title = field(column, "label")
            .or_else(|| field(column, "title"))
            .map(to_string_js)
            .unwrap_or_else(|| name.to_owned());
        plan.push(Column {
            field: name.to_owned(),
            width: estimate(&title) + 36.0,
            title,
            numeric: true,
        });
    }
    let mut seen = vec![false; plan.len()];
    // Walk the actual cells once, even when the rows are sparse.
    for row in rows.iter().filter_map(Val::as_obj) {
        for (name, value) in row {
            let Some(&index) = fields.get(name.as_str()) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            seen[index] = true;
            let column = &mut plan[index];
            column.numeric &= matches!(value, Val::Num(n) if n.is_finite());
            if column.width < 240.0 {
                let w = match value {
                    Val::Str(s) => estimate(s),
                    Val::Obj(_) | Val::Arr(_) => 240.0,
                    _ => estimate(&to_string_js(value)),
                };
                column.width = column.width.max(w + 16.0);
            }
        }
    }
    for (column, seen) in plan.iter_mut().zip(seen) {
        column.numeric &= seen;
        column.width = if column.numeric {
            column.width.clamp(80.0, 160.0)
        } else {
            column.width.clamp(104.0, 240.0)
        };
    }
    plan
}

struct State {
    columns: Weak<[Val]>,
    rows: Weak<[Val]>,
    plan: Vec<Column>,
    sort: Option<(usize, bool)>,
    order: Vec<usize>,
    page: usize,
    expanded: Option<usize>,
}

#[derive(Clone, Copy)]
enum Action {
    Sort(usize),
    Page(usize),
    Expand(usize),
}

impl State {
    fn new(columns: &Arc<[Val]>, rows: &Arc<[Val]>) -> Self {
        Self {
            columns: Arc::downgrade(columns),
            rows: Arc::downgrade(rows),
            plan: plan(columns, rows),
            sort: None,
            order: Vec::new(),
            page: 0,
            expanded: None,
        }
    }

    fn widths(&self, available: f32) -> Vec<f32> {
        let spare = (available - LEADING - self.plan.iter().map(|c| c.width).sum::<f32>()).max(0.0);
        let texts = self.plan.iter().filter(|c| !c.numeric).count();
        self.plan
            .iter()
            .map(|c| {
                c.width
                    + if texts == 0 {
                        spare / self.plan.len() as f32
                    } else if c.numeric {
                        0.0
                    } else {
                        spare / texts as f32
                    }
            })
            .collect()
    }

    fn apply(&mut self, action: Action, rows: &[Val]) {
        match action {
            Action::Expand(i) => self.expanded = (self.expanded != Some(i)).then_some(i),
            Action::Page(page) => {
                self.page = page.min(rows.len().saturating_sub(1) / PAGE_SIZE);
                self.expanded = None;
            }
            Action::Sort(i) => {
                let Some(column) = self.plan.get(i) else {
                    return;
                };
                self.page = 0;
                self.expanded = None;
                self.order.clear();
                if self.sort == Some((i, true)) {
                    self.sort = None;
                    return;
                }
                let descending = self.sort == Some((i, false));
                self.sort = Some((i, descending));
                self.order.extend(0..rows.len());
                let value = |j: usize| field(&rows[j], &column.field);
                if column.numeric {
                    let number = |j| value(j).and_then(chart_number);
                    self.order.sort_by(|&a, &b| {
                        compare(number(a), number(b), descending, |x, y| x.total_cmp(&y))
                    });
                } else {
                    let keys: Vec<_> = (0..rows.len()).map(|j| value(j).map(display)).collect();
                    self.order.sort_by(|&a, &b| {
                        compare(
                            keys[a].as_deref(),
                            keys[b].as_deref(),
                            descending,
                            rune_kit::natural_cmp,
                        )
                    });
                }
            }
        }
    }

    fn page_rows(&self, count: usize) -> impl Iterator<Item = usize> + '_ {
        let first = self.page * PAGE_SIZE;
        (first..(first + PAGE_SIZE).min(count)).map(|i| self.order.get(i).copied().unwrap_or(i))
    }
}

fn compare<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    cmp: impl FnOnce(T, T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => {
            if descending {
                cmp(b, a)
            } else {
                cmp(a, b)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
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
    let mut wrap = data_section(key, node);
    let (Some(Val::Arr(columns)), Some(Val::Arr(rows))) =
        (node.props.get("columns"), node.props.get("rows"))
    else {
        return wrap.child(widgets::caption("缺少表格列或行数据"));
    };
    let mut states = cached.tables.0.borrow_mut();
    let state = states
        .entry(node.id.clone())
        .or_insert_with(|| State::new(columns, rows));
    if !state.columns.ptr_eq(&Arc::downgrade(columns)) || !state.rows.ptr_eq(&Arc::downgrade(rows))
    {
        *state = State::new(columns, rows);
    }
    if state.plan.is_empty() || state.plan.len() != columns.len() {
        return wrap.child(widgets::caption("表格列需要不重复的字段名"));
    }
    if rows.is_empty() {
        return wrap.child(widgets::caption("暂无数据"));
    }
    let handler = |action| {
        let (id, component) = (doc_id.to_owned(), node.id.clone());
        let version = state.rows.clone();
        move |root: &mut Root| {
            data::update_doc(root, &id, |doc| {
                if let Some(state) = doc.tables.0.get_mut().get_mut(&component)
                    && state.rows.ptr_eq(&version)
                    && let Some(rows) = version.upgrade()
                {
                    state.apply(action, &rows);
                }
            });
        }
    };

    let widths = state.widths(width);
    let total = LEADING + widths.iter().sum::<f32>();
    let mut header = row().w(total).items_center().fill(t.sidebar_bg).pl(LEADING);
    for (i, (column, &w)) in state.plan.iter().zip(&widths).enumerate() {
        let direction = state
            .sort
            .filter(|(index, _)| *index == i)
            .map(|(_, desc)| desc);
        let hint = match direction {
            None => "按此列升序排列",
            Some(false) => "当前升序，按此列降序排列",
            Some(true) => "当前降序，恢复原顺序",
        };
        let help = format!("{}，{hint}", column.title);
        let mut cell = row()
            .key(format!("{key}-sort-{i}"))
            .w(w)
            .min_w(w)
            .h(32.0)
            .px(tokens::S2)
            .gap(tokens::S1)
            .items_center()
            .role("button")
            .label(&help)
            .help(help)
            .focusable(true)
            .hover(t.press_overlay)
            .focus_ring(1.0, 0.0, t.accent)
            .on_press(handler(Action::Sort(i)));
        if column.numeric {
            cell = cell.justify_end();
        }
        cell = cell.child(
            text(column.title.clone())
                .font(tokens::caption())
                .color(if direction.is_some() {
                    t.accent_text
                } else {
                    t.text_secondary
                })
                .min_w(0.0)
                .shrink()
                .truncate(),
        );
        if let Some(desc) = direction {
            cell = cell.child(icons::icon(
                if desc { "chevron-down" } else { "chevron-up" },
                12.0,
                t.accent_text,
            ));
        }
        header = header.child(cell);
    }
    let mut grid = col().w(total).min_w(total).child(header);
    for index in state.page_rows(rows.len()) {
        let expanded = state.expanded == Some(index);
        let mut line = row()
            .key(format!("{key}-r-{index}"))
            .w(total)
            .min_h(32.0)
            .py(tokens::S2)
            .items_center()
            .role("button")
            .focusable(true)
            .expanded(expanded)
            .hover(t.press_overlay)
            .focus_ring(1.0, 0.0, t.accent)
            .on_press(handler(Action::Expand(index)))
            .child(el().w(LEADING).center().child(icons::icon(
                if expanded {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                12.0,
                t.text_tertiary,
            )));
        let mut description = Vec::with_capacity(widths.len());
        for (column, &w) in state.plan.iter().zip(&widths) {
            let value = field(&rows[index], &column.field)
                .map(display)
                .unwrap_or_else(|| "—".to_owned());
            description.push(format!("{} {value}", column.title));
            let font = TextStyle::new(13.0, 400.0).lh(18.0);
            let body = text(value.clone())
                .font(if column.numeric {
                    tokens::tabular(font)
                } else {
                    font
                })
                .color(t.text)
                .min_w(0.0)
                .shrink();
            let body = if expanded {
                body.wrap_anywhere()
            } else {
                body.truncate().help_when_truncated(value)
            };
            let cell = row().w(w).min_w(w).px(tokens::S2);
            line = line.child(
                if column.numeric {
                    cell.justify_end()
                } else {
                    cell
                }
                .child(body),
            );
        }
        grid = grid
            .child(widgets::divider())
            .child(line.label(description.join("，")));
    }
    let viewport = row().key(format!("{key}-viewport")).w_full().min_w(0.0);
    let viewport = if total > width + 0.5 {
        viewport.scroll_x().pb(tokens::S2)
    } else {
        viewport
    };
    wrap = wrap.child(viewport.child(grid));
    let count = rows.len();
    if count > PAGE_SIZE {
        let first = state.page * PAGE_SIZE;
        let last = (first + PAGE_SIZE).min(count);
        let mut pager = row().w_full().items_center().gap(tokens::S1).child(
            text(format!("{}–{last} / {count} 行", first + 1))
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_secondary)
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        );
        for (id, icon, name, page, enabled) in [
            (
                "prev",
                "chevron-left",
                "上一页",
                state.page.saturating_sub(1),
                first > 0,
            ),
            (
                "next",
                "chevron-right",
                "下一页",
                state.page + 1,
                last < count,
            ),
        ] {
            pager = pager.child(
                icons::control(icon, name, enabled)
                    .key(format!("{key}-{id}"))
                    .disabled(!enabled)
                    .on_press(handler(Action::Page(page))),
            );
        }
        wrap = wrap.child(pager);
    }
    wrap
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numeric_sort_is_global_stable_and_every_row_remains_reachable() {
        let Val::Arr(columns) = Val::from_json(&json!([{"key":"name"},{"key":"price"}])) else {
            unreachable!()
        };
        let rows: Arc<[Val]> = (0..158)
            .map(|i| {
                let price = match i {
                    0 => None,
                    102 | 103 => Some(-5),
                    _ => Some(i),
                };
                Val::from_json(&json!({"name":format!("样品 {i}"),"price":price}))
            })
            .collect();
        let mut state = State::new(&columns, &rows);
        assert!(state.plan[1].numeric);
        state.apply(Action::Sort(1), &rows);
        assert_eq!(
            state.page_rows(rows.len()).take(4).collect::<Vec<_>>(),
            [102, 103, 1, 2]
        );
        state.apply(Action::Page(usize::MAX), &rows);
        assert_eq!(state.page_rows(rows.len()).collect::<Vec<_>>(), [157, 0]);
        state.apply(Action::Sort(1), &rows);
        assert_eq!(state.page_rows(rows.len()).next(), Some(157));
        assert_eq!(state.order.last(), Some(&0));
        state.apply(Action::Sort(1), &rows);
        let mut seen = Vec::new();
        for page in 0..rows.len().div_ceil(PAGE_SIZE) {
            state.apply(Action::Page(page), &rows);
            seen.extend(state.page_rows(rows.len()));
        }
        assert!(seen.into_iter().eq(0..158));
    }
}
