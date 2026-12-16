use super::*;
use crate::proto::NamedArg;
use crate::testing::TestSql;

struct Fixture {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    create(&path).unwrap();
    Fixture { _dir: dir, path }
}

fn open(fixture: &Fixture) -> Connection {
    Connection::open(&fixture.path, &EngineConfig::default()).unwrap()
}

fn run(conn: &mut Connection, sql: &str) -> Result<StmtResult, Error> {
    conn.execute(
        sql,
        &Args::Positional(&[]),
        true,
        &mut Budget::new(usize::MAX),
    )
}

fn run_args(conn: &mut Connection, sql: &str, args: &[Value]) -> Result<StmtResult, Error> {
    conn.execute(
        sql,
        &Args::Positional(args),
        true,
        &mut Budget::new(usize::MAX),
    )
}

#[test]
fn creates_a_native_primary_and_refuses_to_overwrite() {
    let fixture = fixture();
    let db = super::open(&fixture.path).unwrap();
    assert!(fixture.path.join("data/main.db").is_file());
    assert_eq!(block_on(db.receipt_at(1)).unwrap(), None);
    drop(db);
    assert!(block_on(Database::open(fixture.path.join("data"), [0; 32])).is_err());
    assert!(create(&fixture.path).is_err());
}

#[test]
fn executes_statements_and_reports_columns_rows_and_changes() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(
        &mut conn,
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, score REAL, data BLOB)",
    )
    .unwrap();
    let insert = run_args(
        &mut conn,
        "INSERT INTO users (name, score, data) VALUES (?, ?, ?)",
        &[
            Value::Text("ada".into()),
            Value::Float(1.5),
            Value::Blob(vec![1, 2]),
        ],
    )
    .unwrap();
    assert_eq!(insert.affected_row_count, 1);
    assert_eq!(insert.last_insert_rowid, Some(1));

    let select = run(
        &mut conn,
        "SELECT id, name, score, data, NULL AS empty FROM users",
    )
    .unwrap();
    assert_eq!(
        select.cols,
        vec![
            Col {
                name: Some("id".into()),
                decltype: Some("INTEGER".into())
            },
            Col {
                name: Some("name".into()),
                decltype: Some("TEXT".into())
            },
            Col {
                name: Some("score".into()),
                decltype: Some("REAL".into())
            },
            Col {
                name: Some("data".into()),
                decltype: Some("BLOB".into())
            },
            Col {
                name: Some("empty".into()),
                decltype: None
            },
        ]
    );
    assert_eq!(
        select.rows,
        vec![vec![
            Value::Integer(1),
            Value::Text("ada".into()),
            Value::Float(1.5),
            Value::Blob(vec![1, 2]),
            Value::Null,
        ]]
    );
    // A read after a write reports no changes of its own.
    assert_eq!(select.affected_row_count, 0);
    assert_eq!(select.last_insert_rowid, None);

    let update = run(&mut conn, "UPDATE users SET score = 2").unwrap();
    assert_eq!(update.affected_row_count, 1);
    assert_eq!(update.last_insert_rowid, None);
}

#[test]
fn want_rows_false_executes_without_returning_rows() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let result = conn
        .execute(
            "SELECT 1",
            &Args::Positional(&[]),
            false,
            &mut Budget::new(usize::MAX),
        )
        .unwrap();
    assert!(result.rows.is_empty());
    assert_eq!(result.rows_read, 0);
    assert!(!conn.take_wrote());
}

#[test]
fn binds_bare_names_to_any_prefix_and_prefixed_names_exactly() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let arg = |name: &str, value| NamedArg {
        name: name.into(),
        value: Value::Integer(value),
    };
    let mut execute = |sql: &str, named: &[NamedArg]| {
        conn.execute(sql, &Args::Named(named), true, &mut Budget::new(usize::MAX))
    };
    let result = execute(
        "SELECT :a + @b + $c",
        &[arg("a", 1), arg("@b", 2), arg("$c", 3)],
    )
    .unwrap();
    assert_eq!(result.rows, vec![vec![Value::Integer(6)]]);
    // `:x` and `$x` are different parameters.
    let result = execute("SELECT :x * 10 + $x", &[arg(":x", 1), arg("$x", 2)]).unwrap();
    assert_eq!(result.rows, vec![vec![Value::Integer(12)]]);
    let error = execute("SELECT $c", &[arg(":c", 3)]).unwrap_err();
    assert_eq!(error.code, "ARGS_INVALID");
    // Two arguments for `:x` would leave `:y` unbound (NULL).
    let error = execute("SELECT :x, :y", &[arg(":x", 1), arg("x", 2)]).unwrap_err();
    assert_eq!(error.code, "ARGS_INVALID");
    assert!(error.message.contains("argument"), "{}", error.message);
}

#[test]
fn rejects_argument_mismatches() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let error = run_args(&mut conn, "SELECT ?", &[]).unwrap_err();
    assert_eq!(error.code, "ARGS_INVALID");
    let error = run_args(&mut conn, "SELECT 1", &[Value::Integer(1)]).unwrap_err();
    assert_eq!(error.code, "ARGS_INVALID");
    let named = [NamedArg {
        name: "a".into(),
        value: Value::Null,
    }];
    let error = conn
        .execute(
            "SELECT ?",
            &Args::Named(&named),
            true,
            &mut Budget::new(usize::MAX),
        )
        .unwrap_err();
    assert_eq!(error.code, "ARGS_INVALID");
    let error = conn
        .execute(
            "SELECT :b",
            &Args::Named(&named),
            true,
            &mut Budget::new(usize::MAX),
        )
        .unwrap_err();
    assert_eq!(error.code, "ARGS_INVALID");
}

#[test]
fn maps_engine_errors_to_protocol_codes() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE t (email TEXT UNIQUE NOT NULL)").unwrap();
    run(&mut conn, "INSERT INTO t VALUES ('a')").unwrap();
    let unique = run(&mut conn, "INSERT INTO t VALUES ('a')").unwrap_err();
    assert_eq!(unique.code, "SQLITE_CONSTRAINT");
    assert_eq!(
        unique.extended_code.as_deref(),
        Some("SQLITE_CONSTRAINT_UNIQUE")
    );
    assert!(
        unique.message.contains("UNIQUE constraint failed"),
        "{}",
        unique.message
    );
    let not_null = run(&mut conn, "INSERT INTO t VALUES (NULL)").unwrap_err();
    assert_eq!(
        not_null.extended_code.as_deref(),
        Some("SQLITE_CONSTRAINT_NOTNULL")
    );
    assert_eq!(
        run(&mut conn, "SELEC 1").unwrap_err().code,
        "SQL_PARSE_ERROR"
    );
    assert_eq!(
        run(&mut conn, "SELECT * FROM missing").unwrap_err().code,
        "SQLITE_ERROR"
    );
    assert_eq!(
        run(&mut conn, "SELECT 1; SELECT 2").unwrap_err().code,
        "SQL_MANY_STATEMENTS"
    );
    assert_eq!(run(&mut conn, "  ;; ").unwrap_err().code, "SQL_PARSE_ERROR");
}

#[test]
fn enforces_foreign_keys_by_default() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE a (id INTEGER PRIMARY KEY)").unwrap();
    run(&mut conn, "CREATE TABLE b (a_id INTEGER REFERENCES a(id))").unwrap();
    let error = run(&mut conn, "INSERT INTO b VALUES (7)").unwrap_err();
    assert_eq!(
        error.extended_code.as_deref(),
        Some("SQLITE_CONSTRAINT_FOREIGNKEY")
    );
}

#[test]
fn refuses_to_reach_files_outside_the_database() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let outside = fixture.path.with_file_name("stolen.db");
    let into = run(&mut conn, &format!("VACUUM INTO '{}'", outside.display())).unwrap_err();
    assert_eq!(into.code, "SQLITE_AUTH", "{into:?}");
    assert!(!outside.exists());
    let attach = run(
        &mut conn,
        &format!("ATTACH '{}' AS other", outside.display()),
    )
    .unwrap_err();
    assert_eq!(attach.code, "SQLITE_AUTH");
    assert!(!outside.exists());
    // The engine reports denied functions as a plain error.
    let extension = run(&mut conn, "SELECT load_extension('x')").unwrap_err();
    assert!(
        extension.message.contains("disabled")
            || extension.message.contains("not authorized")
            || extension.message.contains("no such function"),
        "{extension:?}"
    );
    assert_eq!(run(&mut conn, "VACUUM").unwrap_err().code, "SQLITE_AUTH");
}

#[test]
fn allows_introspection_and_session_pragmas_but_not_server_settings() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE t (x)").unwrap();
    run(&mut conn, "PRAGMA table_info(t)").unwrap();
    run(&mut conn, "SELECT * FROM pragma_table_info('t')").unwrap();
    assert!(run(&mut conn, "PRAGMA journal_mode").is_err());
    run(&mut conn, "PRAGMA user_version = 3").unwrap();
    assert!(!conn.is_dirty());
    for denied in [
        "PRAGMA journal_mode = DELETE",
        "PRAGMA synchronous = OFF",
        "PRAGMA locking_mode = EXCLUSIVE",
        "PRAGMA writable_schema = ON",
        "PRAGMA cache_size = -10000000",
        "PRAGMA mmap_size = 1000000000",
        "PRAGMA busy_timeout = 100000",
        "PRAGMA temp_store_directory = '/tmp'",
    ] {
        assert_eq!(
            run(&mut conn, denied).unwrap_err().code,
            "SQLITE_AUTH",
            "{denied}"
        );
    }
    run(&mut conn, "PRAGMA foreign_keys = OFF").unwrap();
    assert!(conn.is_dirty(), "session pragmas mark the connection");
}

#[test]
fn commit_counts_as_a_write() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let wrote = |conn: &mut Connection, sql: &str| {
        conn.execute(
            sql,
            &Args::Positional(&[]),
            true,
            &mut Budget::new(usize::MAX),
        )
        .unwrap();
        conn.take_wrote()
    };
    wrote(&mut conn, "CREATE TABLE t (x)");
    assert!(!wrote(&mut conn, "BEGIN"));
    assert!(!wrote(&mut conn, "INSERT INTO t VALUES (1)"));
    // A snapshot between the insert and the commit must not lose it.
    assert!(
        wrote(&mut conn, "COMMIT"),
        "COMMIT makes the writes durable"
    );
    assert!(!wrote(&mut conn, "SELECT * FROM t"));
}

#[test]
fn backup_tracking_follows_native_receipts() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let wrote = |conn: &mut Connection, sql: &str| {
        conn.execute(
            sql,
            &Args::Positional(&[]),
            true,
            &mut Budget::new(usize::MAX),
        )
        .unwrap();
        conn.take_wrote()
    };
    assert!(wrote(&mut conn, "CREATE TABLE t (x PRIMARY KEY)"));
    assert!(wrote(&mut conn, "INSERT INTO t VALUES (1)"));
    // A polled read transaction, as channel replay and workflows issue.
    for sql in ["BEGIN", "SELECT * FROM t", "COMMIT"] {
        assert!(!wrote(&mut conn, sql), "{sql}");
    }
    // Even a write transaction that matches nothing publishes a receipt.
    for sql in [
        "BEGIN IMMEDIATE",
        "UPDATE t SET x = 2 WHERE x = 5",
        "DELETE FROM t WHERE x = 5",
        "INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING",
    ] {
        assert!(!wrote(&mut conn, sql), "{sql}");
    }
    assert!(wrote(&mut conn, "COMMIT"));
    // Schema and settings changes count even though no row changes.
    assert!(wrote(&mut conn, "CREATE INDEX t_x ON t (x)"));
    assert!(wrote(&mut conn, "PRAGMA user_version = 7"));
}

#[test]
fn streaming_sinks_can_stop_early() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let mut seen = 0;
    let outcome = conn.execute_streaming(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT i FROM n",
        &Args::Positional(&[]),
        |event| {
            if let Event::Row(_) = event {
                seen += 1;
                if seen == 10 {
                    return Err(Error::new(super::STOP, "enough"));
                }
            }
            Ok(())
        },
    );
    assert!(outcome.is_ok(), "stopping is not an error");
    assert_eq!(seen, 10, "an endless query stops at the sink's request");
}

#[test]
fn client_sql_cannot_create_temp_objects_or_attach_databases() {
    let fixture = fixture();
    for sql in [
        "CREATE TEMP TABLE scratch (x)",
        "CREATE TEMP VIEW recent AS SELECT 1",
        "ATTACH DATABASE '' AS extra",
    ] {
        let mut conn = open(&fixture);
        assert!(!conn.is_dirty());
        assert_eq!(run(&mut conn, sql).unwrap_err().code, "SQLITE_AUTH");
    }
}

#[test]
fn statements_stop_at_the_time_limit() {
    let fixture = fixture();
    let config = EngineConfig {
        statement_timeout: Duration::from_millis(200),
        ..EngineConfig::default()
    };
    let mut conn = Connection::open(&fixture.path, &config).unwrap();
    let started = Instant::now();
    let error = run(
        &mut conn,
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) SELECT count(*) FROM n",
    )
    .unwrap_err();
    assert_eq!(error.code, "SQLITE_INTERRUPT");
    assert!(started.elapsed() < Duration::from_secs(5));
    // The connection remains usable.
    assert_eq!(run(&mut conn, "SELECT 1").unwrap().rows.len(), 1);
}

#[test]
fn sequences_and_migrations_give_the_last_statement_only_the_remaining_time() {
    let fixture = fixture();
    let config = EngineConfig {
        statement_timeout: Duration::from_secs(10),
        ..EngineConfig::default()
    };
    let mut conn = Connection::open(&fixture.path, &config).unwrap();
    for migration in [false, true] {
        if migration {
            conn.sequence("BEGIN IMMEDIATE").unwrap();
        }
        // Account for time spent earlier in the script without sleeping or
        // relying on the speed of a particular query on the test machine.
        let now = Instant::now();
        let began = now - Duration::from_millis(9800);
        let error = conn
            .script(
                "SELECT 1; WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n) SELECT count(*) FROM n",
                migration,
                began,
            )
            .unwrap_err();
        assert_eq!(error.code, "SQLITE_INTERRUPT");
        assert!(now.elapsed() < Duration::from_secs(5));
        assert_eq!(
            conn.engine.query_limits().statement_timeout,
            config.statement_timeout
        );
        conn.rollback();
        conn.sequence("SELECT 1").unwrap();
    }
}

#[test]
fn preparing_a_statement_counts_toward_the_time_limit() {
    let fixture = fixture();
    let config = EngineConfig {
        statement_timeout: Duration::from_nanos(1),
        ..EngineConfig::default()
    };
    let mut conn = Connection::open(&fixture.path, &config).unwrap();
    // A very short deadline includes parsing the SQL.
    let sql = format!(
        "SELECT * FROM (SELECT {})",
        std::iter::repeat_n("1 AS a", 2000)
            .collect::<Vec<_>>()
            .join(", ")
    );
    // Describing only prepares; it is stopped all the same.
    assert_eq!(
        conn.describe(&sql, &mut Budget::new(usize::MAX))
            .unwrap_err()
            .code,
        "SQLITE_INTERRUPT"
    );
    assert_eq!(run(&mut conn, &sql).unwrap_err().code, "SQLITE_INTERRUPT");
}

#[test]
fn response_budget_stops_large_results() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let error = conn
        .execute(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n LIMIT 10000) SELECT x FROM n",
            &Args::Positional(&[]),
            true,
            &mut Budget::new(10_000),
        )
        .unwrap_err();
    assert_eq!(error.code, "RESPONSE_TOO_LARGE");
}

#[test]
fn sequence_runs_statements_and_stops_at_the_first_failure() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    conn.sequence("CREATE TABLE t (x); INSERT INTO t VALUES (1); SELECT * FROM t;")
        .unwrap();
    assert!(conn.take_wrote());
    let error = conn
        .sequence(
            "INSERT INTO t VALUES (2); INSERT INTO missing VALUES (3); INSERT INTO t VALUES (4)",
        )
        .unwrap_err();
    assert_eq!(error.code, "SQLITE_ERROR");
    assert!(
        conn.take_wrote(),
        "the first insert wrote before the failure"
    );
    let count = run(&mut conn, "SELECT count(*) FROM t").unwrap();
    assert_eq!(count.rows, vec![vec![Value::Integer(2)]]);
    conn.take_wrote();
    conn.sequence("SELECT 1; SELECT 2").unwrap();
    assert!(!conn.take_wrote());
}

#[test]
fn columns_are_charged_before_they_are_copied() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let alias = "c".repeat(10_000);
    let sql = format!("SELECT 1 AS \"{alias}\"");
    // The column name alone exceeds the budget: nothing runs or is copied.
    let error = conn
        .execute(&sql, &Args::Positional(&[]), true, &mut Budget::new(1_000))
        .unwrap_err();
    assert_eq!(error.code, "RESPONSE_TOO_LARGE");
    let error = conn.describe(&sql, &mut Budget::new(1_000)).unwrap_err();
    assert_eq!(error.code, "RESPONSE_TOO_LARGE");
    // With room for it, both succeed.
    let result = conn
        .execute(
            &sql,
            &Args::Positional(&[]),
            true,
            &mut Budget::new(100_000),
        )
        .unwrap();
    assert_eq!(result.cols[0].name.as_deref(), Some(alias.as_str()));
    assert!(conn.describe(&sql, &mut Budget::new(100_000)).is_ok());
}

#[test]
fn returning_over_budget_is_rolled_back_by_limebase() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE t (x)").unwrap();
    conn.take_wrote();
    let error = conn
        .execute(
            "INSERT INTO t SELECT value FROM json_each('[1,2,3,4]') RETURNING x",
            &Args::Positional(&[]),
            true,
            &mut Budget::new(100),
        )
        .unwrap_err();
    assert_eq!(error.code, "RESPONSE_TOO_LARGE");
    assert!(!conn.take_wrote());
    let count = run(&mut conn, "SELECT count(*) FROM t").unwrap();
    assert_eq!(count.rows, vec![vec![Value::Integer(0)]]);
}

#[test]
fn describe_reports_parameters_and_columns() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
    let described = conn
        .describe(
            "SELECT id, name FROM users WHERE id = :id AND name = ?",
            &mut Budget::new(usize::MAX),
        )
        .unwrap();
    assert_eq!(described.params.len(), 2);
    assert_eq!(described.params[0].name.as_deref(), Some(":id"));
    assert_eq!(described.params[1].name, None);
    assert_eq!(described.cols.len(), 2);
    assert!(described.is_readonly);
    assert!(!described.is_explain);
    assert!(
        conn.describe("EXPLAIN SELECT 1", &mut Budget::new(usize::MAX))
            .unwrap()
            .is_explain
    );
    assert!(
        !conn
            .describe("DELETE FROM users", &mut Budget::new(usize::MAX))
            .unwrap()
            .is_readonly
    );
}

#[test]
fn transactions_span_statements_and_roll_back() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE t (x)").unwrap();
    run(&mut conn, "BEGIN").unwrap();
    assert!(!conn.is_autocommit());
    run(&mut conn, "INSERT INTO t VALUES (1)").unwrap();
    conn.rollback();
    assert!(conn.is_autocommit());
    let count = run(&mut conn, "SELECT count(*) FROM t").unwrap();
    assert_eq!(count.rows, vec![vec![Value::Integer(0)]]);
}

#[test]
fn exports_are_consistent_verified_copies() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE t (x)").unwrap();
    run(&mut conn, "INSERT INTO t VALUES (1), (2)").unwrap();
    run(&mut conn, "BEGIN").unwrap();
    run(&mut conn, "INSERT INTO t VALUES (3)").unwrap();
    let dest = fixture.path.with_file_name("copy.db");
    export(&fixture.path, &dest, Duration::from_secs(1)).unwrap();
    conn.rollback();
    let restored = fixture.path.with_file_name("restored");
    create(&restored).unwrap();
    let copy = super::open(&restored).unwrap();
    block_on(copy.import(&dest, None)).unwrap();
    let count: i64 = block_on(async {
        let mut rows = copy.query("SELECT count(*) FROM t", ()).await.unwrap();
        rows.next().await.unwrap().unwrap().get(0).unwrap()
    });
    assert_eq!(count, 2, "the open transaction is not part of the snapshot");
    assert!(export(&fixture.path, &dest, Duration::from_secs(1)).is_err());
}

#[test]
fn import_rejects_files_that_are_not_databases() {
    let fixture = fixture();
    let path = fixture.path.with_file_name("junk.db");
    std::fs::write(&path, b"invalid database").unwrap();
    let db = super::open(&fixture.path).unwrap();
    assert!(block_on(db.import(&path, None)).is_err());
}

#[test]
fn replacing_preserves_the_previous_primary() {
    let fixture = fixture();
    {
        let mut conn = open(&fixture);
        run(&mut conn, "CREATE TABLE t (x)").unwrap();
        run(&mut conn, "INSERT INTO t VALUES ('old')").unwrap();
    }
    let replacement = fixture.path.with_file_name("new");
    create(&replacement).unwrap();
    {
        let conn = TestSql::open(&replacement).unwrap();
        conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES ('new');")
            .unwrap();
    }
    let previous = fixture.path.with_file_name("previous");
    restore(&fixture.path, &replacement, &previous).unwrap();
    let read = |path: &std::path::Path| -> String {
        TestSql::open(path)
            .unwrap()
            .query_row("SELECT x FROM t", ())
            .unwrap()
            .get(0)
            .unwrap()
    };
    assert_eq!(read(&fixture.path), "new");
    assert_eq!(read(&previous), "old");
    assert!(!replacement.exists());
}

#[test]
fn response_budget_counts_text_as_json_encodes_it() {
    for text in [
        "plain",
        "quote \" and backslash \\",
        "new\nline\ttab\r",
        "\u{0}\u{1}\u{1f}\u{7f}",
        "ünïcödé ✓",
    ] {
        let encoded = serde_json::to_string(text).unwrap();
        assert_eq!(super::escaped_len(text), encoded.len() - 2, "{text:?}");
    }
    let controls = "\u{1}".repeat(1000);
    let row = PendingRow(vec![to_hrana(&Value::Text(controls))]);
    assert!(row.encoded_size() >= 6000);
}

#[test]
fn result_sink_can_reserve_columns_before_copying_names_and_types() {
    let cols = [hrana::Col {
        name: Some("a".repeat(4096)),
        decltype: Some("TEXT".into()),
    }];
    let mut output = Output {
        sink: |event: Event<'_>| {
            let Event::Begin(pending) = event else {
                panic!("expected columns");
            };
            assert!(std::ptr::eq(pending.0, cols.as_slice()));
            let size = pending.encoded_size();
            let copied = pending.into_cols();
            assert_eq!(copied[0].name, cols[0].name);
            assert_eq!(copied[0].decltype, cols[0].decltype);
            assert!(size >= serde_json::to_vec(&copied).unwrap().len());
            Ok(())
        },
        writing_rows: false,
        truncated: false,
        began: false,
        rows: 0,
        error: None,
    };
    output.begin(&cols).unwrap();
}

#[test]
fn result_sink_can_reserve_a_row_before_copying_text_and_blobs() {
    let values = [Value::Text("a".repeat(4096)), Value::Blob(vec![1; 4096])];
    let row = hrana::Row {
        values: values.iter().map(to_hrana).collect(),
    };
    let original = row.values.as_ptr();
    let mut output = Output {
        sink: |event: Event<'_>| {
            let Event::Row(pending) = event else {
                panic!("expected a row");
            };
            let size = pending.encoded_size();
            assert_eq!(pending.0.as_ptr(), original);
            let row = pending.into_values()?;
            assert_eq!(row, values);
            let entry = crate::proto::CursorEntry::Row { row };
            assert!(size > serde_json::to_vec(&entry).unwrap().len());
            Ok(())
        },
        writing_rows: false,
        truncated: false,
        began: false,
        rows: 0,
        error: None,
    };
    block_on(output.row(row, 0)).unwrap();
}

#[test]
fn reset_empties_a_database_that_others_hold_open() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE t (x)").unwrap();
    run(&mut conn, "INSERT INTO t VALUES (1)").unwrap();
    run(
        &mut conn,
        "CREATE TABLE seq (id INTEGER PRIMARY KEY AUTOINCREMENT)",
    )
    .unwrap();
    run(&mut conn, "CREATE VIEW v AS SELECT x FROM t").unwrap();
    run(
        &mut conn,
        "CREATE TRIGGER after_t AFTER INSERT ON t BEGIN SELECT 1; END",
    )
    .unwrap();
    run(&mut conn, "PRAGMA user_version = 7").unwrap();
    super::reset(&fixture.path).unwrap();
    let error = run(&mut conn, "SELECT * FROM t").unwrap_err();
    assert!(error.message.contains("no such table"), "{}", error.message);
    run(&mut conn, "CREATE TABLE t (x)").unwrap();
    let raw = TestSql::open(&fixture.path).unwrap();
    let left: i64 = raw
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' AND name NOT GLOB '__turso_internal_*' AND name <> 't'",
            (),
        )
        .unwrap()
        .get(0)
        .unwrap();
    assert_eq!(left, 0);
    let version: i64 = raw
        .query_row("PRAGMA user_version", ())
        .unwrap()
        .get(0)
        .unwrap();
    assert_eq!(version, 0);
}

#[test]
fn computed_attach_targets_are_refused() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    let other = fixture.path.with_file_name("other.db");
    let error = run_args(
        &mut conn,
        "ATTACH DATABASE ? AS other",
        &[Value::Text(other.display().to_string())],
    )
    .unwrap_err();
    assert_eq!(error.code, "SQLITE_AUTH", "{}", error.message);
    let error = run(&mut conn, "ATTACH DATABASE 'x' || '.db' AS other").unwrap_err();
    assert_eq!(error.code, "SQLITE_AUTH", "{}", error.message);
    assert!(!other.exists());
    assert_eq!(
        run(&mut conn, "EXPLAIN ATTACH 'x' AS other")
            .unwrap_err()
            .code,
        "SQLITE_AUTH"
    );
}

#[test]
fn values_larger_than_a_response_are_refused_before_they_are_copied() {
    let fixture = fixture();
    let mut conn = Connection::open(
        &fixture.path,
        &EngineConfig {
            max_value_bytes: 1024,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let error = run(&mut conn, "SELECT randomblob(4096)").unwrap_err();
    assert_eq!(error.code, "SQLITE_TOOBIG", "{}", error.message);
    run(&mut conn, "SELECT randomblob(512)").unwrap();
}

#[test]
fn inserts_after_comments_report_their_rowid() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(&mut conn, "CREATE TABLE t (id INTEGER PRIMARY KEY)").unwrap();
    run(&mut conn, "INSERT INTO t VALUES (5)").unwrap();
    run(&mut conn, "DELETE FROM t").unwrap();
    // The same rowid again leaves last_insert_rowid() unchanged.
    let result = run(
        &mut conn,
        "-- comment\n/* block */ INSERT INTO t VALUES (5)",
    )
    .unwrap();
    assert_eq!(result.last_insert_rowid, Some(5));
}

#[test]
fn with_updates_and_deletes_report_no_insert_rowid() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    run(
        &mut conn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)",
    )
    .unwrap();
    run(&mut conn, "INSERT INTO t VALUES (7, 0)").unwrap();
    for sql in [
        "WITH c AS (SELECT 7 AS id) UPDATE t SET n = n + 1 WHERE id IN (SELECT id FROM c)",
        "WITH c AS (SELECT 7 AS id) DELETE FROM t WHERE id IN (SELECT id FROM c)",
    ] {
        let result = run(&mut conn, sql).unwrap();
        assert_eq!(result.affected_row_count, 1, "{sql}");
        assert_eq!(result.last_insert_rowid, None, "{sql}");
    }
    // A WITH ... INSERT that moves the rowid still reports it.
    let result = run(
        &mut conn,
        "WITH c AS (SELECT 9 AS id) INSERT INTO t SELECT id, 0 FROM c",
    )
    .unwrap();
    assert_eq!(result.last_insert_rowid, Some(9));
    // So does one whose rowid equals the previous insert's.
    run(&mut conn, "CREATE TABLE u (id INTEGER PRIMARY KEY)").unwrap();
    let result = run(
        &mut conn,
        "WITH c AS (SELECT 9 AS id) INSERT INTO u SELECT id FROM c",
    )
    .unwrap();
    assert_eq!(result.last_insert_rowid, Some(9));
    let error = run(
        &mut conn,
        "CREATE TABLE tags (name TEXT PRIMARY KEY) WITHOUT ROWID",
    )
    .unwrap_err();
    assert!(error.message.contains("WITHOUT ROWID"));
}

#[test]
fn long_statements_run_without_the_statement_cache() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    // Longer than the cache takes; runs the same, twice.
    let sql = format!("/* {} */ SELECT 41 + 1", "x".repeat(8 * 1024));
    for _ in 0..2 {
        let result = run(&mut conn, &sql).unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(42)]]);
    }
    let described = conn.describe(&sql, &mut Budget::new(usize::MAX)).unwrap();
    assert!(described.is_readonly);
}

#[test]
fn clients_cannot_change_native_cache_limits() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    // Apps cannot raise it.
    assert!(run(&mut conn, "PRAGMA cache_size = -1000000").is_err());
}

#[test]
fn value_sizes_cover_their_encoding() {
    let text = "\u{0}\"é\n".repeat(3);
    let blob = [0u8, 255, 7];
    let values = [
        Value::Null,
        Value::Integer(i64::MIN),
        Value::Integer(i64::MAX),
        Value::Float(-2.225_073_858_507_201_4e-308),
        Value::Float(f64::MAX),
        Value::Text(String::new()),
        Value::Text(text),
        Value::Blob(Vec::new()),
        Value::Blob(blob.to_vec()),
    ];
    for value in values {
        // With the comma after it.
        let encoded = serde_json::to_vec(&value).unwrap().len() + 1;
        assert!(
            value_size(&to_hrana(&value)) >= encoded,
            "{value:?}: {encoded}"
        );
    }
    // A row of empty values, with its brackets and comma.
    let row = PendingRow(vec![to_hrana(&Value::Text(String::new())); 2000]);
    let size = row.encoded_size();
    let encoded = serde_json::to_vec(&row.into_values().unwrap())
        .unwrap()
        .len()
        + 1;
    assert!(size >= encoded, "{encoded}");
}

#[test]
fn trigger_only_changes_wake_backups() {
    let fixture = fixture();
    let mut conn = open(&fixture);
    conn.sequence(
        "CREATE TABLE t(x); CREATE TABLE audit(x);
        CREATE TRIGGER record BEFORE INSERT ON t BEGIN
            INSERT INTO audit VALUES(NEW.x);
            SELECT RAISE(IGNORE);
        END;",
    )
    .unwrap();
    conn.take_wrote();
    let result = run(&mut conn, "INSERT INTO t VALUES (42)").unwrap();
    assert_eq!(result.affected_row_count, 0);
    assert!(conn.take_wrote());
    assert_eq!(
        run(&mut conn, "SELECT x FROM audit").unwrap().rows,
        vec![vec![Value::Integer(42)]]
    );
}

#[test]
fn a_failed_generation_is_reopened_only_after_all_sessions_drain() {
    let fixture = fixture();
    let first = open(&fixture);
    let second = open(&fixture);
    first.failed.store(true, Ordering::Release);
    assert!(second.unavailable());
    assert!(second.refuse_if_failed().unwrap_err().is_uncertain_commit());
    drop(first);
    let error = super::open(&fixture.path).err().expect("still draining");
    assert_eq!(map_error(error).code, "COMMIT_OUTCOME_UNKNOWN");
    drop(second);
    assert!(!open(&fixture).unavailable());
}
