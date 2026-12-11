//! `tako db query`: run SQL against a hosted database.

use std::io::Write;

use tako_core::{Command, DatabaseQueryResult};
use unicode_width::UnicodeWidthStr;

use super::send;
use super::target::Home;
use crate::output;

const MAX_CELL_CHARS: usize = 60;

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
    let columns: Vec<_> = result
        .columns
        .iter()
        .map(|name| display_text(name))
        .collect();
    let mut widths: Vec<usize> = columns.iter().map(|name| name.as_str().width()).collect();
    for row in &cells {
        for (width, value) in widths.iter_mut().zip(row) {
            *width = (*width).max(value.as_str().width());
        }
    }
    let line = |values: &[String]| {
        values
            .iter()
            .zip(&widths)
            .map(|(value, width)| {
                let spaces = width - value.as_str().width();
                format!("{value}{:spaces$}", "")
            })
            .collect::<Vec<_>>()
            .join(" │ ")
    };
    writeln!(out, "{}", line(&columns))?;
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
    match value {
        serde_json::Value::Null => "NULL".to_string(),
        serde_json::Value::String(text) => display_text(text),
        serde_json::Value::Object(blob) => match blob.get("base64").and_then(|b| b.as_str()) {
            Some(base64) => {
                let bytes = base64.trim_end_matches('=').len() * 3 / 4;
                let unit = if bytes == 1 { "byte" } else { "bytes" };
                format!("<blob {bytes} {unit}>")
            }
            None => display_text(&value.to_string()),
        },
        other => display_text(&other.to_string()),
    }
}

fn display_text(text: &str) -> String {
    let printable = |character: char| match character {
        '\n' => '⏎',
        '\r' => '␍',
        '\t' => '⇥',
        character if character.is_control() => char::REPLACEMENT_CHARACTER,
        character => character,
    };
    let mut characters = text.chars();
    let mut display: String = characters
        .by_ref()
        .take(MAX_CELL_CHARS - 1)
        .map(printable)
        .collect();
    if let Some(last) = characters.next() {
        display.push(if characters.next().is_some() {
            '…'
        } else {
            printable(last)
        });
    }
    display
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
        assert_eq!(
            cell(&serde_json::json!({"base64": "AQ=="})),
            "<blob 1 byte>"
        );
        assert_eq!(
            cell(&serde_json::json!({"base64": "AQI="})),
            "<blob 2 bytes>"
        );
        assert_eq!(cell(&serde_json::json!("a\nb\r\tc")), "a⏎b␍⇥c");
        assert_eq!(display_text("column\nname"), "column⏎name");
        assert_eq!(
            cell(&serde_json::json!("x".repeat(100))).chars().count(),
            MAX_CELL_CHARS
        );
    }
}
