use super::*;
use crate::testing::TestSql;

fn migration(name: &str, sql: &str) -> Migration {
    Migration {
        name: name.into(),
        sql: sql.into(),
    }
}

fn database() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::local_path(dir.path(), "db");
    (dir, path)
}

fn tables(path: &Path) -> Vec<String> {
    let conn = TestSql::open(path).unwrap();
    conn.query(
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB '__turso_internal_*' ORDER BY name",
        (),
    )
    .unwrap()
    .into_iter()
    .map(|row| row.get(0).unwrap())
    .collect()
}

#[test]
fn names_need_an_order_number() {
    assert_eq!(migration_number("0001_initial.sql"), Some(1));
    assert_eq!(
        migration_number("20260101120000_add-users.v2.sql"),
        Some(20260101120000)
    );
    assert_eq!(migration_number("0007.sql"), Some(7));
    assert_eq!(migration_number("initial.sql"), None);
    assert_eq!(migration_number("0001_.sql"), None);
    assert_eq!(migration_number("0001_a b.sql"), None);
    assert_eq!(migration_number("0001_initial.txt"), None);
    let duplicate = order(&[migration("1_a.sql", ""), migration("01_b.sql", "")]).unwrap_err();
    assert!(duplicate.contains("share the number 1"), "{duplicate}");
}

#[test]
fn previews_create_no_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::local_path(&dir.path().join("data"), "shop");
    let migrations = [
        migration("0002_items.sql", "SELECT 1;"),
        migration("0001_users.sql", "SELECT 1;"),
    ];
    let preview = migrate_file(&path, "shop", &migrations, true).unwrap();
    assert_eq!(preview.pending, ["0001_users.sql", "0002_items.sql"]);
    assert!(!path.exists() && !path.parent().unwrap().exists());
    // Names are still checked.
    let invalid = migrate_file(&path, "shop", &[migration("initial.sql", "")], true);
    assert!(invalid.is_err());
}

#[test]
fn applies_pending_migrations_in_order_once() {
    let (_dir, path) = database();
    let migrations = [
        migration("0002_items.sql", "INSERT INTO users (name) VALUES ('ada');"),
        migration(
            "0001_users.sql",
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT);",
        ),
    ];
    let preview = migrate_file(&path, "shop", &migrations, true).unwrap();
    assert_eq!(preview.pending, ["0001_users.sql", "0002_items.sql"]);
    assert!(preview.applied.is_empty());

    let report = migrate_file(&path, "shop", &migrations, false).unwrap();
    assert_eq!(report.applied, ["0001_users.sql", "0002_items.sql"]);
    let again = migrate_file(&path, "shop", &migrations, false).unwrap();
    assert!(again.applied.is_empty(), "each migration runs once");
    let conn = TestSql::open(&path).unwrap();
    let users: i64 = conn
        .query_row("SELECT count(*) FROM users", ())
        .unwrap()
        .get(0)
        .unwrap();
    assert_eq!(users, 1);
}

#[test]
fn local_registration_and_migrations_share_initialization() {
    let (_dir, path) = database();
    let host = crate::DatabaseHost::new(crate::HostConfig::default());
    let ready = std::sync::Barrier::new(2);
    let migrations = [migration(
        "0001_items.sql",
        "CREATE TABLE items (id INTEGER);",
    )];
    let id = std::thread::scope(|scope| {
        let registration = scope.spawn(|| {
            ready.wait();
            host.register_local(path.clone()).unwrap()
        });
        ready.wait();
        let report = migrate_file(&path, "shop", &migrations, false).unwrap();
        assert_eq!(report.applied, ["0001_items.sql"]);
        registration.join().unwrap()
    });
    assert_eq!(host.register_local(path.clone()).unwrap(), id);
    assert_eq!(host.registered(), [id]);
    assert_eq!(tables(&path), ["_tako_migrations", "items"]);
}

#[test]
fn a_failing_migration_leaves_no_trace_and_keeps_earlier_ones() {
    let (_dir, path) = database();
    let migrations = [
        migration(
            "0001_users.sql",
            "CREATE TABLE users (id INTEGER PRIMARY KEY);",
        ),
        migration(
            "0002_broken.sql",
            "CREATE TABLE half (x); INSERT INTO missing VALUES (1);",
        ),
        migration("0003_later.sql", "CREATE TABLE later (x);"),
    ];
    let error = migrate_file(&path, "shop", &migrations, false).unwrap_err();
    assert!(
        error.contains("Migration `0002_broken.sql` failed"),
        "{error}"
    );
    assert!(
        error.contains("Applied before it: 0001_users.sql"),
        "{error}"
    );
    let tables = tables(&path);
    assert!(tables.contains(&"users".to_owned()));
    assert!(
        !tables.contains(&"half".to_owned()),
        "the failed file rolled back"
    );
    assert!(
        !tables.contains(&"later".to_owned()),
        "later files did not run"
    );
}

#[test]
fn edited_applied_migrations_fail_and_missing_ones_warn() {
    let (_dir, path) = database();
    migrate_file(
        &path,
        "shop",
        &[
            migration("0001_users.sql", "CREATE TABLE users (id INTEGER);"),
            migration("0002_posts.sql", "CREATE TABLE posts (id INTEGER);"),
        ],
        false,
    )
    .unwrap();
    let error = migrate_file(
        &path,
        "shop",
        &[migration(
            "0001_users.sql",
            "CREATE TABLE users (id INTEGER, name TEXT);",
        )],
        false,
    )
    .unwrap_err();
    assert!(error.contains("changed after it was applied"), "{error}");

    let report = migrate_file(
        &path,
        "shop",
        &[migration(
            "0001_users.sql",
            "CREATE TABLE users (id INTEGER);",
        )],
        false,
    )
    .unwrap();
    assert_eq!(report.warnings.len(), 1);
    assert!(report.warnings[0].contains("0002_posts.sql"));
}

#[test]
fn late_migrations_run_with_a_warning() {
    let (_dir, path) = database();
    migrate_file(
        &path,
        "shop",
        &[migration("0005_a.sql", "CREATE TABLE a (x);")],
        false,
    )
    .unwrap();
    let report = migrate_file(
        &path,
        "shop",
        &[
            migration("0005_a.sql", "CREATE TABLE a (x);"),
            migration("0003_b.sql", "CREATE TABLE b (x);"),
        ],
        false,
    )
    .unwrap();
    assert_eq!(report.applied, ["0003_b.sql"]);
    assert!(report.warnings[0].contains("numbered before"));
}

#[test]
fn a_concurrently_recorded_migration_is_rechecked_under_the_write_transaction() {
    let (_dir, path) = database();
    let original = migration("0001_init.sql", "CREATE TABLE a (x);");
    migrate_file(&path, "shop", std::slice::from_ref(&original), false).unwrap();
    let mut conn = Connection::open(&path, &config(&EngineConfig::default())).unwrap();
    // A second runner whose history read predates another commit reaches
    // apply_one with the migration still in its pending list. A different
    // hash must fail instead of silently skipping the changed migration.
    let error = apply_one(
        &mut conn,
        "shop",
        &migration("0001_init.sql", "CREATE TABLE b (x);"),
    )
    .unwrap_err();
    assert!(error.contains("changed after it was applied"), "{error}");
    assert!(conn.is_autocommit(), "the failed check rolled back");
    assert!(!tables(&path).contains(&"b".to_owned()));
    // Same contents are already applied: a harmless no-op.
    assert!(!apply_one(&mut conn, "shop", &original).unwrap());
    // A genuinely pending migration still applies and records its hash.
    assert!(
        apply_one(
            &mut conn,
            "shop",
            &migration("0002_next.sql", "CREATE TABLE b (x);"),
        )
        .unwrap()
    );
}

#[test]
fn apps_sharing_a_database_keep_separate_histories() {
    let (_dir, path) = database();
    migrate_file(
        &path,
        "shop",
        &[migration(
            "0001_initial.sql",
            "CREATE TABLE orders (id INTEGER);",
        )],
        false,
    )
    .unwrap();
    let report = migrate_file(
        &path,
        "admin",
        &[migration(
            "0001_initial.sql",
            "CREATE TABLE audit (id INTEGER);",
        )],
        false,
    )
    .unwrap();
    assert_eq!(report.applied, ["0001_initial.sql"]);
    let tables = tables(&path);
    assert!(tables.contains(&"orders".to_owned()) && tables.contains(&"audit".to_owned()));
}

#[test]
fn migrations_may_not_control_their_transaction() {
    for sql in [
        "CREATE TABLE a (x); COMMIT; CREATE TABLE b (x);",
        "CREATE TABLE a (x); END;",
        "CREATE TABLE a (x); ROLLBACK;",
        "BEGIN; CREATE TABLE a (x);",
        "CREATE TABLE a (x); SAVEPOINT s;",
        "CREATE TABLE a (x); RELEASE s;",
        "CREATE TABLE a (x); ROLLBACK TO s;",
    ] {
        let (_dir, path) = database();
        let error =
            migrate_file(&path, "shop", &[migration("0001_tx.sql", sql)], false).unwrap_err();
        assert!(
            error.contains("controls its own transaction"),
            "{sql}: {error}"
        );
        // Nothing before the refused statement was committed.
        let tables = tables(&path);
        assert!(!tables.contains(&"a".to_owned()), "{sql}: {tables:?}");
    }
}

#[test]
fn migrations_can_rebuild_referenced_tables_but_not_break_references() {
    let (_dir, path) = database();
    let initial = migration(
        "0001_initial.sql",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);
         CREATE TABLE posts (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users(id));
         INSERT INTO users VALUES (1); INSERT INTO posts VALUES (1, 1);",
    );
    // Rebuild the parent table while preserving references from its children.
    let rebuild = migration(
        "0002_rebuild_users.sql",
        "CREATE TABLE users_new (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '');
         INSERT INTO users_new (id) SELECT id FROM users;
         DROP TABLE users;
         ALTER TABLE users_new RENAME TO users;",
    );
    let report = migrate_file(&path, "shop", &[initial.clone(), rebuild.clone()], false).unwrap();
    assert_eq!(report.applied.len(), 2);

    let broken = migration("0003_orphans.sql", "DELETE FROM users;");
    let error = migrate_file(&path, "shop", &[initial, rebuild, broken], false).unwrap_err();
    assert!(error.contains("break foreign keys"), "{error}");
    assert!(error.contains("`posts`"), "{error}");
    let conn = TestSql::open(&path).unwrap();
    let users: i64 = conn
        .query_row("SELECT count(*) FROM users", ())
        .unwrap()
        .get(0)
        .unwrap();
    assert_eq!(users, 1, "the breaking migration rolled back");
}
