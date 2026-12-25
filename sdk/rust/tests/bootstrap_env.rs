//! Exercise startup before any SDK access in a fresh process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn secrets_are_inherited_while_metadata_is_consumed_at_startup() {
    use std::process::Command;
    if std::env::var_os("TAKO_TEST_ENV_CHILD").is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .env("TAKO_TEST_ENV_CHILD", "1")
            .env("API_KEY", "private")
            .env(
                tako::BOOTSTRAP_DATA_ENV,
                r#"{"token":"internal","secretNames":["API_KEY"]}"#,
            )
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    assert!(std::env::var_os(tako::BOOTSTRAP_DATA_ENV).is_none());
    let child = Command::new("sh")
        .args([
            "-c",
            r#"test "$API_KEY" = private && test -z "$TAKO_BOOTSTRAP_DATA""#,
        ])
        .status()
        .unwrap();
    assert!(child.success());
    let bootstrap = tako::bootstrap().unwrap();
    assert_eq!(bootstrap.token(), Some("internal"));
    assert_eq!(bootstrap.secret("API_KEY"), Some("private"));
    assert_eq!(bootstrap.secret("PATH"), None);
}
