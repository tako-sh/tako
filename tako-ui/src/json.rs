use std::io::{self, Write};

use serde::Serialize;

/// Write one compact JSON record followed by a newline and flush.
pub fn write_json_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let mut json = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    json.push(b'\n');
    writer.write_all(&json)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_line_is_compact_and_newline_terminated() {
        let mut out = Vec::new();
        write_json_line(&mut out, &json!({"ok": true, "command": "status"})).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.ends_with("\n"));
        assert!(!text.contains(": "));
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, json!({"ok": true, "command": "status"}));
    }
}
