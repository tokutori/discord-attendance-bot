#!/bin/sh
# One-shot health summary for the Discord attendance bot (#72).
#
# Prints OK / WARN / NG lines for the indicators that can be checked
# without the Discord API, and exits non-zero if any NG is found.
# Indicators that are only recorded in the journal (recording
# failures, panel cleanup results, export failures) are NOT covered
# here; see docs/monitoring.md for the journal procedures.
#
# Nothing secret is printed: only unit states, file names, sizes,
# counts and timestamps.
#
# Environment (all optional):
#   ATTENDANCE_DATA_DIR        default /var/lib/discord-attendance-bot
#   ATTENDANCE_DB_FILE         default attendance.db
#   ATTENDANCE_BACKUP_DIR      default <data dir>/backups
#   ATTENDANCE_CORE_UNIT       default discord-attendance-core
#   ATTENDANCE_VIEW_UNIT       default discord-attendance-view
#   ATTENDANCE_BACKUP_TIMER    default discord-attendance-backup.timer
#   ATTENDANCE_DISK_WARN_PERCENT  free-space WARN threshold (default 20)
#   ATTENDANCE_DISK_NG_PERCENT    free-space NG threshold (default 10)
#   ATTENDANCE_BACKUP_MAX_AGE_HOURS  backup freshness WARN (default 48)
set -u

DATA_DIR="${ATTENDANCE_DATA_DIR:-/var/lib/discord-attendance-bot}"
DB_FILE="${ATTENDANCE_DB_FILE:-attendance.db}"
BACKUP_DIR="${ATTENDANCE_BACKUP_DIR:-$DATA_DIR/backups}"
CORE_UNIT="${ATTENDANCE_CORE_UNIT:-discord-attendance-core}"
VIEW_UNIT="${ATTENDANCE_VIEW_UNIT:-discord-attendance-view}"
BACKUP_TIMER="${ATTENDANCE_BACKUP_TIMER:-discord-attendance-backup.timer}"
DISK_WARN="${ATTENDANCE_DISK_WARN_PERCENT:-20}"
DISK_NG="${ATTENDANCE_DISK_NG_PERCENT:-10}"
BACKUP_MAX_AGE_HOURS="${ATTENDANCE_BACKUP_MAX_AGE_HOURS:-48}"

DB_PATH="$DATA_DIR/$DB_FILE"
NG=0

ok()   { echo "OK   $*"; }
warn() { echo "WARN $*"; }
ng()   { echo "NG   $*"; NG=1; }
info() { echo "INFO $*"; }

human() { # bytes -> human readable
    awk -v b="$1" 'BEGIN { split("B KiB MiB GiB TiB", u); i=1; while (b>=1024 && i<5) { b/=1024; i++ } printf "%.1f %s", b, u[i] }'
}

# --- systemd units ---------------------------------------------------
if command -v systemctl >/dev/null 2>&1; then
    # Core and view are reported separately: a dead core stops
    # recording, a dead view only stops presentation.
    for pair in "core:$CORE_UNIT" "view:$VIEW_UNIT"; do
        role="${pair%%:*}"; unit="${pair#*:}"
        state="$(systemctl is-active "$unit" 2>/dev/null || true)"
        if [ "$state" = "active" ]; then
            ok "$role unit $unit is active"
        else
            ng "$role unit $unit is $state"
        fi
    done
    timer_state="$(systemctl is-active "$BACKUP_TIMER" 2>/dev/null || true)"
    if [ "$timer_state" = "active" ]; then
        ok "timer $BACKUP_TIMER is active"
    else
        warn "timer $BACKUP_TIMER is $timer_state (backups may not be scheduled)"
    fi
else
    warn "systemctl not available; unit states skipped"
fi

# --- database files --------------------------------------------------
if [ -f "$DB_PATH" ]; then
    ok "database exists: $DB_PATH"
    for f in "$DB_PATH" "$DB_PATH-wal" "$DB_PATH-shm"; do
        if [ -f "$f" ]; then
            size="$(wc -c < "$f")"
            info "size $(basename "$f"): $(human "$size") ($size bytes)"
        fi
    done
else
    ng "database not found: $DB_PATH"
fi

# --- disk free space ---------------------------------------------------
if [ -d "$DATA_DIR" ] && command -v df >/dev/null 2>&1; then
    # Percent of free space on the filesystem holding the data dir.
    free_pct="$(df -P "$DATA_DIR" | awk 'NR==2 { gsub(/%/, "", $5); print 100 - $5 }')"
    if [ "$free_pct" -le "$DISK_NG" ]; then
        ng "disk free space is ${free_pct}% (NG threshold ${DISK_NG}%)"
    elif [ "$free_pct" -le "$DISK_WARN" ]; then
        warn "disk free space is ${free_pct}% (WARN threshold ${DISK_WARN}%)"
    else
        ok "disk free space is ${free_pct}%"
    fi
fi

# --- last backup -------------------------------------------------------
latest_backup="$(ls -t "$BACKUP_DIR"/attendance-*.db 2>/dev/null | head -n 1)"
if [ -n "$latest_backup" ]; then
    now="$(date +%s)"
    mtime="$(date -r "$latest_backup" +%s 2>/dev/null || stat -c %Y "$latest_backup")"
    age_hours=$(( (now - mtime) / 3600 ))
    if [ "$age_hours" -gt "$BACKUP_MAX_AGE_HOURS" ]; then
        warn "last backup is ${age_hours}h old: $(basename "$latest_backup")"
    else
        ok "last backup is ${age_hours}h old: $(basename "$latest_backup")"
    fi
else
    warn "no backup found in $BACKUP_DIR"
fi

# --- database contents (read-only) ------------------------------------
# A failed query is NG, never disguised as an empty result: a
# corrupt or schema-less database must not look like "no records
# yet". Missing sqlite3 only skips these checks (WARN), and a
# missing database file was already reported NG above.
# Sets QUERY_OUT on success. Not called in a command substitution,
# so that ng can set the script-wide NG flag.
query() { # label, sql
    label="$1"; sql="$2"
    QUERY_OUT="$(sqlite3 "file:$DB_PATH?mode=ro" "$sql" 2>&1)"
    status=$?
    if [ "$status" -ne 0 ]; then
        ng "database query failed ($label): $QUERY_OUT"
        return 1
    fi
}

if [ ! -f "$DB_PATH" ]; then
    warn "database contents not checked: database missing"
elif ! command -v sqlite3 >/dev/null 2>&1; then
    warn "sqlite3 not available; database content checks skipped"
else
    if query "last auto-end" \
        "SELECT COALESCE(MAX(applied_at), 0) FROM attendance_auto_end_events;"; then
        last_auto_end="$QUERY_OUT"
        if [ "$last_auto_end" != "0" ]; then
            info "last auto-end applied at (unix): $last_auto_end"
        else
            info "no auto-end event recorded yet"
        fi
    fi
    if query "last session update" \
        "SELECT COALESCE(MAX(updated_at), 0) FROM attendance_sessions;"; then
        last_record="$QUERY_OUT"
        if [ "$last_record" != "0" ]; then
            info "last session update at (unix): $last_record"
        else
            info "no session recorded yet"
        fi
    fi
    if query "open sessions" \
        "SELECT COUNT(*) FROM attendance_sessions WHERE ended_at IS NULL AND deleted_at IS NULL;"; then
        open_count="$QUERY_OUT"
        info "currently open sessions: $open_count"
    fi
fi

exit "$NG"
