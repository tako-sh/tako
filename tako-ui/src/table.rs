use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Alignment {
    #[default]
    Left,
    Right,
}

/// Render a padded table. Cells are separated by two spaces; trailing
/// whitespace is removed from each row.
pub fn render_table(headers: &[&str], rows: &[Vec<String>]) -> Vec<String> {
    render_table_aligned(headers, rows, &[])
}

pub fn render_table_aligned(
    headers: &[&str],
    rows: &[Vec<String>],
    alignments: &[Alignment],
) -> Vec<String> {
    let columns = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if columns == 0 {
        return Vec::new();
    }

    let mut widths = vec![0usize; columns];
    for (index, header) in headers.iter().enumerate() {
        widths[index] = widths[index].max(display_width(header));
    }
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(display_width(cell));
        }
    }

    let mut lines = Vec::with_capacity(headers.len().min(1) + rows.len());
    if !headers.is_empty() {
        lines.push(render_row(headers, &widths, alignments));
    }
    for row in rows {
        lines.push(render_row(row, &widths, alignments));
    }
    lines
}

fn render_row(cells: &[impl AsRef<str>], widths: &[usize], alignments: &[Alignment]) -> String {
    let mut line = String::new();
    for (index, cell) in cells.iter().enumerate() {
        if index > 0 {
            line.push_str("  ");
        }
        let cell = cell.as_ref();
        let width = widths[index];
        let padding = width.saturating_sub(display_width(cell));
        if alignments.get(index).copied().unwrap_or_default() == Alignment::Right {
            line.extend(std::iter::repeat_n(' ', padding));
            line.push_str(cell);
        } else {
            line.push_str(cell);
            line.extend(std::iter::repeat_n(' ', padding));
        }
    }
    let trimmed = line.trim_end().len();
    line.truncate(trimmed);
    line
}

fn display_width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_aligns_columns_and_omits_trailing_whitespace() {
        let lines = render_table(
            &["Name", "Status"],
            &[
                vec!["api".to_string(), "running".to_string()],
                vec!["worker-long".to_string(), "stopped".to_string()],
            ],
        );
        assert_eq!(
            lines,
            vec![
                "Name         Status",
                "api          running",
                "worker-long  stopped",
            ]
        );
    }

    #[test]
    fn table_supports_right_alignment_and_ragged_rows() {
        let lines = render_table_aligned(
            &["Name", "Count"],
            &[
                vec!["api".to_string(), "3".to_string()],
                vec!["worker".to_string(), "42".to_string()],
                vec!["extra".to_string(), "1".to_string(), "more".to_string()],
            ],
            &[Alignment::Left, Alignment::Right, Alignment::Left],
        );
        assert_eq!(
            lines,
            vec![
                "Name    Count",
                "api         3",
                "worker     42",
                "extra       1  more",
            ]
        );
    }

    #[test]
    fn table_uses_display_width_for_wide_characters() {
        let lines = render_table(
            &["Name", "Value"],
            &[vec!["日本".to_string(), "ok".to_string()]],
        );
        assert_eq!(lines, vec!["Name  Value", "日本  ok"]);
    }

    #[test]
    fn empty_table_renders_no_lines() {
        assert!(render_table(&[], &[]).is_empty());
    }
}
