# DriveX: project understanding

This document describes the repository at [`411ef31d11f9`](https://github.com/ANTOJERRIN/DriveX/tree/411ef31d11f9582bff00762ea5d9f686b750beba). It is a source review inspired by the evidence-first approach in [REA](https://github.com/ANTOJERRIN/Reverse-engineer); the REA tool was not run. It describes the code inspected, not a live deployment or a complete audit.

## Problem and purpose

Coordinate driving-school plans, bookings, instructors and administration.

## Stack and responsibilities

- **Frontend:** Vanilla JavaScript, HTML and CSS in `dist/`, including PWA assets.
- **Backend:** Rust Axum service exposes authentication, driving-school RPC, payments, notification worker and calendar routes; Node/Neon gateway code is also present.
- **Data and database:** Neon PostgreSQL and Neon Auth; historical Supabase migrations remain in the repository.

## Main workflow

Learner signs in → purchases a credit plan → books a lesson, reserving a credit → instructor completes the lesson and the database consumes a credit → administrators manage operations; payment and notification routes integrate external services.

## Limits and open questions

The repository states hosted Neon migration and deployment are NOT VERIFIED and historical accounts have not been imported. This review did not access hosted services.

Further investigation should trace additional paths and run relevant checks before treating this overview as exhaustive or relying on deployment behavior.

## Evidence inspected

- [`AGENTS.md`](https://github.com/ANTOJERRIN/DriveX/blob/411ef31d11f9582bff00762ea5d9f686b750beba/AGENTS.md)
- [`backend/rust/src/main.rs`](https://github.com/ANTOJERRIN/DriveX/blob/411ef31d11f9582bff00762ea5d9f686b750beba/backend/rust/src/main.rs)
- [`backend/neon/server.mjs`](https://github.com/ANTOJERRIN/DriveX/blob/411ef31d11f9582bff00762ea5d9f686b750beba/backend/neon/server.mjs)
- [`README.md`](https://github.com/ANTOJERRIN/DriveX/blob/411ef31d11f9582bff00762ea5d9f686b750beba/README.md)
