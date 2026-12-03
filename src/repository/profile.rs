pub use attendance_query::sql::{get_user_profile, user_profiles_for_export};
use sqlx::SqlitePool;

use super::{UserProfile, UserProfileUpdate};

pub async fn upsert_user_profile(
    pool: &SqlitePool,
    guild_id: i64,
    user_id: i64,
    update: UserProfileUpdate<'_>,
    now: i64,
) -> Result<UserProfile, sqlx::Error> {
    upsert_user_profile_on(pool, guild_id, user_id, update, now).await
}

async fn upsert_user_profile_on<'e, E>(
    executor: E,
    guild_id: i64,
    user_id: i64,
    update: UserProfileUpdate<'_>,
    now: i64,
) -> Result<UserProfile, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_as(
        "INSERT INTO attendance_user_profiles (
            guild_id, user_id, generation, school_year, department_course, real_name, role, name_reading, created_at, updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (guild_id, user_id) DO UPDATE SET
            generation = COALESCE(excluded.generation, attendance_user_profiles.generation),
            school_year = COALESCE(excluded.school_year, attendance_user_profiles.school_year),
            department_course = COALESCE(excluded.department_course, attendance_user_profiles.department_course),
            real_name = COALESCE(excluded.real_name, attendance_user_profiles.real_name),
            role = COALESCE(excluded.role, attendance_user_profiles.role),
            name_reading = COALESCE(excluded.name_reading, attendance_user_profiles.name_reading),
            updated_at = excluded.updated_at
         RETURNING guild_id, user_id, generation, school_year, department_course, real_name, role, name_reading, updated_at",
    )
    .bind(guild_id)
    .bind(user_id)
    .bind(update.generation)
    .bind(update.school_year)
    .bind(update.department_course)
    .bind(update.real_name)
    .bind(update.role)
    .bind(update.name_reading)
    .bind(now)
    .bind(now)
    .fetch_one(executor)
    .await
}

/// Applies a batch of profile updates atomically: either every update is
/// committed or none of them is. Used by the CSV bulk import so a database
/// error midway can never leave a silently partial registration (#39).
pub async fn upsert_user_profiles_batch(
    pool: &SqlitePool,
    guild_id: i64,
    updates: &[(i64, UserProfileUpdate<'_>)],
    now: i64,
) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    for (user_id, update) in updates {
        upsert_user_profile_on(&mut *transaction, guild_id, *user_id, *update, now).await?;
    }
    transaction.commit().await
}

pub async fn delete_user_profile(
    pool: &SqlitePool,
    guild_id: i64,
    user_id: i64,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM attendance_user_profiles
         WHERE guild_id = ? AND user_id = ?",
    )
    .bind(guild_id)
    .bind(user_id)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn batch_import_is_atomic_when_a_row_fails() {
        let pool = test_pool().await;
        let long_name = "あ".repeat(101);
        let updates = [
            (
                10,
                UserProfileUpdate {
                    generation: None,
                    school_year: Some(2),
                    department_course: None,
                    real_name: Some("山田太郎"),
                    role: None,
                    name_reading: None,
                },
            ),
            (
                11,
                UserProfileUpdate {
                    generation: None,
                    school_year: Some(3),
                    department_course: None,
                    real_name: Some(&long_name),
                    role: None,
                    name_reading: None,
                },
            ),
        ];
        // The second row violates the real_name length CHECK, so the whole
        // batch must roll back: the first row may not remain registered.
        assert!(
            upsert_user_profiles_batch(&pool, 1, &updates, 100)
                .await
                .is_err()
        );
        assert!(get_user_profile(&pool, 1, 10).await.unwrap().is_none());
        assert!(get_user_profile(&pool, 1, 11).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn batch_import_applies_every_row_and_preserves_other_fields() {
        let pool = test_pool().await;
        upsert_user_profile(
            &pool,
            1,
            10,
            UserProfileUpdate {
                generation: Some(7),
                school_year: None,
                department_course: None,
                real_name: None,
                role: Some("代表"),
                name_reading: None,
            },
            1,
        )
        .await
        .unwrap();
        let updates = [
            (
                10,
                UserProfileUpdate {
                    generation: None,
                    school_year: Some(2),
                    department_course: Some("機械科学コース"),
                    real_name: Some("山田太郎"),
                    role: None,
                    name_reading: None,
                },
            ),
            (
                11,
                UserProfileUpdate {
                    generation: None,
                    school_year: Some(3),
                    department_course: None,
                    real_name: Some("佐藤花子"),
                    role: None,
                    name_reading: None,
                },
            ),
        ];
        upsert_user_profiles_batch(&pool, 1, &updates, 100)
            .await
            .unwrap();
        let first = get_user_profile(&pool, 1, 10).await.unwrap().unwrap();
        assert_eq!(first.generation, Some(7));
        assert_eq!(first.role.as_deref(), Some("代表"));
        assert_eq!(first.school_year, Some(2));
        assert_eq!(first.real_name.as_deref(), Some("山田太郎"));
        assert!(get_user_profile(&pool, 1, 11).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn profile_updates_only_specified_fields() {
        let pool = test_pool().await;
        let created = upsert_user_profile(
            &pool,
            1,
            2,
            UserProfileUpdate {
                generation: Some(5),
                school_year: Some(2),
                department_course: Some("理工学部 機械科学コース"),
                real_name: Some("山田太郎"),
                role: Some("代表"),
                name_reading: Some("やまだたろう"),
            },
            100,
        )
        .await
        .unwrap();
        assert_eq!(created.generation, Some(5));
        assert_eq!(created.school_year, Some(2));
        assert_eq!(
            created.department_course.as_deref(),
            Some("理工学部 機械科学コース")
        );
        assert_eq!(created.real_name.as_deref(), Some("山田太郎"));
        assert_eq!(created.name_reading.as_deref(), Some("やまだたろう"));

        let updated = upsert_user_profile(
            &pool,
            1,
            2,
            UserProfileUpdate {
                generation: None,
                school_year: None,
                department_course: None,
                real_name: None,
                role: Some("設計班"),
                name_reading: None,
            },
            200,
        )
        .await
        .unwrap();
        assert_eq!(updated.generation, Some(5));
        assert_eq!(updated.school_year, Some(2));
        assert_eq!(
            updated.department_course.as_deref(),
            Some("理工学部 機械科学コース")
        );
        assert_eq!(updated.real_name.as_deref(), Some("山田太郎"));
        assert_eq!(updated.role.as_deref(), Some("設計班"));
        assert_eq!(updated.name_reading.as_deref(), Some("やまだたろう"));

        assert!(delete_user_profile(&pool, 1, 2).await.unwrap());
        assert!(get_user_profile(&pool, 1, 2).await.unwrap().is_none());
        assert!(!delete_user_profile(&pool, 1, 2).await.unwrap());
    }
}
