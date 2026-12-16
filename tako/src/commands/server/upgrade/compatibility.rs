fn remote_upgrade_reload_marker_path(data_dir: &str) -> String {
    format!(
        "{}/{}",
        data_dir.trim_end_matches('/'),
        tako_core::UPGRADE_RELOAD_MARKER_FILE
    )
}

pub(super) fn remote_prepare_upgrade_reload_command(data_dir: &str, owner: &str) -> String {
    let marker = crate::shell::shell_single_quote(&remote_upgrade_reload_marker_path(data_dir));
    let owner = crate::shell::shell_single_quote(owner);
    format!("umask 077; printf '%s\\n' {owner} > {marker}; chmod 0644 {marker}")
}

pub(super) fn remote_cleanup_upgrade_reload_command(data_dir: &str) -> String {
    let marker = crate::shell::shell_single_quote(&remote_upgrade_reload_marker_path(data_dir));
    format!("rm -f {marker}")
}
