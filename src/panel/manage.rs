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
    /// history must not let cleanup guess at message IDs.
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
}

/// Caller serializes management requests with a management-only mutex.
/// No SQLite transaction spans a network request. Registration's commit is the
/// cutoff: clicks from the old location are rejected after that commit.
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
    let enabled = transport.update(location, true).await.is_ok();
    let old_disabled = match old.filter(|p| *p != location && p.application_id == application_id) {
        Some(old) => transport.update(old, false).await.is_ok(),
        None => true,
    };
    Ok(Managed {
        location,
        enabled,
        old_disabled,
    })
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
    let enabled = transport.update(location, true).await.is_ok();
    let old_disabled = match transport.delete(old).await {
        Ok(()) => true,
        Err(_) => transport.update(old, false).await.is_ok(),
    };
    Ok(Some(Managed {
        location,
        enabled,
        old_disabled,
    }))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cleanup {
    /// Non-panel bot messages deleted by this run.
    pub deleted: usize,
    /// Bot messages that could not be deleted (already gone counts as deleted).
    pub failed: usize,
    /// Whether the registered panel itself predated the cutoff and was
    /// replaced with a fresh panel at the bottom of the channel.
    pub panel_replaced: bool,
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
    let Some(mut cursor) = snowflake_before(cutoff_timestamp) else {
        return Ok(cleanup);
    };
    // Collect every target before deleting anything: paging is driven by
    // message IDs, and deleting mid-scan could disturb the page sequence.
    let mut targets: Vec<MessageSummary> = Vec::new();
    loop {
        let page = transport
            .messages_before(panel.channel_id, cursor, 100)
            .await?;
        let Some(oldest) = page.iter().map(|message| message.id).min() else {
            break;
        };
        let full_page = page.len() >= 100;
        targets.extend(deletable_bot_messages(&page, application_id));
        if !full_page || oldest >= cursor {
            break;
        }
        cursor = oldest;
    }
    let panel_is_old = targets.iter().any(|message| message.id == panel.message_id);
    if panel_is_old {
        // Replace before deleting so the channel never loses its panel.
        // `relocate` deletes the old panel message itself.
        if let Some(managed) = relocate(pool, guild_id, transport).await? {
            cleanup.panel_replaced = managed.old_disabled;
        }
    }
    for target in targets {
        if panel_is_old && target.id == panel.message_id {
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
    Ok(cleanup)
}
