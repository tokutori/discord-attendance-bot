mod discord;
pub mod housekeeping;
mod manage;
pub(crate) mod store;

use crate::{Context, Data, Error, presentation, repository};
use poise::{CreateReply, serenity_prelude as serenity};

/// 共用の活動記録パネルをこのチャンネルに設置・更新する。
#[poise::command(slash_command, guild_only)]
pub async fn panel(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    // Explicit boundary validation in addition to Poise's command metadata.
    let guild = ctx
        .guild_id()
        .filter(|g| g.get() == ctx.data().guild_id)
        .ok_or_else(|| anyhow::anyhow!("設定されたサーバーで実行してほしい"))?;
    let poise::Context::Application(application) = ctx else {
        anyhow::bail!("Slash Commandで実行してほしい");
    };
    discord::check_permissions(
        application
            .interaction
            .member
            .as_ref()
            .and_then(|m| m.permissions),
        application.interaction.app_permissions,
    )?;
    let channel = ctx
        .channel_id()
        .to_channel(ctx.serenity_context())
        .await?
        .guild()
        .ok_or_else(|| anyhow::anyhow!("サーバーのテキストチャンネルで実行してほしい"))?;
    anyhow::ensure!(
        channel.guild_id == guild
            && matches!(
                channel.kind,
                serenity::ChannelType::Text | serenity::ChannelType::News
            ),
        "サーバーのテキストチャンネルまたはアナウンスチャンネルで実行してほしい"
    );
    let _guard = ctx.data().panel_management.lock().await;
    let mut transport = discord::DiscordTransport(ctx.serenity_context());
    let result = manage::install(
        &ctx.data().database,
        i64::try_from(guild.get())?,
        i64::try_from(channel.id.get())?,
        i64::try_from(ctx.data().application_id)?,
        &mut transport,
    )
    .await?;
    ctx.data().panel_state.remember_location(result.location);
    let mut message = if result.enabled {
        format!(
            "活動記録パネルを設置・更新した。\nhttps://discord.com/channels/{}/{}/{}",
            result.location.guild_id, result.location.channel_id, result.location.message_id
        )
    } else {
        "パネルは登録されたが、ボタンの有効化に失敗した。同じチャンネルで /attendance panel を再実行してほしい。".into()
    };
    if !result.old_disabled {
        message.push_str("\n旧パネルの見た目を更新できなかった。旧パネルからの記録は拒否される。不要なメッセージは管理者が削除してほしい。");
    }
    ctx.send(
        CreateReply::default()
            .embed(presentation::response_embed("活動記録パネル", message))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Pure trigger rule for keeping the panel at the bottom: a message moves
/// the panel only when it lands in the panel channel after the current
/// panel message. Messages at or before the panel (including the panel
/// itself, and triggers already overtaken by a relocation) change nothing.
///
/// Messages authored by this application never trigger a relocation. The
/// application only posts panel messages in this channel, and a panel it
/// created must not move the panel again: when activation of a replacement
/// panel fails, the registration rolls back to the previous panel, so the
/// replacement's (newer) message ID would otherwise satisfy the rule when
/// its creation event is processed afterwards and chain another relocation
/// (#38). The check uses the author ID, which the gateway supplies without
/// the MESSAGE_CONTENT intent, and does not depend on which message is
/// currently registered. Other bots' messages are not the application's
/// own panels, so they still trigger relocation like any user post.
pub fn should_relocate(
    panel: store::Location,
    guild_id: Option<u64>,
    channel_id: u64,
    message_id: u64,
    author_id: u64,
    data_guild_id: u64,
    application_id: u64,
) -> bool {
    author_id != application_id
        && guild_id == Some(data_guild_id)
        && i64::try_from(channel_id).is_ok_and(|id| id == panel.channel_id)
        && i64::try_from(message_id).is_ok_and(|id| id > panel.message_id)
}

/// Startup recovery for the registered panel (#63): re-enables it, or
/// recreates its message when it is gone. Serialized with the other
/// panel management operations. Failures are logged and never
/// propagated, so a broken panel cannot stop the recording process;
/// `/join` and `/exit` keep working without a panel.
pub async fn recover_at_startup(
    ctx: &serenity::Context,
    database: &sqlx::SqlitePool,
    guild_id: u64,
    application_id: u64,
    panel_management: &tokio::sync::Mutex<()>,
    panel_state: &PanelState,
) {
    let (Ok(guild), Ok(application)) = (i64::try_from(guild_id), i64::try_from(application_id))
    else {
        return;
    };
    let _guard = panel_management.lock().await;
    let mut transport = discord::DiscordTransport(ctx);
    match manage::recover_registered_panel(database, guild, application, &mut transport).await {
        Ok(manage::Recovery::NoPanel) | Ok(manage::Recovery::SkippedForeignPanel) => {}
        Ok(outcome) => {
            match outcome {
                manage::Recovery::Reenabled(location)
                | manage::Recovery::Recreated(location)
                | manage::Recovery::StillDisabled(location) => {
                    panel_state.remember_location(location);
                }
                manage::Recovery::NoPanel | manage::Recovery::SkippedForeignPanel => {}
            }
            tracing::info!(
                guild_id,
                ?outcome,
                "recovered the registered panel at startup"
            );
        }
        Err(error) => {
            tracing::error!(
                %error,
                guild_id,
                "failed to recover the registered panel at startup; recording continues, and an administrator can rerun /attendance panel"
            );
        }
    }
}

/// How long a cached panel location stays usable. The cache is only a
/// pre-filter for the per-message check: the authoritative location is
/// re-read from SQLite under the management lock before any move, so a
/// stale entry can cause at most a redundant check, never a wrong move.
const LOCATION_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(10);
/// Minimum interval between two panel relocations. Triggers arriving
/// during the cooldown are coalesced into a single deferred move.
const RELOCATION_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(5);

/// A message that landed below the panel and may require a relocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelocationTrigger {
    pub guild_id: Option<u64>,
    pub channel_id: u64,
    pub message_id: u64,
    pub author_id: u64,
}

/// In-memory panel state shared by the message handler, the panel
/// command, startup recovery, and the relocation worker (#65).
///
/// Two jobs: cache the registered panel's location so MessageCreate
/// does not query SQLite for every message, and coalesce relocation
/// requests during a cooldown so a burst of messages below the panel
/// causes one repost instead of one per message (each repost costs
/// several Discord API calls).
pub struct PanelState {
    location: std::sync::RwLock<Option<(store::Location, std::time::Instant)>>,
    last_relocation: std::sync::Mutex<Option<std::time::Instant>>,
    pending: std::sync::Mutex<Option<RelocationTrigger>>,
    cache_ttl: std::time::Duration,
    cooldown: std::time::Duration,
}

impl PanelState {
    pub fn new() -> Self {
        Self::with_durations(LOCATION_CACHE_TTL, RELOCATION_COOLDOWN)
    }

    fn with_durations(cache_ttl: std::time::Duration, cooldown: std::time::Duration) -> Self {
        Self {
            location: std::sync::RwLock::new(None),
            last_relocation: std::sync::Mutex::new(None),
            pending: std::sync::Mutex::new(None),
            cache_ttl,
            cooldown,
        }
    }

    /// The cached location, if one was stored within the TTL.
    pub fn cached_location(&self) -> Option<store::Location> {
        let entry = self.location.read().ok()?;
        let (location, stored_at) = (*entry)?;
        (stored_at.elapsed() < self.cache_ttl).then_some(location)
    }

    pub fn remember_location(&self, location: store::Location) {
        if let Ok(mut entry) = self.location.write() {
            *entry = Some((location, std::time::Instant::now()));
        }
    }

    /// Whether a relocation may start now. Starting one is recorded
    /// immediately, so a failing relocation also cools down instead of
    /// being retried by every following message.
    fn begin_relocation(&self) -> bool {
        let Ok(mut last) = self.last_relocation.lock() else {
            return false;
        };
        if last.is_some_and(|at| at.elapsed() < self.cooldown) {
            return false;
        }
        *last = Some(std::time::Instant::now());
        true
    }

    /// Keeps a trigger for the relocation worker, retaining only the
    /// newest message: older triggers are covered by the same move.
    fn defer_relocation(&self, trigger: RelocationTrigger) {
        if let Ok(mut pending) = self.pending.lock() {
            let keep_newer = pending
                .as_ref()
                .is_some_and(|kept| kept.message_id > trigger.message_id);
            if !keep_newer {
                *pending = Some(trigger);
            }
        }
    }

    /// Takes the deferred trigger once the cooldown has elapsed and
    /// records the relocation as started.
    fn take_due_relocation(&self) -> Option<RelocationTrigger> {
        if !self.begin_relocation() {
            return None;
        }
        self.pending.lock().ok()?.take()
    }
}

impl Default for PanelState {
    fn default() -> Self {
        Self::new()
    }
}

/// Runs for every new message. When a message lands below the panel in the
/// panel channel, the panel is reposted so it stays the bottom message.
pub async fn handle_message(ctx: &serenity::Context, event: &serenity::FullEvent, data: &Data) {
    let serenity::FullEvent::Message { new_message } = event else {
        return;
    };
    let Ok(guild) = i64::try_from(data.guild_id) else {
        return;
    };
    let panel = match data.panel_state.cached_location() {
        Some(location) => Some(location),
        None => match store::location(&data.database, guild).await {
            Ok(location) => {
                if let Some(location) = location {
                    data.panel_state.remember_location(location);
                }
                location
            }
            Err(_) => return,
        },
    };
    let Some(panel) = panel else {
        return;
    };
    let trigger = RelocationTrigger {
        guild_id: new_message.guild_id.map(|id| id.get()),
        channel_id: new_message.channel_id.get(),
        message_id: new_message.id.get(),
        author_id: new_message.author.id.get(),
    };
    if !should_relocate(
        panel,
        trigger.guild_id,
        trigger.channel_id,
        trigger.message_id,
        trigger.author_id,
        data.guild_id,
        data.application_id,
    ) {
        return;
    }
    if !data.panel_state.begin_relocation() {
        data.panel_state.defer_relocation(trigger);
        return;
    }
    relocate_now(
        ctx,
        &data.database,
        data.guild_id,
        data.application_id,
        &data.panel_management,
        &data.panel_state,
        trigger,
    )
    .await;
}

/// Performs one relocation for `trigger`, serialized with the other
/// panel management operations. The location is re-read under the
/// lock: a relocation or reinstallation may already have moved the
/// panel past this trigger message.
async fn relocate_now(
    ctx: &serenity::Context,
    database: &sqlx::SqlitePool,
    guild_id: u64,
    application_id: u64,
    panel_management: &tokio::sync::Mutex<()>,
    panel_state: &PanelState,
    trigger: RelocationTrigger,
) {
    let Ok(guild) = i64::try_from(guild_id) else {
        return;
    };
    let _guard = panel_management.lock().await;
    let Ok(Some(panel)) = store::location(database, guild).await else {
        return;
    };
    panel_state.remember_location(panel);
    if !should_relocate(
        panel,
        trigger.guild_id,
        trigger.channel_id,
        trigger.message_id,
        trigger.author_id,
        guild_id,
        application_id,
    ) {
        return;
    }
    let mut transport = discord::DiscordTransport(ctx);
    match manage::relocate(database, guild, &mut transport).await {
        Ok(Some(managed)) => {
            panel_state.remember_location(managed.location);
            if !managed.enabled || !managed.old_disabled {
                tracing::warn!(
                    guild_id,
                    enabled = managed.enabled,
                    old_disabled = managed.old_disabled,
                    "panel moved to the bottom but cleanup of the old panel was incomplete"
                );
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::error!(%error, guild_id, "failed to move the panel to the bottom");
        }
    }
}

/// Spawns the worker that executes relocations deferred during the
/// cooldown (#65). Ticks once a second; a deferred trigger is executed
/// at most once per cooldown.
pub fn spawn_relocation_worker(
    ctx: serenity::Context,
    database: sqlx::SqlitePool,
    guild_id: u64,
    application_id: u64,
    panel_management: std::sync::Arc<tokio::sync::Mutex<()>>,
    panel_state: std::sync::Arc<PanelState>,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let Some(trigger) = panel_state.take_due_relocation() else {
                continue;
            };
            relocate_now(
                &ctx,
                &database,
                guild_id,
                application_id,
                &panel_management,
                &panel_state,
                trigger,
            )
            .await;
        }
    });
}

/// Runs for every component interaction, including messages posted before restart.
pub async fn handle(ctx: &serenity::Context, event: &serenity::FullEvent, data: &Data) {
    let serenity::FullEvent::InteractionCreate {
        interaction: serenity::Interaction::Component(interaction),
    } = event
    else {
        return;
    };
    if !interaction.data.custom_id.starts_with("attendance:") {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    process(
        &data.database,
        discord::request(interaction, data, now),
        interaction.id.get(),
        &mut discord::ResponseTransport { ctx, interaction },
    )
    .await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Acknowledgement {
    Accepted,
    AlreadyAcknowledged,
    Failed,
}

trait Response {
    fn acknowledge(&mut self) -> impl std::future::Future<Output = Acknowledgement> + Send;
    fn reply(&mut self, content: &str) -> impl std::future::Future<Output = bool> + Send;
}

async fn process(
    database: &sqlx::SqlitePool,
    input: Result<store::Request, discord::InputError>,
    interaction_id: u64,
    transport: &mut impl Response,
) {
    let acknowledgement = transport.acknowledge().await;
    if acknowledgement == Acknowledgement::Failed {
        tracing::warn!(
            interaction_id,
            "panel acknowledgement failed; recording not attempted"
        );
        return;
    }
    let request = match input {
        Ok(request) => request,
        Err(error) => {
            transport.reply(&error.to_string()).await;
            return;
        }
    };
    // A duplicate ACK only recovers a receipt. If the original handler is still
    // committing or its ACK response was lost, never create a new mutation.
    let result = if acknowledgement == Acknowledgement::AlreadyAcknowledged {
        match store::recover(database, &request).await {
            Ok(Some(receipt)) => Ok(receipt),
            _ => {
                transport.reply("受付済みの操作である。処理中または結果を確認できないため、履歴を確認してほしい。記録変更は再適用していない。").await;
                return;
            }
        }
    } else {
        store::record(database, &request).await
    };
    let receipt = match result {
        Ok(receipt) => receipt,
        Err(
            error @ (store::RecordingError::InvalidPanel
            | store::RecordingError::Expired
            | store::RecordingError::ReceiptMismatch),
        ) => {
            transport.reply(&error.to_string()).await;
            return;
        }
        Err(_) => match store::recover(database, &request).await {
            Ok(Some(receipt)) => receipt,
            _ => {
                tracing::error!(
                    interaction_id,
                    "panel recording result could not be confirmed"
                );
                transport.reply("記録結果を確認できなかった。履歴を確認し、同じ操作を繰り返す前に記録状態を確認してほしい。").await;
                return;
            }
        },
    };
    let mut content = match render(&receipt) {
        Ok(content) => content,
        Err(_) => "記録処理は完了したが結果を表示できなかった。履歴を確認してほしい。".into(),
    };
    let notice = match repository::peek_auto_end_notice(
        database,
        request.location.guild_id,
        request.user_id,
    )
    .await
    {
        Ok(notice) => notice,
        Err(_) => {
            tracing::warn!(interaction_id, "panel notice lookup failed");
            None
        }
    };
    if let Some(notice) = &notice {
        content.push_str(&format!(
            "\n\n【自動終了のお知らせ】\n{}",
            presentation::auto_end_notice_text(notice)
        ));
    }
    if transport.reply(&content).await
        && let Some(notice) = notice
        && repository::acknowledge_auto_end_notice(
            database,
            notice.event_id,
            request.location.guild_id,
            request.user_id,
            request.received_at,
        )
        .await
        .is_err()
    {
        tracing::warn!(
            interaction_id,
            "panel response sent but notice acknowledgement failed"
        );
    }
}

fn render(receipt: &store::Receipt) -> Result<String, Error> {
    use store::{Outcome, Rejection};
    let mut content = match &receipt.outcome {
        Outcome::Start(outcome) => presentation::start_outcome(outcome, receipt.received_at),
        Outcome::End(outcome) => presentation::end_outcome(outcome, receipt.received_at)?,
        Outcome::Rejected(reason) => match reason {
            Rejection::EndBeforeStart => "終了時刻は開始時刻以降である必要がある。",
            Rejection::Overlap => "活動記録の時間帯が別の記録と重複している。",
            Rejection::FutureTime => "未来の時刻は指定できない。",
            Rejection::OpenSessionConflict => {
                "活動中の記録を確認できなかった。履歴を確認してほしい。"
            }
        }
        .into(),
        Outcome::Erased => {
            "この操作は処理済みで、記録内容は完全消去されている。再適用は行わない。".into()
        }
    };
    if receipt.replayed {
        content.push_str("\n\n処理済み操作の結果を表示した。記録変更は再適用していない。");
    }
    Ok(content)
}

#[cfg(test)]
mod tests;
