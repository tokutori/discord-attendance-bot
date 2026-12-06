-- Profile fields and the panel cleanup watermark (#27, #28, #33, #43).
--
-- During development these were folded into 0001_initial_schema.sql,
-- which made every database created with the original 0001 fail sqlx's
-- checksum validation after an update (#48). Applied migrations are
-- never modified again: schema changes ship as new numbered files, and
-- 0001 stays frozen at its original content. Databases that already
-- applied a folded variant of 0001 are repaired at startup by
-- src/migrations.rs, which rebuilds the two affected tables into the
-- exact shape this migration produces and aligns the ledger.
ALTER TABLE attendance_user_profiles
    ADD COLUMN school_year INTEGER
    CHECK (school_year IS NULL OR school_year BETWEEN 1 AND 12);

ALTER TABLE attendance_user_profiles
    ADD COLUMN department_course TEXT
    CHECK (department_course IS NULL OR length(department_course) BETWEEN 1 AND 100);

-- Snowflake boundary up to which the daily cleanup has fully scanned
-- the channel; the next cleanup only scans newer history (#43).
ALTER TABLE attendance_panels
    ADD COLUMN cleanup_watermark INTEGER;
