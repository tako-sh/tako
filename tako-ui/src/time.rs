use std::time::Duration;

/// Format elapsed time for pretty output. Very short durations render empty.
pub fn format_elapsed(duration: Duration) -> String {
    if duration < Duration::from_millis(100) {
        return String::new();
    }
    format_elapsed_always(duration)
}

/// Like format_elapsed but also shows sub-100ms durations down to 50ms.
pub fn format_elapsed_always(duration: Duration) -> String {
    if duration < Duration::from_millis(50) {
        return String::new();
    }
    let secs = duration.as_secs_f64();
    if secs < 10.0 {
        format!("{:.1}s", secs)
    } else if secs < 60.0 {
        format!("{}s", secs as u64)
    } else {
        let mins = secs as u64 / 60;
        let remaining = secs as u64 % 60;
        format!("{}m{}s", mins, remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_elapsed_ranges() {
        assert_eq!(format_elapsed(Duration::from_millis(50)), "");
        assert_eq!(format_elapsed(Duration::from_millis(3200)), "3.2s");
        assert_eq!(format_elapsed(Duration::from_secs(42)), "42s");
        assert_eq!(format_elapsed(Duration::from_secs(125)), "2m5s");
    }

    #[test]
    fn formats_elapsed_always_down_to_fifty_ms() {
        assert_eq!(format_elapsed_always(Duration::from_millis(49)), "");
        assert_eq!(format_elapsed_always(Duration::from_millis(50)), "0.1s");
    }
}
