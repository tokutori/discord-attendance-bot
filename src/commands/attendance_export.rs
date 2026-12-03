use chrono::Utc;
use poise::{CreateReply, serenity_prelude as serenity};

use crate::{Context, Error, presentation, profile_csv, repository, text};

/// 帳票に使う本人の情報を設定する。
#[poise::command(
    slash_command,
    rename = "attendanceexport",
    subcommands("userconfig", "clearuserconfig", "importprofiles", "help"),
    subcommand_required
)]
pub async fn attendanceexport(_: Context<'_>) -> Result<(), Error> {
    Ok(())
}

fn ids(ctx: Context<'_>) -> Result<(i64, i64), Error> {
    let guild =
        crate::config::require_guild(ctx.data().guild_id, ctx.guild_id().map(|guild| guild.get()))?;
    Ok((guild, i64::try_from(ctx.author().id.get())?))
}

async fn acknowledge_notice(
    ctx: Context<'_>,
    notice: &repository::AutoEndNotice,
) -> Result<(), Error> {
    let (guild_id, user_id) = ids(ctx)?;
    repository::acknowledge_auto_end_notice(
        &ctx.data().database,
        notice.event_id,
        guild_id,
        user_id,
        Utc::now().timestamp(),
    )
    .await?;
    Ok(())
}

/// エクスポートコマンドの使い方を表示する。
#[poise::command(slash_command, guild_only)]
pub async fn help(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    ctx.send(
        CreateReply::default()
            .embed(presentation::export_help_embed())
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// CSV・PDFと活動中名簿に使用する本人の代・学年・氏名・役割・読み仮名を設定する。
#[poise::command(slash_command, guild_only)]
pub async fn userconfig(
    ctx: Context<'_>,
    #[description = "所属する代（整数）"] generation: Option<i64>,
    #[description = "学年（1から12の整数）"] school_year: Option<i64>,
    #[description = "学科・コース"]
    #[max_length = 100]
    department_course: Option<String>,
    #[description = "CSV・PDFに表示する氏名"]
    #[max_length = 100]
    real_name: Option<String>,
    #[description = "代表・新入生・班名などの役割"]
    #[max_length = 100]
    role: Option<String>,
    #[description = "名簿を五十音順に並べるための氏名の読み仮名"]
    #[max_length = 100]
    name_reading: Option<String>,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let (guild_id, user_id) = ids(ctx)?;
    let department_course = department_course.as_deref().map(str::trim);
    let real_name = real_name.as_deref().map(str::trim);
    let role = role.as_deref().map(str::trim);
    let name_reading = name_reading.as_deref().map(str::trim);
    if department_course.is_some_and(str::is_empty)
        || real_name.is_some_and(str::is_empty)
        || role.is_some_and(str::is_empty)
        || name_reading.is_some_and(str::is_empty)
    {
        ctx.send(
            CreateReply::default()
                .embed(presentation::error_embed(
                    "ユーザー設定を確認してください",
                    "氏名・役割・名前の読みには空白だけの値を指定できない。",
                ))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if school_year.is_some_and(|year| !(1..=12).contains(&year)) {
        ctx.send(
            CreateReply::default()
                .embed(presentation::error_embed(
                    "ユーザー設定を確認してください",
                    "学年は1から12の整数で指定してほしい。",
                ))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let normalized_name_reading = match name_reading.map(text::normalize_name_reading) {
        Some(Ok(value)) => Some(value),
        Some(Err(error)) => {
            ctx.send(
                CreateReply::default()
                    .embed(presentation::error_embed(
                        "名前の読みを確認してください",
                        error.to_string(),
                    ))
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
        None => None,
    };

    let has_update = generation.is_some()
        || school_year.is_some()
        || department_course.is_some()
        || real_name.is_some()
        || role.is_some()
        || normalized_name_reading.is_some();
    let profile = if has_update {
        Some(
            repository::upsert_user_profile(
                &ctx.data().database,
                guild_id,
                user_id,
                repository::UserProfileUpdate {
                    generation,
                    school_year,
                    department_course,
                    real_name,
                    role,
                    name_reading: normalized_name_reading.as_deref(),
                },
                Utc::now().timestamp(),
            )
            .await?,
        )
    } else {
        repository::get_user_profile(&ctx.data().database, guild_id, user_id).await?
    };
    let mut embed = presentation::user_profile_embed(profile.as_ref(), has_update);
    let notice = repository::peek_auto_end_notice(&ctx.data().database, guild_id, user_id).await?;
    if let Some(notice) = &notice {
        embed = embed.field(
            "自動終了のお知らせ",
            presentation::auto_end_notice_text(notice),
            false,
        );
    }
    ctx.send(CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    if let Some(notice) = &notice
        && let Err(error) = acknowledge_notice(ctx, notice).await
    {
        tracing::warn!(
            %error,
            event_id = notice.event_id,
            "response sent but failed to acknowledge automatic-end notice"
        );
    }
    Ok(())
}

/// 名前・Discord ID・学年を紐付けるCSVを一括で読み込み、プロフィールへ登録する。
#[poise::command(slash_command, guild_only)]
pub async fn importprofiles(
    ctx: Context<'_>,
    #[description = "名前,Discord ID,学年の列（学科・コースは任意）を持つUTF-8のCSVファイル"] file: serenity::Attachment,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let guild_id =
        crate::config::require_guild(ctx.data().guild_id, ctx.guild_id().map(|guild| guild.get()))?;
    // Registration writes other members' profiles, so require MANAGE_GUILD
    // from the interaction payload, as the panel command does.
    let poise::Context::Application(application) = ctx else {
        anyhow::bail!("Slash Commandで実行してほしい");
    };
    let permissions = application
        .interaction
        .member
        .as_ref()
        .and_then(|member| member.permissions);
    if !permissions.is_some_and(|p| {
        p.contains(serenity::Permissions::MANAGE_GUILD)
            || p.contains(serenity::Permissions::ADMINISTRATOR)
    }) {
        ctx.send(
            CreateReply::default()
                .embed(presentation::error_embed(
                    "権限が不足している",
                    "CSVの一括登録にはサーバー管理権限が必要である。",
                ))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if file.size > 1_000_000 {
        ctx.send(
            CreateReply::default()
                .embed(presentation::error_embed(
                    "CSVを確認してください",
                    "CSVファイルが大きすぎる（上限1 MB）。",
                ))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let bytes = file.download().await?;
    let parsed = match profile_csv::parse_profile_csv(&bytes) {
        Ok(parsed) => parsed,
        Err(message) => {
            ctx.send(
                CreateReply::default()
                    .embed(presentation::error_embed("CSVを確認してください", &message))
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    let now = Utc::now().timestamp();
    let updates: Vec<(i64, repository::UserProfileUpdate<'_>)> = parsed
        .rows
        .iter()
        .map(|row| {
            (
                row.user_id,
                repository::UserProfileUpdate {
                    generation: None,
                    school_year: Some(row.school_year),
                    department_course: row.department_course.as_deref(),
                    real_name: Some(&row.real_name),
                    role: None,
                    name_reading: None,
                },
            )
        })
        .collect();
    // The batch is atomic: a database error leaves every profile unchanged
    // instead of silently registering only the rows before the failure.
    if let Err(error) =
        repository::upsert_user_profiles_batch(&ctx.data().database, guild_id, &updates, now).await
    {
        tracing::error!(%error, "CSV一括登録のDB更新に失敗した");
        ctx.send(
            CreateReply::default()
                .embed(presentation::error_embed(
                    "登録に失敗した",
                    "データベースエラーのため、プロフィールは1件も登録していない。時間をおいて再実行してほしい。",
                ))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let registered = parsed.rows.len();
    let mut message = format!(
        "{}件のプロフィールを登録した。氏名・学年・学科・コース（列がある場合）を更新し、代・役割・名前の読みは変更していない。",
        registered
    );
    if !parsed.errors.is_empty() {
        message.push_str(&format!(
            "\n{}件の行は登録していない。",
            parsed.errors.len()
        ));
        for error in parsed.errors.iter().take(10) {
            message.push_str(&format!("\n{}行目: {}", error.line, error.message));
        }
        if parsed.errors.len() > 10 {
            message.push_str(&format!("\n他{}件", parsed.errors.len() - 10));
        }
    }
    ctx.send(
        CreateReply::default()
            .embed(presentation::response_embed("CSV一括登録", message))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// 本人の代・氏名・役割・読み仮名の設定をすべて解除する。
#[poise::command(slash_command, guild_only)]
pub async fn clearuserconfig(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let (guild_id, user_id) = ids(ctx)?;
    let deleted = repository::delete_user_profile(&ctx.data().database, guild_id, user_id).await?;
    let description = if deleted {
        "代・学年・学科・コース・氏名・役割・名前の読みをすべて削除した。活動記録は変更していない。"
    } else {
        "削除するユーザー設定はなかった。活動記録は変更していない。"
    };
    ctx.send(
        CreateReply::default()
            .embed(presentation::response_embed(
                "ユーザー設定を解除した",
                description,
            ))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}
