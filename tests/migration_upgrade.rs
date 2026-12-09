//! Upgrades from every database state the folded 0001 produced (#48):
//! the original 0001, the school_year-only variant, and the final folded
//! variant must all reach the current schema with their data intact and
//! pass the same verification a fresh database passes.

use std::path::{Path, PathBuf};

use discord_attendance_bot::{maintenance, migrations};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

const MODIFIED_FINAL: &str = include_str!("fixtures/0001_modified_final.sql");
const SCHOOL_YEAR_ONLY: &str = include_str!("fixtures/0001_school_year_only.sql");
const ORIGINAL: &str = include_str!("../migrations/0001_initial_schema.sql");
const PROFILE_FIELDS: &str =
    include_str!("../migrations/0002_profile_fields_and_cleanup_watermark.sql");

async fn pool_for(path: &Path) -> SqlitePool {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap()
}

/// Builds a database exactly as a historical binary did: a migrations
/// directory whose only file is that era's variant of 0001.
async fn historical_database(dir: &Path, fixture_sql: &str) -> (SqlitePool, PathBuf) {
    let migrations_dir = dir.join("historical-migrations");
    std::fs::create_dir_all(&migrations_dir).unwrap();
    std::fs::write(migrations_dir.join("0001_initial_schema.sql"), fixture_sql).unwrap();
    let path = dir.join("attendance.db");
    let pool = pool_for(&path).await;
    sqlx::migrate::Migrator::new(migrations_dir)
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    (pool, path)
}

async fn insert_session(pool: &SqlitePool) {
    sqlx::query(
        "INSERT INTO attendance_sessions \
         (guild_id, user_id, display_name, started_at, ended_at, created_at, updated_at) \
         VALUES (1, 2, 'dummy', 10, 20, 10, 10)",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn assert_upgraded(pool: &SqlitePool, path: &Path) {
    // The ledger matches the embedded migration chain exactly.
    let ledger: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await
            .unwrap();
    let expected: Vec<(i64, bool, Vec<u8>)> = migrations::MIGRATOR
        .iter()
        .map(|migration| (migration.version, true, migration.checksum.to_vec()))
        .collect();
    assert_eq!(ledger, expected);
    // Attendance records survive the upgrade.
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attendance_sessions")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(sessions, 1);
    pool.close().await;
    // The upgraded database is indistinguishable from a fresh one.
    maintenance::verify_database(path).await.unwrap();
}

#[tokio::test]
async fn upgrade_from_original_0001_applies_0002_and_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, path) = historical_database(dir.path(), ORIGINAL).await;
    sqlx::query(
        "INSERT INTO attendance_user_profiles \
         (guild_id, user_id, real_name, created_at, updated_at) \
         VALUES (1, 2, '山田太郎', 10, 10)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attendance_panels (guild_id, channel_id, message_id, application_id) \
         VALUES (1, 10, 20, 30)",
    )
    .execute(&pool)
    .await
    .unwrap();
    insert_session(&pool).await;

    migrations::run(&pool).await.unwrap();

    let profile: (String, Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT real_name, school_year, department_course FROM attendance_user_profiles \
         WHERE guild_id = 1 AND user_id = 2",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(profile, ("山田太郎".to_string(), None, None));
    let watermark: Option<i64> =
        sqlx::query_scalar("SELECT cleanup_watermark FROM attendance_panels WHERE guild_id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(watermark, None);
    assert_upgraded(&pool, &path).await;
}

#[tokio::test]
async fn upgrade_from_school_year_only_0001_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, path) = historical_database(dir.path(), SCHOOL_YEAR_ONLY).await;
    sqlx::query(
        "INSERT INTO attendance_user_profiles \
         (guild_id, user_id, school_year, real_name, created_at, updated_at) \
         VALUES (1, 2, 3, '山田太郎', 10, 10)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attendance_panels (guild_id, channel_id, message_id, application_id) \
         VALUES (1, 10, 20, 30)",
    )
    .execute(&pool)
    .await
    .unwrap();
    insert_session(&pool).await;

    migrations::run(&pool).await.unwrap();

    let profile: (String, Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT real_name, school_year, department_course FROM attendance_user_profiles \
         WHERE guild_id = 1 AND user_id = 2",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(profile, ("山田太郎".to_string(), Some(3), None));
    let watermark: Option<i64> =
        sqlx::query_scalar("SELECT cleanup_watermark FROM attendance_panels WHERE guild_id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(watermark, None);
    assert_upgraded(&pool, &path).await;
}

#[tokio::test]
async fn upgrade_from_final_folded_0001_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, path) = historical_database(dir.path(), MODIFIED_FINAL).await;
    sqlx::query(
        "INSERT INTO attendance_user_profiles \
         (guild_id, user_id, school_year, department_course, real_name, created_at, updated_at) \
         VALUES (1, 2, 2, '機械科学コース', '山田太郎', 10, 10)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attendance_panels \
         (guild_id, channel_id, message_id, application_id, cleanup_watermark) \
         VALUES (1, 10, 20, 30, 12345)",
    )
    .execute(&pool)
    .await
    .unwrap();
    insert_session(&pool).await;

    migrations::run(&pool).await.unwrap();

    let profile: (String, Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT real_name, school_year, department_course FROM attendance_user_profiles \
         WHERE guild_id = 1 AND user_id = 2",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        profile,
        (
            "山田太郎".to_string(),
            Some(2),
            Some("機械科学コース".to_string())
        )
    );
    let watermark: Option<i64> =
        sqlx::query_scalar("SELECT cleanup_watermark FROM attendance_panels WHERE guild_id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(watermark, Some(12345));
    assert_upgraded(&pool, &path).await;
}

/// The repair must stay correct when the chain grows past the version
/// it aligns the ledger to (#51): a hypothetical 0003 that adds a
/// column to a repaired table has to apply normally after the repair,
/// not collide with a rebuild target that already contains it.
#[tokio::test]
async fn repair_with_a_future_migration_applies_it_afterwards() {
    let dir = tempfile::tempdir().unwrap();
    let future_dir = dir.path().join("future-migrations");
    std::fs::create_dir_all(&future_dir).unwrap();
    std::fs::write(future_dir.join("0001_initial_schema.sql"), ORIGINAL).unwrap();
    std::fs::write(
        future_dir.join("0002_profile_fields_and_cleanup_watermark.sql"),
        PROFILE_FIELDS,
    )
    .unwrap();
    std::fs::write(
        future_dir.join("0003_example.sql"),
        "ALTER TABLE attendance_user_profiles ADD COLUMN example TEXT;\n",
    )
    .unwrap();
    let future = sqlx::migrate::Migrator::new(future_dir).await.unwrap();

    let (pool, _path) = historical_database(dir.path(), MODIFIED_FINAL).await;
    sqlx::query(
        "INSERT INTO attendance_user_profiles \
         (guild_id, user_id, school_year, department_course, real_name, created_at, updated_at) \
         VALUES (1, 2, 2, '機械科学コース', '山田太郎', 10, 10)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attendance_panels \
         (guild_id, channel_id, message_id, application_id, cleanup_watermark) \
         VALUES (1, 10, 20, 30, 12345)",
    )
    .execute(&pool)
    .await
    .unwrap();
    insert_session(&pool).await;

    migrations::run_with(&pool, &future).await.unwrap();

    // The ledger matches the future chain, 0003 included.
    let ledger: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    let expected: Vec<(i64, bool, Vec<u8>)> = future
        .iter()
        .map(|migration| (migration.version, true, migration.checksum.to_vec()))
        .collect();
    assert_eq!(ledger, expected);
    // Data survives, and the column 0003 added exists and is empty.
    let profile: (String, Option<i64>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT real_name, school_year, department_course, example \
         FROM attendance_user_profiles WHERE guild_id = 1 AND user_id = 2",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        profile,
        (
            "山田太郎".to_string(),
            Some(2),
            Some("機械科学コース".to_string()),
            None
        )
    );
    let watermark: Option<i64> =
        sqlx::query_scalar("SELECT cleanup_watermark FROM attendance_panels WHERE guild_id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(watermark, Some(12345));
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attendance_sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sessions, 1);
}

/// Startup migration is serialized with BEGIN IMMEDIATE, so two
/// processes starting together both succeed instead of racing the
/// chain (#53).
#[tokio::test]
async fn concurrent_runs_on_a_folded_database_both_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, path) = historical_database(dir.path(), MODIFIED_FINAL).await;
    sqlx::query(
        "INSERT INTO attendance_user_profiles \
         (guild_id, user_id, school_year, department_course, real_name, created_at, updated_at) \
         VALUES (1, 2, 2, '機械科学コース', '山田太郎', 10, 10)",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let pool_a = pool_for(&path).await;
    let pool_b = pool_for(&path).await;
    let (a, b) = tokio::join!(migrations::run(&pool_a), migrations::run(&pool_b));
    a.unwrap();
    b.unwrap();
    pool_a.close().await;
    pool_b.close().await;
    maintenance::verify_database(&path).await.unwrap();
}

#[tokio::test]
async fn concurrent_runs_on_a_fresh_database_both_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attendance.db");
    let pool_a = pool_for(&path).await;
    let pool_b = pool_for(&path).await;
    let (a, b) = tokio::join!(migrations::run(&pool_a), migrations::run(&pool_b));
    a.unwrap();
    b.unwrap();
}

/// A database whose tables were created outside the migration chain
/// has no ledger; it is rejected with an explanation, not a raw
/// CREATE TABLE failure (#54).
#[tokio::test]
async fn tables_without_a_ledger_are_rejected_with_an_explanation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attendance.db");
    let pool = pool_for(&path).await;
    sqlx::raw_sql(ORIGINAL).execute(&pool).await.unwrap();
    let error = migrations::run(&pool).await.unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("no migration ledger"), "{message}");
}

/// A migration failure is reported once, without the repeated
/// database error the anyhow chain used to produce (#56).
#[tokio::test]
async fn migration_failure_is_reported_without_duplication() {
    let dir = tempfile::tempdir().unwrap();
    let broken_dir = dir.path().join("broken-migrations");
    std::fs::create_dir_all(&broken_dir).unwrap();
    std::fs::write(broken_dir.join("0001_initial_schema.sql"), ORIGINAL).unwrap();
    std::fs::write(
        broken_dir.join("0002_profile_fields_and_cleanup_watermark.sql"),
        PROFILE_FIELDS,
    )
    .unwrap();
    std::fs::write(
        broken_dir.join("0003_broken.sql"),
        "ALTER TABLE no_such_table ADD COLUMN example INTEGER;\n",
    )
    .unwrap();
    let broken = sqlx::migrate::Migrator::new(broken_dir).await.unwrap();
    let path = dir.path().join("attendance.db");
    let pool = pool_for(&path).await;
    let error = migrations::run_with(&pool, &broken).await.unwrap_err();
    let message = format!("{error:#}");
    assert_eq!(message.matches("no such table").count(), 1, "{message}");
}

#[tokio::test]
async fn fresh_database_initializes_and_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attendance.db");
    let pool = pool_for(&path).await;
    migrations::run(&pool).await.unwrap();
    insert_session(&pool).await;
    assert_upgraded(&pool, &path).await;
}
