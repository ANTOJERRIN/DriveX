use crate::{App, Failure, Result, User, failure};
use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{env, str::FromStr, time::Duration};

pub fn pool(variable: &str, limit: u32) -> std::result::Result<PgPool, String> {
    let dsn = env::var(variable)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Set restricted {variable} for DriveX."))?;
    let options =
        PgConnectOptions::from_str(&dsn).map_err(|_| format!("Invalid {variable} for DriveX."))?;
    Ok(PgPoolOptions::new()
        .max_connections(limit)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("set statement_timeout = '10s'")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_lazy_with(options))
}

fn database_error(error: sqlx::Error) -> Failure {
    let Some(db) = error.as_database_error() else {
        return unavailable();
    };
    match db.code().as_deref() {
        Some("P0001") if db.message().starts_with("RATE_LIMIT_EXCEEDED") => {
            failure(StatusCode::TOO_MANY_REQUESTS, db.message())
        }
        Some("P0001" | "22023") => failure(StatusCode::BAD_REQUEST, db.message()),
        Some("42501") => failure(
            StatusCode::FORBIDDEN,
            "This operation is not permitted or conflicts with existing data.",
        ),
        Some("23P01" | "23505" | "23514" | "22P02") => failure(
            StatusCode::BAD_REQUEST,
            "This operation is not permitted or conflicts with existing data.",
        ),
        _ => unavailable(),
    }
}

pub fn unavailable() -> Failure {
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "DriveX service is unavailable.",
    )
}

pub fn worker(app: &App) -> Result<&PgPool> {
    app.worker.as_ref().ok_or_else(unavailable)
}

pub async fn dispatch(pool: &PgPool, user: &User, action: &str, payload: Value) -> Result<Value> {
    let name: String = user
        .name
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| user.email.split('@').next().unwrap_or_default())
        .chars()
        .take(100)
        .collect();
    let mut db = pool.begin().await.map_err(database_error)?;
    let uid: uuid::Uuid = sqlx::query_scalar(
        "insert into auth.users(provider_subject,email,raw_user_meta_data)
        values($1,lower($2),jsonb_build_object('name',$3::text))
        on conflict(provider_subject) do update set email=excluded.email returning id",
    )
    .bind(&user.id)
    .bind(&user.email)
    .bind(name)
    .fetch_one(&mut *db)
    .await
    .map_err(database_error)?;
    sqlx::query("select set_config('drivex.verified_uid',$1,true)")
        .bind(uid.to_string())
        .execute(&mut *db)
        .await
        .map_err(database_error)?;
    sqlx::query("set local role authenticated")
        .execute(&mut *db)
        .await
        .map_err(database_error)?;
    let value = sqlx::query_scalar("select public.drivex($1,$2)")
        .bind(action)
        .bind(payload)
        .fetch_one(&mut *db)
        .await
        .map_err(database_error)?;
    db.commit().await.map_err(database_error)?;
    Ok(value)
}
