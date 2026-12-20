use std::io::{self, Write};

use serde::Serialize;

use crate::json::write_json_line;
use crate::key_values::render_key_values;
use crate::table::{Alignment, render_table, render_table_aligned};
use crate::task_tree::{TreeNode, render_plain_lines};

/// A writer-backed renderer for structured CLI output.
///
/// Printer is intentionally free of terminal globals and styling so tests
/// can assert exact bytes written to a buffer.
pub struct Printer<W: Write> {
    writer: W,
}

impl<W: Write> Printer<W> {
    pub fn new(writer: W) -> Self {
        Self { writer }
    }

    pub fn into_inner(self) -> W {
        self.writer
    }

    pub fn write_str(&mut self, text: &str) -> io::Result<()> {
        self.writer.write_all(text.as_bytes())
    }

    pub fn line(&mut self, line: &str) -> io::Result<()> {
        writeln!(self.writer, "{line}")
    }

    pub fn blank_line(&mut self) -> io::Result<()> {
        writeln!(self.writer)
    }

    pub fn lines(&mut self, lines: &[String]) -> io::Result<()> {
        for line in lines {
            self.line(line)?;
        }
        Ok(())
    }

    pub fn table(&mut self, headers: &[&str], rows: &[Vec<String>]) -> io::Result<()> {
        self.lines(&render_table(headers, rows))
    }

    pub fn table_aligned(
        &mut self,
        headers: &[&str],
        rows: &[Vec<String>],
        alignments: &[Alignment],
    ) -> io::Result<()> {
        self.lines(&render_table_aligned(headers, rows, alignments))
    }

    pub fn key_values(&mut self, pairs: &[(&str, &str)]) -> io::Result<()> {
        self.lines(&render_key_values(pairs))
    }

    pub fn task_tree(&mut self, tree: &[TreeNode]) -> io::Result<()> {
        self.lines(&render_plain_lines(tree))
    }

    pub fn json<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        write_json_line(&mut self.writer, value)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printer_writes_structured_output_to_buffer() {
        let mut printer = Printer::new(Vec::new());
        printer
            .table(
                &["Name", "Count"],
                &[vec!["api".to_string(), "2".to_string()]],
            )
            .unwrap();
        printer
            .key_values(&[("env", "production"), ("app", "shop")])
            .unwrap();
        printer.json(&serde_json::json!({"ok": true})).unwrap();
        let output = String::from_utf8(printer.into_inner()).unwrap();
        assert_eq!(
            output,
            "Name  Count\napi   2\nenv  production\napp  shop\n{\"ok\":true}\n"
        );
    }
}
