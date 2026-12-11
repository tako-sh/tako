#[test]
fn journal_verification_never_creates_a_journal() {
    let fixture = Fixture::new();
    assert!(verify_journal(&fixture.journal()).is_err());
    std::fs::write(fixture.journal(), b"").unwrap();
    assert!(verify_journal(&fixture.journal()).is_err());
    assert_eq!(std::fs::metadata(fixture.journal()).unwrap().len(), 0);
    std::fs::write(fixture.journal(), b"not a journal").unwrap();
    assert!(verify_journal(&fixture.journal()).is_err());
    std::fs::remove_file(fixture.journal()).unwrap();
    let old = fixture.journal().with_extension("db");
    std::fs::write(&old, b"old journal").unwrap();
    assert!(verify_journal(&fixture.journal()).is_err());
    assert!(!fixture.journal().exists());
    assert_eq!(std::fs::read(old).unwrap(), b"old journal");
}
