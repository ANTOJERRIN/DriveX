FROM node:24-bookworm-slim AS frontend
WORKDIR /app
COPY package*.json ./
RUN npm ci
COPY dist ./dist
COPY scripts ./scripts
COPY ui ./ui
RUN npm run build

FROM rust:1.100.1-bookworm AS backend
WORKDIR /app
COPY backend/rust ./backend/rust
RUN cargo build --locked --release --manifest-path backend/rust/Cargo.toml

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=frontend /app/dist ./dist
COPY --from=backend /app/backend/rust/target/release/drivex-backend /usr/local/bin/drivex-backend
USER 65534:65534
CMD ["drivex-backend"]
