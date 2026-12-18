use crate::{App, Result, authenticate, db, error, failure, headers_for_browser, parse};
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::env;
use uuid::Uuid;

fn prefixed(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub async fn create_order(State(app): State<App>, headers: HeaderMap, bytes: Bytes) -> Response {
    let mut cookies = HeaderMap::new();
    let result = async {
        headers_for_browser(&app, &headers)?;
        let input = parse(&bytes)?;
        let user = authenticate(&app, &headers, &mut cookies).await?;
        let enrollment = input["enrollment_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| {
                failure(
                    StatusCode::BAD_REQUEST,
                    "A valid enrollment_id is required.",
                )
            })?;
        create(&app, &user, enrollment).await
    }
    .await;
    let mut response = result
        .map(|value| Json(value).into_response())
        .unwrap_or_else(|fail| error(fail, "error"));
    response.headers_mut().extend(cookies);
    response
}

async fn create(app: &App, user: &crate::User, enrollment: Uuid) -> Result<Value> {
    let key = env::var("RAZORPAY_KEY_ID").unwrap_or_default();
    let secret = env::var("RAZORPAY_KEY_SECRET").unwrap_or_default();
    if !(prefixed(&key, "rzp_test_") || prefixed(&key, "rzp_live_")) || secret.is_empty() {
        return Err(failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "Online payments are not configured. Contact the school.",
        ));
    }
    if key.starts_with("rzp_live_") && env::var("RAZORPAY_ALLOW_LIVE").as_deref() != Ok("true") {
        return Err(failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "Live payments are disabled.",
        ));
    }
    let details = db::dispatch(
        &app.pool,
        user,
        "get_checkout",
        json!({"enrollment_id": enrollment}),
    )
    .await
    .map_err(|(status, message)| {
        (
            if status == StatusCode::BAD_REQUEST {
                StatusCode::CONFLICT
            } else {
                status
            },
            message,
        )
    })?;
    let amount = details["amount_paise"]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(db::unavailable)?;
    if let Some(order) = details["order_id"].as_str() {
        return Ok(json!({"order_id":order,"amount":amount,"currency":"INR","key_id":key}));
    }
    let worker = db::worker(app)?;
    let upstream = app.client.post("https://api.razorpay.com/v1/orders").basic_auth(&key, Some(secret))
        .json(&json!({"amount":amount,"currency":"INR","receipt":format!("dx_{}", enrollment.simple()),
                     "notes":{"enrollment_id":enrollment}})).send().await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| failure(StatusCode::BAD_GATEWAY, "Payment provider could not create an order. Try again later."))?;
    let invalid = || failure(StatusCode::BAD_GATEWAY, "Invalid payment provider order.");
    let order = upstream.json::<Value>().await.map_err(|_| invalid())?;
    let id = order["id"]
        .as_str()
        .filter(|id| prefixed(id, "order_"))
        .ok_or_else(invalid)?;
    if order["amount"].as_i64() != Some(i64::from(amount)) || order["currency"] != "INR" {
        return Err(invalid());
    }
    let mut stored: Value = sqlx::query_scalar("select public.register_payment_order($1,$2,$3)")
        .bind(enrollment)
        .bind(id)
        .bind(amount)
        .fetch_one(worker)
        .await
        .map_err(|_| db::unavailable())?;
    stored["key_id"] = json!(key);
    Ok(stored)
}

fn valid_signature(raw: &[u8], signature: &str, secret: &str) -> bool {
    let Ok(bytes) = hex::decode(signature) else {
        return false;
    };
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(raw);
    mac.verify_slice(&bytes).is_ok()
}

pub async fn webhook(State(app): State<App>, headers: HeaderMap, bytes: Bytes) -> Response {
    let result = async {
        let secret = env::var("RAZORPAY_WEBHOOK_SECRET")
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Webhook is not configured.",
                )
            })?;
        let signature = headers
            .get("x-razorpay-signature")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !valid_signature(&bytes, signature, &secret) {
            return Err(failure(StatusCode::BAD_REQUEST, "Invalid signature."));
        }
        let body = parse(&bytes)?;
        let failed = match body["event"].as_str() {
            Some("payment.captured" | "order.paid") => false,
            Some("payment.failed") => true,
            _ => return Ok(json!({"status":"ignored"})),
        };
        let payment = &body["payload"]["payment"]["entity"];
        let invalid = || failure(StatusCode::BAD_REQUEST, "Invalid payment event.");
        let event = headers
            .get("x-razorpay-event-id")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)?;
        let id = payment["id"]
            .as_str()
            .filter(|id| prefixed(id, "pay_"))
            .ok_or_else(invalid)?;
        let order = payment["order_id"]
            .as_str()
            .filter(|id| prefixed(id, "order_"))
            .ok_or_else(invalid)?;
        let amount = payment["amount"]
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(invalid)?;
        if payment["currency"] != "INR" {
            return Err(invalid());
        }
        if payment["status"] != if failed { "failed" } else { "captured" } {
            return Err(failure(
                StatusCode::BAD_REQUEST,
                "Unexpected payment state.",
            ));
        }
        let unavailable = || {
            failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "Payment reconciliation is unavailable. Retry delivery.",
            )
        };
        let result: Value =
            sqlx::query_scalar("select public.process_payment_event($1,$2,$3,$4,$5,$6)")
                .bind(order)
                .bind(id)
                .bind(amount)
                .bind("INR")
                .bind(event)
                .bind(if failed { "failed" } else { "paid" })
                .fetch_one(db::worker(&app).map_err(|_| unavailable())?)
                .await
                .map_err(|_| unavailable())?;
        Ok(json!({"status":"success","result":result}))
    }
    .await;
    result
        .map(|value| Json(value).into_response())
        .unwrap_or_else(|fail| error(fail, "error"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signature_covers_unmodified_webhook_bytes() {
        let mut mac = Hmac::<Sha256>::new_from_slice(b"test-secret").unwrap();
        mac.update(b"{ \"value\": 1 }");
        let sig = hex::encode(mac.finalize().into_bytes());
        assert!(valid_signature(b"{ \"value\": 1 }", &sig, "test-secret"));
        assert!(!valid_signature(b"{\"value\":1}", &sig, "test-secret"));
        assert!(!valid_signature(
            b"{ \"value\": 1 }",
            "invalid",
            "test-secret"
        ));
    }
}
