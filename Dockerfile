# Stage 1: Build SolidJS frontend
FROM node:20-alpine AS frontend-builder

WORKDIR /build

COPY frontend/package.json frontend/package-lock.json* ./
RUN npm ci

COPY frontend/ ./
RUN npm run build

# Stage 2: Build Rust backend
FROM rust:1-slim-trixie AS backend-builder

WORKDIR /build

# Cache dependencies separately from sources.
COPY backend/Cargo.toml backend/Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs && cargo build --release --locked && rm -rf src

COPY backend/src ./src
RUN touch src/main.rs && cargo build --release --locked

# Stage 3: Runtime
FROM debian:trixie-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl ffmpeg && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY nostr.json members.json /app/
RUN curl -sf --max-time 10 https://600.wtf/.well-known/nostr.json -o /app/nostr.json || echo "Using local nostr.json" && \
    curl -sf --max-time 10 https://600.wtf/members.json -o /app/members.json   || echo "Using local members.json"

COPY --from=backend-builder /build/target/release/memes-600-wtf /usr/local/bin/memes-600-wtf
COPY --from=frontend-builder /build/dist /app/static

RUN mkdir -p /app/uploads

EXPOSE 8000

CMD ["memes-600-wtf"]
