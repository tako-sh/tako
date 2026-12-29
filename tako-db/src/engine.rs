//! Private SQLite engine for internal database fixtures and runtime queries.
//! App databases only use PostgreSQL, including in development.
use crate::proto::{Col, DescribeParam, DescribeResult, Error, NamedArg, StmtResult, Value};
use crate::response_budget::{Budget, col_size, escaped_len};
use rusqlite::{
    Batch, Connection as Sqlite,
    fallible_iterator::FallibleIterator,
    hooks::{AuthAction, AuthContext, Authorization},
    types::ValueRef,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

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
            .expect("start database runtime")
    });
    let _guard = RUNTIME.enter();
    futures_executor::block_on(future)
}

pub fn local_path(directory: &Path, name: &str) -> PathBuf {
    directory.join(format!("{name}.sqlite"))
}

pub fn create(path: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .create(path)
        .map_err(|e| e.to_string())?;
    let result = (|| -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        let db = Sqlite::open(path.join("runtime.db"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(path);
    }
    result.map_err(|e| e.to_string())
}
pub fn open(path: &Path) -> anyhow::Result<Sqlite> {
    let db = Sqlite::open_with_flags(
        path.join("runtime.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF")?;
    Ok(db)
}
pub fn reset(path: &Path) -> Result<(), String> {
    let mut dest = open(path).map_err(|e| e.to_string())?;
    let src = Sqlite::open_in_memory().map_err(|e| e.to_string())?;
    rusqlite::backup::Backup::new(&src, &mut dest)
        .and_then(|b| b.run_to_completion(128, Duration::from_millis(5), None::<fn(_)>))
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
    let db = open(source).map_err(|e| e.to_string())?;
    db.busy_timeout(busy).map_err(|e| e.to_string())?;
    let file = File::create_new(dest).map_err(|e| e.to_string())?;
    db.backup("main", dest, None::<fn(_)>)
        .map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}

pub struct Connection {
    inserting: Arc<AtomicBool>,
    db: Sqlite,
    timeout: Duration,
    dirty: bool,
    wrote: bool,
    pending: bool,
}
fn authorize(ctx: AuthContext<'_>) -> Authorization {
    use AuthAction::*;
    match ctx.action {
        Attach { .. }
        | Detach { .. }
        | CreateTempIndex { .. }
        | CreateTempTable { .. }
        | CreateTempTrigger { .. }
        | CreateTempView { .. }
        | CreateVtable { .. }
        | DropVtable { .. }
        | Unknown { .. } => Authorization::Deny,
        Pragma { pragma_name, .. }
            if !matches!(
                pragma_name.to_ascii_lowercase().as_str(),
                "user_version"
                    | "foreign_keys"
                    | "table_info"
                    | "table_xinfo"
                    | "index_list"
                    | "index_info"
                    | "foreign_key_check"
                    | "foreign_key_list"
                    | "schema_version"
                    | "integrity_check"
                    | "quick_check"
                    | "database_list"
            ) =>
        {
            Authorization::Deny
        }
        Function { function_name } if function_name.eq_ignore_ascii_case("load_extension") => {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }
}
fn map_error(e: rusqlite::Error) -> Error {
    use rusqlite::ErrorCode::*;
    let message = e.to_string();
    let code = match e.sqlite_error_code() {
        Some(DatabaseBusy | DatabaseLocked) => "SQLITE_BUSY",
        Some(OperationInterrupted) => "SQLITE_INTERRUPT",
        Some(AuthorizationForStatementDenied | PermissionDenied) => "SQLITE_AUTH",
        Some(TooBig) => "SQLITE_TOOBIG",
        Some(ConstraintViolation) => "SQLITE_CONSTRAINT",
        _ if message.contains("syntax error") || message.contains("incomplete input") => {
            "SQL_PARSE_ERROR"
        }
        _ => "SQLITE_ERROR",
    };
    let mut err = Error::new(code, message);
    if code == "SQLITE_CONSTRAINT" {
        err.extended_code = ["UNIQUE", "NOT NULL", "FOREIGN KEY", "PRIMARY KEY", "CHECK"]
            .into_iter()
            .find(|k| err.message.contains(k))
            .map(|k| format!("SQLITE_CONSTRAINT_{}", k.replace(' ', "")));
    }
    err
}
impl Connection {
    pub fn open(path: &Path, config: &EngineConfig) -> Result<Self, Error> {
        let mut db = open(path).map_err(|e| Error::new("SQLITE_CANTOPEN", e.to_string()))?;
        db.busy_timeout(config.busy_timeout).map_err(map_error)?;
        db.set_limit(
            rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH,
            config.max_value_bytes.min(i32::MAX as usize) as i32,
        )
        .map_err(map_error)?;
        let inserting = Arc::new(AtomicBool::new(false));
        let flag = inserting.clone();
        db.authorizer(Some(move |ctx: AuthContext<'_>| {
            if ctx.accessor.is_none() && matches!(ctx.action, AuthAction::Insert { .. }) {
                flag.store(true, Ordering::Relaxed);
            }
            authorize(ctx)
        }))
        .map_err(map_error)?;
        Ok(Self {
            inserting,
            db,
            timeout: config.statement_timeout,
            dirty: false,
            wrote: false,
            pending: false,
        })
    }
    pub fn is_autocommit(&self) -> bool {
        self.db.is_autocommit()
    }
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
    pub fn take_wrote(&mut self) -> bool {
        std::mem::take(&mut self.wrote)
    }
    pub fn rollback(&mut self) {
        if !self.is_autocommit() {
            let _ = self.db.execute_batch("ROLLBACK");
            self.pending = false;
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

    fn check_timeout(start: Instant, timeout: Duration) -> Result<(), Error> {
        if !timeout.is_zero() && start.elapsed() >= timeout {
            return Err(Error::new("SQLITE_INTERRUPT", "statement timed out"));
        }
        Ok(())
    }
    fn deadline(&mut self, start: Instant) -> Result<(), Error> {
        let timeout = self.timeout;
        if !timeout.is_zero() {
            if start.elapsed() >= timeout {
                return Err(Error::new("SQLITE_INTERRUPT", "statement timed out"));
            }
            self.db
                .progress_handler(1000, Some(move || start.elapsed() >= timeout))
                .map_err(map_error)?;
        }
        Ok(())
    }
    fn script(&mut self, sql: &str, migration: bool, began: Instant) -> Result<bool, Error> {
        self.deadline(began)?;
        let mut batch = Batch::new(&self.db, sql);
        while let Some(mut stmt) = batch.next().map_err(map_error)? {
            Self::check_timeout(began, self.timeout)?;
            let op = command(stmt.expanded_sql().as_deref().unwrap_or(""));
            if migration
                && matches!(
                    op.as_str(),
                    "BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE"
                )
            {
                return Ok(false);
            }
            let written = !stmt.readonly();
            let mut rows = stmt.raw_query();
            while rows.next().map_err(map_error)?.is_some() {}
            track(
                &self.db,
                &op,
                written,
                &mut self.pending,
                &mut self.wrote,
                &mut self.dirty,
            );
        }
        Ok(true)
    }
    fn prepare<'a>(&'a self, sql: &str) -> Result<rusqlite::Statement<'a>, Error> {
        let mut batch = Batch::new(&self.db, sql);
        let stmt = batch
            .next()
            .map_err(map_error)?
            .ok_or_else(|| Error::new("SQL_PARSE_ERROR", "empty SQL statement"))?;
        if !matches!(batch.next(), Ok(None)) {
            return Err(Error::new(
                "SQL_MANY_STATEMENTS",
                "expected a single SQL statement",
            ));
        }
        Ok(stmt)
    }
    pub fn describe(&mut self, sql: &str, budget: &mut Budget) -> Result<DescribeResult, Error> {
        self.deadline(Instant::now())?;
        let stmt = self.prepare(sql)?;
        let cols = columns(&stmt);
        let params: Vec<_> = (1..=stmt.parameter_count())
            .map(|i| DescribeParam {
                name: stmt
                    .parameter_name(i)
                    .filter(|s| !s.starts_with('?'))
                    .map(str::to_owned),
            })
            .collect();
        if !budget.charge(
            PendingColumns(&cols).encoded_size()
                + params
                    .iter()
                    .map(|p| 18 + p.name.as_deref().map_or(4, escaped_len))
                    .sum::<usize>(),
        ) {
            return Err(Error::new(
                "RESPONSE_TOO_LARGE",
                "statement description exceeds budget",
            ));
        }
        Ok(DescribeResult {
            cols,
            params,
            is_explain: stmt.is_explain() != 0,
            is_readonly: stmt.readonly(),
        })
    }
    fn run(
        &mut self,
        began: Instant,
        sql: &str,
        args: &Args<'_>,
        want: bool,
        mut sink: impl FnMut(Event<'_>) -> Result<(), Error>,
    ) -> Result<Outcome, Error> {
        self.deadline(began)?;
        let op = command(sql);
        if op == "VACUUM" {
            return Err(Error::new("SQLITE_AUTH", "statement not allowed"));
        }
        self.inserting.store(false, Ordering::Relaxed);
        let mut stmt = self.prepare(sql)?;
        Self::check_timeout(began, self.timeout)?;
        let write = !stmt.readonly();
        bind(&mut stmt, args)?;
        let cols = columns(&stmt);
        sink(Event::Begin(PendingColumns(&cols)))?;
        let guard = write && !cols.is_empty() && op != "PRAGMA";
        if guard {
            self.db
                .execute_batch("SAVEPOINT tako_result")
                .map_err(map_error)?;
        }
        let mut count = 0;
        let result = (|| {
            let mut rows = stmt.raw_query();
            let mut truncated = false;
            while let Some(row) = rows.next().map_err(map_error)? {
                if want && !truncated {
                    let values = (0..cols.len())
                        .map(|i| row.get_ref(i).map_err(map_error))
                        .collect::<Result<Vec<_>, _>>()?;
                    if let Err(e) = sink(Event::Row(PendingRow(values))) {
                        if e.code != STOP {
                            return Err(e);
                        }
                        if !write {
                            break;
                        }
                        truncated = true;
                    } else {
                        count += 1
                    }
                }
            }
            Ok(())
        })();
        drop(stmt);
        if guard {
            if result.is_err() {
                let _ = self.db.execute_batch("ROLLBACK TO tako_result");
            }
            self.db
                .execute_batch("RELEASE tako_result")
                .map_err(map_error)?;
        }
        result?;
        track(
            &self.db,
            &op,
            write,
            &mut self.pending,
            &mut self.wrote,
            &mut self.dirty,
        );
        let insert = matches!(op.as_str(), "INSERT" | "REPLACE")
            || op == "WITH" && self.inserting.load(Ordering::Relaxed);
        let changed = if write
            && matches!(
                op.as_str(),
                "INSERT" | "REPLACE" | "UPDATE" | "DELETE" | "WITH"
            ) {
            self.db.changes()
        } else {
            0
        };
        Ok(Outcome {
            rows: count,
            affected: changed,
            last_insert_rowid: insert.then(|| self.db.last_insert_rowid()),
        })
    }
}
fn command(mut sql: &str) -> String {
    loop {
        sql = sql.trim_start_matches(|c: char| c.is_whitespace() || c == ';');
        if let Some(s) = sql.strip_prefix("--") {
            sql = s.split_once('\n').map_or("", |x| x.1);
        } else if let Some(s) = sql.strip_prefix("/*") {
            sql = s.split_once("*/").map_or("", |x| x.1);
        } else {
            break;
        }
    }
    sql.split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("")
        .to_ascii_uppercase()
}
fn track(
    db: &Sqlite,
    op: &str,
    write: bool,
    pending: &mut bool,
    wrote: &mut bool,
    dirty: &mut bool,
) {
    *dirty |= op == "PRAGMA"
        && !write
        && db
            .pragma_query_value(None, "foreign_keys", |row| row.get::<_, i64>(0))
            .ok()
            != Some(1);
    *pending |= write && op != "BEGIN";
    if db.is_autocommit() {
        *wrote |= *pending && op != "ROLLBACK";
        *pending = false;
    }
}
fn bind(stmt: &mut rusqlite::Statement<'_>, args: &Args<'_>) -> Result<(), Error> {
    let invalid = || Error::new("ARGS_INVALID", "invalid statement arguments");
    let count = stmt.parameter_count();
    if match args {
        Args::Positional(a) => a.len(),
        Args::Named(a) => a.len(),
    } != count
    {
        return Err(invalid());
    }
    for i in 1..=count {
        let v = match args {
            Args::Positional(a) => &a[i - 1],
            Args::Named(a) => {
                let name = stmt.parameter_name(i).ok_or_else(invalid)?;
                &a.iter()
                    .find(|a| {
                        a.name == name
                            || Some(a.name.as_str()) == name.strip_prefix([':', '@', '$'])
                    })
                    .ok_or_else(invalid)?
                    .value
            }
        };
        let v = match v {
            Value::Null => ValueRef::Null,
            Value::Integer(n) => ValueRef::Integer(*n),
            Value::Float(n) => ValueRef::Real(*n),
            Value::Text(s) => ValueRef::Text(s.as_bytes()),
            Value::Blob(b) => ValueRef::Blob(b),
        };
        stmt.raw_bind_parameter(i, v).map_err(map_error)?;
    }
    Ok(())
}
fn columns(stmt: &rusqlite::Statement<'_>) -> Vec<Col> {
    stmt.columns()
        .map(|c| Col {
            name: Some(c.name().into()),
            decltype: c.decl_type().map(str::to_string),
        })
        .collect()
}
pub(crate) const STOP: &str = "TAKO_STOP";
struct Outcome {
    rows: u64,
    affected: u64,
    last_insert_rowid: Option<i64>,
}

pub enum Event<'a> {
    Begin(PendingColumns<'a>),
    Row(PendingRow<'a>),
}

// Column names and declared types can be large. Borrow them until the
// consumer has reserved space for the response.
pub struct PendingColumns<'a>(&'a [Col]);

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

pub struct PendingRow<'a>(Vec<ValueRef<'a>>);
impl PendingRow<'_> {
    pub fn encoded_size(&self) -> usize {
        24 + self
            .0
            .iter()
            .map(|v| {
                32 + match v {
                    ValueRef::Text(b) => std::str::from_utf8(b).map_or(b.len() * 6, escaped_len),
                    ValueRef::Blob(b) => b.len().div_ceil(3) * 4,
                    _ => 24,
                }
            })
            .sum::<usize>()
    }
    pub fn into_values(self) -> Result<Vec<Value>, Error> {
        self.0
            .into_iter()
            .map(|v| {
                Ok(match v {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => Value::Integer(n),
                    ValueRef::Real(n) => Value::Float(n),
                    ValueRef::Text(b) => Value::Text(
                        std::str::from_utf8(b)
                            .map_err(|_| Error::new("SQLITE_ERROR", "invalid UTF-8"))?
                            .to_owned(),
                    ),
                    ValueRef::Blob(b) => Value::Blob(b.to_owned()),
                })
            })
            .collect()
    }
}
#[cfg(test)]
mod tests;
