use crate::{App, Result, db, error, failure};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::env;
use subtle::ConstantTimeEq;

#[derive(Deserialize)]
struct Job {
    id: String,
    claim_token: String,
    delivery: Value,
}

fn clean(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_default()
        .replace(['\r', '\n', '\0'], " ")
}

fn message(delivery: &Value, app_url: &str) -> Option<(&'static str, String)> {
    let (subject, body) = match delivery["event"].as_str()? {
        "booking_confirmed" => (
            "Your DriveX lesson is booked",
            "Your lesson has been booked.",
        ),
        "booking_cancelled" => (
            "Your DriveX lesson cancellation",
            if delivery["cancellation_pending"].as_bool() == Some(true) {
                "Your lesson cancellation was requested. Contact the school about the refund."
            } else {
                "Your lesson was cancelled. Any applicable refund is handled by the school."
            },
        ),
        "lesson_reminder" => (
            "Your upcoming DriveX lesson",
            "A reminder about your upcoming lesson.",
        ),
        "refund_recorded" => ("Your DriveX refund record", ""),
        _ => return None,
    };
    let body = if body.is_empty() {
        let amount = delivery["amount_inr"].as_f64()?;
        format!(
            "The school recorded a completed refund of INR {amount}. Contact the school if you have a question about the returned payment."
        )
    } else {
        format!(
            "{body}\n\nDate: {}\nTime: {} IST\nInstructor: {}\nVehicle: {}",
            clean(&delivery["date"]),
            clean(&delivery["time"]),
            clean(&delivery["instructor_name"]),
            clean(&delivery["vehicle_name"])
        )
    };
    let link = if app_url.is_empty() {
        String::new()
    } else {
        format!("\n\nOpen DriveX for the latest status: {app_url}")
    };
    Some((
        subject,
        format!(
            "Hi {},\n\n{body}{link}\n\nDriveX Driving Academy",
            clean(&delivery["name"])
        ),
    ))
}

async fn queue(app: &App, action: &str, payload: Value) -> Result<Value> {
    sqlx::query_scalar("select public.drivex_notification_jobs($1,$2)")
        .bind(action)
        .bind(payload)
        .fetch_one(db::worker(app)?)
        .await
        .map_err(|_| {
            failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "Notification service unavailable. Jobs will recover after their lease expires.",
            )
        })
}

async fn deliver(app: &App, job: &Job, from: &str, key: &str, url: &str) -> Value {
    let Some((subject, text)) = message(&job.delivery, url) else {
        return json!({"success":false,"error":"invalid_recipient","permanent":true});
    };
    let response = app
        .client
        .post("https://api.resend.com/emails")
        .bearer_auth(key)
        .header("Idempotency-Key", format!("drivex-{}", job.id))
        .json(&json!({"from":from,"to":[job.delivery["to"]],"subject":subject,"text":text}))
        .send()
        .await;
    let Ok(response) = response else {
        return json!({"success":false,"error":"network_error","permanent":false});
    };
    let status = response.status();
    if status.is_success()
        && let Ok(body) = response.json::<Value>().await
        && let Some(id) = body["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 200)
    {
        return json!({"success":true,"provider_id":id});
    }
    json!({"success":false,"error":match status {
        StatusCode::TOO_MANY_REQUESTS => "provider_throttled",
        StatusCode::BAD_REQUEST => "invalid_recipient",
        _ => "provider_failure"
    },"permanent":status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS})
}

pub async fn run(State(app): State<App>, headers: HeaderMap) -> Response {
    let result = async {
        let token = env::var("NOTIFICATION_WORKER_TOKEN").unwrap_or_default();
        if token.len() < 32 {
            return Err(failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "Notification worker is not configured.",
            ));
        }
        let supplied = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !bool::from(Sha256::digest(supplied).ct_eq(&Sha256::digest(format!("Bearer {token}")))) {
            return Err(failure(StatusCode::UNAUTHORIZED, "Unauthorized."));
        }
        let key = env::var("RESEND_API_KEY").unwrap_or_default();
        let from = env::var("RESEND_FROM").unwrap_or_default();
        let url = env::var("DRIVEX_APP_URL").unwrap_or_default();
        if key.is_empty()
            || !from.contains('@')
            || from.contains(['\r', '\n'])
            || (!url.is_empty()
                && (!url.starts_with("https://") || url.contains(char::is_whitespace)))
        {
            return Err(failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "Notification delivery is not configured.",
            ));
        }
        let jobs: Vec<Job> = serde_json::from_value(queue(&app, "claim", json!({})).await?)
            .ok()
            .filter(|jobs: &Vec<Job>| jobs.len() <= 10)
            .ok_or_else(db::unavailable)?;
        let (mut processed, mut sent, mut retried, mut failed) = (0, 0, 0, 0);
        for job in jobs {
            let mut outcome = deliver(&app, &job, &from, &key, &url).await;
            outcome["id"] = json!(job.id);
            outcome["claim_token"] = json!(job.claim_token);
            let result = queue(&app, "finish", outcome).await?;
            processed += 1;
            match result["status"].as_str() {
                Some("sent") => sent += 1,
                Some("pending") => retried += 1,
                Some("dead") => failed += 1,
                _ => {}
            }
        }
        Ok(json!({"processed":processed,"sent":sent,"retried":retried,"failed":failed}))
    }
    .await;
    result
        .map(|value| Json(value).into_response())
        .unwrap_or_else(|fail| error(fail, "error"))
}
