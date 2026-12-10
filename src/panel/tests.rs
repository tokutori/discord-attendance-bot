use super::store::*;
use crate::{attendance, repository};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};

fn source() -> Location {
    Location {
        guild_id: 1,
        channel_id: 2,
        message_id: 3,
        application_id: 4,
    }
}

fn request(id: i64, user: i64, action: Action, now: i64) -> Request {
    Request {
        location: source(),
        interaction_id: id,
        user_id: user,
        display_name: "架空メンバー".into(),
        action,
        created_at: now,
        received_at: now,
    }
}

async fn memory() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    register(&pool, source()).await.unwrap();
    pool
}

async fn count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM attendance_sessions")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The two adapters share state transitions, timestamps and optional-note semantics.
#[tokio::test]
async fn buttons_and_commands_produce_identical_results() {
    let button = memory().await;
    let command = memory().await;
    for (id, action, now) in [
        (1, Action::Join, 100),
        (2, Action::Join, 101),
        (3, Action::Exit, 200),
        (4, Action::Exit, 201),
    ] {
        let clicked = record(&button, &request(id, 10, action, now))
            .await
            .unwrap();
        let expected = match action {
            Action::Join => Outcome::Start(
                attendance::start(&command, 1, 10, "架空メンバー", now, None, now)
                    .await
                    .unwrap(),
            ),
            Action::Exit => Outcome::End(
                attendance::end(&command, 1, 10, now, None, now)
                    .await
                    .unwrap(),
            ),
        };
        assert_eq!(
            serde_json::to_value(clicked.outcome).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
    assert_eq!(count(&button).await, 1);
}

/// An old join cannot reopen a session after a later exit, even after reconnection.
#[tokio::test]
async fn replay_survives_restart_and_preserves_the_original_result_time() {
    let dir = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("dummy.db"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    register(&pool, source()).await.unwrap();
    let join = request(1, 10, Action::Join, 100);
    record(&pool, &join).await.unwrap();
    let active = request(2, 10, Action::Join, 150);
    let original = record(&pool, &active).await.unwrap();
    record(&pool, &request(3, 10, Action::Exit, 200))
        .await
        .unwrap();
    pool.close().await;
    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .unwrap();
    let replay = record(
        &pool,
        &Request {
            received_at: 250,
            ..join
        },
    )
    .await
    .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.received_at, 100);
    let replay = record(
        &pool,
        &Request {
            received_at: 250,
            ..active
        },
    )
    .await
    .unwrap();
    assert_eq!(replay.received_at, original.received_at);
    assert_eq!(
        serde_json::to_value(replay.outcome).unwrap(),
        serde_json::to_value(original.outcome).unwrap()
    );
    assert!(
        repository::open_session(&pool, 1, 10)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(count(&pool).await, 1);
    pool.close().await;
}

/// Clicks and Slash Commands compete through the same SQLite write transaction.
#[tokio::test]
async fn concurrent_clicks_commands_and_users_preserve_single_open_session() {
    let dir = tempfile::tempdir().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(dir.path().join("dummy.db"))
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    register(&pool, source()).await.unwrap();
    let a = request(1, 10, Action::Join, 100);
    let b = request(2, 10, Action::Join, 100);
    let c = request(3, 20, Action::Join, 100);
    let (a, b, c, d, e) = tokio::join!(
        record(&pool, &a),
        record(&pool, &a),
        record(&pool, &b),
        record(&pool, &c),
        attendance::start(&pool, 1, 10, "架空メンバー", 100, None, 100)
    );
    assert!(a.is_ok() && b.is_ok() && c.is_ok() && d.is_ok() && e.is_ok());
    assert_eq!(count(&pool).await, 2);
    let a = request(4, 10, Action::Exit, 200);
    let b = request(5, 10, Action::Exit, 200);
    let (a, b, c) = tokio::join!(
        record(&pool, &a),
        record(&pool, &b),
        attendance::end(&pool, 1, 10, 200, None, 200)
    );
    assert!(a.is_ok() && b.is_ok() && c.is_ok());
    assert!(
        repository::open_session(&pool, 1, 10)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repository::open_session(&pool, 1, 20)
            .await
            .unwrap()
            .is_some()
    );
    pool.close().await;
}

/// Every persisted source coordinate is required; replacing a panel revokes its buttons.
#[tokio::test]
async fn rejects_unknown_sources_and_mismatched_receipts() {
    let pool = memory().await;
    let locations = [
        Location {
            guild_id: 9,
            ..source()
        },
        Location {
            channel_id: 9,
            ..source()
        },
        Location {
            message_id: 9,
            ..source()
        },
        Location {
            application_id: 9,
            ..source()
        },
    ];
    for location in locations {
        let req = Request {
            location,
            ..request(1, 10, Action::Join, 100)
        };
        assert!(matches!(
            record(&pool, &req).await,
            Err(RecordingError::InvalidPanel)
        ));
    }
    let original = request(1, 10, Action::Join, 100);
    record(&pool, &original).await.unwrap();
    assert!(matches!(
        record(&pool, &request(1, 20, Action::Join, 100)).await,
        Err(RecordingError::ReceiptMismatch)
    ));
    assert!(matches!(
        record(&pool, &request(1, 10, Action::Exit, 100)).await,
        Err(RecordingError::ReceiptMismatch)
    ));
    register(
        &pool,
        Location {
            message_id: 5,
            ..source()
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        record(&pool, &original).await,
        Err(RecordingError::InvalidPanel)
    ));
    assert_eq!(count(&pool).await, 1);
}

/// Failed receipt persistence rolls back the activity and its audit change together.
#[tokio::test]
async fn receipt_failure_rolls_back_recording_and_recovery_never_reapplies() {
    let pool = memory().await;
    sqlx::query("CREATE TRIGGER dummy_failure BEFORE INSERT ON attendance_panel_receipts BEGIN SELECT RAISE(ABORT,'dummy failure'); END")
        .execute(&pool).await.unwrap();
    let req = request(1, 10, Action::Join, 100);
    assert!(record(&pool, &req).await.is_err());
    assert_eq!(count(&pool).await, 0);
    let changes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attendance_changes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(changes, 0);
    assert!(recover(&pool, &req).await.unwrap().is_none());
    sqlx::query("DROP TRIGGER dummy_failure")
        .execute(&pool)
        .await
        .unwrap();
    record(&pool, &req).await.unwrap();
    // Simulate losing the Discord response after commit: only consult the receipt.
    assert!(recover(&pool, &req).await.unwrap().unwrap().replayed);
    assert_eq!(count(&pool).await, 1);
}

/// A business rejection is fixed, even if later operations would make it valid.
#[tokio::test]
async fn rejected_operation_is_not_applied_after_state_changes() {
    let pool = memory().await;
    attendance::start(&pool, 1, 10, "dummy", 200, None, 200)
        .await
        .unwrap();
    let req = request(1, 10, Action::Exit, 100);
    assert!(matches!(
        record(&pool, &req).await.unwrap().outcome,
        Outcome::Rejected(Rejection::EndBeforeStart)
    ));
    attendance::end(&pool, 1, 10, 250, None, 250).await.unwrap();
    assert!(matches!(
        record(&pool, &req).await.unwrap().outcome,
        Outcome::Rejected(Rejection::EndBeforeStart)
    ));
}

/// User erasure removes receipt ownership/payload while retaining replay protection.
#[tokio::test]
async fn erasure_leaves_only_an_anonymous_receipt_tombstone() {
    let pool = memory().await;
    let req = request(1, 10, Action::Join, 100);
    record(&pool, &req).await.unwrap();
    record(&pool, &request(2, 20, Action::Join, 100))
        .await
        .unwrap();
    repository::purge_user_data(&pool, 1, 10).await.unwrap();
    assert!(matches!(
        record(&pool, &req).await.unwrap().outcome,
        Outcome::Erased
    ));
    let cleared: bool = sqlx::query_scalar("SELECT guild_id IS NULL AND user_id IS NULL AND channel_id IS NULL AND message_id IS NULL AND application_id IS NULL AND action IS NULL AND outcome_json IS NULL FROM attendance_panel_receipts WHERE interaction_id=1")
        .fetch_one(&pool).await.unwrap();
    assert!(cleared);
    assert_eq!(count(&pool).await, 1);
    assert!(
        repository::open_session(&pool, 1, 20)
            .await
            .unwrap()
            .is_some()
    );
}

/// Expiry is checked before cleanup; a forgotten receipt cannot make an old click new.
#[tokio::test]
async fn expired_interaction_remains_rejected_after_receipt_cleanup() {
    let pool = memory().await;
    let req = request(1, 10, Action::Join, 100);
    record(&pool, &req).await.unwrap();
    record(&pool, &request(2, 10, Action::Exit, 200))
        .await
        .unwrap();
    let now = 100 + RECEIPT_RETENTION + 1;
    record(&pool, &request(3, 20, Action::Join, now))
        .await
        .unwrap();
    assert!(recover(&pool, &req).await.unwrap().is_none());
    assert!(matches!(
        record(
            &pool,
            &Request {
                received_at: now,
                ..req
            }
        )
        .await,
        Err(RecordingError::Expired)
    ));
    assert_eq!(count(&pool).await, 2);
    assert_eq!(Action::parse("attendance:v2:join"), None);
    assert_eq!(Action::parse("attendance:v1:join:20"), None);
}

/// Buttons use the very same automatic-end correction rule as Slash Commands.
#[tokio::test]
async fn exit_corrects_automatic_end_and_repeated_exit_does_not_move_it() {
    use chrono::TimeZone;
    let pool = memory().await;
    let start = chrono::Utc
        .with_ymd_and_hms(2026, 8, 1, 1, 0, 0)
        .unwrap()
        .timestamp();
    record(&pool, &request(1, 10, Action::Join, start))
        .await
        .unwrap();
    let now = start + 15 * 3600;
    repository::apply_due_auto_ends(&pool, 1, now)
        .await
        .unwrap();
    let outcome = record(&pool, &request(2, 10, Action::Exit, now))
        .await
        .unwrap()
        .outcome;
    assert!(matches!(
        outcome,
        Outcome::End(attendance::EndOutcome::AutoEndedCorrected { .. })
    ));
    let next = record(&pool, &request(3, 10, Action::Exit, now + 60))
        .await
        .unwrap()
        .outcome;
    match next {
        Outcome::End(attendance::EndOutcome::AlreadyInactive(Some(session))) => {
            assert_eq!(session.ended_at, Some(now))
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[derive(Default)]
struct FakeTransport {
    updates: std::collections::VecDeque<Result<(), super::manage::TransportError>>,
    delete_results: std::collections::VecDeque<Result<(), super::manage::TransportError>>,
    calls: Vec<String>,
    history: Vec<super::manage::MessageSummary>,
    history_calls: usize,
    /// 1-based index of the `messages_before` call that fails, if any.
    fail_history_on_call: Option<usize>,
}
impl super::manage::Transport for FakeTransport {
    async fn update(
        &mut self,
        location: Location,
        enabled: bool,
    ) -> Result<(), super::manage::TransportError> {
        self.calls
            .push(format!("update:{}:{enabled}", location.message_id));
        self.updates.pop_front().unwrap_or(Ok(()))
    }
    async fn create_disabled(
        &mut self,
        channel: i64,
    ) -> Result<i64, super::manage::TransportError> {
        self.calls.push(format!("create_disabled:{channel}"));
        Ok(1000)
    }
    async fn delete(&mut self, location: Location) -> Result<(), super::manage::TransportError> {
        self.calls.push(format!("delete:{}", location.message_id));
        self.delete_results.pop_front().unwrap_or(Ok(()))
    }
    async fn messages_before(
        &mut self,
        channel: i64,
        before_message_id: i64,
        limit: u8,
    ) -> Result<Vec<super::manage::MessageSummary>, super::manage::TransportError> {
        self.calls.push(format!(
            "messages_before:{channel}:{before_message_id}:{limit}"
        ));
        self.history_calls += 1;
        if self.fail_history_on_call == Some(self.history_calls) {
            return Err(super::manage::TransportError::Failed);
        }
        let mut page: Vec<_> = self
            .history
            .iter()
            .copied()
            .filter(|message| message.id < before_message_id)
            .collect();
        page.sort_by_key(|message| std::cmp::Reverse(message.id));
        page.truncate(usize::from(limit));
        Ok(page)
    }
}

#[tokio::test]
async fn management_updates_existing_and_recreates_only_missing_message() {
    use super::manage::{TransportError, install};
    let pool = memory().await;
    let mut http = FakeTransport::default();
    install(&pool, 1, 2, 4, &mut http).await.unwrap();
    assert_eq!(http.calls, ["update:3:true"]);
    http.calls.clear();
    http.updates.push_back(Err(TransportError::Failed));
    assert!(install(&pool, 1, 2, 4, &mut http).await.is_err());
    assert_eq!(http.calls, ["update:3:true"]);
    assert_eq!(location(&pool, 1).await.unwrap(), Some(source()));
    http.calls.clear();
    http.updates.push_back(Err(TransportError::MissingMessage));
    install(&pool, 1, 2, 4, &mut http).await.unwrap();
    assert_eq!(
        http.calls,
        [
            "update:3:true",
            "create_disabled:2",
            "update:1000:true",
            "update:3:false"
        ]
    );
    assert_eq!(location(&pool, 1).await.unwrap().unwrap().message_id, 1000);
}

#[tokio::test]
async fn recovery_reenables_the_registered_panel() {
    use super::manage::{Recovery, recover_registered_panel};
    let pool = memory().await;
    let mut http = FakeTransport::default();
    let outcome = recover_registered_panel(&pool, 1, 4, &mut http)
        .await
        .unwrap();
    assert_eq!(outcome, Recovery::Reenabled(source()));
    assert_eq!(http.calls, ["update:3:true"]);
}

#[tokio::test]
async fn recovery_recreates_a_missing_panel_message() {
    use super::manage::{Recovery, TransportError, recover_registered_panel};
    let pool = memory().await;
    let mut http = FakeTransport::default();
    http.updates.push_back(Err(TransportError::MissingMessage));
    let outcome = recover_registered_panel(&pool, 1, 4, &mut http)
        .await
        .unwrap();
    let expected = Location {
        message_id: 1000,
        ..source()
    };
    assert_eq!(outcome, Recovery::Recreated(expected));
    assert_eq!(
        http.calls,
        ["update:3:true", "create_disabled:2", "update:1000:true"]
    );
    assert_eq!(location(&pool, 1).await.unwrap(), Some(expected));
}

#[tokio::test]
async fn recovery_reports_a_recreated_panel_that_stays_disabled() {
    use super::manage::{Recovery, TransportError, recover_registered_panel};
    let pool = memory().await;
    let mut http = FakeTransport::default();
    http.updates.push_back(Err(TransportError::MissingMessage));
    http.updates.push_back(Err(TransportError::Failed));
    let outcome = recover_registered_panel(&pool, 1, 4, &mut http)
        .await
        .unwrap();
    let expected = Location {
        message_id: 1000,
        ..source()
    };
    assert_eq!(outcome, Recovery::StillDisabled(expected));
    assert_eq!(location(&pool, 1).await.unwrap(), Some(expected));
}

#[tokio::test]
async fn recovery_skips_a_panel_owned_by_another_application() {
    use super::manage::{Recovery, recover_registered_panel};
    let pool = memory().await;
    register(
        &pool,
        Location {
            application_id: 99,
            ..source()
        },
    )
    .await
    .unwrap();
    let mut http = FakeTransport::default();
    let outcome = recover_registered_panel(&pool, 1, 4, &mut http)
        .await
        .unwrap();
    assert_eq!(outcome, Recovery::SkippedForeignPanel);
    assert!(http.calls.is_empty());
}

#[tokio::test]
async fn failed_registration_cleans_disabled_orphan_and_preserves_old_panel() {
    let pool = memory().await;
    sqlx::query("CREATE TRIGGER dummy_failure BEFORE INSERT ON attendance_panels BEGIN SELECT RAISE(ABORT,'dummy'); END").execute(&pool).await.unwrap();
    let mut http = FakeTransport::default();
    assert!(
        super::manage::install(&pool, 1, 9, 4, &mut http)
            .await
            .is_err()
    );
    assert_eq!(http.calls, ["create_disabled:9", "delete:1000"]);
    assert_eq!(location(&pool, 1).await.unwrap(), Some(source()));
    record(&pool, &request(1, 10, Action::Join, 100))
        .await
        .unwrap();
}

#[tokio::test]
async fn replacement_failure_keeps_old_panel_usable_and_retry_completes_the_move() {
    use super::manage::{TransportError, install};
    let pool = memory().await;
    let mut http = FakeTransport::default();
    http.updates.push_back(Err(TransportError::Failed));
    // Activation of the replacement fails: the move is rejected as a whole
    // and the old panel keeps recording (#38).
    assert!(install(&pool, 1, 9, 4, &mut http).await.is_err());
    assert_eq!(location(&pool, 1).await.unwrap(), Some(source()));
    record(&pool, &request(1, 10, Action::Join, 100))
        .await
        .unwrap();
    // A retry performs the move and the new location records.
    http.calls.clear();
    let result = install(&pool, 1, 9, 4, &mut http).await.unwrap();
    assert!(result.enabled);
    assert_eq!(
        http.calls,
        ["create_disabled:9", "update:1000:true", "update:3:false"]
    );
    record(
        &pool,
        &Request {
            location: result.location,
            ..request(2, 10, Action::Join, 100)
        },
    )
    .await
    .unwrap();
}

fn interaction_json() -> serde_json::Value {
    serde_json::json!({
        "id":"1000000000000000000", "application_id":"4", "type":3,
        "data":{"custom_id":"attendance:v1:join","component_type":2,"values":[]},
        "guild_id":"1", "channel_id":"2",
        "member":{"user":{"id":"10","username":"dummy","discriminator":"0","avatar":null},
            "flags":0,"roles":[],"joined_at":"2026-01-01T00:00:00Z","deaf":false,"mute":false,"permissions":"0"},
        "token":"dummy-interaction-token", "version":1, "locale":"ja",
        "message":{"id":"3","channel_id":"2","guild_id":"1", "author":{"id":"4","username":"dummy-bot","discriminator":"0","avatar":null,"bot":true},
            "content":"", "timestamp":"2026-01-01T00:00:00Z","edited_timestamp":null,
            "tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"flags":0,"type":0},
        "entitlements":[],"attachment_size_limit":20971520
    })
}

#[tokio::test]
async fn discord_envelope_rejects_wrong_sources_and_component_types() {
    use super::discord::{InputError, request as parse};
    let data = crate::Data {
        database: memory().await,
        guild_id: 1,
        application_id: 4,
        panel_management: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        panel_state: std::sync::Arc::new(crate::panel::PanelState::new()),
    };
    let decode = |value| {
        serde_json::from_value::<poise::serenity_prelude::ComponentInteraction>(value).unwrap()
    };
    let valid = decode(interaction_json());
    let parsed = parse(&valid, &data, 123).unwrap();
    assert_eq!(parsed.user_id, 10);
    assert_eq!(parsed.received_at, 123);
    assert_eq!(parsed.location, source());
    for (pointer, replacement, expected) in [
        ("/guild_id", serde_json::json!("9"), InputError::Guild),
        (
            "/application_id",
            serde_json::json!("9"),
            InputError::Source,
        ),
        (
            "/message/author/id",
            serde_json::json!("9"),
            InputError::Source,
        ),
        (
            "/message/channel_id",
            serde_json::json!("9"),
            InputError::Source,
        ),
        (
            "/message/guild_id",
            serde_json::json!("9"),
            InputError::Source,
        ),
        (
            "/data/custom_id",
            serde_json::json!("attendance:v2:join"),
            InputError::Unsupported,
        ),
        (
            "/data/custom_id",
            serde_json::json!("attendance:v1:join:20"),
            InputError::Unsupported,
        ),
        (
            "/data/component_type",
            serde_json::json!(3),
            InputError::Unsupported,
        ),
    ] {
        let mut payload = interaction_json();
        *payload.pointer_mut(pointer).unwrap() = replacement;
        assert_eq!(parse(&decode(payload), &data, 123).unwrap_err(), expected);
    }
    let mut mismatch = valid.clone();
    mismatch.member.as_mut().unwrap().user.id = poise::serenity_prelude::UserId::new(99);
    assert_eq!(
        parse(&mismatch, &data, 123).unwrap_err(),
        InputError::Source
    );
    mismatch = valid.clone();
    mismatch.member = None;
    assert_eq!(
        parse(&mismatch, &data, 123).unwrap_err(),
        InputError::Source
    );
    mismatch = valid;
    mismatch.user.bot = true;
    assert_eq!(
        parse(&mismatch, &data, 123).unwrap_err(),
        InputError::Source
    );
}

#[test]
fn panel_permissions_and_two_explicit_buttons_are_fixed() {
    let command = super::panel();
    assert!(command.guild_only);
    assert!(command.required_permissions.is_empty());
    assert!(command.required_bot_permissions.is_empty());
    for enabled in [false, true] {
        let value = serde_json::to_value(super::discord::components(enabled)).unwrap();
        let buttons = value[0]["components"].as_array().unwrap();
        assert_eq!(buttons.len(), 2);
        assert_eq!(buttons[0]["custom_id"], "attendance:v1:join");
        assert_eq!(buttons[1]["custom_id"], "attendance:v1:exit");
        for button in buttons {
            assert_eq!(button["disabled"], !enabled);
        }
    }
}

#[test]
fn management_payload_permissions_fail_closed() {
    use poise::serenity_prelude::Permissions as P;
    let bot = P::VIEW_CHANNEL | P::SEND_MESSAGES | P::EMBED_LINKS | P::READ_MESSAGE_HISTORY;
    let check = super::discord::check_permissions;
    assert!(check(Some(P::MANAGE_GUILD), Some(bot)).is_ok());
    assert!(check(Some(P::ADMINISTRATOR), Some(P::ADMINISTRATOR)).is_ok());
    for user in [None, Some(P::empty()), Some(P::SEND_MESSAGES)] {
        assert!(check(user, Some(bot)).is_err());
    }
    assert!(check(Some(P::MANAGE_GUILD), None).is_err());
    for bit in [
        P::VIEW_CHANNEL,
        P::SEND_MESSAGES,
        P::EMBED_LINKS,
        P::READ_MESSAGE_HISTORY,
    ] {
        assert!(check(Some(P::MANAGE_GUILD), Some(bot - bit)).is_err());
    }
}

#[test]
fn snowflake_before_matches_discord_epoch_encoding() {
    use super::manage::snowflake_before;
    // The first instant of the Discord epoch has no earlier messages.
    assert_eq!(snowflake_before(1_420_070_400), None);
    assert_eq!(snowflake_before(0), None);
    // One second after the epoch, the boundary is 1000 ms << 22.
    assert_eq!(snowflake_before(1_420_070_401), Some(1_000 << 22));
    // A message created exactly at the cutoff is not before it.
    let cutoff = 1_700_000_000;
    let boundary = snowflake_before(cutoff).unwrap();
    let message_at_cutoff = ((cutoff * 1_000 - 1_420_070_400_000) << 22) + (1 << 22) - 1;
    assert!(message_at_cutoff >= boundary);
    let message_before_cutoff = ((cutoff * 1_000 - 1_420_070_400_000 - 1) << 22) + (1 << 22) - 1;
    assert!(message_before_cutoff < boundary);
}

#[test]
fn relocation_triggers_only_for_later_messages_in_the_panel_channel() {
    let panel = source();
    // A later message by a user in the panel channel triggers.
    assert!(super::should_relocate(panel, Some(1), 2, 4, 10, 1, 4));
    // Another bot's later message also triggers: only this application's
    // own posts are excluded.
    assert!(super::should_relocate(panel, Some(1), 2, 4, 99, 1, 4));
    // The panel itself, earlier messages, other channels, other guilds and
    // direct messages do not.
    assert!(!super::should_relocate(panel, Some(1), 2, 3, 10, 1, 4));
    assert!(!super::should_relocate(panel, Some(1), 2, 2, 10, 1, 4));
    assert!(!super::should_relocate(panel, Some(1), 9, 4, 10, 1, 4));
    assert!(!super::should_relocate(panel, Some(9), 2, 4, 10, 1, 4));
    assert!(!super::should_relocate(panel, None, 2, 4, 10, 1, 4));
}

#[test]
fn own_panel_posts_never_trigger_relocation_even_after_a_rollback() {
    // #38 regression: relocation posts replacement panel B (message 1000),
    // its activation fails and the registration rolls back to panel A
    // (message 3). B's creation event is only processed afterwards. B is
    // newer than A, so an ID-only rule would relocate again and chain;
    // the author rule must exclude it because the application posted B.
    let panel_a = source();
    assert!(!super::should_relocate(panel_a, Some(1), 2, 1000, 4, 1, 4));
    // The same holds while B is still the registered panel (its event
    // arriving during the switch, processed after registration moved).
    let panel_b = Location {
        message_id: 1000,
        ..source()
    };
    assert!(!super::should_relocate(panel_b, Some(1), 2, 1000, 4, 1, 4));
    // A genuine user post after the rollback still moves the panel.
    assert!(super::should_relocate(panel_a, Some(1), 2, 1001, 10, 1, 4));
}

#[tokio::test]
async fn relocation_reposts_registers_and_deletes_the_old_panel() {
    let pool = memory().await;
    let mut http = FakeTransport::default();
    let managed = super::manage::relocate(&pool, 1, &mut http)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(managed.location.message_id, 1000);
    assert!(managed.enabled && managed.old_disabled);
    assert_eq!(
        http.calls,
        ["create_disabled:2", "update:1000:true", "delete:3"]
    );
    assert_eq!(location(&pool, 1).await.unwrap(), Some(managed.location));
    // The old location no longer records; the new one does.
    assert!(matches!(
        record(&pool, &request(1, 10, Action::Join, 100)).await,
        Err(RecordingError::InvalidPanel)
    ));
    record(
        &pool,
        &Request {
            location: managed.location,
            ..request(2, 10, Action::Join, 100)
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn cleanup_deletes_only_unpinned_bot_messages_before_the_cutoff() {
    use super::manage::{MessageSummary, cleanup_old_bot_messages};
    let pool = memory().await;
    // Cutoff whose snowflake boundary is 5000: IDs below 5000 are "old".
    // (timestamp chosen so (t*1000 - epoch) << 22 lands above every test ID;
    // the fake history is filtered by ID, so use a far-future cutoff and
    // explicit IDs relative to the boundary instead.)
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    let old = |id: i64, author_id: i64, pinned: bool| MessageSummary {
        id: boundary - id,
        author_id,
        pinned,
    };
    let mut http = FakeTransport {
        history: vec![
            old(1, 4, false),  // bot, old -> delete
            old(2, 10, false), // another user, old -> keep
            old(3, 4, true),   // bot, pinned -> keep
            old(4, 99, false), // another bot, old -> keep
            MessageSummary {
                id: boundary + 5,
                author_id: 4,
                pinned: false,
            }, // bot, today -> the scan never returns it
        ],
        ..Default::default()
    };
    let cleanup = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert_eq!(cleanup.deleted, 1);
    assert_eq!(cleanup.failed, 0);
    assert!(!cleanup.panel_replaced);
    assert!(
        http.calls
            .iter()
            .any(|call| call == &format!("delete:{}", boundary - 1))
    );
    assert!(
        !http
            .calls
            .iter()
            .any(|call| call.starts_with("delete:") && call != &format!("delete:{}", boundary - 1))
    );
    // The registered panel (message 3, not in the scanned history) is intact.
    assert_eq!(location(&pool, 1).await.unwrap(), Some(source()));
}

#[tokio::test]
async fn relocate_activation_failure_keeps_the_old_panel_registered_and_enabled() {
    use super::manage::{TransportError, relocate};
    let pool = memory().await;
    let mut http = FakeTransport::default();
    // The new panel's activation fails.
    http.updates.push_back(Err(TransportError::Failed));
    assert!(relocate(&pool, 1, &mut http).await.is_err());
    // Registration still points at the old panel (message 3), the new
    // message was removed, and the old one was never deleted or disabled.
    assert_eq!(location(&pool, 1).await.unwrap(), Some(source()));
    assert_eq!(
        http.calls,
        ["create_disabled:2", "update:1000:true", "delete:1000"]
    );
}

#[tokio::test]
async fn install_activation_failure_restores_the_previous_panel() {
    use super::manage::{TransportError, install};
    let pool = memory().await;
    let mut http = FakeTransport::default();
    http.updates.push_back(Err(TransportError::Failed));
    // Moving the panel to another channel (9) fails at activation.
    assert!(install(&pool, 1, 9, 4, &mut http).await.is_err());
    assert_eq!(location(&pool, 1).await.unwrap(), Some(source()));
    assert_eq!(
        http.calls,
        ["create_disabled:9", "update:1000:true", "delete:1000"]
    );
}

#[tokio::test]
async fn rollback_failure_keeps_the_new_panel_and_surfaces_a_database_error() {
    use super::manage::{ManagementError, TransportError, relocate};
    let pool = memory().await;
    // Registration writes to the old location (message 3) fail, so the
    // rollback after a failed activation cannot complete.
    sqlx::query("CREATE TRIGGER dummy_failure BEFORE UPDATE ON attendance_panels WHEN NEW.message_id = 3 BEGIN SELECT RAISE(ABORT,'dummy'); END").execute(&pool).await.unwrap();
    let mut http = FakeTransport::default();
    http.updates.push_back(Err(TransportError::Failed));
    let error = relocate(&pool, 1, &mut http).await.unwrap_err();
    // The failure is reported as the database error it is, not swallowed
    // as a successful rollback (#38).
    assert!(matches!(error, ManagementError::Database(_)));
    // The registration still points at the new panel, and the new message
    // was NOT deleted: the database may point at it.
    let current = location(&pool, 1).await.unwrap().unwrap();
    assert_eq!(current.message_id, 1000);
    assert_eq!(http.calls, ["create_disabled:2", "update:1000:true"]);
}

#[tokio::test]
async fn install_rollback_failure_keeps_the_new_panel_and_surfaces_a_database_error() {
    use super::manage::{ManagementError, TransportError, install};
    let pool = memory().await;
    sqlx::query("CREATE TRIGGER dummy_failure BEFORE UPDATE ON attendance_panels WHEN NEW.message_id = 3 BEGIN SELECT RAISE(ABORT,'dummy'); END").execute(&pool).await.unwrap();
    let mut http = FakeTransport::default();
    http.updates.push_back(Err(TransportError::Failed));
    let error = install(&pool, 1, 9, 4, &mut http).await.unwrap_err();
    assert!(matches!(error, ManagementError::Database(_)));
    let current = location(&pool, 1).await.unwrap().unwrap();
    assert_eq!(current.channel_id, 9);
    assert_eq!(current.message_id, 1000);
    assert_eq!(http.calls, ["create_disabled:9", "update:1000:true"]);
}

#[tokio::test]
async fn cleanup_history_failure_aborts_without_deleting_or_advancing_the_watermark() {
    use super::manage::{MessageSummary, cleanup_old_bot_messages};
    let pool = memory().await;
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    // Failure on the first page: nothing is deleted, the error surfaces,
    // and the range is not treated as scanned (#43).
    let mut http = FakeTransport {
        history: vec![MessageSummary {
            id: boundary - 1,
            author_id: 4,
            pinned: false,
        }],
        fail_history_on_call: Some(1),
        ..Default::default()
    };
    assert!(
        cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
            .await
            .is_err()
    );
    assert!(!http.calls.iter().any(|call| call.starts_with("delete:")));
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        None
    );

    // Failure on the second page: targets collected from the first page
    // are not deleted either, because deletion starts only after a
    // complete scan.
    let mut http = FakeTransport {
        history: (1..=150)
            .map(|offset| MessageSummary {
                id: boundary - offset,
                author_id: 4,
                pinned: false,
            })
            .collect(),
        fail_history_on_call: Some(2),
        ..Default::default()
    };
    assert!(
        cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
            .await
            .is_err()
    );
    assert!(!http.calls.iter().any(|call| call.starts_with("delete:")));
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn cleanup_pinned_bot_message_is_tracked_until_unpinned() {
    use super::manage::{MessageSummary, cleanup_old_bot_messages};
    let pool = memory().await;
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    let mut http = FakeTransport {
        history: vec![MessageSummary {
            id: boundary - 1,
            author_id: 4,
            pinned: true,
        }],
        ..Default::default()
    };
    // Pinned: kept, but tracked by ID while the watermark advances
    // past it, so later cleanups do not rescan the whole history
    // (#43, #63).
    let first = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert_eq!(first.deleted, 0);
    assert_eq!(first.blocked, 1);
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        Some(boundary)
    );
    assert_eq!(
        super::store::cleanup_blocked_ids(&pool, 1).await.unwrap(),
        vec![boundary - 1]
    );
    // Unpinned later: the next cleanup rechecks the tracked ID and
    // deletes the message even though it is below the watermark.
    http.history[0].pinned = false;
    let second = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert_eq!(second.deleted, 1);
    assert_eq!(second.blocked, 0);
    assert_eq!(
        super::store::cleanup_blocked_ids(&pool, 1).await.unwrap(),
        Vec::<i64>::new()
    );
}

#[tokio::test]
async fn cleanup_retries_a_replaced_panel_whose_old_message_was_only_disabled() {
    use super::manage::{MessageSummary, TransportError, cleanup_old_bot_messages};
    let pool = memory().await;
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    let old_panel = Location {
        message_id: boundary - 10,
        ..source()
    };
    register(&pool, old_panel).await.unwrap();
    let old_message = MessageSummary {
        id: boundary - 10,
        author_id: 4,
        pinned: false,
    };
    let mut http = FakeTransport {
        history: vec![old_message],
        ..Default::default()
    };
    // The replacement's deletion of the old message fails; disabling
    // succeeds (the default update result). The message still exists.
    http.delete_results.push_back(Err(TransportError::Failed));
    let first = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert!(first.panel_replaced);
    assert_eq!(first.failed, 1);
    // The surviving old message is tracked by ID; the watermark still
    // advances (#63).
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        Some(boundary)
    );
    assert_eq!(
        super::store::cleanup_blocked_ids(&pool, 1).await.unwrap(),
        vec![boundary - 10]
    );
    // The next cleanup rechecks the tracked ID and deletes the old
    // message. (The new panel's real message ID postdates the cutoff,
    // so it is not part of the scanned history.)
    http.history = vec![old_message];
    let second = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert_eq!(second.deleted, 1);
    assert_eq!(second.failed, 0);
    assert_eq!(second.blocked, 0);
    assert_eq!(
        super::store::cleanup_blocked_ids(&pool, 1).await.unwrap(),
        Vec::<i64>::new()
    );
}

#[tokio::test]
async fn cleanup_retries_a_replaced_panel_when_disabling_the_old_message_also_fails() {
    use super::manage::{MessageSummary, TransportError, cleanup_old_bot_messages};
    let pool = memory().await;
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    let old_panel = Location {
        message_id: boundary - 10,
        ..source()
    };
    register(&pool, old_panel).await.unwrap();
    let mut http = FakeTransport {
        history: vec![MessageSummary {
            id: boundary - 10,
            author_id: 4,
            pinned: false,
        }],
        ..Default::default()
    };
    http.delete_results.push_back(Err(TransportError::Failed));
    // relocate's own activation update succeeds (first queued result is
    // consumed by it); the fallback update of the old message fails.
    http.updates.push_back(Ok(()));
    http.updates.push_back(Err(TransportError::Failed));
    let cleanup = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert!(cleanup.panel_replaced);
    assert_eq!(cleanup.failed, 1);
    assert_eq!(
        super::store::cleanup_blocked_ids(&pool, 1).await.unwrap(),
        vec![boundary - 10]
    );
}

#[tokio::test]
async fn moving_the_panel_to_another_channel_clears_the_cleanup_watermark() {
    let pool = memory().await;
    super::store::set_cleanup_watermark(&pool, 1, 123_456)
        .await
        .unwrap();
    let mut http = FakeTransport::default();
    super::manage::install(&pool, 1, 9, 4, &mut http)
        .await
        .unwrap();
    // The old channel's watermark must not bound the new channel's first
    // scan (#43).
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn moving_the_panel_to_another_channel_clears_the_watermark_even_when_activation_fails() {
    use super::manage::{TransportError, install};
    let pool = memory().await;
    super::store::set_cleanup_watermark(&pool, 1, 123_456)
        .await
        .unwrap();
    let mut http = FakeTransport::default();
    http.updates.push_back(Err(TransportError::Failed));
    // Activation fails, so the registration rolls back to the old panel.
    let failed = install(&pool, 1, 9, 4, &mut http).await;
    assert!(failed.is_err());
    assert_eq!(location(&pool, 1).await.unwrap(), Some(source()));
    // The old channel's watermark is already cleared: it was cleared at
    // registration, before activation, so a stop in between cannot leave
    // it behind (#43).
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn cleanup_scans_the_full_history_after_a_failed_channel_move() {
    use super::manage::{MessageSummary, TransportError, cleanup_old_bot_messages, install};
    let pool = memory().await;
    super::store::set_cleanup_watermark(&pool, 1, 123_456)
        .await
        .unwrap();
    let mut http = FakeTransport::default();
    http.updates.push_back(Err(TransportError::Failed));
    assert!(install(&pool, 1, 9, 4, &mut http).await.is_err());
    // Retry succeeds and moves the panel to the new channel.
    install(&pool, 1, 9, 4, &mut http).await.unwrap();
    assert_eq!(
        location(&pool, 1).await.unwrap(),
        Some(Location {
            channel_id: 9,
            message_id: 1000,
            ..source()
        })
    );
    // An old bot message in the new channel, below the previous
    // watermark. It is only found when the next cleanup scans the full
    // history instead of stopping at the old channel's boundary.
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    let mut http = FakeTransport {
        history: vec![MessageSummary {
            id: 100_000,
            author_id: 4,
            pinned: false,
        }],
        ..Default::default()
    };
    let cleanup = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert_eq!(cleanup.deleted, 1);
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        Some(boundary)
    );
}

#[tokio::test]
async fn cleanup_keeps_the_registered_panel_when_replacement_fails() {
    use super::manage::{MessageSummary, TransportError, cleanup_old_bot_messages};
    let pool = memory().await;
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    let old_panel = Location {
        message_id: boundary - 10,
        ..source()
    };
    register(&pool, old_panel).await.unwrap();
    let mut http = FakeTransport {
        history: vec![
            MessageSummary {
                id: boundary - 10,
                author_id: 4,
                pinned: false,
            },
            MessageSummary {
                id: boundary - 1,
                author_id: 4,
                pinned: false,
            },
        ],
        ..Default::default()
    };
    http.updates.push_back(Err(TransportError::Failed));
    let cleanup = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert!(!cleanup.panel_replaced);
    assert!(cleanup.panel_replace_failed);
    // The other old bot message is still cleaned up...
    assert_eq!(cleanup.deleted, 1);
    // ...but the registered panel message is not deleted and stays registered.
    assert_eq!(location(&pool, 1).await.unwrap(), Some(old_panel));
    assert!(
        !http
            .calls
            .iter()
            .any(|call| call == &format!("delete:{}", boundary - 10))
    );
}

#[tokio::test]
async fn cleanup_watermark_bounds_the_next_scan_to_new_history() {
    use super::manage::{MessageSummary, cleanup_old_bot_messages};
    let pool = memory().await;
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    // A long-lived channel: 150 old bot messages below the first boundary.
    let mut history: Vec<MessageSummary> = (1..=150)
        .map(|offset| MessageSummary {
            id: boundary - offset,
            author_id: 4,
            pinned: false,
        })
        .collect();
    let mut http = FakeTransport {
        history: history.clone(),
        ..Default::default()
    };
    let first = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert_eq!(first.deleted, 150);
    let first_scan_calls = http
        .calls
        .iter()
        .filter(|call| call.starts_with("messages_before"))
        .count();
    assert_eq!(first_scan_calls, 2);
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        Some(boundary)
    );

    // Next day: three new bot messages above the watermark. The fake
    // history still holds the deleted ones, as Discord's would not, but
    // the watermark must bound paging to a single page and exclude them.
    history.extend([10, 20, 30].into_iter().map(|offset| MessageSummary {
        id: boundary + offset,
        author_id: 4,
        pinned: false,
    }));
    http.history = history;
    http.calls.clear();
    let second = cleanup_old_bot_messages(&pool, 1, 4, cutoff + 86_400, &mut http)
        .await
        .unwrap();
    assert_eq!(second.deleted, 3);
    let second_scan_calls = http
        .calls
        .iter()
        .filter(|call| call.starts_with("messages_before"))
        .count();
    assert_eq!(second_scan_calls, 1);
}

#[tokio::test]
async fn cleanup_failed_deletion_is_tracked_and_retried_by_id() {
    use super::manage::{MessageSummary, TransportError, cleanup_old_bot_messages};
    let pool = memory().await;
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    let mut http = FakeTransport {
        history: vec![MessageSummary {
            id: boundary - 1,
            author_id: 4,
            pinned: false,
        }],
        ..Default::default()
    };
    http.delete_results.push_back(Err(TransportError::Failed));
    let first = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert_eq!(first.failed, 1);
    // The failed message is tracked by ID and the watermark advances
    // (#63).
    assert_eq!(
        super::store::cleanup_watermark(&pool, 1).await.unwrap(),
        Some(boundary)
    );
    assert_eq!(
        super::store::cleanup_blocked_ids(&pool, 1).await.unwrap(),
        vec![boundary - 1]
    );
    // The next run rechecks the tracked ID and deletes the message.
    let second = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert_eq!(second.deleted, 1);
    assert_eq!(
        super::store::cleanup_blocked_ids(&pool, 1).await.unwrap(),
        Vec::<i64>::new()
    );
}

#[tokio::test]
async fn cleanup_replaces_an_old_panel_and_keeps_a_working_one() {
    use super::manage::{MessageSummary, cleanup_old_bot_messages};
    let pool = memory().await;
    let cutoff = 1_800_000_000;
    let boundary = super::manage::snowflake_before(cutoff).unwrap();
    // Register a panel whose message ID predates the cutoff.
    let old_panel = Location {
        message_id: boundary - 10,
        ..source()
    };
    register(&pool, old_panel).await.unwrap();
    let mut http = FakeTransport {
        history: vec![MessageSummary {
            id: boundary - 10,
            author_id: 4,
            pinned: false,
        }],
        ..Default::default()
    };
    let cleanup = cleanup_old_bot_messages(&pool, 1, 4, cutoff, &mut http)
        .await
        .unwrap();
    assert!(cleanup.panel_replaced);
    let current = location(&pool, 1).await.unwrap().unwrap();
    assert_eq!(current.message_id, 1000);
    assert!(
        http.calls
            .iter()
            .any(|call| call == &format!("delete:{}", boundary - 10))
    );
}

#[test]
fn panel_state_cache_expires_after_its_ttl() {
    let state = super::PanelState::with_durations(
        std::time::Duration::from_millis(30),
        std::time::Duration::from_secs(60),
    );
    assert_eq!(state.cached_location(), None);
    state.remember_location(source());
    assert_eq!(state.cached_location(), Some(source()));
    std::thread::sleep(std::time::Duration::from_millis(45));
    assert_eq!(state.cached_location(), None);
}

#[test]
fn panel_state_coalesces_relocations_during_the_cooldown() {
    let state = super::PanelState::with_durations(
        std::time::Duration::from_secs(60),
        std::time::Duration::from_millis(40),
    );
    let trigger = |message_id| super::RelocationTrigger {
        guild_id: Some(1),
        channel_id: 2,
        message_id,
        author_id: 9,
    };
    assert!(state.begin_relocation());
    assert!(!state.begin_relocation());
    state.defer_relocation(trigger(10));
    state.defer_relocation(trigger(12));
    // Older than the kept trigger: covered by the same move.
    state.defer_relocation(trigger(11));
    // Still cooling down: nothing is due yet.
    assert_eq!(state.take_due_relocation(), None);
    std::thread::sleep(std::time::Duration::from_millis(55));
    assert_eq!(state.take_due_relocation(), Some(trigger(12)));
    assert_eq!(state.take_due_relocation(), None);
}

struct FakeResponse {
    ack: super::Acknowledgement,
    fail_reply: bool,
    events: Vec<String>,
}
impl super::Response for FakeResponse {
    async fn acknowledge(&mut self) -> super::Acknowledgement {
        self.events.push("ack".into());
        self.ack
    }
    async fn reply(&mut self, content: &str) -> bool {
        self.events.push(content.to_owned());
        !self.fail_reply
    }
}
fn response(ack: super::Acknowledgement, fail_reply: bool) -> FakeResponse {
    FakeResponse {
        ack,
        fail_reply,
        events: vec![],
    }
}

#[tokio::test]
async fn failed_or_lost_ack_never_starts_recording() {
    let pool = memory().await;
    let mut http = response(super::Acknowledgement::Failed, false);
    super::process(&pool, Ok(request(1, 10, Action::Join, 100)), 1, &mut http).await;
    assert_eq!(http.events, ["ack"]);
    assert_eq!(count(&pool).await, 0);
    assert!(
        recover(&pool, &request(1, 10, Action::Join, 100))
            .await
            .unwrap()
            .is_none()
    );
    // If Discord received the ACK but its response was lost, redelivery yields
    // AlreadyAcknowledged. Without a committed receipt it must not mutate.
    http = response(super::Acknowledgement::AlreadyAcknowledged, false);
    super::process(&pool, Ok(request(1, 10, Action::Join, 100)), 1, &mut http).await;
    assert_eq!(count(&pool).await, 0);
    assert!(http.events[1].contains("処理中"));
}

#[tokio::test]
async fn lost_reply_keeps_commit_and_duplicate_ack_recovers_without_reapplying() {
    let pool = memory().await;
    let mut http = response(super::Acknowledgement::Accepted, true);
    super::process(&pool, Ok(request(1, 10, Action::Join, 100)), 1, &mut http).await;
    assert_eq!(http.events[0], "ack");
    assert_eq!(count(&pool).await, 1);
    assert!(
        recover(&pool, &request(1, 10, Action::Join, 100))
            .await
            .unwrap()
            .is_some()
    );
    attendance::end(&pool, 1, 10, 200, None, 200).await.unwrap();
    http = response(super::Acknowledgement::AlreadyAcknowledged, false);
    super::process(
        &pool,
        Ok(Request {
            received_at: 250,
            ..request(1, 10, Action::Join, 100)
        }),
        1,
        &mut http,
    )
    .await;
    assert!(http.events[1].contains("再適用していない"));
    assert_eq!(count(&pool).await, 1);
    assert!(
        repository::open_session(&pool, 1, 10)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn handler_rejects_invalid_input_and_reports_receipt_persistence_failure() {
    let pool = memory().await;
    let mut http = response(super::Acknowledgement::Accepted, false);
    super::process(&pool, Err(super::discord::InputError::Source), 1, &mut http).await;
    assert_eq!(http.events[0], "ack");
    assert_eq!(count(&pool).await, 0);
    sqlx::query("CREATE TRIGGER dummy_failure BEFORE INSERT ON attendance_panel_receipts BEGIN SELECT RAISE(ABORT,'dummy'); END").execute(&pool).await.unwrap();
    http.events.clear();
    super::process(&pool, Ok(request(1, 10, Action::Join, 100)), 1, &mut http).await;
    assert!(http.events[1].contains("記録結果を確認できなかった"));
    assert_eq!(count(&pool).await, 0);
}
