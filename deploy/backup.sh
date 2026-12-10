#!/bin/sh
# Backs up the attendance database while the bots may be running.
#
# Uses the sqlite3 CLI's `.backup`, which takes a consistent snapshot
# of a live WAL database; a plain `cp` of the .db file is NOT safe
# while the core is writing. Requires the `sqlite3` command.
#
# Environment (all optional):
#   ATTENDANCE_DATA_DIR     data directory (default below)
#   ATTENDANCE_DB_FILE      database file name inside the data dir
#   ATTENDANCE_BACKUP_DIR   backup destination (default: <data>/backups)
#   ATTENDANCE_BACKUP_KEEP_DAYS  delete backups older than this (default 30)
set -eu

DATA_DIR="${ATTENDANCE_DATA_DIR:-/var/lib/discord-attendance-bot}"
DB_FILE="${ATTENDANCE_DB_FILE:-attendance.db}"
BACKUP_DIR="${ATTENDANCE_BACKUP_DIR:-$DATA_DIR/backups}"
KEEP_DAYS="${ATTENDANCE_BACKUP_KEEP_DAYS:-30}"

command -v sqlite3 >/dev/null 2>&1 || {
    echo "backup: sqlite3 command not found" >&2
    exit 1
}
[ -f "$DATA_DIR/$DB_FILE" ] || {
    echo "backup: database not found: $DATA_DIR/$DB_FILE" >&2
    exit 1
}

mkdir -p "$BACKUP_DIR"
STAMP="$(date +%Y%m%d-%H%M%S)"
DEST="$BACKUP_DIR/attendance-$STAMP.db"

# Write to a temporary name first so a failed backup is never
# mistaken for a complete one, then rename atomically.
sqlite3 "$DATA_DIR/$DB_FILE" ".backup '$DEST.tmp'"
mv "$DEST.tmp" "$DEST"
echo "backup: wrote $DEST"

find "$BACKUP_DIR" -name 'attendance-*.db' -type f -mtime +"$KEEP_DAYS" -delete
