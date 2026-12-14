//! Prepare Tako's runtime tables in a single transaction on the staged database.

use limebase::{Database, Error, Result, Transaction};
use turso_parser::{
    ast::{Cmd, Stmt},
    parser::Parser,
};

pub(super) async fn prepare_runtime_state(
    current: &Database,
    replacement: &Database,
) -> std::result::Result<(), String> {
    prepare(current, replacement)
        .await
        .map_err(|e| e.to_string())
}

// Turso loads the target from the SQL. A catalog's tbl_name column can
// disagree with the definition, so check the same parsed target here.
fn check_trigger(sql: &str) -> Result<()> {
    let mut parser = Parser::new(sql.as_bytes());
    let Some(Cmd::Stmt(Stmt::CreateTrigger { tbl_name, .. })) = parser
        .next_cmd()
        .map_err(|e| Error::Invalid(e.to_string()))?
    else {
        return Err(Error::Invalid("invalid trigger definition".into()));
    };
    if matches!(
        tbl_name.name.as_str().to_ascii_lowercase().as_str(),
        "tako_replay_apps"
            | "tako_workflow_meta"
            | "tako_workflow_schedule_releases"
            | "tako_workflow_schedules"
            | "tako_workflow_runs"
    ) {
        return Err(Error::Invalid(
            "remove triggers on Tako runtime tables before restoring this database".into(),
        ));
    }
    Ok(())
}

async fn has_columns(db: &Transaction, table: &str, columns: &[&str]) -> Result<bool> {
    let exists = db
        .run(
            "SELECT count(*) FROM main.sqlite_schema
             WHERE type = 'table' AND lower(name) = ?1
               AND upper(sql) NOT LIKE 'CREATE VIRTUAL TABLE%'",
            [table],
        )
        .await?;
    if exists.rows()[0].get::<i64>(0)? == 0 {
        return Ok(false);
    }
    let mut names = std::collections::HashSet::new();
    let mut rows = db
        .query("SELECT name FROM pragma_table_info(?1)", [table])
        .await?;
    while let Some(row) = rows.next().await? {
        names.insert(row.get::<String>(0)?.to_ascii_lowercase());
    }
    Ok(columns.iter().all(|name| names.contains(*name)))
}

async fn prepare(current: &Database, replacement: &Database) -> Result<()> {
    let live = current.begin().await?;
    let db = replacement.begin().await?;
    // Native transactions start with foreign keys off. Refuse triggers
    // which could intercept maintenance writes or alter application data.
    let mut triggers = db
        .query(
            "SELECT sql FROM main.sqlite_schema WHERE type = 'trigger'",
            (),
        )
        .await?;
    while let Some(row) = triggers.next().await? {
        check_trigger(&row.get::<String>(0)?)?;
    }
    drop(triggers);

    // Running releases only register schedules at startup. A restore or
    // reset must keep those registrations even if the copy predates them.
    let meta = live
        .run(
            "SELECT count(*) FROM main.sqlite_schema
             WHERE type = 'table' AND name = 'tako_workflow_meta'",
            (),
        )
        .await?;
    let workflow_store = meta.rows()[0].get::<i64>(0)? != 0;
    if workflow_store {
        tako_workflows::enqueue::keep_live_schedules(&live, &db).await?;
    }
    live.rollback().await?;

    // Cursors from the old timeline must resync.
    let replay = has_columns(&db, "tako_replay_apps", &["app", "epoch"]).await?;
    if replay {
        db.execute(
            "UPDATE main.tako_replay_apps SET epoch = lower(hex(randomblob(16)))",
            (),
        )
        .await?;
    }
    let workflows = has_columns(
        &db,
        "tako_workflow_runs",
        &[
            "status",
            "worker_id",
            "lease_until",
            "attempts",
            "max_attempts",
        ],
    )
    .await?;
    if workflows {
        // Revoke pre-restore leases. A run with attempts left is ready for
        // another claim. Otherwise the next reclaim ends it and wakes waiters.
        db.execute(
            "UPDATE main.tako_workflow_runs
             SET status = CASE WHEN attempts >= max_attempts THEN 'running' ELSE 'pending' END,
                 lease_until = CASE WHEN attempts >= max_attempts THEN 0 ELSE NULL END,
                 worker_id = NULL
             WHERE status = 'running'",
            (),
        )
        .await?;
    }
    if replay || workflows || workflow_store {
        if db
            .query("PRAGMA foreign_key_check", ())
            .await?
            .next()
            .await?
            .is_some()
        {
            return Err(Error::Invalid(
                "foreign key check failed after preparing runtime tables".into(),
            ));
        }
        db.commit().await?;
    } else {
        db.rollback().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn databases(dir: &tempfile::TempDir, setup: &[&str]) -> Result<(Database, Database)> {
        let current = Database::open_local(dir.path().join("live"), [1; 32]).await?;
        let staged = Database::open_local(dir.path().join("staged"), [2; 32]).await?;
        let tx = staged.begin().await?;
        for sql in setup {
            tx.execute(sql, ()).await?;
        }
        tx.commit().await?;
        Ok((current, staged))
    }

    #[tokio::test]
    async fn restore_rejects_triggers_on_runtime_tables_before_they_can_run() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (current, replacement) = databases(
            &dir,
            &[
                "CREATE TABLE tako_replay_apps (app TEXT, epoch TEXT)",
                "INSERT INTO tako_replay_apps VALUES ('shop', 'old')",
                "CREATE TRIGGER intercept AFTER UPDATE ON [TaKo_Replay_Apps]
             BEGIN DELETE FROM tako_replay_apps; END",
            ],
        )
        .await?;
        let error = prepare_runtime_state(&current, &replacement)
            .await
            .unwrap_err();
        assert!(error.contains("triggers on Tako runtime tables"), "{error}");
        let mut rows = replacement
            .query("SELECT epoch FROM tako_replay_apps", ())
            .await?;
        assert_eq!(rows.next().await?.unwrap().get::<String>(0)?, "old");
        Ok(())
    }

    #[tokio::test]
    async fn restore_rolls_back_on_a_broken_reference_without_firing_cascades() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (current, replacement) = databases(&dir, &[
            "CREATE TABLE tako_replay_apps (app TEXT, epoch TEXT PRIMARY KEY)",
            "INSERT INTO tako_replay_apps VALUES ('shop', 'old')",
            "CREATE TABLE app_history (epoch TEXT REFERENCES tako_replay_apps(epoch) ON UPDATE CASCADE)",
            "INSERT INTO app_history VALUES ('old')",
            "CREATE TABLE audit (epoch TEXT)",
            "CREATE TRIGGER record_history AFTER UPDATE ON app_history
             BEGIN INSERT INTO audit VALUES (NEW.epoch); END",
        ]).await?;
        let error = prepare_runtime_state(&current, &replacement)
            .await
            .unwrap_err();
        assert!(error.contains("foreign key check failed"), "{error}");
        let mut rows = replacement
            .query("SELECT epoch FROM tako_replay_apps", ())
            .await?;
        assert_eq!(rows.next().await?.unwrap().get::<String>(0)?, "old");
        let mut audit = replacement.query("SELECT epoch FROM audit", ()).await?;
        assert!(audit.next().await?.is_none());
        Ok(())
    }
}
