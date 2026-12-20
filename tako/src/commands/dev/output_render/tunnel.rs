use super::shared::{RESET, ansi_rgb};

pub(in crate::commands::dev) fn format_tunnel_block(url: &str, color: bool) -> Vec<String> {
    let url = if color {
        format!("{}{url}{RESET}", ansi_rgb(240, 175, 95))
    } else {
        url.to_owned()
    };
    vec![
        String::new(),
        "  Your app is now available on the public internet at this URL".to_string(),
        String::new(),
        format!("  {url}"),
        String::new(),
    ]
}
