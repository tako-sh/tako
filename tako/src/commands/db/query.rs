//! `tako db query`: run SQL against a hosted database.

use std::io::Write;

use tako_core::{Command, DatabaseQueryResult};

use super::send;
use super::target::Home;
use crate::output;

const CELL_WIDTH: usize = 60;

pub(super) async fn run(
    home: &Home,
    name: &str,
    sql: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let result: DatabaseQueryResult = send(
        home,
        Command::QueryDatabase {
            name: name.to_owned(),
            sql: sql.to_owned(),
        },
    )
    .await?;
    if output::is_json() {
        println!("{}", serde_json::to_string(&result)?);
        return Ok(());
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if result.columns.is_empty() {
        writeln!(out, "{} row(s) changed", result.affected_row_count)?;
        return Ok(());
    }
    let cells: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| row.iter().map(cell).collect())
        .collect();
    let mut widths: Vec<usize> = result.columns.iter().map(|c| c.chars().count()).collect();
    for row in &cells {
        for (width, value) in widths.iter_mut().zip(row) {
            *width = (*width).max(value.chars().count());
        }
    }
    let line = |values: &[String]| {
        values
            .iter()
            .zip(&widths)
            .map(|(value, width)| format!("{value:<width$}"))
            .collect::<Vec<_>>()
            .join(" │ ")
    };
    writeln!(out, "{}", line(&result.columns))?;
    writeln!(
        out,
        "{}",
        widths
            .iter()
            .map(|w| "─".repeat(*w))
            .collect::<Vec<_>>()
            .join("─┼─")
    )?;
    for row in &cells {
        writeln!(out, "{}", line(row))?;
    }
    if result.truncated {
        writeln!(
            out,
            "(showing the first {} rows)",
            tako_core::DATABASE_QUERY_MAX_ROWS
        )?;
    }
    Ok(())
}

fn cell(value: &serde_json::Value) -> String {
    let text = match value {
        serde_json::Value::Null => "NULL".to_string(),
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Object(blob) => match blob.get("base64").and_then(|b| b.as_str()) {
            Some(base64) => format!("<blob {} bytes>", base64.len() * 3 / 4),
            None => value.to_string(),
        },
        other => other.to_string(),
    };
    let text = text.replace('\n', "⏎");
    if text.chars().count() > CELL_WIDTH {
        let mut cut: String = text.chars().take(CELL_WIDTH - 1).collect();
        cut.push('…');
        cut
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_are_readable_and_bounded() {
        assert_eq!(cell(&serde_json::Value::Null), "NULL");
        assert_eq!(
            cell(&serde_json::json!({"base64": "AAAA"})),
            "<blob 3 bytes>"
        );
        assert_eq!(cell(&serde_json::json!("a\nb")), "a⏎b");
        assert_eq!(
            cell(&serde_json::json!("x".repeat(100))).chars().count(),
            CELL_WIDTH
        );
    }
}
