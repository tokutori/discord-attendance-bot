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
/// Recovery after a process stops mid-switch is manual: startup does not
/// re-run installation. An administrator runs `/attendance panel` in the
/// same channel, which re-enables the registered panel through this
/// function, or recreates it when Discord reports the message as missing.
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
    // scanned: messages below it are known to hold no remaining targets,
    // so a normal run only scans the newest day of history (#43). The
    // watermark advances only after a complete scan with no failed
    // deletion, so an interrupted or partially failed run rescans the
    // same range next time and no target is permanently skipped. A scan
    // error aborts the run before anything is deleted, so an unprocessed
    // range is never skipped either.
    let watermark = store::cleanup_watermark(pool, guild_id).await?;
    let mut cursor = boundary;
    // Collect every target before deleting anything: paging is driven by
    // message IDs, and deleting mid-scan could disturb the page sequence.
    let mut targets: Vec<MessageSummary> = Vec::new();
    // A pinned message of this application is never deleted, but it is
    // still a target once unpinned. While one remains in the scanned
    // range the watermark must not advance past it, or a later unpin
    // would leave it permanently out of scan range (#43).
    let mut pinned_target_remains = false;
    loop {
        let page = transport
            .messages_before(panel.channel_id, cursor, 100)
            .await?;
        let Some(oldest) = page.iter().map(|message| message.id).min() else {
            break;
        };
        let full_page = page.len() >= 100;
        pinned_target_remains |= page
            .iter()
            .any(|message| message.author_id == application_id && message.pinned);
        targets.extend(deletable_bot_messages(&page, application_id));
        if !full_page || oldest >= cursor || watermark.is_some_and(|mark| oldest <= mark) {
            break;
        }
        cursor = oldest;
    }
    // Messages at or below the watermark were handled by an earlier run;
    // only strictly newer ones can still be targets.
    if let Some(mark) = watermark {
        targets.retain(|message| message.id > mark);
    }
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
                    // Count it as an unconfirmed deletion so the watermark
                    // does not advance and the next cleanup retries it
                    // as an ordinary target (#43).
                    cleanup.failed += 1;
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
            Err(_) => cleanup.failed += 1,
        }
    }
    if cleanup.failed == 0 && !cleanup.panel_replace_failed && !pinned_target_remains {
        store::set_cleanup_watermark(pool, guild_id, boundary).await?;
    }
    Ok(cleanup)
}
