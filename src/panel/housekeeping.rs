//! Keeps the panel channel tidy: deletes this bot's previous-day messages
//! and keeps a fresh panel available afterwards.
//!
//! The cleanup runs once at startup (covering midnights missed while the
//! bot was stopped) and then at every local date boundary, mirroring the
//! automatic-end scheduler. Failures are logged and retried at the next
//! boundary; recording itself never depends on cleanup succeeding.

use std::{sync::Arc, time::Duration};

use poise::serenity_prelude as serenity;
use sqlx::SqlitePool;

use super::{discord, manage};

/// Start of the current local day as a Unix timestamp, using the same
/// calendar-boundary policy as the automatic-end scheduler.
fn today_start(now: chrono::DateTime<chrono::Utc>) -> anyhow::Result<i64> {
    let timezone = crate::time::display_timezone();
    let date = timezone
        .datetime(now.timestamp())
        .map_err(|_| anyhow::anyhow!("current time is outside the display timezone"))?
        .date_naive();
    crate::time::day_boundary_in(timezone, date)
}

/// Runs one cleanup pass for the registered panel, if any. The caller holds
/// no lock; this function serializes with panel installation and relocation
/// through `panel_management`.
pub async fn cleanup_once(
    ctx: &serenity::Context,
    database: &SqlitePool,
    guild_id: u64,
    application_id: u64,
    panel_management: &tokio::sync::Mutex<()>,
) {
    let guild = match i64::try_from(guild_id) {
        Ok(guild) => guild,
        Err(_) => return,
    };
    let application = match i64::try_from(application_id) {
        Ok(application) => application,
        Err(_) => return,
    };
    let cutoff = match today_start(chrono::Utc::now()) {
        Ok(cutoff) => cutoff,
        Err(error) => {
            tracing::error!(%error, guild_id, "failed to calculate panel cleanup boundary");
            return;
        }
    };
    let _guard = panel_management.lock().await;
    let mut transport = discord::DiscordTransport(ctx);
    match manage::cleanup_old_bot_messages(database, guild, application, cutoff, &mut transport)
        .await
    {
        Ok(cleanup)
            if cleanup.deleted > 0
                || cleanup.failed > 0
                || cleanup.blocked > 0
                || cleanup.panel_replaced
                || cleanup.panel_replace_failed =>
        {
            tracing::info!(
                guild_id,
                deleted = cleanup.deleted,
                failed = cleanup.failed,
                blocked = cleanup.blocked,
                panel_replaced = cleanup.panel_replaced,
                panel_replace_failed = cleanup.panel_replace_failed,
                "cleaned previous-day bot messages from the panel channel"
            );
        }
        Ok(_) => {}
        Err(error) => {
            tracing::error!(%error, guild_id, "panel channel cleanup failed");
        }
    }
}

/// Spawns the startup pass and the daily-boundary loop.
pub fn spawn_housekeeping(
    ctx: serenity::Context,
    database: SqlitePool,
    guild_id: u64,
    application_id: u64,
    panel_management: Arc<tokio::sync::Mutex<()>>,
) {
    tokio::spawn(async move {
        cleanup_once(&ctx, &database, guild_id, application_id, &panel_management).await;
        loop {
            let now = chrono::Utc::now();
            let seconds_until_midnight = match crate::time::next_midnight_timestamp(now) {
                Ok(next_midnight) => (next_midnight - now.timestamp()).max(1) as u64,
                Err(error) => {
                    tracing::error!(%error, "failed to calculate next panel cleanup time");
                    60
                }
            };
            tokio::time::sleep(Duration::from_secs(seconds_until_midnight)).await;
            cleanup_once(&ctx, &database, guild_id, application_id, &panel_management).await;
        }
    });
}
