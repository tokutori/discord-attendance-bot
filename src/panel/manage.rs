use std::future::Future;

use sqlx::SqlitePool;
use thiserror::Error;

use super::store::{self, Location};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TransportError {
    #[error("panel message does not exist")]
    MissingMessage,
    #[error("panel request failed")]
    Failed,
}

/// One channel message as seen by the cleanup scan. Only the fields the
/// selection logic needs cross this boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageSummary {
    pub id: i64,
    pub author_id: i64,
    pub pinned: bool,
}

/// A narrow HTTP boundary, replaceable in tests. Only Discord's Unknown Message
/// error permits recreation; permissions, missing channels and timeouts do not.
pub trait Transport {
    fn update(
        &mut self,
        location: Location,
        enabled: bool,
    ) -> impl Future<Output = Result<(), TransportError>> + Send;
    fn create_disabled(
        &mut self,
        channel_id: i64,
    ) -> impl Future<Output = Result<i64, TransportError>> + Send;
    fn delete(
        &mut self,
        location: Location,
    ) -> impl Future<Output = Result<(), TransportError>> + Send;
    /// Returns up to `limit` messages with an ID below `before_message_id`,
    /// newest first. The default fails closed: a transport that cannot scan
    /// history must not let cleanup guess at message IDs. Implementations
    /// must return `Err` when history cannot be read (for example when the
    /// READ_MESSAGE_HISTORY permission is missing): an empty page is only
    /// legitimate at the start of a channel's history, and cleanup treats
    /// an empty page as a completed scan (#43).
    fn messages_before(
        &mut self,
        _channel_id: i64,
        _before_message_id: i64,
        _limit: u8,
    ) -> impl Future<Output = Result<Vec<MessageSummary>, TransportError>> + Send {
        async { Err(TransportError::Failed) }
    }
}

/// Discord snowflake IDs encode their creation time: the ID of the first
/// possible message at `timestamp` (Unix seconds) is the millisecond offset
/// from the Discord epoch shifted into the high bits. Messages with a smaller
/// ID were therefore created before `timestamp`. Returns `None` when the
/// timestamp predates the Discord epoch, so nothing can precede it.
pub fn snowflake_before(timestamp: i64) -> Option<i64> {
    const DISCORD_EPOCH_MILLIS: i64 = 1_420_070_400_000;
    let millis = timestamp.checked_mul(1_000)?;
    let offset = millis.checked_sub(DISCORD_EPOCH_MILLIS)?;
    if offset <= 0 {
        return None;
    }
    i64::try_from((offset as u64) << 22).ok()
}

/// Selects, from one scanned page, the messages cleanup may delete: authored
/// by this application and not pinned. Other users' and other bots' messages
/// are never selected.
pub fn deletable_bot_messages(
    messages: &[MessageSummary],
    application_id: i64,
) -> Vec<MessageSummary> {
    messages
        .iter()
        .copied()
        .filter(|message| message.author_id == application_id && !message.pinned)
        .collect()
}

#[derive(Debug, Error)]
pub enum ManagementError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
}

#[derive(Debug)]
pub struct Managed {
    pub location: Location,
    pub enabled: bool,
    pub old_disabled: bool,
    /// Whether the previous panel message is confirmed gone. `false` when
    /// a previous message remains in its channel, either disabled (its
    /// buttons reject clicks because it is no longer registered) or not.
    /// Cleanup uses this to distinguish "deleted" from "merely disabled":
    /// a message that remains is retried by a later cleanup instead of
    /// being treated as processed (#43).
    pub old_deleted: bool,
}

/// Caller serializes management requests with a management-only mutex.
/// No SQLite transaction spans a network request. Registration's commit is the
/// cutoff: clicks from the old location are rejected after that commit.
///
/// Failure and recovery semantics (#38): when activation of a replacement
/// panel fails, the registration is rolled back to the previous panel and
/// the new message is removed, so the previous panel keeps recording. When
/// a transport result is unknown (timeout after the request was sent), the
/// same rollback runs; a possibly-enabled orphan is deleted on a best-effort
/// basis and is never registered, so it cannot accept clicks. If the
/// rollback itself fails, the new message is NOT deleted — the database
/// may still point at it — and the database error is returned instead of
/// being mistaken for a successful recovery.
///
/// If a process stops mid-switch, startup recovery
/// ([`recover_registered_panel`]) re-enables the registered panel or
/// recreates its message; an administrator can still run
/// `/attendance panel` in the same channel to repair it manually
/// through this function.
///
/// When the panel moves to another channel, the cleanup watermark is
/// cleared at registration, before activation, so a stop mid-switch cannot
/// leave the previous channel's watermark behind (#43).
pub async fn install(
    pool: &SqlitePool,
    guild_id: i64,
    channel_id: i64,
    application_id: i64,
    transport: &mut impl Transport,
) -> Result<Managed, ManagementError> {
    let old = store::location(pool, guild_id).await?;
    if let Some(location) =
        old.filter(|p| p.channel_id == channel_id && p.application_id == application_id)
    {
        match transport.update(location, true).await {
            Ok(()) => {
                return Ok(Managed {
                    location,
                    enabled: true,
                    old_disabled: true,
                    old_deleted: true,
                });
            }
            Err(TransportError::MissingMessage) => (),
            Err(error) => return Err(error.into()),
        }
    }
    let message_id = transport.create_disabled(channel_id).await?;
    let location = Location {
        guild_id,
        channel_id,
        message_id,
        application_id,
    };
    if let Err(error) = store::register(pool, location).await {
        // An orphan remains disabled and unregistered even if cleanup also fails.
        let _ = transport.delete(location).await;
        return Err(error.into());
    }
    let previous = old.filter(|p| *p != location && p.application_id == application_id);
    if previous.is_some_and(|old| old.channel_id != channel_id) {
        // The watermark describes the previous channel's history; the new
        // channel needs one full scan first (#43). Clear it at registration,
        // before activation: a stop between activation and the clear would
        // otherwise leave the old channel's watermark behind and let the
        // next cleanup skip the new channel's old bot messages. If
        // activation then fails and the registration rolls back, the next
        // cleanup simply does one full scan of the old channel.
        store::clear_cleanup_watermark(pool, guild_id).await?;
    }
    match transport.update(location, true).await {
        Ok(()) => {
            let old_disabled = match previous {
                Some(old) => transport.update(old, false).await.is_ok(),
                None => true,
            };
            Ok(Managed {
                location,
                enabled: true,
                old_disabled,
                // The previous message is disabled, never deleted here.
                old_deleted: previous.is_none(),
            })
        }
        Err(error) => match previous {
            // Activation failed: hand the registration back to the previous
            // panel and remove the new message, so the previous panel keeps
            // working instead of both panels ending up unusable (#38).
            Some(old) => {
                if let Err(rollback) = store::register(pool, old).await {
                    // The registration may still point at the new panel, so
                    // deleting it could remove the registered panel. Surface
                    // the failure instead of reporting a recovery that did
                    // not happen (#38).
                    tracing::error!(
                        %rollback,
                        activation_error = %error,
                        "パネルの登録を旧パネルへ戻せなかった。新パネルは削除しない"
                    );
                    return Err(rollback.into());
                }
                let _ = transport.delete(location).await;
                Err(error.into())
            }
            // No previous panel to protect: stay registered but disabled and
            // report it, so a later retry can enable the same message.
            None => Ok(Managed {
                location,
                enabled: false,
                old_disabled: true,
                old_deleted: true,
            }),
        },
    }
}

/// The outcome of the startup recovery of a registered panel.
#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    /// No panel is registered for the guild.
    NoPanel,
    /// The registered panel message was re-enabled.
    Reenabled(Location),
    /// The registered message was gone; a replacement was created,
    /// registered, and enabled in the same channel.
    Recreated(Location),
    /// A replacement message was created and registered, but enabling
    /// it failed. It stays registered but disabled; recording through
    /// `/join` and `/exit` is unaffected, and a later recovery or
    /// `/attendance panel` retry can enable it.
    StillDisabled(Location),
    /// The registered panel belongs to a different application (the
    /// bot was replaced); it is left untouched.
    SkippedForeignPanel,
}

/// Verifies the registered panel at startup and repairs the states a
/// process stop mid-switch can leave behind (#63): a panel that was
/// registered but never enabled is enabled, and a registered message
/// that no longer exists is recreated in its channel. Callers log the
/// outcome and continue startup even when recovery fails, so a broken
/// panel never takes recording down with it.
pub async fn recover_registered_panel(
    pool: &SqlitePool,
    guild_id: i64,
    application_id: i64,
    transport: &mut impl Transport,
) -> Result<Recovery, ManagementError> {
    let Some(location) = store::location(pool, guild_id).await? else {
        return Ok(Recovery::NoPanel);
    };
    if location.application_id != application_id {
        return Ok(Recovery::SkippedForeignPanel);
    }
    match transport.update(location, true).await {
        Ok(()) => Ok(Recovery::Reenabled(location)),
        Err(TransportError::MissingMessage) => {
            let message_id = transport.create_disabled(location.channel_id).await?;
            let recreated = Location {
                message_id,
                ..location
            };
            if let Err(error) = store::register(pool, recreated).await {
                // An orphan remains disabled and unregistered even if
                // cleanup also fails.
                let _ = transport.delete(recreated).await;
                return Err(error.into());
            }
            match transport.update(recreated, true).await {
                Ok(()) => Ok(Recovery::Recreated(recreated)),
                Err(_) => Ok(Recovery::StillDisabled(recreated)),
            }
        }
        Err(error) => Err(error.into()),
    }
}

/// Moves the registered panel to the bottom of its own channel: a new panel
/// message is posted, registered and enabled, then the old message is
/// deleted. Registration's commit is the cutoff, so clicks on the old
/// message are rejected even while its deletion is still pending. When the
/// old message cannot be deleted it is disabled instead, and
/// `old_disabled` reports whether it was removed or disabled.
/// Caller serializes with the same management mutex as [`install`].
pub async fn relocate(
    pool: &SqlitePool,
    guild_id: i64,
    transport: &mut impl Transport,
) -> Result<Option<Managed>, ManagementError> {
    let Some(old) = store::location(pool, guild_id).await? else {
        return Ok(None);
    };
    let message_id = transport.create_disabled(old.channel_id).await?;
    let location = Location { message_id, ..old };
    if let Err(error) = store::register(pool, location).await {
        // An orphan remains disabled and unregistered even if cleanup also fails.
        let _ = transport.delete(location).await;
        return Err(error.into());
    }
    if let Err(error) = transport.update(location, true).await {
        // Activation failed: restore the old panel's registration and remove
        // the new message. The old panel is neither deleted nor disabled, so
        // recording from it keeps working (#38).
        if let Err(rollback) = store::register(pool, old).await {
            // The registration may still point at the new panel, so deleting
            // it could remove the registered panel. Surface the failure
            // instead of reporting a recovery that did not happen (#38).
            tracing::error!(
                %rollback,
                activation_error = %error,
                "パネルの登録を旧パネルへ戻せなかった。新パネルは削除しない"
            );
            return Err(rollback.into());
        }
        let _ = transport.delete(location).await;
        return Err(error.into());
    }
    // Deletion and deactivation are distinct outcomes (#43): a message that
    // could only be disabled still exists and is not confirmed gone.
    let (old_disabled, old_deleted) = match transport.delete(old).await {
        Ok(()) => (true, true),
        Err(_) => (transport.update(old, false).await.is_ok(), false),
    };
    Ok(Some(Managed {
        location,
        enabled: true,
        old_disabled,
        old_deleted,
    }))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cleanup {
    /// Non-panel bot messages deleted by this run.
    pub deleted: usize,
    /// Bot messages that could not be deleted (already gone counts as
    /// deleted). Includes a replaced panel whose old message could not be
    /// confirmed deleted; such a run does not advance the watermark, so
    /// the message is retried by the next cleanup (#43).
    pub failed: usize,
    /// Whether the registered panel itself predated the cutoff and was
    /// replaced with a fresh panel at the bottom of the channel.
    pub panel_replaced: bool,
    /// Whether replacing the panel failed. The registered panel is kept
    /// (and excluded from deletion) in that case, so recording keeps
    /// working and the next cleanup retries the replacement.
    pub panel_replace_failed: bool,
    /// Messages still tracked as blocked after this run (pinned, or
    /// deletion failed). They are stored by ID and rechecked
    /// individually by the next cleanup; the watermark advances past
    /// them instead of stalling on them.
    pub blocked: usize,
}

/// Deletes this application's messages in the panel channel that were
/// created before `cutoff_timestamp` (Unix seconds, normally the start of
/// the current local day). Pinned messages and every other author's
/// messages are kept. When the registered panel is among the deleted
/// messages it is replaced first, so a usable panel always remains.
/// Caller serializes with the same management mutex as [`install`].
pub async fn cleanup_old_bot_messages(
    pool: &SqlitePool,
    guild_id: i64,
    application_id: i64,
    cutoff_timestamp: i64,
    transport: &mut impl Transport,
) -> Result<Cleanup, ManagementError> {
    let mut cleanup = Cleanup::default();
    let Some(panel) = store::location(pool, guild_id).await? else {
        return Ok(cleanup);
    };
    let Some(boundary) = snowflake_before(cutoff_timestamp) else {
        return Ok(cleanup);
    };
    // The stored watermark is the boundary a previous cleanup fully
    // scanned: messages below it are known to hold no remaining targets
    // except the blocked ones rechecked above, so a normal run only
    // scans the newest day of history (#43). A scan error aborts the
    // run before anything is deleted, so an unprocessed range is never
    // skipped either.
    // Messages an earlier run could not finish with are rechecked one
    // by one before the scan. They are tracked by ID precisely so the
    // watermark below can advance past them: a pinned or undeletable
    // message must not stall the watermark and force every later run
    // to rescan the whole history (#43, #63).
    let mut blocked: std::collections::BTreeSet<i64> = store::cleanup_blocked_ids(pool, guild_id)
        .await?
        .into_iter()
        .collect();
    for id in blocked.clone() {
        if id == panel.message_id {
            // The registered panel is managed by the replacement logic
            // below, never by the blocked list.
            blocked.remove(&id);
            continue;
        }
        match recheck_blocked_message(transport, panel, id).await? {
            BlockedOutcome::Deleted => {
                blocked.remove(&id);
                cleanup.deleted += 1;
            }
            BlockedOutcome::Gone => {
                blocked.remove(&id);
            }
            BlockedOutcome::StillBlocked => {}
        }
    }
    let watermark = store::cleanup_watermark(pool, guild_id).await?;
    let mut cursor = boundary;
    // Collect every target before deleting anything: paging is driven by
    // message IDs, and deleting mid-scan could disturb the page sequence.
    let mut targets: Vec<MessageSummary> = Vec::new();
    // A pinned message of this application is never deleted, but it is
    // still a target once unpinned, so its ID joins the blocked list
    // instead of holding the watermark back (#63).
    let mut pinned_targets: Vec<i64> = Vec::new();
    loop {
        let page = transport
            .messages_before(panel.channel_id, cursor, 100)
            .await?;
        let Some(oldest) = page.iter().map(|message| message.id).min() else {
            break;
        };
        let full_page = page.len() >= 100;
        pinned_targets.extend(
            page.iter()
                .filter(|message| message.author_id == application_id && message.pinned)
                .map(|message| message.id),
        );
        targets.extend(deletable_bot_messages(&page, application_id));
        if !full_page || oldest >= cursor || watermark.is_some_and(|mark| oldest <= mark) {
            break;
        }
        cursor = oldest;
    }
    // Messages at or below the watermark were handled by an earlier run;
    // only strictly newer ones can still be targets. Messages that are
    // still blocked were already rechecked above.
    if let Some(mark) = watermark {
        targets.retain(|message| message.id > mark);
    }
    targets.retain(|message| !blocked.contains(&message.id));
    let panel_is_old = targets.iter().any(|message| message.id == panel.message_id);
    // The registered panel message is only ever removed by a successful
    // replacement; when replacement fails it stays registered and usable.
    let mut keep_panel_message = false;
    if panel_is_old {
        // Replace before deleting so the channel never loses its panel.
        // `relocate` deletes the old panel message itself.
        match relocate(pool, guild_id, transport).await {
            Ok(Some(managed)) => {
                cleanup.panel_replaced = true;
                keep_panel_message = true;
                if !managed.old_deleted {
                    // The old message still exists (at best disabled).
                    // Count it as an unconfirmed deletion and track it
                    // as blocked, so the next cleanup retries it by ID
                    // even though the watermark advances (#43, #63).
                    cleanup.failed += 1;
                    blocked.insert(panel.message_id);
                }
            }
            Ok(None) => {}
            Err(error) => {
                cleanup.panel_replace_failed = true;
                keep_panel_message = true;
                tracing::error!(%error, "パネルの置換に失敗したため、既存パネルを維持する");
            }
        }
    }
    for target in targets {
        if keep_panel_message && target.id == panel.message_id {
            continue;
        }
        let location = Location {
            message_id: target.id,
            ..panel
        };
        match transport.delete(location).await {
            Ok(()) | Err(TransportError::MissingMessage) => cleanup.deleted += 1,
            Err(_) => {
                cleanup.failed += 1;
                blocked.insert(target.id);
            }
        }
    }
    blocked.extend(pinned_targets);
    cleanup.blocked = blocked.len();
    // Persist the blocked list before advancing the watermark: if this
    // write fails, the watermark stays and the next run rescans the
    // range, so no blocked message can be lost track of.
    store::set_cleanup_blocked_ids(pool, guild_id, &blocked.into_iter().collect::<Vec<_>>())
        .await?;
    // The watermark advances even when some messages remain blocked —
    // they are tracked above — except when the panel replacement
    // itself failed: the registered panel message is below the new
    // boundary then, and only the scan range brings it back for a
    // retry (#63).
    if !cleanup.panel_replace_failed {
        store::set_cleanup_watermark(pool, guild_id, boundary).await?;
    }
    Ok(cleanup)
}

enum BlockedOutcome {
    /// Deleted by this recheck.
    Deleted,
    /// No longer in the channel (or no longer this application's).
    Gone,
    /// Still present and still not deletable (pinned, or deletion
    /// failed again).
    StillBlocked,
}

/// Rechecks one blocked message by ID. The message, if it still
/// exists, is the newest message below its own ID + 1, so a one-item
/// history read finds it without scanning the channel.
async fn recheck_blocked_message(
    transport: &mut impl Transport,
    panel: Location,
    message_id: i64,
) -> Result<BlockedOutcome, ManagementError> {
    let page = transport
        .messages_before(panel.channel_id, message_id + 1, 1)
        .await?;
    let Some(message) = page.iter().find(|message| message.id == message_id) else {
        return Ok(BlockedOutcome::Gone);
    };
    if message.author_id != panel.application_id {
        return Ok(BlockedOutcome::Gone);
    }
    if message.pinned {
        return Ok(BlockedOutcome::StillBlocked);
    }
    let location = Location {
        message_id,
        ..panel
    };
    match transport.delete(location).await {
        Ok(()) | Err(TransportError::MissingMessage) => Ok(BlockedOutcome::Deleted),
        Err(_) => Ok(BlockedOutcome::StillBlocked),
    }
}
