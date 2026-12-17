use gpui::{AnyElement, App, SharedString, Window, div, prelude::*, relative};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, StyledExt as _};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownTable {
    pub headers: Vec<String>,
    pub alignments: Vec<TableAlign>,
    pub rows: Vec<Vec<String>>,
}

/// Splits a single GFM table row into trimmed cell strings.
/// Respects escaped pipes (`\|`) and pipes inside inline code spans (`` `a|b` ``).
fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = if trimmed.ends_with('|') && !trimmed.ends_with("\\|") {
        &trimmed[..trimmed.len() - 1]
    } else {
        trimmed
    };

    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = trimmed.chars().peekable();
    let mut in_code = false;

    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(&'|') = chars.peek() {
                    chars.next();
                    current.push('|');
                } else {
                    current.push(ch);
                }
            }
            '`' => {
                in_code = !in_code;
                current.push(ch);
            }
            '|' if !in_code => {
                cells.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    cells.push(current.trim().to_string());
    cells
}

/// Parses a single separator cell (e.g., `---`, `:---`, `---:`, `:---:`).
fn parse_separator_cell(cell: &str) -> Option<TableAlign> {
    let s = cell.trim();
    if s.is_empty() {
        return None;
    }
    let left_colon = s.starts_with(':');
    let right_colon = s.ends_with(':');
    let core = s.trim_start_matches(':').trim_end_matches(':');
    if core.is_empty() || !core.chars().all(|c| c == '-') {
        return None;
    }
    Some(match (left_colon, right_colon) {
        (true, true) => TableAlign::Center,
        (false, true) => TableAlign::Right,
        _ => TableAlign::Left,
    })
}

/// Returns `true` if `line` looks like a GFM table separator row (e.g. `| --- | ---: |`).
pub fn is_table_separator_line(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return false;
    }
    let cells = split_table_row(trimmed);
    !cells.is_empty() && cells.iter().all(|c| parse_separator_cell(c).is_some())
}

/// Attempts to parse a markdown block as a GFM table.
pub fn parse_markdown_table(block: &str) -> Option<MarkdownTable> {
    let lines: Vec<&str> = block
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return None;
    }
    if !lines[0].contains('|') || !is_table_separator_line(lines[1]) {
        return None;
    }

    let headers = split_table_row(lines[0]);
    let sep_cells = split_table_row(lines[1]);
    if headers.is_empty() || headers.len() != sep_cells.len() {
        return None;
    }

    let alignments: Vec<TableAlign> = sep_cells
        .iter()
        .map(|c| parse_separator_cell(c))
        .collect::<Option<Vec<_>>>()?;

    let col_count = headers.len();
    let mut rows = Vec::with_capacity(lines.len().saturating_sub(2));
    for line in &lines[2..] {
        if !line.contains('|') {
            return None;
        }
        let mut cells = split_table_row(line);
        if cells.len() < col_count {
            cells.resize(col_count, String::new());
        } else if cells.len() > col_count {
            let tail = cells.split_off(col_count - 1).join(" | ");
            cells.push(tail);
        }
        rows.push(cells);
    }

    Some(MarkdownTable {
        headers,
        alignments,
        rows,
    })
}

/// Estimates the visible character count of a markdown cell by stripping common inline syntax.
fn visible_cell_len(cell: &str) -> usize {
    let mut s = cell.to_string();
    // Replace markdown links [label](url) with label
    while let Some(open) = s.find('[') {
        let Some(close_rel) = s[open + 1..].find("](") else {
            break;
        };
        let close = open + 1 + close_rel;
        let Some(end_rel) = s[close + 2..].find(')') else {
            break;
        };
        let end = close + 2 + end_rel;
        let label = s[open + 1..close].to_string();
        s.replace_range(open..=end, &label);
    }

    let mut count = 0usize;
    let mut code_spans = 0usize;
    for ch in s.chars() {
        match ch {
            '`' => code_spans += 1,
            '*' | '~' => {}
            _ => count += 1,
        }
    }
    count + (code_spans / 2) * 2
}

/// Computes normalized column width fractions summing to `1.0` so the table always fits
/// `w_full()` cleanly (both inline in chat and in the full-width expanded panel),
/// with every column aligned across all rows and cell text wrapping naturally.
pub fn compute_column_fractions(table: &MarkdownTable) -> Vec<f32> {
    const MIN_WEIGHT: f32 = 8.0;
    const MAX_WEIGHT: f32 = 48.0;

    let col_count = table.headers.len();
    if col_count == 0 {
        return Vec::new();
    }

    let mut max_chars = vec![0usize; col_count];
    for (ix, h) in table.headers.iter().enumerate() {
        max_chars[ix] = max_chars[ix].max(visible_cell_len(h));
    }
    for row in &table.rows {
        for (ix, cell) in row.iter().enumerate().take(col_count) {
            max_chars[ix] = max_chars[ix].max(visible_cell_len(cell));
        }
    }

    let weights: Vec<f32> = max_chars
        .into_iter()
        .map(|chars| (chars as f32).clamp(MIN_WEIGHT, MAX_WEIGHT))
        .collect();
    let total: f32 = weights.iter().sum();
    weights.into_iter().map(|w| w / total).collect()
}

/// Renders a parsed GFM table fitting `w_full()` with proportional column widths,
/// wrapped cells, distinct header styling, and subtle row striping.
pub fn render_markdown_table(
    id_prefix: &str,
    table: &MarkdownTable,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let fractions = compute_column_fractions(table);
    let col_count = table.headers.len();

    let header_row = div()
        .w_full()
        .flex()
        .flex_row()
        .bg(theme.secondary)
        .border_b_1()
        .border_color(theme.border)
        .font_semibold()
        .children(table.headers.iter().enumerate().map(|(col_ix, cell)| {
            let frac = fractions[col_ix];
            let align = table
                .alignments
                .get(col_ix)
                .copied()
                .unwrap_or(TableAlign::Left);
            let is_last = col_ix + 1 == col_count;

            let mut cell_el = div()
                .w(relative(frac))
                .min_w_0()
                .whitespace_normal()
                .px_3()
                .py_2()
                .when(!is_last, |el| el.border_r_1().border_color(theme.border));

            cell_el = match align {
                TableAlign::Left => cell_el.text_left(),
                TableAlign::Center => cell_el.text_center(),
                TableAlign::Right => cell_el.text_right(),
            };

            if !cell.is_empty() {
                let mut tv = TextView::markdown(
                    SharedString::from(format!("tv-{id_prefix}-h-{col_ix}")),
                    cell.clone(),
                    window,
                    cx,
                )
                .h_auto()
                .w_full()
                .selectable(true);

                tv = match align {
                    TableAlign::Left => tv.text_left(),
                    TableAlign::Center => tv.text_center(),
                    TableAlign::Right => tv.text_right(),
                };
                cell_el = cell_el.child(tv);
            }
            cell_el
        }));

    let body_rows = table.rows.iter().enumerate().map(|(row_ix, row)| {
        let is_last_row = row_ix + 1 == table.rows.len();
        let stripe = row_ix % 2 == 1;

        div()
            .w_full()
            .flex()
            .flex_row()
            .when(stripe, |el| el.bg(theme.secondary.opacity(0.35)))
            .when(!is_last_row, |el| el.border_b_1().border_color(theme.border))
            .children(row.iter().enumerate().take(col_count).map(|(col_ix, cell)| {
                let frac = fractions[col_ix];
                let align = table
                    .alignments
                    .get(col_ix)
                    .copied()
                    .unwrap_or(TableAlign::Left);
                let is_last = col_ix + 1 == col_count;

                let mut cell_el = div()
                    .w(relative(frac))
                    .min_w_0()
                    .whitespace_normal()
                    .px_3()
                    .py_2()
                    .when(!is_last, |el| el.border_r_1().border_color(theme.border));

                cell_el = match align {
                    TableAlign::Left => cell_el.text_left(),
                    TableAlign::Center => cell_el.text_center(),
                    TableAlign::Right => cell_el.text_right(),
                };

                if !cell.is_empty() {
                    let mut tv = TextView::markdown(
                        SharedString::from(format!("tv-{id_prefix}-r{row_ix}-c{col_ix}")),
                        cell.clone(),
                        window,
                        cx,
                    )
                    .h_auto()
                    .w_full()
                    .selectable(true);

                    tv = match align {
                        TableAlign::Left => tv.text_left(),
                        TableAlign::Center => tv.text_center(),
                        TableAlign::Right => tv.text_right(),
                    };
                    cell_el = cell_el.child(tv);
                }
                cell_el
            }))
    });

    div()
        .w_full()
        .border_1()
        .border_color(theme.border)
        .rounded_md()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header_row)
        .children(body_rows)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gfm_table_with_alignments_and_inline_code_pipes() {
        let md = "\
| Team | Primary Affected Component | OOMs (24h) | <512 KiB Slabs (6h) |
| :--- | --- | ---: | :---: |
| **Loki** | `memcached` (38 jobs) | **39.5M** | 98.2% (13.17M / 13.41M) |
| **Tempo** | `a|b` \\| c | 5.43M | 100.0% |";

        let table = parse_markdown_table(md).expect("should parse GFM table");
        assert_eq!(table.headers.len(), 4);
        assert_eq!(
            table.alignments,
            vec![
                TableAlign::Left,
                TableAlign::Left,
                TableAlign::Right,
                TableAlign::Center,
            ]
        );
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.rows[0][0], "**Loki**");
        assert_eq!(table.rows[1][1], "`a|b` | c");
    }

    #[test]
    fn rejects_non_table_blocks() {
        assert!(parse_markdown_table("Just a paragraph\nwith two lines").is_none());
        assert!(parse_markdown_table("Heading\n---").is_none());
        assert!(parse_markdown_table("| only one line |").is_none());
    }

    #[test]
    fn column_fractions_sum_to_one_and_stay_balanced() {
        let md = "\
| A | Long Description |
| --- | --- |
| x | This is a very long cell with plenty of text that should wrap cleanly instead of starving the other column |";
        let table = parse_markdown_table(md).unwrap();
        let fracs = compute_column_fractions(&table);
        assert_eq!(fracs.len(), 2);
        let sum: f32 = fracs.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5);
        assert!(fracs[0] >= 0.14);
        assert!(fracs[1] > fracs[0]);
    }
}
