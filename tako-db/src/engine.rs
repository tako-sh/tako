//! Each primary is an encrypted Limebase database. The host lends
//! Hrana sessions to streams and bounds their output across all databases.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use limebase::Database;
use limebase::sql::{Engine, QueryLimits, ResultRows, Session, proto as hrana};
use parking_lot::Mutex;
use turso_ast::{Cmd, Stmt};
use turso_parser::parser::Parser;

use crate::proto::{Col, DescribeParam, DescribeResult, Error, NamedArg, StmtResult, Value};
use crate::response_budget::{Budget, col_size, escaped_len};

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub busy_timeout: Duration,
    pub statement_timeout: Duration,
    pub max_value_bytes: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            busy_timeout: Duration::from_secs(5),
            statement_timeout: Duration::from_secs(30),
            max_value_bytes: 64 * 1024 * 1024,
        }
    }
}

pub enum Args<'a> {
    Positional(&'a [Value]),
    Named(&'a [NamedArg]),
}

// Native commits run on a runtime that outlives individual host requests.
// The synchronous host already dispatches SQL work to blocking threads.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("tako-sql")
            .enable_all()
            .build()
            .expect("start Limebase runtime")
    });
    let _guard = RUNTIME.enter();
    futures_executor::block_on(future)
}

pub fn local_path(directory: &Path, name: &str) -> PathBuf {
    directory.join(format!("{name}.limebase"))
}

pub fn create(path: &Path) -> Result<(), String> {
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|e| e.to_string())?;
    create_with_key(path, key)
}

pub fn create_with_key(path: &Path, key: [u8; 32]) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let result = (|| -> anyhow::Result<()> {
        let mut options = File::options();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .write(true)
            .create_new(true)
            .open(path.join(".key"))?;
        file.write_all(&key)?;
        file.sync_all()?;
        block_on(Database::open(path.join("data"), key))?;
        File::open(path)?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(path);
        return Err(e.to_string());
    }
    Ok(())
}

// Limebase holds an exclusive directory lock. Share the primary across all
// streams, migrations and backups, without keeping paused databases alive.
#[derive(Default)]
struct Generation {
    database: Weak<Database>,
    failed: Arc<AtomicBool>,
}
type Primary = Mutex<Generation>;
static DATABASES: LazyLock<Mutex<HashMap<PathBuf, Arc<Primary>>>> = LazyLock::new(Default::default);

/// Open an existing Tako database with its stored key, sharing the live writer.
pub fn open(path: &Path) -> anyhow::Result<Arc<Database>> {
    open_primary(path, EngineConfig::default().busy_timeout).map(|(db, _)| db)
}

fn open_primary(
    path: &Path,
    timeout: Duration,
) -> anyhow::Result<(Arc<Database>, Arc<AtomicBool>)> {
    let path = path.canonicalize()?;
    let slot = {
        let mut handles = DATABASES.lock();
        if let Some(slot) = handles.get(&path) {
            slot.clone()
        } else {
            handles.retain(|_, slot| {
                Arc::strong_count(slot) > 1
                    || slot
                        .try_lock()
                        .is_none_or(|g| g.database.strong_count() > 0)
            });
            handles.entry(path.clone()).or_default().clone()
        }
    };
    let mut generation = slot.lock();
    if let Some(db) = generation.database.upgrade() {
        if generation.failed.load(Ordering::Acquire) {
            return Err(anyhow::Error::new(UncertainCommit));
        }
        return Ok((db, generation.failed.clone()));
    }
    let key = fs::read(path.join(".key"))?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid database key"))?;
    let directory = path.join("data");
    anyhow::ensure!(
        directory.join("main.db").is_file(),
        "missing Limebase database"
    );
    let start = Instant::now();
    let db = loop {
        match block_on(Database::open(&directory, key)) {
            Ok(db) => break Arc::new(db),
            Err(limebase::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // During a graceful upgrade the previous server can still own
                // the writer. Let workflow recovery retry without dropping routes.
                if start.elapsed() >= timeout {
                    return Err(limebase::sql::QueryError::WriterBusy.into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error.into()),
        }
    };
    generation.database = Arc::downgrade(&db);
    generation.failed = Arc::default();
    Ok((db, generation.failed.clone()))
}

/// Clear the database while retaining its key, identity and backup history.
pub fn reset(path: &Path) -> Result<(), String> {
    let db = open(path).map_err(|e| e.to_string())?;
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let key = fs::read(path.join(".key"))
        .map_err(|e| e.to_string())?
        .try_into()
        .map_err(|_| "invalid database key")?;
    block_on(async {
        drop(Database::open(temp.path(), key).await?);
        db.import(temp.path(), Some(key)).await
    })
    .map(drop)
    .map_err(|e| e.to_string())
}

/// Install a restored primary with all requests paused. Keep the displaced
/// directory so a failed install can be undone without rewriting the data.
pub fn restore(path: &Path, replacement: &Path, previous: &Path) -> Result<(), String> {
    fn swap(path: &Path, replacement: &Path, previous: &Path) -> anyhow::Result<()> {
        drop(open(replacement)?);
        if previous.try_exists()? {
            fs::remove_dir_all(previous)?;
        }
        // Place both generations under one parent, then switch them with
        // one filesystem operation. The live path always names a primary.
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let parent = File::open(path.parent().unwrap_or(Path::new(".")))?;
        fs::rename(replacement, previous)?;
        let exchange = || renameat_with(CWD, path, CWD, previous, RenameFlags::EXCHANGE);
        exchange()?;
        if let Err(error) = parent.sync_all() {
            // The caller reverts the backup holder on failure. Put the
            // corresponding primary back before releasing the pause.
            exchange().map_err(|rollback| {
                anyhow::anyhow!(
                    "failed to sync restored database ({error}) and undo the swap ({rollback})"
                )
            })?;
            parent.sync_all()?;
            return Err(error.into());
        }
        Ok(())
    }
    swap(path, replacement, previous).map_err(|e| e.to_string())
}

pub fn export(source: &Path, dest: &Path, busy: Duration) -> Result<(), String> {
    let (db, _) = open_primary(source, busy).map_err(|e| e.to_string())?;
    block_on(db.dump(dest)).map(drop).map_err(|e| e.to_string())
}

pub struct Connection {
    session: Session,
    engine: Engine,
    // Drop after the engine and session so the registry has a live owner
    // while either can access the underlying primary.
    _primary: Arc<Database>,
    failed: Arc<AtomicBool>,
    busy_timeout: Duration,
    dirty: bool,
    wrote: bool,
}

impl Connection {
    pub fn open(path: &Path, config: &EngineConfig) -> Result<Self, Error> {
        let (primary, failed) = open_primary(path, config.busy_timeout).map_err(map_error)?;
        let limits = QueryLimits {
            statement_timeout: config.statement_timeout,
            max_value_bytes: config.max_value_bytes,
            max_row_bytes: config.max_value_bytes,
            max_result_bytes: config.max_value_bytes,
        };
        let engine = Engine::new((*primary).clone().with_query_limits(limits));
        let mut session = Session::default();
        block_on(session.execute(&engine, hrana::Stmt::new("PRAGMA foreign_keys=ON", false)))
            .map_err(map_error)?;
        Ok(Self {
            session,
            engine,
            _primary: primary,
            failed,
            busy_timeout: config.busy_timeout,
            dirty: false,
            wrote: false,
        })
    }
    pub fn is_autocommit(&self) -> bool {
        self.session.autocommit()
    }
    pub fn unavailable(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
    pub fn take_wrote(&mut self) -> bool {
        std::mem::take(&mut self.wrote)
    }
    pub fn rollback(&mut self) {
        if self.unavailable() {
            return;
        }
        if !self.is_autocommit() {
            let _ = block_on(
                self.session
                    .execute(&self.engine, hrana::Stmt::new("ROLLBACK", false)),
            );
        }
    }
    pub fn execute(
        &mut self,
        sql: &str,
        args: &Args<'_>,
        want_rows: bool,
        budget: &mut Budget,
    ) -> Result<StmtResult, Error> {
        let started = Instant::now();
        let mut rows = Vec::new();
        let mut cols = Vec::new();
        let outcome = self.run(started, sql, args, want_rows, |event| match event {
            Event::Begin(columns) => {
                if !budget.charge(columns.encoded_size()) {
                    return Err(Error::new(
                        "RESPONSE_TOO_LARGE",
                        "the statement's columns exceed the response size limit",
                    ));
                }
                cols = columns.into_cols();
                Ok(())
            }
            Event::Row(row) => {
                if want_rows {
                    if !budget.charge(row.encoded_size()) {
                        return Err(Error::new(
                            "RESPONSE_TOO_LARGE",
                            "result exceeds the response size limit; use the cursor endpoint or LIMIT",
                        ));
                    }
                    rows.push(row.into_values()?);
                }
                Ok(())
            }
        })?;
        Ok(StmtResult {
            cols,
            rows,
            affected_row_count: outcome.affected,
            last_insert_rowid: outcome.last_insert_rowid,
            rows_read: outcome.rows,
            rows_written: outcome.affected,
            query_duration_ms: started.elapsed().as_secs_f64() * 1000.0,
        })
    }

    /// Executes a statement, passing its columns and then its rows to `sink`
    /// as they are produced. Returns `(affected_row_count, last_insert_rowid)`.
    pub fn execute_streaming(
        &mut self,
        sql: &str,
        args: &Args<'_>,
        sink: impl FnMut(Event<'_>) -> Result<(), Error>,
    ) -> Result<(u64, Option<i64>), Error> {
        let outcome = self.run(Instant::now(), sql, args, true, sink)?;
        Ok((outcome.affected, outcome.last_insert_rowid))
    }

    pub(crate) fn sequence_in_transaction(&mut self, sql: &str) -> Result<bool, Error> {
        self.script(sql, true, Instant::now())
    }

    pub fn sequence(&mut self, sql: &str) -> Result<(), Error> {
        self.script(sql, false, Instant::now()).map(|_| ())
    }

    fn script(&mut self, sql: &str, in_migration: bool, began: Instant) -> Result<bool, Error> {
        let mut parser = Parser::new(sql.as_bytes());
        let mut start = 0;
        while let Some(cmd) = parser.next_cmd().map_err(parse_error)? {
            if in_migration
                && matches!(
                    cmd.stmt(),
                    Stmt::Begin { .. }
                        | Stmt::Commit { .. }
                        | Stmt::Rollback { .. }
                        | Stmt::Savepoint { .. }
                        | Stmt::Release { .. }
                )
            {
                return Ok(false);
            }
            let end = parser.offset();
            self.run(
                began,
                &sql[start..end],
                &Args::Positional(&[]),
                false,
                |_| Ok(()),
            )?;
            start = end;
        }
        Ok(true)
    }

    fn remaining_limits(&self, began: Instant) -> Result<QueryLimits, Error> {
        let mut limits = self.engine.query_limits();
        if !limits.statement_timeout.is_zero() {
            // Zero disables the VM timeout. Never pass it for an expired deadline.
            limits.statement_timeout = limits.statement_timeout.saturating_sub(began.elapsed());
            if limits.statement_timeout.is_zero() {
                return Err(map_error(limebase::sql::QueryError::Timeout.into()));
            }
        }
        Ok(limits)
    }

    pub fn describe(&mut self, sql: &str, budget: &mut Budget) -> Result<DescribeResult, Error> {
        self.refuse_if_failed()?;
        let start = Instant::now();
        check_statement(sql)?;
        self.remaining_limits(start)?;
        let result =
            block_on(self.session.describe(&self.engine, sql.into())).map_err(map_error)?;
        let size: usize = result
            .cols
            .iter()
            .map(|col| col_size(Some(&col.name), col.decltype.as_deref()))
            .sum::<usize>()
            + result
                .params
                .iter()
                .map(|p| 18 + p.name.as_deref().map_or(4, escaped_len))
                .sum::<usize>();
        if !budget.charge(size) {
            return Err(Error::new(
                "RESPONSE_TOO_LARGE",
                "the statement's description exceeds the response size limit",
            ));
        }
        Ok(DescribeResult {
            cols: result
                .cols
                .into_iter()
                .map(|col| Col {
                    name: Some(col.name),
                    decltype: col.decltype,
                })
                .collect(),
            params: result
                .params
                .into_iter()
                .map(|p| DescribeParam {
                    name: p.name.filter(|s| !s.starts_with('?')),
                })
                .collect(),
            is_explain: result.is_explain,
            is_readonly: result.is_readonly,
        })
    }

    fn run(
        &mut self,
        began: Instant,
        sql: &str,
        args: &Args<'_>,
        want_rows: bool,
        sink: impl FnMut(Event<'_>) -> Result<(), Error>,
    ) -> Result<Outcome, Error> {
        self.refuse_if_failed()?;
        let started = Instant::now();
        let command = check_statement(sql)?;
        self.dirty |= matches!(command.stmt(), Stmt::Pragma {name, body:Some(_)} if name.name.as_str().eq_ignore_ascii_case("foreign_keys"));
        let writing_rows = matches!(
            command.stmt(),
            Stmt::Update(_) | Stmt::Insert { .. } | Stmt::Delete { .. }
        );
        let bind = || {
            let mut stmt = hrana::Stmt::new(sql, want_rows);
            match args {
                Args::Positional(values) => stmt.args = values.iter().map(to_hrana).collect(),
                Args::Named(values) => {
                    stmt.named_args = values
                        .iter()
                        .map(|arg| hrana::NamedArg {
                            name: arg.name.clone(),
                            value: to_hrana(&arg.value),
                        })
                        .collect()
                }
            }
            stmt
        };
        let mut output = Output {
            sink,
            writing_rows,
            truncated: false,
            began: false,
            rows: 0,
            error: None,
        };
        // Wait only before the first result and outside a transaction. Never
        // replay a client's transaction, a partial cursor or an uncertain commit.
        let autocommit = self.is_autocommit();
        let mut delay = Duration::from_millis(1);
        let result = loop {
            let stmt = bind();
            let limits = self.remaining_limits(began)?;
            // Apply the sequence's remaining time to this VM execution only.
            // Keep the session, transaction and engine caches across statements.
            let db = self.engine.db.clone().with_query_limits(limits);
            let original = std::mem::replace(&mut self.engine.db, db);
            let result = block_on(self.session.execute_to(&self.engine, stmt, &mut output));
            self.engine.db = original;
            let result = result.map_err(map_error);
            let committed = self.session.take_committed_receipt().is_some();
            self.wrote |= committed;
            // An ambiguous flush leaves every session on this native primary
            // unusable. Drain this generation and check the disk on reopen.
            if matches!(&result, Err(e) if e.is_uncertain_commit()) {
                self.failed.store(true, Ordering::Release);
                self.wrote = true;
                break result;
            }
            if !autocommit
                || committed
                || output.began
                || !self.is_autocommit()
                || !matches!(&result, Err(e) if e.code=="SQLITE_BUSY")
                || started.elapsed() >= self.busy_timeout
            {
                break result;
            }
            let mut wait = delay.min(self.busy_timeout.saturating_sub(started.elapsed()));
            let remaining = self.remaining_limits(began)?.statement_timeout;
            if !remaining.is_zero() {
                wait = wait.min(remaining);
            }
            std::thread::sleep(wait);
            delay = (delay * 2).min(Duration::from_millis(25));
        };
        if let Some(error) = output.error {
            if error.code == STOP {
                return Ok(Outcome {
                    rows: output.rows,
                    affected: 0,
                    last_insert_rowid: None,
                });
            }
            return Err(error);
        }
        let result = result?;
        if !output.began {
            (output.sink)(Event::Begin(PendingColumns(&result.cols)))?;
        }
        Ok(Outcome {
            rows: output.rows,
            affected: result.affected_row_count,
            last_insert_rowid: result.last_insert_rowid,
        })
    }

    fn refuse_if_failed(&self) -> Result<(), Error> {
        if self.failed.load(Ordering::Acquire) {
            return Err(Error::new(
                crate::proto::COMMIT_OUTCOME_UNKNOWN,
                UncertainCommit.to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("database is draining after an uncertain commit")]
struct UncertainCommit;

fn parse_error(e: impl std::fmt::Display) -> Error {
    Error::new("SQL_PARSE_ERROR", e.to_string())
}

fn check_statement(sql: &str) -> Result<Cmd, Error> {
    let mut parser = Parser::new(sql.as_bytes());
    let cmd = parser
        .next_cmd()
        .map_err(parse_error)?
        .ok_or_else(|| parse_error("empty SQL statement"))?;
    if parser.next_cmd().map_err(parse_error)?.is_some() {
        return Err(Error::new(
            "SQL_MANY_STATEMENTS",
            "expected a single SQL statement",
        ));
    }
    match cmd.stmt() {
        Stmt::Attach { .. } | Stmt::Detach { .. } | Stmt::Vacuum { .. } => {
            Err(Error::new("SQLITE_AUTH", "statement not allowed"))
        }
        _ => Ok(cmd),
    }
}

struct Output<F> {
    sink: F,
    writing_rows: bool,
    truncated: bool,
    began: bool,
    rows: u64,
    error: Option<Error>,
}

impl<F: FnMut(Event<'_>) -> Result<(), Error>> Output<F> {
    fn emit(&mut self, event: Event<'_>) -> anyhow::Result<()> {
        if self.truncated {
            return Ok(());
        }
        if let Err(err) = (self.sink)(event) {
            // STOP is successful truncation by an administrator. Let Limebase
            // finish RETURNING, since an error here would roll back the write.
            if self.writing_rows && err.code == STOP {
                self.truncated = true;
                return Ok(());
            }
            self.error = Some(err);
            anyhow::bail!("result consumer stopped");
        }
        Ok(())
    }
}
impl<F: FnMut(Event<'_>) -> Result<(), Error>> ResultRows for Output<F> {
    fn streams_rows(&self) -> bool {
        true
    }
    fn begin(&mut self, cols: &[hrana::Col]) -> anyhow::Result<()> {
        self.began = true;
        self.emit(Event::Begin(PendingColumns(cols)))
    }
    fn row(
        &mut self,
        row: hrana::Row,
        _: usize,
    ) -> impl Future<Output = anyhow::Result<()>> + Send {
        self.rows += 1;
        std::future::ready(self.emit(Event::Row(PendingRow(row.values))))
    }
}
pub(crate) const STOP: &str = "TAKO_STOP";

struct Outcome {
    rows: u64,
    affected: u64,
    last_insert_rowid: Option<i64>,
}

pub enum Event<'a> {
    Begin(PendingColumns<'a>),
    Row(PendingRow),
}

// Column names and declared types can be large. Borrow them until the
// consumer has reserved space for the response.
pub struct PendingColumns<'a>(&'a [hrana::Col]);

impl PendingColumns<'_> {
    pub fn encoded_size(&self) -> usize {
        self.0
            .iter()
            .map(|col| col_size(col.name.as_deref(), col.decltype.as_deref()))
            .sum()
    }
    pub fn into_cols(self) -> Vec<Col> {
        self.0
            .iter()
            .map(|col| Col {
                name: col.name.clone(),
                decltype: col.decltype.clone(),
            })
            .collect()
    }
}

// Keep Limebase's row intact while the consumer waits for buffer permits.
// Only copy text and blobs once the consumer has reserved the row's bytes.
pub struct PendingRow(Vec<hrana::Value>);

impl PendingRow {
    pub fn encoded_size(&self) -> usize {
        // Include the cursor entry wrapper and newline.
        24 + self.0.iter().map(value_size).sum::<usize>()
    }
    pub fn into_values(self) -> Result<Vec<Value>, Error> {
        self.0
            .into_iter()
            .map(|v| match v {
                hrana::Value::Null => Ok(Value::Null),
                hrana::Value::Integer { value } => Ok(Value::Integer(value)),
                hrana::Value::Float { value } => Ok(Value::Float(value)),
                hrana::Value::Text { value } => Ok(Value::Text(value.to_string())),
                hrana::Value::Blob { value } => Ok(Value::Blob(value.to_vec())),
                hrana::Value::None => Err(Error::new("SQLITE_ERROR", "missing value")),
            })
            .collect()
    }
}

fn to_hrana(value: &Value) -> hrana::Value {
    match value {
        Value::Null => hrana::Value::Null,
        Value::Integer(value) => hrana::Value::Integer { value: *value },
        Value::Float(value) => hrana::Value::Float { value: *value },
        Value::Text(value) => hrana::Value::Text {
            value: value.as_str().into(),
        },
        Value::Blob(value) => hrana::Value::Blob {
            value: value.clone().into(),
        },
    }
}

// Upper bound including the Hrana type tag, delimiters and comma.
fn value_size(value: &hrana::Value) -> usize {
    32 + match value {
        hrana::Value::Text { value } => escaped_len(value),
        hrana::Value::Blob { value } => value.len().div_ceil(3) * 4,
        _ => 24,
    }
}

fn map_error(err: anyhow::Error) -> Error {
    if err.downcast_ref::<UncertainCommit>().is_some() {
        return Error::new(crate::proto::COMMIT_OUTCOME_UNKNOWN, err.to_string());
    }
    let hrana::Error { message, code } = limebase::sql::hrana::sql_error(err);
    let mut error = Error::new(
        match code.as_str() {
            "SQL_ERROR" if message.contains("argument") => "ARGS_INVALID",
            "SQL_ERROR" if message.contains("unsupported by the Limebase") => "SQLITE_AUTH",
            "SQL_ERROR" => "SQLITE_ERROR",
            other => other,
        },
        message,
    );
    if code == "SQLITE_CONSTRAINT" {
        error.extended_code = ["UNIQUE", "NOT NULL", "FOREIGN KEY", "PRIMARY KEY", "CHECK"]
            .into_iter()
            .find(|kind| error.message.contains(kind))
            .map(|kind| format!("SQLITE_CONSTRAINT_{}", kind.replace(' ', "")));
    }
    error
}

#[cfg(test)]
mod tests;
