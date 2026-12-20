/// Output options for one invocation, including the detected terminal capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputMode {
    pub verbose: bool,
    pub ci: bool,
    pub json: bool,
    pub dry_run: bool,
    pub protocol: bool,
    pub interactive: bool,
    pub color: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Live,
    Plain,
    Trace,
    Silent,
}

impl OutputMode {
    /// JSON and protocol consumers also require non-interactive, unstyled output.
    pub fn non_interactive(self) -> bool {
        self.ci || self.json || self.protocol
    }

    pub fn progress(self) -> Progress {
        if self.protocol {
            Progress::Silent
        } else if self.verbose || self.ci {
            Progress::Trace
        } else if self.json {
            Progress::Silent
        } else if self.interactive {
            Progress::Live
        } else {
            Progress::Plain
        }
    }

    pub fn is_pretty(self) -> bool {
        matches!(self.progress(), Progress::Live | Progress::Plain)
    }
}
