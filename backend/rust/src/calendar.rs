use crate::{App, Result, authenticate, db, error, failure};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

#[derive(Deserialize)]
struct Lesson {
    id: Uuid,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    instructor_name: Option<String>,
    vehicle_name: Option<String>,
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\\n")
        .replace(';', "\\;")
        .replace(',', "\\,")
}

fn write_line(output: &mut String, line: &str) {
    let mut bytes = 0;
    for ch in line.chars() {
        if bytes + ch.len_utf8() > 75 {
            output.push_str("\r\n ");
            bytes = 1;
        }
        output.push(ch);
        bytes += ch.len_utf8();
    }
    output.push_str("\r\n");
}

fn event(lesson: &Lesson, generated: DateTime<Utc>) -> String {
    let time = |ts: DateTime<Utc>| ts.format("%Y%m%dT%H%M%SZ");
    let instructor = lesson
        .instructor_name
        .as_deref()
        .unwrap_or("Assigned instructor");
    let vehicle = lesson.vehicle_name.as_deref().unwrap_or("Training vehicle");
    let description = escape(&format!("Instructor: {instructor}\nVehicle: {vehicle}"));
    let mut calendar = String::new();
    for line in [
        "BEGIN:VCALENDAR".into(),
        "VERSION:2.0".into(),
        "PRODID:-//DriveX//Lessons//EN".into(),
        "BEGIN:VEVENT".into(),
        format!("UID:{}@drivex", lesson.id),
        format!("DTSTAMP:{}", time(generated)),
        format!("DTSTART:{}", time(lesson.starts_at)),
        format!("DTEND:{}", time(lesson.ends_at)),
        "SUMMARY:DriveX driving lesson".into(),
        format!("DESCRIPTION:{description}"),
        "STATUS:CONFIRMED".into(),
        "END:VEVENT".into(),
        "END:VCALENDAR".into(),
    ] {
        write_line(&mut calendar, &line);
    }
    calendar
}

pub async fn download(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let mut cookies = HeaderMap::new();
    let result: Result<_> = async {
        let user = authenticate(&app, &headers, &mut cookies).await?;
        let snapshot = db::dispatch(&app.pool, &user, "snapshot", json!({})).await?;
        let missing = || failure(StatusCode::NOT_FOUND, "Confirmed lesson not found.");
        let id = id.to_string();
        let booking = snapshot["bookings"]
            .as_array()
            .and_then(|bookings| {
                bookings
                    .iter()
                    .find(|booking| booking["id"] == id && booking["status"] == "confirmed")
            })
            .ok_or_else(missing)?;
        let lesson: Lesson =
            serde_json::from_value(booking.clone()).map_err(|_| db::unavailable())?;
        let now = Utc::now();
        if lesson.starts_at <= now || lesson.ends_at <= lesson.starts_at {
            return Err(missing());
        }
        Ok((
            [
                (header::CONTENT_TYPE, "text/calendar; charset=utf-8"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=drivex-lesson.ics",
                ),
            ],
            event(&lesson, now),
        ))
    }
    .await;
    let mut response = result
        .map(IntoResponse::into_response)
        .unwrap_or_else(|fail| error(fail, "message"));
    response.headers_mut().extend(cookies);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calendar_converts_ist_and_escapes_description() {
        let lesson = Lesson {
            id: Uuid::nil(),
            starts_at: "2027-01-04T10:30:00+05:30".parse().unwrap(),
            ends_at: "2027-01-04T11:30:00+05:30".parse().unwrap(),
            instructor_name: Some("Name, Sr.;\nNext".into()),
            vehicle_name: Some("é".repeat(90)),
        };
        let text = event(&lesson, "2027-01-01T00:00:00Z".parse().unwrap());
        assert!(text.contains("DTSTART:20270104T050000Z\r\nDTEND:20270104T060000Z"));
        assert!(text.contains("DESCRIPTION:Instructor: Name\\, Sr.\\;\\nNext\\nVehicle:"));
        assert!(text.split("\r\n").all(|line| line.len() <= 75));
    }
}
