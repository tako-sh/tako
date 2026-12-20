use unicode_width::UnicodeWidthStr;

/// Render aligned key/value rows with a two-space gap.
pub fn render_key_values(pairs: &[(&str, &str)]) -> Vec<String> {
    let width = pairs
        .iter()
        .map(|(key, _)| UnicodeWidthStr::width(*key))
        .max()
        .unwrap_or(0);
    pairs
        .iter()
        .map(|(key, value)| {
            let padding = width.saturating_sub(UnicodeWidthStr::width(*key));
            let mut line = String::new();
            line.push_str(key);
            line.extend(std::iter::repeat_n(' ', padding));
            if !value.is_empty() {
                line.push_str("  ");
                line.push_str(value);
            }
            line.trim_end().to_string()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_values_align_to_widest_key() {
        let lines = render_key_values(&[
            ("Environment", "production"),
            ("App", "shop"),
            ("Region", ""),
        ]);
        assert_eq!(
            lines,
            vec!["Environment  production", "App          shop", "Region",]
        );
    }

    #[test]
    fn key_values_handle_wide_characters() {
        let lines = render_key_values(&[("名前", "tako"), ("env", "prod")]);
        assert_eq!(lines, vec!["名前  tako", "env   prod"]);
    }
}
