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
    .fetch_one(pool)
    .await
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
