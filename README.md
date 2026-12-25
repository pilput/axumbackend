# Axum Backend

Rust backend (Axum + SeaORM + PostgreSQL) for the Pilput platform. It is a port of the Go `echobackend` and keeps its API behaviour: response envelope, validation errors, rate limits and Redis key layout.

## Features

- **Auth**: register/login, rotating refresh tokens with sessions, password reset by email, activity logs, GitHub OAuth (one-time exchange code). Passwords use Argon2id; legacy bcrypt hashes are upgraded on login.
- **Blog**: posts, tags, comments, likes, bookmarks (with folders), views, follows, reports and moderation, notifications, statistics.
- **Guilds**: communities with members, channels and messages, with realtime delivery over SSE.
- **AI chat**: conversations and messages via OpenRouter, with SSE streaming and generated titles.
- **AI article generation**: streams an HTML draft article (SSE, may include Mermaid diagrams as `<pre><code class="language-mermaid">`) from a prompt, tone, length, optional title and optional OpenRouter model for the create/edit-post page; nothing is stored.
- **Holdings**: investment portfolio with analytics, corporate actions, and stock/exchange-rate quotes.
- **Platform**: global and per-route rate limiting, optional Redis cache (fail-open), S3 uploads, SMTP/Resend email, structured logging, graceful shutdown, Docker.

## Quick Start

### 1. Set up environment

```bash
cp .env.example .env
```

Edit `.env` with your database credentials:

```env
PORT=8080
DATABASE_URL="postgresql://postgres:password@localhost:5432/axumbackend"
DB_POOL_MAX_OPEN=5
JWT_SECRET="change-this-to-at-least-32-characters"
FRONTEND_RESET_PASSWORD_URL="http://localhost:3000/reset-password"
FRONTEND_DELETE_ACCOUNT_URL="http://localhost:3000/confirm-delete-account"
SMTP_HOST=""
SMTP_FROM="noreply@pilput.net"
```

### 2. Run the application

```bash
cargo run
```

Server starts on `http://localhost:8080`

## API Endpoints

All routes are under `/api` unless noted. Responses use the `{ success, message, data, error, meta }` envelope. `Auth` = Bearer JWT; `Admin` = super admin (checked in the DB).

| Area | Endpoints |
|------|-----------|
| Health | `GET /`, `GET /health` |
| Auth | `POST /auth/register`, `/auth/login`, `/auth/refresh`, `/auth/logout`, `/auth/forgot-password`, `/auth/reset-password`, `/auth/check-username`; `GET/PUT /auth/profile`; `PATCH /auth/password`; `POST /auth/account/delete-request`, `/auth/account/delete-confirm`; `POST /auth/sessions/revoke-all`; `DELETE /auth/sessions/{user_id}` (Admin); `GET /auth/activity-logs[/recent\|/failed-logins]` |
| Web sessions | `POST /auth/web/login`, `/auth/web/refresh`, `/auth/web/logout`, `/auth/web/oauth/exchange` (see below) |
| GitHub OAuth | `GET /auth/oauth/github`, `GET /auth/oauth/github/callback` (web only) |
| Posts | `GET/POST /posts`; `GET/PUT/DELETE /posts/{id}`; `GET /posts/random`, `/trending`, `/sitemap`, `/me`, `/feed/for-you`, `/tag/{tag}`, `/username/{username}`, `/u/{username}/{slug}`; `GET/PUT/DELETE /posts/me/{id}`; `POST /posts/image`; stats: `/posts/stats`, `/stats/engagement`, `/me/analytics[/likes-by-month]` |
| Post engagement | `POST/DELETE /posts/{id}/like`, `GET /posts/{id}/likes\|like-stats\|liked`; `POST /posts/{id}/view`, `GET /posts/{id}/views\|view-stats\|viewed` |
| Moderation | `POST/GET /posts/{id}/reports`, `GET /posts/reports`, `GET /posts/reports/stats`, `POST/GET /posts/{id}/moderation` |
| Comments | `GET/POST /posts/{id}/comments` (public: `visible` only), `PUT/DELETE /posts/{id}/comments/{comment_id}` (delete: author, post owner or admin), `PATCH /posts/{id}/comments/{comment_id}/status` (post owner or admin: `visible\|hidden\|spam`; hide/spam/delete mark pending reports reviewed); reports: `POST /posts/{id}/comments/{comment_id}/reports` (any user), `GET/PATCH` same path (post owner or admin: list, resolve `reviewed\|dismissed`); dashboard: `GET /posts/me/comments` (`post_id`, `status` incl. `reported`, `search`, `limit`, `offset`), `GET /posts/me/comments/counts` |
| Tags | `GET/POST /tags`, `GET/PUT/DELETE /tags/{id}`, `GET /tags/stats\|trending\|sitemap` |
| Users | `GET/POST /users`, `GET/PUT/DELETE /users/{id}`, `GET /users/me`, `/users/stats`, `/users/username/{username}`, `POST /users/me/image`, `POST /users/{id}/restore`; follows: `POST /users/follow`, `DELETE /users/{id}/follow`, `GET /users/{id}/followers\|following\|follow-stats\|follow-status\|mutual-follows` |
| Bookmarks | `GET /bookmarks`, `POST/PATCH /bookmarks/{id}`, `PATCH /bookmarks/{id}/move`, `GET/POST /bookmarks/folders`, `PATCH/DELETE /bookmarks/folders/{folder_id}` |
| Notifications | `GET /notifications`, `GET /notifications/unread-count`, `PATCH /notifications/read-all`, `PATCH /notifications/{id}/read` |
| Guilds | `GET/POST /guilds`, `GET /guilds/me` (`?can_publish=true` for those you may publish as), `GET/PATCH/DELETE /guilds/{slug}`, `GET /guilds/{slug}/members`, `POST /guilds/{slug}/join`, `DELETE /guilds/{slug}/leave`, channels and messages under `/guilds/{slug}/channels/...` (plus an SSE stream), `GET /guilds/{slug}/posts`, `DELETE /guilds/{slug}/posts/{id}`; `PUT/DELETE /posts/me/{id}/guild` publishes or withdraws your post |
| AI chat | `GET/POST /chat/conversations`, `POST /chat/conversations/stream`, `GET/PUT/DELETE /chat/conversations/{id}`, `GET/POST /chat/conversations/{id}/messages`, `POST .../messages/stream`, `GET/DELETE /chat/messages/{id}` |
| AI article | `POST /ai/generate-article` (SSE; 20/hour), `GET /ai/models` (text models, cached 1 hour, plus the default). Both are super admin only and answer 503 when OpenRouter is not configured |
| Holdings | `GET/POST /holdings`, `GET/PUT/DELETE /holdings/{id}`, `GET /holdings/summary\|trends\|compare\|monthly\|calendar`, `POST /holdings/duplicate\|sync`, `GET /holding-types` |
| Exchange rates | `GET /exchange-rates` |

The routers in `src/handlers/` are the source of truth for the exact list.

### Web and Native Sessions

Both use the same session table, rotation and reuse detection. Only the refresh token's transport differs:

- **Web** (`/api/auth/web/*`): an `HttpOnly; SameSite=Strict` host-only cookie (`__Host-refresh_token`), never in a body. Requests need `credentials: "include"`, and their `Origin` must equal the origin of `FRONTEND_URL` (403 otherwise). CORS credentials are enabled only for that origin on these routes, so `FRONTEND_URL` must be set in production. With an `http://` `FRONTEND_URL` (local development) the cookie is a plain `refresh_token` without `Secure`.
- **Native** (`/api/auth/login`, `/refresh`, `/logout`): the refresh token in the JSON body. These routes never read the cookie.

GitHub login codes can only be redeemed at `/api/auth/web/oauth/exchange`. There is no JSON exchange: the code is visible to scripts on the frontend, so it must not buy a readable refresh token. A native GitHub login needs its own flow (PKCE, with the client type bound to the code).

### Password Reset and Account Deletion Email

`POST /api/auth/forgot-password` always returns the same success response for registered and unregistered emails. Like echobackend, the email is queued in-process (capacity 128) and delivered by 2 background workers, so the request never waits on delivery:

| Variable | Description |
|----------|-------------|
| `SMTP_HOST` / `SMTP_PORT` | SMTP server (delivery is enabled when `SMTP_HOST` is set) |
| `SMTP_USERNAME` / `SMTP_PASSWORD` | Optional credentials (PLAIN auth) |
| `SMTP_TLS` | `true` for implicit TLS (port 465); otherwise STARTTLS when offered |
| `SMTP_TIMEOUT_SECONDS` / `SMTP_TASK_TIMEOUT_SECONDS` | Per-operation and per-email timeouts |
| `SMTP_FROM` (alias `EMAIL_FROM`) | Sender email address |
| `RESEND_API_KEY` | axum-only fallback transport, used when `SMTP_HOST` is empty |
| `FRONTEND_RESET_PASSWORD_URL` | Frontend reset page; backend appends `?token=...` |
| `FRONTEND_DELETE_ACCOUNT_URL` | Frontend page confirming an account deletion (default `http://localhost:3000/confirm-delete-account`); backend appends `?token=...` |

If no transport is configured, the reset token is still created and a `devMode: true` activity log is recorded (the link itself is never logged).

Deleting an account needs email confirmation: `POST /api/auth/account/delete-request` (authenticated, 3 per 5 min) emails a one-time link valid for 30 minutes, and `POST /api/auth/account/delete-confirm` with `{"token": "..."}` (no auth, 5 per 5 min) soft-deletes the account and revokes its sessions. Without a configured transport the request answers 503 and creates no token. Tokens live in `account_deletion_tokens` (echobackend migration `20261109120000`).

## Development

```bash
# Build
cargo build

# Run
cargo run

# Test (no database or Redis needed)
cargo test

# Format
cargo fmt

# Lint
cargo clippy
```

CI (`.github/workflows/docker-build.yml`) runs `cargo fmt --all -- --check`, `cargo clippy --all-targets --locked -- -D warnings` and `cargo test --locked` on Rust 1.98 before building the image, so clippy warnings fail the build.

## Docker

```bash
docker build -t axumbackend .
docker run -p 8080:8080 --env-file .env axumbackend
```

## Project Structure

```
src/
├── main.rs         # Entry point
├── state.rs        # Shared AppState
├── config/         # Env-based configuration (env.rs parsing helpers, loader.rs per-section loaders, types.rs)
├── handlers/       # Routes + HTTP handlers (per domain; large ones are folders: auth/, post/)
├── services/       # Business logic (large ones are folders: auth/, post/, holding/, chat/)
├── dto/            # Request/query input types
├── models/         # Response types
├── entities/       # SeaORM entities
├── http/           # Extractors, responses, errors, middleware, rate limit
├── infra/          # Database, cache, storage, email, realtime
├── clients/        # Third-party API clients
└── domain/         # Slug, antispam
```

The database schema is managed outside this repo (no migrations); entities must match it.

## Tech Stack

- **Framework**: Axum 0.8
- **Database**: PostgreSQL via SeaORM 2.0 (sqlx)
- **Async runtime**: Tokio
- **Serialization**: Serde
- **Validation**: garde
- **Cache / pub-sub**: Redis or Valkey (optional)
- **Storage / email**: S3-compatible (rusty-s3), SMTP (lettre) or Resend
