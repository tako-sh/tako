//! Prompt layout shared by text fields, confirmations, selections and wizards.
//! The caller handles terminal input, cursor movement and masking passwords.

const INDENT: &str = "  ";

pub struct PromptTheme {
    pub accent: fn(&str) -> String,
    pub muted: fn(&str) -> String,
    pub error: fn(&str) -> String,
    pub warning: fn(&str) -> String,
    pub dim: fn(&str) -> String,
    pub underline: fn(&str) -> String,
}

impl PromptTheme {
    pub fn header(&self, label: &str, warning: Option<&str>, has_error: bool) -> Vec<String> {
        let style = if has_error { self.error } else { self.accent };
        let mut lines = vec![format!("{} {}", style("◆"), style(label))];
        if let Some(warning) = warning {
            lines.push(format!("{INDENT}{}", (self.warning)(warning)));
        }
        lines
    }

    pub fn hint_line(&self, message: &str) -> String {
        format!("{INDENT}{}", (self.muted)(message))
    }

    pub fn error_line(&self, message: &str) -> String {
        format!("{INDENT}{}", (self.error)(message))
    }

    pub fn input_prefix(&self, has_error: bool) -> String {
        let style = if has_error { self.error } else { self.accent };
        format!("{INDENT}{} ", style("›"))
    }

    pub fn key_hints(&self, escape: Option<&str>, enter: &str) -> String {
        let muted = self.muted;
        let dim = self.dim;
        let mut line = INDENT.to_owned();
        if let Some(action) = escape {
            line.push_str(&format!("{} {} {} ", muted("esc"), dim(action), dim("·")));
        }
        format!("{line}{} {}", muted("enter"), dim(enter))
    }

    pub fn confirm(&self, label: &str, description: Option<&str>, default: bool) -> Vec<String> {
        let accent = self.accent;
        let hint = (self.muted)(if default { "[Y/n]" } else { "[y/N]" });
        let mut lines = vec![format!("{} {} {hint}", accent("◆"), accent(label))];
        if let Some(description) = description {
            lines.push(self.hint_line(description));
        }
        lines.push(self.input_prefix(false).trim_end().to_owned());
        lines
    }

    pub fn select_header(&self, prompt: &str) -> Vec<String> {
        let mut lines = prompt.lines();
        let title = lines.next().unwrap_or(prompt);
        let mut formatted = self.header(title, None, false);
        formatted.extend(lines.map(|line| self.hint_line(line)));
        formatted
    }

    pub fn select_options(&self, labels: &[&str], hints: &[&str], selected: usize) -> Vec<String> {
        let mut lines = Vec::with_capacity(labels.len());
        for (i, label) in labels.iter().enumerate() {
            let mut line = if i == selected {
                format!("{INDENT}{} {}", (self.accent)("→"), (self.underline)(label))
            } else {
                format!("{INDENT}{INDENT}{label}")
            };
            if let Some(hint) = hints.get(i).filter(|hint| !hint.is_empty()) {
                line.push(' ');
                line.push_str(&(self.muted)(&format!("({hint})")));
            }
            lines.push(line);
        }
        lines
    }

    fn inactive_label(&self, label: &str) -> String {
        let muted = self.muted;
        format!("{} {}", muted("◇"), muted(label))
    }

    pub fn placeholder(&self, label: &str) -> Vec<String> {
        vec![self.inactive_label(label), (self.muted)("›"), String::new()]
    }

    /// Pass the display value, already masked for password prompts.
    pub fn completion(&self, label: &str, warning: Option<&str>, value: &str) -> Vec<String> {
        let mut lines = vec![self.inactive_label(label)];
        if let Some(warning) = warning {
            lines.push(format!("{INDENT}{}", (self.warning)(warning)));
        }
        lines.push(if value.is_empty() {
            String::new()
        } else {
            format!("{INDENT}{value}")
        });
        lines.push(String::new());
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEME: PromptTheme = PromptTheme {
        accent: |text| format!("<accent>{text}</accent>"),
        muted: |text| format!("<muted>{text}</muted>"),
        error: |text| format!("<error>{text}</error>"),
        warning: str::to_owned,
        dim: str::to_owned,
        underline: |text| format!("<u>{text}</u>"),
    };

    #[test]
    fn selection_underlines_only_the_selected_label() {
        assert_eq!(
            THEME.select_options(&["東京", "Paris"], &["", "detected"], 0),
            [
                "  <accent>→</accent> <u>東京</u>",
                "    Paris <muted>(detected)</muted>"
            ]
        );
    }

    #[test]
    fn validation_colors_only_the_active_prompt() {
        assert_eq!(
            THEME.header("App name", Some("Choose once"), true),
            ["<error>◆</error> <error>App name</error>", "  Choose once"]
        );
        assert_eq!(THEME.input_prefix(true), "  <error>›</error> ");
        assert_eq!(
            THEME.completion("App name", Some("Choose once"), ""),
            [
                "<muted>◇</muted> <muted>App name</muted>",
                "  Choose once",
                "",
                ""
            ]
        );
    }
}
