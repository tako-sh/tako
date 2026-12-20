mod confirm;
pub mod select;
pub mod text_field;
mod wizard;

pub use confirm::{confirm, confirm_with_description};
pub use select::select;
pub use text_field::{TextField, password_field};
pub use wizard::Wizard;

use std::io;

use super::{
    OPERATION_CANCELLED, emit, theme_accent, theme_dim, theme_error, theme_muted, theme_warning,
};

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

/// Check if an error signals "go back" (ESC pressed in a wizard prompt).
pub fn is_wizard_back(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Interrupted && err.to_string() == "wizard_back"
}

fn is_operation_cancelled(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Interrupted && !is_wizard_back(err)
}

pub fn is_operation_cancelled_error(err: &(dyn std::error::Error + 'static)) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(is_operation_cancelled)
}

pub fn operation_cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, OPERATION_CANCELLED)
}

const SILENT_EXIT: &str = "silent_exit";

/// Returns an error that signals the process should exit with failure but not print any message.
/// Use when the error was already displayed to the user (e.g. in a task tree).
pub fn silent_exit_error() -> io::Error {
    io::Error::other(SILENT_EXIT)
}

fn is_silent_exit(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Other && err.to_string() == SILENT_EXIT
}

pub fn is_silent_exit_error(err: &(dyn std::error::Error + 'static)) -> bool {
    err.downcast_ref::<io::Error>().is_some_and(is_silent_exit)
}

fn format_operation_cancelled_lines() -> Vec<String> {
    vec![theme_error(OPERATION_CANCELLED)]
}

pub fn operation_cancelled() {
    for line in format_operation_cancelled_lines() {
        emit(&line);
    }
}

fn wizard_back_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "wizard_back")
}

#[derive(Debug, PartialEq, Eq)]
enum EscapeAction {
    Ignore,
    Back,
}

fn prompt_escape_action(show_back: bool) -> EscapeAction {
    if show_back {
        EscapeAction::Back
    } else {
        EscapeAction::Ignore
    }
}

// ---------------------------------------------------------------------------
// Prompt format helpers
// ---------------------------------------------------------------------------

const PROMPT: tako_ui::prompts::PromptTheme = tako_ui::prompts::PromptTheme {
    accent: |text| theme_accent(text),
    muted: |text| theme_muted(text),
    error: |text| theme_error(text),
    warning: |text| theme_warning(text),
    dim: |text| theme_dim(text),
    underline: |text| super::underline(text),
};

fn format_key_hints(show_back: bool) -> String {
    PROMPT.key_hints(show_back.then_some("back"), "submit")
}

/// Blank separation appended after preserving an active prompt on Ctrl-C.
fn format_pretty_cancelled_prompt() -> Vec<String> {
    vec![String::new()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pretty_prompt_header_places_warning_below_label() {
        let lines = PROMPT.header(
            "Application name",
            Some("Name cannot be changed after the first deployment."),
            false,
        );

        assert_eq!(
            lines,
            vec![
                "◆ Application name".to_string(),
                "  Name cannot be changed after the first deployment.".to_string(),
            ]
        );
    }

    #[test]
    fn pretty_prompt_header_marks_error_without_rendering_error_text() {
        let lines = PROMPT.header("Passphrase", None, true);

        assert_eq!(lines, vec!["◆ Passphrase".to_string()]);
    }

    #[test]
    fn pretty_prompt_error_line_is_indented_without_icon() {
        assert_eq!(
            PROMPT.error_line("Invalid passphrase"),
            "  Invalid passphrase".to_string(),
        );
    }

    #[test]
    fn pretty_prompt_hint_line_is_indented() {
        assert_eq!(
            PROMPT.hint_line("Cloudflare API token"),
            "  Cloudflare API token".to_string()
        );
    }

    #[test]
    fn pretty_prompt_input_prefix_uses_chevron() {
        assert_eq!(PROMPT.input_prefix(true), "  › ".to_string());
        assert_eq!(PROMPT.input_prefix(false), "  › ".to_string());
    }

    #[test]
    fn pretty_confirm_prompt_keeps_default_choice_on_label_line() {
        let lines = PROMPT.confirm("Overwrite configuration?", None, false);
        assert_eq!(
            lines,
            vec![
                "◆ Overwrite configuration? [y/N]".to_string(),
                "  ›".to_string(),
            ]
        );
    }

    #[test]
    fn pretty_confirm_prompt_indents_description_inside_prompt_body() {
        let lines = PROMPT.confirm(
            "Use iCloud Keychain?",
            Some("Stores the key in your macOS login keychain."),
            false,
        );
        assert_eq!(
            lines,
            vec![
                "◆ Use iCloud Keychain? [y/N]".to_string(),
                "  Stores the key in your macOS login keychain.".to_string(),
                "  ›".to_string(),
            ]
        );
    }

    #[test]
    fn pretty_confirm_completion_aligns_answer_under_label_without_chevron() {
        let lines = PROMPT.completion("Overwrite configuration?", None, "no");
        assert_eq!(
            lines,
            vec![
                "◇ Overwrite configuration?".to_string(),
                "  no".to_string(),
                String::new(),
            ]
        );
    }

    #[test]
    fn pretty_prompt_completion_shows_value_on_separate_line() {
        let lines = PROMPT.completion("Runtime", None, "bun");
        assert_eq!(
            lines,
            vec!["◇ Runtime".to_string(), "  bun".to_string(), String::new(),]
        );
    }

    #[test]
    fn pretty_cancelled_prompt_adds_only_spacing() {
        let lines = format_pretty_cancelled_prompt();
        assert_eq!(lines, vec![String::new()]);
    }

    #[test]
    fn pretty_cancelled_confirm_adds_only_spacing() {
        let lines = format_pretty_cancelled_prompt();
        assert_eq!(lines, vec![String::new()]);
    }

    #[test]
    fn operation_cancelled_error_uses_interrupted_kind() {
        let err = operation_cancelled_error();
        assert!(is_operation_cancelled(&err));
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(err.to_string(), "Operation cancelled");
    }

    #[test]
    fn silent_exit_error_is_detected_by_is_silent_exit_error() {
        let err = silent_exit_error();
        assert!(is_silent_exit_error(&err));
    }

    #[test]
    fn is_silent_exit_error_rejects_other_errors() {
        let other = std::io::Error::other("some other error");
        assert!(!is_silent_exit_error(&other));
        let cancelled = operation_cancelled_error();
        assert!(!is_silent_exit_error(&cancelled));
    }

    #[test]
    fn format_operation_cancelled_lines_output() {
        assert_eq!(
            format_operation_cancelled_lines(),
            vec![theme_error(OPERATION_CANCELLED)]
        );
    }

    #[test]
    fn prompt_escape_ignores_when_back_hint_is_hidden() {
        assert_eq!(prompt_escape_action(false), EscapeAction::Ignore);
    }

    #[test]
    fn prompt_escape_goes_back_when_back_hint_is_visible() {
        assert_eq!(prompt_escape_action(true), EscapeAction::Back);
    }

    #[test]
    fn pretty_text_prompt_completion_keeps_warning_and_value_on_separate_lines() {
        let lines = PROMPT.completion(
            "Application name",
            Some("Name cannot be changed after the first deployment."),
            "my-app",
        );

        assert_eq!(
            lines,
            vec![
                "◇ Application name".to_string(),
                "  Name cannot be changed after the first deployment.".to_string(),
                "  my-app".to_string(),
                String::new(),
            ]
        );
    }
}
