# memes.600.wtf

Meme board for the [600.wtf](https://600.wtf) Nostr community. Members can upload images and videos, anyone can browse.

## Auth

Uploads require a [NIP-07](https://github.com/nostr-protocol/nips/blob/master/07.md) browser extension (Alby, nos2x). The server validates a [NIP-98](https://github.com/nostr-protocol/nips/blob/master/98.md) signed event and checks the uploader's pubkey against `nostr.json`. Each signed event is accepted only once: the ids are remembered in memory until they expire (60s clock skew), so run a single replica.

## Stack

- **Frontend** — SolidJS + Vite
- **Backend** — Rust (axum), `k256` for BIP-340 Schnorr verification, `image` + `ffmpeg` for thumbnails
- **Auth** — NIP-98 HTTP Auth (kind 27235), members from `nostr.json`

## Build & run

```bash
make build
make run
```

Runs on port `8000`. Uploads are persisted in `./uploads/`.

## Health check

`GET /healthz` (no auth) returns `200 ok` when `UPLOADS_DIR` is writable and at least one member pubkey is loaded, otherwise `503` with a short reason (`uploads dir not writable` or `no members loaded`).

## Release (GHCR)

Pushing a `v*` tag runs `cargo audit` and then publishes `ghcr.io/<owner>/<repo>` (tags: version, `major.minor`, `sha-…`, `latest`):

```bash
git tag v1.0.0 && git push origin v1.0.0
docker pull ghcr.io/<owner>/<repo>:latest
```

CI (`.github/workflows/ci.yml`) runs fmt, clippy, tests and `cargo audit` on every push/PR and weekly.

## Checks

```bash
make test    # fmt + clippy + tests
make audit   # cargo audit (RustSec advisories)
```

## Local dev

```bash
# Backend (paths default to /app/...; override for local dev)
cd backend && UPLOADS_DIR=../uploads STATIC_DIR=../frontend/dist \
  NOSTR_JSON=../nostr.json MEMBERS_JSON=../members.json cargo run

# Frontend (separate terminal)
cd frontend && npm install && npm run dev   # :5173, proxies /api → :8000
```
