//! Prepare a workflow store before the server publishes a restored database.

use limebase::{Result, Transaction};

use super::schema_statements;

/// Ensure the staged database has the workflow tables, and keep the schedule
/// state of the live database. The caller owns both transactions and commits
/// the replacement only after all runtime state has been prepared.
///
/// Schedules belong to the running releases, which register them only when
/// they start. The revision counter cannot go back either, or a later deploy
/// could take a revision an app's running release already holds.
pub async fn keep_live_schedules(live: &Transaction, replacement: &Transaction) -> Result<()> {
    for sql in schema_statements() {
        replacement.execute(&sql, ()).await?;
    }
    let tables = live
        .run(
            "SELECT count(*) FROM main.sqlite_schema WHERE type = 'table' AND name IN
             ('tako_workflow_meta', 'tako_workflow_schedule_releases', 'tako_workflow_schedules')",
            (),
        )
        .await?;
    if tables.rows()[0].get::<i64>(0)? != 3 {
        return Ok(());
    }
    let revision = live
        .run(
            "SELECT MAX(
                 COALESCE((SELECT value FROM tako_workflow_meta WHERE name = 'schedule_revision'), 0),
                 COALESCE((SELECT MAX(revision) FROM tako_workflow_schedule_releases), 0))",
            (),
        )
        .await?;
    replacement
        .execute(
            "UPDATE tako_workflow_meta
             SET value = MAX(value, ?1,
                 COALESCE((SELECT MAX(revision) FROM tako_workflow_schedule_releases), 0))
             WHERE name = 'schedule_revision'",
            [revision.rows()[0].get::<i64>(0)?],
        )
        .await?;
    replacement
        .execute("DELETE FROM tako_workflow_schedule_releases", ())
        .await?;
    replacement
        .execute("DELETE FROM tako_workflow_schedules", ())
        .await?;
    let mut releases = live
        .query(
            "SELECT app, build, revision FROM tako_workflow_schedule_releases",
            (),
        )
        .await?;
    while let Some(row) = releases.next().await? {
        replacement.execute(
            "INSERT INTO tako_workflow_schedule_releases (app, build, revision) VALUES (?1, ?2, ?3)",
            (row.get::<String>(0)?, row.get::<String>(1)?, row.get::<i64>(2)?),
        ).await?;
    }
    drop(releases);
    let mut schedules = live
        .query(
            "SELECT app, name, cron, last_run_at, max_attempts FROM tako_workflow_schedules",
            (),
        )
        .await?;
    while let Some(row) = schedules.next().await? {
        replacement
            .execute(
                "INSERT INTO tako_workflow_schedules (app, name, cron, last_run_at, max_attempts)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                (
                    row.get::<String>(0)?,
                    row.get::<String>(1)?,
                    row.get::<String>(2)?,
                    row.get_value(3)?,
                    row.get_value(4)?,
                ),
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use limebase::Database;

    async fn store(dir: &tempfile::TempDir, name: &str, setup: &[&str]) -> Result<Database> {
        let db = Database::open_local(dir.path().join(name), [5; 32]).await?;
        let tx = db.begin().await?;
        for sql in schema_statements() {
            tx.execute(&sql, ()).await?;
        }
        for sql in setup {
            tx.execute(sql, ()).await?;
        }
        tx.commit().await?;
        Ok(db)
    }

    async fn copy(live: &Database, old: &Database) -> Result<()> {
        let tx = old.begin().await?;
        keep_live_schedules(&live.begin().await?, &tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn revision(db: &Database) -> Result<i64> {
        let mut rows = db
            .query(
                "SELECT value FROM tako_workflow_meta WHERE name = 'schedule_revision'",
                (),
            )
            .await?;
        Ok(rows.next().await?.unwrap().get(0)?)
    }

    #[tokio::test]
    async fn a_replacement_keeps_the_running_releases_schedules_and_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let live = store(&dir, "live", &[
            "UPDATE tako_workflow_meta SET value = 12 WHERE name = 'schedule_revision'",
            "INSERT INTO tako_workflow_schedule_releases VALUES ('shop', 'b2', 12)",
            "INSERT INTO tako_workflow_schedules VALUES ('shop', 'nightly', '0 3 * * *', 900, 2)",
        ]).await?;
        let old = store(&dir, "old", &[
            "UPDATE tako_workflow_meta SET value = 4 WHERE name = 'schedule_revision'",
            "INSERT INTO tako_workflow_schedule_releases VALUES ('shop', 'b1', 4)",
            "INSERT INTO tako_workflow_schedules VALUES ('shop', 'hourly', '0 * * * *', 100, NULL)",
        ]).await?;

        copy(&live, &old).await?;

        assert_eq!(revision(&old).await?, 12);
        let mut rows = old
            .query(
                "SELECT build, revision, name, last_run_at, max_attempts
             FROM tako_workflow_schedules JOIN tako_workflow_schedule_releases USING (app)
             WHERE app = 'shop'",
                (),
            )
            .await?;
        let row = rows.next().await?.unwrap();
        assert_eq!(row.get::<String>(0)?, "b2");
        assert_eq!(row.get::<i64>(1)?, 12);
        assert_eq!(row.get::<String>(2)?, "nightly");
        assert_eq!(row.get::<i64>(3)?, 900);
        assert_eq!(row.get::<i64>(4)?, 2);
        assert!(rows.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_copy_restores_the_previous_schedule_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let live = store(&dir, "live", &[
            "INSERT INTO tako_workflow_schedule_releases VALUES ('shop', 'b2', 12)",
            "INSERT INTO tako_workflow_schedules VALUES ('shop', 'nightly', '0 3 * * *', NULL, NULL)",
        ]).await?;
        let old = store(
            &dir,
            "old",
            &[
                "INSERT INTO tako_workflow_schedule_releases VALUES ('shop', 'b1', 4)",
                "ALTER TABLE tako_workflow_schedules DROP COLUMN max_attempts",
            ],
        )
        .await?;

        assert!(copy(&live, &old).await.is_err());
        assert_eq!(revision(&old).await?, 0);
        let mut rows = old
            .query(
                "SELECT build FROM tako_workflow_schedule_releases WHERE app = 'shop'",
                (),
            )
            .await?;
        assert_eq!(rows.next().await?.unwrap().get::<String>(0)?, "b1");
        Ok(())
    }

    #[tokio::test]
    async fn a_replacement_never_lowers_the_revision_counter() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let live = store(&dir, "live", &[]).await?;
        let newer = store(
            &dir,
            "newer",
            &["UPDATE tako_workflow_meta SET value = 30 WHERE name = 'schedule_revision'"],
        )
        .await?;
        copy(&live, &newer).await?;
        assert_eq!(revision(&newer).await?, 30);
        Ok(())
    }
}
