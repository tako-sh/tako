use crate::output;

/// A command supplies its eligible targets in display order, after applying
/// explicit arguments and project context. Use only for a single-target action.
pub(super) struct TargetSelection<T> {
    pub title: &'static str,
    pub description: Option<&'static str>,
    pub choices: Vec<(String, T)>,
}

impl<T> TargetSelection<T> {
    pub fn select_one(
        mut self,
        interactive: bool,
        empty: impl FnOnce() -> String,
        ambiguous: impl FnOnce() -> String,
    ) -> Result<T, String> {
        match self.choices.len() {
            0 => Err(empty()),
            1 => Ok(self.choices.remove(0).1),
            _ if interactive => output::select(self.title, self.description, self.choices)
                .map_err(|error| format!("Failed to read selection: {error}")),
            _ => {
                let labels: Vec<_> = self
                    .choices
                    .iter()
                    .map(|(label, _)| label.as_str())
                    .collect();
                Err(format!("{} Choices: {}.", ambiguous(), labels.join(", ")))
            }
        }
    }
}
