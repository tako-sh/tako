use super::*;
use tempfile::TempDir;

#[test]
fn test_generate_version_falls_back_when_git_commit_missing() {
    let temp = TempDir::new().unwrap();
    let executor = BuildExecutor::new(temp.path());

    let version = executor.generate_version(Some("abcdef123456")).unwrap();
    assert_eq!(version, "nogit_abcdef12");
}

#[test]
fn test_generate_version_falls_back_with_timestamp_when_no_hash() {
    let temp = TempDir::new().unwrap();
    let executor = BuildExecutor::new(temp.path());

    let version = executor.generate_version(None).unwrap();
    assert!(version.starts_with("nogit_"));
    assert!(version.len() > "nogit_".len());
}
