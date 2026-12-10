//! Schema migrations and the one-time repair for databases that applied
//! a development variant of the initial migration (#48).
//!
//! During development, new columns were folded into
//! `0001_initial_schema.sql` (school_year in #28, department_course in
//! #33, cleanup_watermark in #43). sqlx validates the checksum of every
//! applied migration, so a database created with the original 0001
//! refused to start once 0001 changed, and a database created with a
//! folded 0001 breaks the same way now that 0001 is frozen again.
//!
//! The rules from here on:
//! - an applied migration file is never modified again;
//! - schema changes ship as new numbered migration files (0002 covers
//!   the folded columns for databases on the original 0001);
//! - a database whose version-1 checksum differs from the frozen 0001
//!   applied one of the folded variants. Its schema is already at or
//!   past 0002 for the two affected tables, so [`run`] rebuilds those
//!   tables into the exact shape the migration chain produces, keeps
//!   every row, and aligns the migration ledger before sqlx validates
//!   it. No other database state takes the repair path.
//! - the repair fires only for the known folded variants listed in
//!   [`KNOWN_FOLDED_VARIANTS`], and only after the affected tables are
//!   verified to match that variant's schema exactly. An unknown
//!   checksum or an unexpected schema stops startup without changing
//!   the database, because rebuilding by shared columns alone would
//!   silently drop data the canonical schema does not know (#59).
//!   The repair also verifies row counts, integrity, and foreign keys
//!   inside its transaction, so a failed check rolls everything back.
//! - the repair aligns the ledger only up to [`REPAIR_TARGET_VERSION`],
//!   so its rebuild target is built from the migrations up to that
//!   version alone. Later migrations must still apply normally after
//!   the repair; building the target from the whole chain would give
//!   the rebuilt tables columns a later migration then tries to add
//!   again (#51).
//! - the whole startup migration runs under one `BEGIN IMMEDIATE`
//!   transaction, because sqlx's SQLite migrator takes no lock of its
//!   own and concurrent starters would otherwise race the chain
//!   (#53). A database that has application tables but no migration
//!   ledger was not initialized by this application and is rejected
//!   with an explanation instead of a raw CREATE TABLE failure (#54).

use anyhow::Context as _;
use sha2::{Digest as _, Sha384};
use sqlx::migrate::Migrator;
use sqlx::{Connection as _, Sqlite, SqliteConnection, SqlitePool, Transaction};

pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The newest migration the folded-0001 repair accounts for: the
/// rebuilt tables already contain everything up to this version, so
/// the repair records it as applied instead of running it.
const REPAIR_TARGET_VERSION: i64 = 2;

/// Tables whose definitions the folded 0001 variants changed.
const REPAIRED_TABLES: [&str; 2] = ["attendance_user_profiles", "attendance_panels"];

/// One development variant of 0001 that folded later columns into the
/// initial schema. The repair accepts exactly these variants: a
/// database is recognized by the SHA-384 of the SQL it applied, which
/// is the checksum sqlx records in the migration ledger.
struct FoldedVariant {
    label: &'static str,
    sql: &'static str,
}

/// The folded variants of 0001 that actually shipped during
/// development (#48). The texts are the historical files themselves,
/// so a database whose ledger checksum matches none of them applied
/// something this repair does not know and is refused (#59).
const KNOWN_FOLDED_VARIANTS: [FoldedVariant; 3] = [
    FoldedVariant {
        label: "school_year folded into 0001 (#28)",
        sql: include_str!("migration_variants/0001_school_year_only.sql"),
    },
    FoldedVariant {
        label: "school_year and department_course folded into 0001 (#28, #33)",
        sql: include_str!("migration_variants/0001_school_year_and_department.sql"),
    },
    FoldedVariant {
        label: "final folded 0001 (#28, #33, #43)",
        sql: include_str!("migration_variants/0001_modified_final.sql"),
    },
];

/// The checksum sqlx records for a migration text: SHA-384 of its
/// bytes.
fn migration_checksum(sql: &str) -> Vec<u8> {
    Sha384::digest(sql.as_bytes()).to_vec()
}

/// Runs every pending migration, repairing a folded-0001 database first
/// so sqlx's checksum validation sees the frozen ledger.
pub async fn run(pool: &SqlitePool) -> anyhow::Result<()> {
    run_with(pool, &MIGRATOR).await
}

/// [`run`] with an explicit migration chain. Production always passes
/// the embedded [`MIGRATOR`]; tests pass chains that add hypothetical
/// future migrations to prove the repair stays correct as the chain
/// grows (#51).
pub async fn run_with(pool: &SqlitePool, migrator: &Migrator) -> anyhow::Result<()> {
    let mut connection = pool
        .acquire()
        .await
        .context("failed to acquire a migration connection")?;
    // Both pragmas are per connection and cannot change inside a
    // transaction, so they are set before the serialized section: a
    // generous busy timeout lets a concurrent starter wait for the
    // lock below, and the repair swaps table definitions, which is
    // done with foreign-key enforcement off (the two rebuilt tables
    // are neither parents nor children of any foreign key). The
    // previous values are restored afterwards: the connection returns
    // to the pool, and leaving migration-only settings behind would
    // change how later work on it behaves (#59).
    let prior_busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
        .fetch_one(&mut *connection)
        .await?;
    let prior_foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *connection)
        .await?;
    sqlx::query("PRAGMA busy_timeout = 30000")
        .execute(&mut *connection)
        .await?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await?;
    let result = run_serialized(&mut connection, migrator).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA busy_timeout = {prior_busy_timeout}"
    )))
    .execute(&mut *connection)
    .await
    .ok();
    sqlx::query(if prior_foreign_keys == 1 {
        "PRAGMA foreign_keys = ON"
    } else {
        "PRAGMA foreign_keys = OFF"
    })
    .execute(&mut *connection)
    .await
    .ok();
    result
}

/// Runs the repair check and the migration chain under one
/// `BEGIN IMMEDIATE` transaction. sqlx's SQLite migrator takes no
/// lock of its own, so without this, two processes starting together
/// race the chain and one fails on objects the other just created
/// (#53). Holding the write lock from the start serializes starters:
/// the second waits on busy timeout, then sees the finished ledger.
async fn run_serialized(
    connection: &mut SqliteConnection,
    migrator: &Migrator,
) -> anyhow::Result<()> {
    let mut tx = connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .context("failed to start the migration transaction")?;
    let result = run_in_transaction(&mut tx, migrator).await;
    match result {
        Ok(()) => {
            tx.commit()
                .await
                .context("failed to commit the migration transaction")?;
            Ok(())
        }
        Err(error) => {
            tx.rollback().await.ok();
            Err(error)
        }
    }
}

async fn run_in_transaction(
    tx: &mut Transaction<'_, Sqlite>,
    migrator: &Migrator,
) -> anyhow::Result<()> {
    repair_folded_initial_schema(tx, migrator).await?;
    migrator
        .run(&mut *tx)
        .await
        .map_err(flatten_migrate_error)?;
    Ok(())
}

/// Reports a migration failure as a single message. The migrate
/// error's own display already embeds the database error, so keeping
/// the anyhow source chain as well would print it repeatedly (#56).
fn flatten_migrate_error(error: sqlx::migrate::MigrateError) -> anyhow::Error {
    anyhow::anyhow!("database migration failed: {error}")
}

async fn repair_folded_initial_schema(
    tx: &mut Transaction<'_, Sqlite>,
    migrator: &Migrator,
) -> anyhow::Result<()> {
    let ledger_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations')",
    )
    .fetch_one(&mut **tx)
    .await?;
    if !ledger_exists {
        // A database with application tables but no ledger was not
        // initialized through this migration chain; running the chain
        // anyway would only fail on the first CREATE TABLE. Refuse
        // with the actual state instead (#54).
        let app_tables_exist: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name IN \
             ('attendance_sessions', 'attendance_changes', 'attendance_user_profiles', \
              'attendance_panels', 'attendance_auto_end_events'))",
        )
        .fetch_one(&mut **tx)
        .await?;
        anyhow::ensure!(
            !app_tables_exist,
            "database contains attendance tables but no migration ledger (_sqlx_migrations); \
             it was not initialized by this application or its ledger was lost — \
             restore the database from a backup, or remove it and start from a new database"
        );
        return Ok(());
    }
    let applied: Option<(bool, Vec<u8>)> =
        sqlx::query_as("SELECT success, checksum FROM _sqlx_migrations WHERE version = 1")
            .fetch_optional(&mut **tx)
            .await?;
    let Some((success, checksum)) = applied else {
        return Ok(());
    };
    anyhow::ensure!(
        success,
        "migration 1 is recorded as failed; restore the database from a backup before retrying"
    );
    let initial = migrator
        .iter()
        .find(|migration| migration.version == 1)
        .context("migration 1 is missing from the migration chain")?;
    if checksum == initial.checksum.to_vec() {
        return Ok(());
    }
    // Only the folded variants that actually shipped may be repaired.
    // Anything else — a hand-edited schema, an unshipped development
    // build, corruption — is refused without changing the database:
    // guessing at an unknown schema could drop data the canonical
    // schema does not know (#59).
    let Some(variant) = KNOWN_FOLDED_VARIANTS
        .iter()
        .find(|variant| migration_checksum(variant.sql) == checksum)
    else {
        anyhow::bail!(
            "version 1 was applied from an unknown variant of the initial schema; \
             automatic repair covers only the known development variants, so startup \
             stops without changing the database — restore the database from a backup, \
             or inspect it with the attendance-maintenance command"
        );
    };
    validate_folded_variant_schema(tx, variant).await?;
    tracing::warn!(
        variant = variant.label,
        "version 1 was applied from a modified initial schema; rebuilding the affected tables and aligning the migration ledger (#48)"
    );
    let canonical = canonical_schema(migrator).await?;
    repair_in_transaction(tx, migrator, &canonical).await
}

/// Checks that the two repaired tables in the database match the
/// known variant's definitions exactly — stored table SQL and index
/// SQL alike. The checksum alone proves which file was applied, not
/// that the schema stayed untouched afterwards, and the rebuild must
/// not meet a schema it does not expect (#59).
async fn validate_folded_variant_schema(
    tx: &mut Transaction<'_, Sqlite>,
    variant: &FoldedVariant,
) -> anyhow::Result<()> {
    let mut memory = SqliteConnection::connect("sqlite::memory:")
        .await
        .context("failed to open the scratch schema database")?;
    sqlx::raw_sql(variant.sql)
        .execute(&mut memory)
        .await
        .context("failed to build the known variant schema")?;
    let expected = schema_objects(&mut memory).await?;
    memory.close().await.ok();
    let actual = schema_objects(tx).await?;
    anyhow::ensure!(
        actual == expected,
        "the schema of the repaired tables does not match the known variant ({}); \
         automatic repair stops without changing the database — restore the database \
         from a backup, or inspect it with the attendance-maintenance command",
        variant.label
    );
    Ok(())
}

/// The stored definitions of the repaired tables and their indexes,
/// in a stable order, for exact comparison.
async fn schema_objects(
    connection: &mut SqliteConnection,
) -> anyhow::Result<Vec<(String, String, String, String)>> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT type, name, tbl_name, sql FROM sqlite_master \
         WHERE sql IS NOT NULL AND tbl_name IN ('attendance_user_profiles', 'attendance_panels') \
         ORDER BY type, name",
    )
    .fetch_all(connection)
    .await?;
    Ok(rows)
}

async fn repair_in_transaction(
    connection: &mut SqliteConnection,
    migrator: &Migrator,
    canonical: &[CanonicalObject],
) -> anyhow::Result<()> {
    let mut tx = connection
        .begin()
        .await
        .context("failed to start the schema repair transaction")?;
    let counts_before = repaired_row_counts(&mut tx).await?;
    for table in REPAIRED_TABLES {
        rebuild_table(&mut tx, canonical, table).await?;
    }
    let initial = migrator
        .iter()
        .find(|migration| migration.version == 1)
        .context("migration 1 is missing from the migration chain")?;
    sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = 1")
        .bind(initial.checksum.to_vec())
        .execute(&mut *tx)
        .await?;
    // The rebuilt schema already includes everything the repair-target
    // migration adds, so it is recorded as applied instead of running
    // its ALTERs a second time.
    if let Some(migration) = migrator
        .iter()
        .find(|migration| migration.version == REPAIR_TARGET_VERSION)
    {
        let recorded: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = ?)")
                .bind(REPAIR_TARGET_VERSION)
                .fetch_one(&mut *tx)
                .await?;
        if !recorded {
            sqlx::query(
                "INSERT INTO _sqlx_migrations \
                 (version, description, installed_on, success, checksum, execution_time) \
                 VALUES (?, ?, CURRENT_TIMESTAMP, TRUE, ?, 0)",
            )
            .bind(migration.version)
            .bind(migration.description.as_ref())
            .bind(migration.checksum.to_vec())
            .execute(&mut *tx)
            .await?;
        }
    }
    // The repair must provably keep the data: the same row counts as
    // before the rebuild, a clean integrity check, and no foreign-key
    // violations. Any failure propagates, and the surrounding startup
    // transaction rolls the whole repair back (#59).
    let counts_after = repaired_row_counts(&mut tx).await?;
    anyhow::ensure!(
        counts_after == counts_before,
        "row counts changed during the schema repair ({counts_before:?} before, \
         {counts_after:?} after); rolling the repair back"
    );
    let integrity_failures: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_integrity_check() WHERE integrity_check <> 'ok'",
    )
    .fetch_one(&mut *tx)
    .await?;
    anyhow::ensure!(
        integrity_failures == 0,
        "integrity check failed after the schema repair; rolling the repair back"
    );
    let foreign_key_violations: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check()")
            .fetch_one(&mut *tx)
            .await?;
    anyhow::ensure!(
        foreign_key_violations == 0,
        "foreign key check failed after the schema repair; rolling the repair back"
    );
    tx.commit()
        .await
        .context("failed to commit the schema repair")?;
    Ok(())
}

/// Row counts of the repaired tables, in [`REPAIRED_TABLES`] order.
async fn repaired_row_counts(tx: &mut SqliteConnection) -> anyhow::Result<Vec<(String, i64)>> {
    let mut counts = Vec::new();
    for table in REPAIRED_TABLES {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&mut *tx)
                .await?;
        counts.push((table.to_string(), count));
    }
    Ok(counts)
}

struct CanonicalObject {
    kind: String,
    name: String,
    table: String,
    sql: String,
}

/// The schema the migration chain produces up to
/// [`REPAIR_TARGET_VERSION`], read from a scratch in-memory database so
/// the repair target can never drift from the migration files
/// themselves. Migrations past the target are excluded on purpose:
/// they run against the real database after the repair, so their
/// changes must not be part of the rebuild target (#51).
async fn canonical_schema(migrator: &Migrator) -> anyhow::Result<Vec<CanonicalObject>> {
    let mut memory = SqliteConnection::connect("sqlite::memory:")
        .await
        .context("failed to open the scratch schema database")?;
    let up_to_target = Migrator {
        migrations: migrator
            .iter()
            .filter(|migration| migration.version <= REPAIR_TARGET_VERSION)
            .cloned()
            .collect(),
        ignore_missing: migrator.ignore_missing,
        locking: migrator.locking,
        no_tx: migrator.no_tx,
        table_name: migrator.table_name.clone(),
        create_schemas: migrator.create_schemas.clone(),
    };
    up_to_target
        .run(&mut memory)
        .await
        .context("failed to build the canonical schema")?;
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT type, name, tbl_name, sql FROM sqlite_master \
         WHERE sql IS NOT NULL AND tbl_name IN ('attendance_user_profiles', 'attendance_panels') \
         ORDER BY type, name",
    )
    .fetch_all(&mut memory)
    .await?;
    memory.close().await.ok();
    Ok(rows
        .into_iter()
        .map(|(kind, name, table, sql)| CanonicalObject {
            kind,
            name,
            table,
            sql,
        })
        .collect())
}

async fn rebuild_table(
    tx: &mut SqliteConnection,
    canonical: &[CanonicalObject],
    table: &str,
) -> anyhow::Result<()> {
    let target = canonical
        .iter()
        .find(|object| object.kind == "table" && object.name == table)
        .with_context(|| format!("canonical schema has no table {table}"))?;
    let current: Option<String> =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(table)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(current) = current else {
        // The ledger claims 0001 ran, so a missing table means the
        // database is damaged in a way this repair does not guess at.
        anyhow::bail!("table {table} is missing although migration 1 is recorded as applied");
    };
    if current == target.sql {
        return Ok(());
    }
    // The statements below interpolate identifiers only: table names
    // come from REPAIRED_TABLES and sqlite_master, column names from
    // PRAGMA table_info of those tables, and index definitions from
    // sqlite_master. No user input reaches them, hence AssertSqlSafe.
    //
    // The old table is renamed out of the way and the replacement is
    // created under the final name: renaming a table INTO place would
    // make SQLite rewrite the stored definition with a quoted name,
    // which the backup verification compares byte for byte.
    let staging = format!("{table}__migration_old");
    let body = target
        .sql
        .split_once('(')
        .map(|(_, body)| body)
        .with_context(|| format!("canonical definition of {table} has no column list"))?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE {table} RENAME TO {staging}"
    )))
    .execute(&mut *tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TABLE {table} ({body}")))
        .execute(&mut *tx)
        .await?;
    let old_columns = column_names(tx, &staging).await?;
    let new_columns = column_names(tx, table).await?;
    // Every column of the old table must have a place in the new one.
    // Copying only the shared columns would silently discard the rest
    // (#59); the schema validation should already have ruled this
    // out, and this check keeps the rebuild itself honest.
    for column in &old_columns {
        anyhow::ensure!(
            new_columns.contains(column),
            "column {column} of table {table} has no counterpart in the canonical \
             definition; stopping instead of dropping its data"
        );
    }
    let shared: Vec<&str> = new_columns
        .iter()
        .map(String::as_str)
        .filter(|column| old_columns.iter().any(|old| old == column))
        .collect();
    anyhow::ensure!(
        !shared.is_empty(),
        "table {table} shares no columns with its canonical definition"
    );
    let columns = shared.join(", ");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} ({columns}) SELECT {columns} FROM {staging}"
    )))
    .execute(&mut *tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE {staging}")))
        .execute(&mut *tx)
        .await?;
    for object in canonical
        .iter()
        .filter(|object| object.kind == "index" && object.table == table)
    {
        sqlx::query(sqlx::AssertSqlSafe(object.sql.clone()))
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

async fn column_names(tx: &mut SqliteConnection, table: &str) -> anyhow::Result<Vec<String>> {
    let rows: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!("PRAGMA table_info({table})")))
            .fetch_all(&mut *tx)
            .await?;
    Ok(rows.into_iter().map(|row| row.1).collect())
}
