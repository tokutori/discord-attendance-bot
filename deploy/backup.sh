#!/bin/sh
# Backs up the attendance database while the bots may be running.
#
# Delegates to attendance-maintenance, which takes a consistent
# snapshot of the live WAL database with VACUUM INTO, verifies it
# (schema, migration ledger, foreign keys, integrity) and refuses
# to overwrite an existing destination. A plain `cp` of the .db
# file is NOT safe while the core is writing, and a database
# without the application schema fails verification instead of
# producing a silently useless backup.
#
# The maintenance binary must come from the same release as the
# database schema: verification compares the migration ledger and
# schema against the binary's own migrations, so an older-schema
# database needs the matching older binary.
#
# Environment (all optional):
#   ATTENDANCE_DATA_DIR     data directory (default below)
#   ATTENDANCE_DB_FILE      database file name inside the data dir
#   ATTENDANCE_BACKUP_DIR   backup destination (default: <data>/backups)
#   ATTENDANCE_BACKUP_KEEP_DAYS  delete backups older than this (default 30)
#   ATTENDANCE_MAINTENANCE_BIN   attendance-maintenance path
set -eu
umask 077

DATA_DIR="${ATTENDANCE_DATA_DIR:-/var/lib/discord-attendance-bot}"
DB_FILE="${ATTENDANCE_DB_FILE:-attendance.db}"
BACKUP_DIR="${ATTENDANCE_BACKUP_DIR:-$DATA_DIR/backups}"
KEEP_DAYS="${ATTENDANCE_BACKUP_KEEP_DAYS:-30}"
MAINTENANCE_BIN="${ATTENDANCE_MAINTENANCE_BIN:-/opt/discord-attendance-bot/bin/attendance-maintenance}"

[ -x "$MAINTENANCE_BIN" ] || {
    echo "backup: maintenance binary not found or not executable: $MAINTENANCE_BIN" >&2
    exit 1
}
[ -f "$DATA_DIR/$DB_FILE" ] || {
    echo "backup: database not found: $DATA_DIR/$DB_FILE" >&2
    exit 1
}

mkdir -p "$BACKUP_DIR"
chmod 700 "$BACKUP_DIR"

# Unique destination per run: timestamp plus PID, so two runs in
# the same second (timer plus manual start) produce two backups
# instead of replacing each other. attendance-maintenance also
# refuses an existing destination, so a collision can never
# overwrite an earlier generation; on failure the existing
# backups are left untouched.
STAMP="$(date +%Y%m%d-%H%M%S)"
DEST="$BACKUP_DIR/attendance-$STAMP-$$.db"
"$MAINTENANCE_BIN" backup "$DATA_DIR/$DB_FILE" "$DEST"
echo "backup: wrote $DEST"

find "$BACKUP_DIR" -name 'attendance-*.db' -type f -mtime +"$KEEP_DAYS" -delete
