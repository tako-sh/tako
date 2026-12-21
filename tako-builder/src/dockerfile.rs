use std::collections::BTreeMap;

use crate::{BuildError, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heredoc {
    pub raw_token: String,
    pub marker: String,
    pub content: String,
    pub expand: bool,
    pub strip_tabs: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    pub line: usize,
    pub dependency_step: bool,
    pub keyword: String,
    pub args: String,
    pub heredocs: Vec<Heredoc>,
}

fn scan_heredoc_markers(line: &str) -> Vec<(String, String, bool, bool)> {
    let bytes = line.as_bytes();
    let mut markers = Vec::new();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && q != b'\'' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => {
                quote = Some(b);
                i += 1;
            }
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'<' if i + 1 < bytes.len() && bytes[i + 1] == b'<' => {
                if i + 2 < bytes.len() && bytes[i + 2] == b'<' {
                    i += 3;
                    continue;
                }
                if i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric()
                        || matches!(bytes[i - 1], b'_' | b')' | b']'))
                {
                    i += 2;
                    continue;
                }
                let start = i;
                i += 2;
                let mut strip_tabs = false;
                if i < bytes.len() && bytes[i] == b'-' {
                    strip_tabs = true;
                    i += 1;
                }
                let delimiter_quote = if i < bytes.len() && matches!(bytes[i], b'\'' | b'"') {
                    let q = bytes[i];
                    i += 1;
                    Some(q)
                } else {
                    None
                };
                let marker_start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-'))
                {
                    i += 1;
                }
                if i == marker_start {
                    i = start + 2;
                    continue;
                }
                if !matches!(bytes[marker_start], b'a'..=b'z' | b'A'..=b'Z' | b'_') {
                    i = start + 2;
                    continue;
                }
                let marker = line[marker_start..i].to_string();
                if let Some(q) = delimiter_quote {
                    if i < bytes.len() && bytes[i] == q {
                        i += 1;
                    } else {
                        i = start + 2;
                        continue;
                    }
                }
                if i < bytes.len()
                    && !matches!(
                        bytes[i],
                        b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'|' | b'&' | b';' | b')'
                    )
                {
                    continue;
                }
                let raw_token = line[start..i].to_string();
                markers.push((raw_token, marker, delimiter_quote.is_none(), strip_tabs));
            }
            _ => i += 1,
        }
    }
    markers
}

pub fn parse(text: &str) -> Result<Vec<Instruction>> {
    let mut escape = '\\';
    let mut saw_instruction = false;
    let mut instructions = Vec::new();
    let mut pending = String::new();
    let mut pending_line = 0usize;
    let mut dependency_step = false;
    let lines: Vec<&str> = text.lines().collect();
    let mut index = 0usize;

    while index < lines.len() {
        let raw = lines[index];
        index += 1;
        let line_no = index;
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if pending.is_empty() && trimmed == "# tako:dependencies" {
            dependency_step = true;
            continue;
        }
        if !saw_instruction && pending.is_empty() && trimmed.starts_with('#') {
            let directive = trimmed[1..].trim();
            if let Some(value) = directive.strip_prefix("escape=") {
                let value = value.trim();
                let mut chars = value.chars();
                match (chars.next(), chars.next()) {
                    (Some(c @ ('\\' | '`')), None) => escape = c,
                    _ => {
                        return Err(BuildError::new(format!(
                            "Dockerfile line {line_no}: invalid escape directive"
                        )));
                    }
                }
            }
            continue;
        }
        if trimmed.is_empty() && pending.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            continue;
        }
        if pending.is_empty() {
            pending_line = line_no;
        }
        let mut continued = false;
        let mut content = line;
        let escape_byte = escape as u8;
        let bytes = content.as_bytes();
        if !bytes.is_empty() && bytes[bytes.len() - 1] == escape_byte {
            let mut count = 0usize;
            for b in bytes.iter().rev() {
                if *b == escape_byte {
                    count += 1;
                } else {
                    break;
                }
            }
            if count % 2 == 1 {
                content = &content[..content.len() - escape.len_utf8()];
                continued = true;
            }
        }
        if !pending.is_empty() {
            pending.push(' ');
        }
        pending.push_str(content.trim());
        if continued {
            continue;
        }
        let logical = std::mem::take(&mut pending);
        let trimmed = logical.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_instruction = true;
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let keyword = parts.next().unwrap_or_default().to_ascii_lowercase();
        let args = parts.next().unwrap_or_default().trim().to_string();
        if args.is_empty() {
            return Err(BuildError::new(format!(
                "Dockerfile line {pending_line}: missing arguments for {}",
                keyword.to_ascii_uppercase()
            )));
        }
        let markers = scan_heredoc_markers(&logical);
        let mut heredocs = Vec::new();
        if !markers.is_empty() {
            if !matches!(keyword.as_str(), "run" | "copy" | "add") {
                return Err(BuildError::unsupported(format!(
                    "Dockerfile line {pending_line}: heredocs are only supported on RUN, COPY and ADD"
                )));
            }
            for (raw_token, marker, expand, strip_tabs) in markers {
                let mut content = String::new();
                let mut terminated = false;
                while index < lines.len() {
                    let raw_line = lines[index];
                    index += 1;
                    let text = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                    let stripped = if strip_tabs {
                        text.trim_start_matches('\t')
                    } else {
                        text
                    };
                    if stripped == marker {
                        terminated = true;
                        break;
                    }
                    content.push_str(stripped);
                    content.push('\n');
                }
                if !terminated {
                    return Err(BuildError::new(format!(
                        "Dockerfile line {pending_line}: unterminated heredoc '{marker}'"
                    )));
                }
                heredocs.push(Heredoc {
                    raw_token,
                    marker,
                    content,
                    expand,
                    strip_tabs,
                });
            }
        }
        instructions.push(Instruction {
            line: pending_line,
            dependency_step: std::mem::take(&mut dependency_step),
            keyword,
            args,
            heredocs,
        });
    }
    if !pending.trim().is_empty() {
        return Err(BuildError::new(format!(
            "Dockerfile line {pending_line}: unfinished line continuation"
        )));
    }
    Ok(instructions)
}
/// Lex one Dockerfile word list with quote handling and environment replacement.
pub fn expand_words(input: &str, vars: &BTreeMap<String, String>) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut active = false;
    let mut quote: Option<u8> = None;
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if quote.is_none() && (b == b' ' || b == b'\t' || b == b'\n' || b == b'\r') {
            if active {
                words.push(std::mem::take(&mut current));
                active = false;
            }
            i += 1;
            continue;
        }
        active = true;
        match b {
            b'\'' | b'"' => {
                if quote == Some(b) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(b);
                } else {
                    current.push(b as char);
                }
                i += 1;
            }
            b'\\' if quote != Some(b'\'') => {
                i += 1;
                if i >= bytes.len() {
                    return Err(BuildError::new("trailing escape in Dockerfile argument"));
                }
                push_utf8_char(&mut current, bytes, &mut i);
            }
            b'$' if quote != Some(b'\'') => {
                i += 1;
                expand_dollar(input, bytes, &mut i, vars, &mut current, false)?;
            }
            _ => push_utf8_char(&mut current, bytes, &mut i),
        }
    }
    if quote.is_some() {
        return Err(BuildError::new("unclosed quote in Dockerfile argument"));
    }
    if active {
        words.push(current);
    }
    Ok(words)
}

/// Expand a string while preserving quotes and treating it as one value.
pub fn expand_value(input: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' | b'"' => {
                if quote == Some(b) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(b);
                } else {
                    out.push(b as char);
                }
                i += 1;
            }
            b'\\' if quote != Some(b'\'') => {
                i += 1;
                if i >= bytes.len() {
                    return Err(BuildError::new("trailing escape in Dockerfile value"));
                }
                push_utf8_char(&mut out, bytes, &mut i);
            }
            b'$' if quote != Some(b'\'') => {
                i += 1;
                expand_dollar(input, bytes, &mut i, vars, &mut out, false)?;
            }
            _ => push_utf8_char(&mut out, bytes, &mut i),
        }
    }
    if quote.is_some() {
        return Err(BuildError::new("unclosed quote in Dockerfile value"));
    }
    Ok(out)
}

/// Expand Dockerfile variables in heredoc content without stripping quotes or
/// backslashes that belong to the script or file body.
pub fn expand_heredoc(input: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            out.push('$');
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            i += 1;
            expand_dollar(input, bytes, &mut i, vars, &mut out, false)?;
            continue;
        }
        push_utf8_char(&mut out, bytes, &mut i);
    }
    Ok(out)
}

fn push_utf8_char(out: &mut String, bytes: &[u8], i: &mut usize) {
    let start = *i;
    let first = bytes[start];
    let width = if first < 0x80 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else {
        4
    };
    let end = (start + width).min(bytes.len());
    if let Ok(s) = std::str::from_utf8(&bytes[start..end]) {
        out.push_str(s);
    } else {
        out.push(char::REPLACEMENT_CHARACTER);
    }
    *i = end;
}

fn expand_dollar(
    source: &str,
    bytes: &[u8],
    i: &mut usize,
    vars: &BTreeMap<String, String>,
    out: &mut String,
    in_modifier: bool,
) -> Result<()> {
    if *i >= bytes.len() {
        out.push('$');
        return Ok(());
    }
    let b = bytes[*i];
    if b == b'{' {
        *i += 1;
        let start = *i;
        let mut depth = 1usize;
        while *i < bytes.len() {
            match bytes[*i] {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            *i += 1;
        }
        if *i >= bytes.len() {
            return Err(BuildError::new(
                "unterminated variable expansion in Dockerfile",
            ));
        }
        let body = &source[start..*i];
        *i += 1;
        expand_braced(body, vars, out)?;
        return Ok(());
    }
    if b == b'_' || b.is_ascii_alphabetic() {
        let start = *i;
        while *i < bytes.len() && (bytes[*i] == b'_' || bytes[*i].is_ascii_alphanumeric()) {
            *i += 1;
        }
        let name = &source[start..*i];
        if let Some(value) = vars.get(name) {
            out.push_str(value);
        }
        return Ok(());
    }
    if b == b'$' && !in_modifier {
        out.push('$');
        *i += 1;
        return Ok(());
    }
    out.push('$');
    Ok(())
}

fn expand_braced(body: &str, vars: &BTreeMap<String, String>, out: &mut String) -> Result<()> {
    let bytes = body.as_bytes();
    let mut name_end = 0usize;
    while name_end < bytes.len()
        && (bytes[name_end] == b'_' || bytes[name_end].is_ascii_alphanumeric())
    {
        name_end += 1;
    }
    let name = &body[..name_end];
    if name.is_empty() {
        return Err(BuildError::new(format!(
            "invalid variable expansion ${{{body}}}"
        )));
    }
    let value = vars.get(name).map(String::as_str);
    if name_end == body.len() {
        if let Some(value) = value {
            out.push_str(value);
        }
        return Ok(());
    }
    let rest = &body[name_end..];
    let (op, word) = if let Some(w) = rest.strip_prefix(":-") {
        (":-", w)
    } else if let Some(w) = rest.strip_prefix(":?") {
        (":?", w)
    } else if let Some(w) = rest.strip_prefix(":+") {
        (":+", w)
    } else if let Some(w) = rest.strip_prefix('-') {
        ("-", w)
    } else if let Some(w) = rest.strip_prefix('?') {
        ("?", w)
    } else if let Some(w) = rest.strip_prefix('+') {
        ("+", w)
    } else {
        return Err(BuildError::unsupported(format!(
            "unsupported variable expansion ${{{body}}}"
        )));
    };
    let set = value.is_some_and(|v| !v.is_empty());
    let defined = value.is_some();
    match op {
        ":-" | "-" => {
            if if op == ":-" { !set } else { !defined } {
                let expanded = expand_value(word, vars)?;
                out.push_str(&expanded);
            } else if let Some(value) = value {
                out.push_str(value);
            }
        }
        ":?" | "?" => {
            if if op == ":?" { !set } else { !defined } {
                let expanded = expand_value(word, vars)?;
                return Err(BuildError::new(format!(
                    "{name}: {}",
                    if expanded.is_empty() {
                        "variable is not set"
                    } else {
                        &expanded
                    }
                )));
            } else if let Some(value) = value {
                out.push_str(value);
            }
        }
        ":+" | "+" => {
            if if op == ":+" { set } else { defined } {
                let expanded = expand_value(word, vars)?;
                out.push_str(&expanded);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

pub fn parse_json_strings(input: &str, line: usize) -> Result<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(input)
        .map_err(|e| BuildError::new(format!("Dockerfile line {line}: invalid JSON array: {e}")))?;
    let array = value
        .as_array()
        .ok_or_else(|| BuildError::new(format!("Dockerfile line {line}: expected a JSON array")))?;
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        let s = item.as_str().ok_or_else(|| {
            BuildError::new(format!(
                "Dockerfile line {line}: JSON array must contain strings"
            ))
        })?;
        out.push(s.to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_continuations_comments_and_directives() {
        let text = concat!(
            "# syntax=docker/dockerfile:1\n",
            "# escape=`\n",
            "FROM alpine:3.22\n",
            "RUN echo one `\n",
            "  && echo two\n",
            "# comment\n",
            "COPY . /app\n"
        );
        let parsed = parse(text).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].keyword, "from");
        assert_eq!(parsed[0].args, "alpine:3.22");
        assert_eq!(parsed[1].keyword, "run");
        assert_eq!(parsed[1].args, "echo one && echo two");
        assert_eq!(parsed[2].keyword, "copy");
    }
    #[test]
    fn expands_quotes_escapes_and_defaults() {
        let vars = BTreeMap::from([
            ("A".to_string(), "hello world".to_string()),
            ("EMPTY".to_string(), "".to_string()),
        ]);
        assert_eq!(
            expand_words(
                r#"one "two three" 'four five' \$A $A ${MISSING:-fallback} ${EMPTY:+x} ${A:+y}"#,
                &vars
            )
            .unwrap(),
            vec![
                "one",
                "two three",
                "four five",
                "$A",
                "hello world",
                "fallback",
                "",
                "y"
            ]
        );
        assert_eq!(
            expand_value(r#""quoted" and \$A"#, &vars).unwrap(),
            "quoted and $A"
        );
        assert!(expand_words(r#"unterminated "quote"#, &vars).is_err());
        assert!(expand_words("${MISSING:?must be set}", &vars).is_err());
    }

    #[test]
    fn parses_heredocs_with_quoting_and_tab_stripping() {
        let parsed = parse(
            "FROM alpine\nRUN <<EOF\necho $HOME\nEOF\nCOPY <<-'FILE' /out\n\tone\n\ttwo\n\tFILE\n",
        )
        .unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1].keyword, "run");
        assert_eq!(parsed[1].args, "<<EOF");
        assert_eq!(parsed[1].heredocs.len(), 1);
        assert_eq!(parsed[1].heredocs[0].marker, "EOF");
        assert_eq!(parsed[1].heredocs[0].content, "echo $HOME\n");
        assert!(parsed[1].heredocs[0].expand);
        assert_eq!(parsed[2].keyword, "copy");
        assert_eq!(parsed[2].heredocs[0].content, "one\ntwo\n");
        assert!(!parsed[2].heredocs[0].expand);
        assert!(parsed[2].heredocs[0].strip_tabs);
    }

    #[test]
    fn skips_comment_lines_inside_continued_instructions_and_quoted_double_heredocs() {
        let parsed = parse(
            "FROM alpine\nRUN echo one \\\n# ignored comment\n  && echo two\nCOPY <<\"EOF\" /template\n${TEMPLATE}\nEOF\n",
        )
        .unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1].keyword, "run");
        assert_eq!(parsed[1].args, "echo one && echo two");
        assert_eq!(parsed[2].keyword, "copy");
        assert_eq!(parsed[2].heredocs[0].content, "${TEMPLATE}\n");
        assert!(!parsed[2].heredocs[0].expand);
    }

    #[test]
    fn rejects_unterminated_heredocs_and_unfinished_lines() {
        assert!(parse("FROM alpine\nRUN <<EOF\necho hi\n").is_err());
        assert!(parse("FROM alpine\nRUN echo hi \\\n").is_err());
    }

    #[test]
    fn ignores_shell_shift_operators_that_are_not_heredocs() {
        for command in ["echo $((1<<2))", "echo $((a<<B))", "echo $[x<<N]"] {
            let parsed = parse(&format!("FROM alpine\nRUN {command}\n")).unwrap();
            assert_eq!(parsed.len(), 2);
            assert!(parsed[1].heredocs.is_empty());
            assert_eq!(parsed[1].args, command);
        }
    }
}
