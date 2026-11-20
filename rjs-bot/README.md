# rjs-bot 🌷

Send a post link. Get its original photos and videos back as Telegram files.
The bot uses `rjs-core`, including original Pinterest HEIC images.
Public YouTube videos and Shorts also work through the native Rust extractor;
YouTube playlists, live streams, and protected/SABR-only streams are excluded.

Replies are short: “On it! Getting your files 🌷” → files → “All yours ✨”.
Download errors use friendly messages; technical details stay in server logs.

## Deploy on Render Free

The bot now uses **webhooks**: Telegram delivers messages to the HTTP server.
No polling process or separate background-worker service is needed.

1. When you're ready to publish the code, push it to your GitHub repository.
   Codex will ask your permission before pushing.
2. In Render, choose **New → Blueprint** and select the repository.
   The root `render.yaml` creates a Free Docker web service.
3. Enter `TELEGRAM_BOT_TOKEN` from **@BotFather**.
4. Set `TELEGRAM_ALLOWED_USERS` to your numeric Telegram ID for a personal bot.
   If you don't know it yet, leave it empty, deploy, send `/id`, then set it in
   Render's Environment page and redeploy.
5. Render generates `TELEGRAM_WEBHOOK_SECRET` and supplies the public service URL.
   The bot registers `/telegram/webhook` with Telegram at startup.
6. Wait for the service to become healthy, then send `/start` to your bot.

For manual setup: choose **Web Service → Docker → Free**, keep the repository
root as the build context, set Dockerfile Path to `rjs-bot/Dockerfile`, and use
`/health` as the health check. Supply the same environment variables; generate
the secret yourself with `openssl rand -hex 32`. No `WEBHOOK_URL` override is
needed on Render. The container includes FFmpeg and runs as a non-root user.

**Stop the old polling bot first.** Telegram does not allow polling while a
webhook is active. Startup changes the webhook to this deployment and preserves
pending messages. Run only one deployment per bot token.

## Run locally

You need a public HTTPS tunnel forwarding to local port `10000`.

```bash
cp rjs-bot/.env.example rjs-bot/.env
```

Set your bot token, a random webhook secret, and `WEBHOOK_URL` to your tunnel's
public HTTPS base address. Then:

```bash
cargo run -p rjs-bot --release
```

Health check: `http://localhost:10000/health`.
Telegram endpoint: `POST /telegram/webhook`.

## Settings

| Variable | Purpose |
| --- | --- |
| `TELEGRAM_BOT_TOKEN` | Required token from @BotFather. |
| `TELEGRAM_WEBHOOK_SECRET` | Required random secret: 1–256 letters, numbers, `_`, or `-`. Render's Blueprint generates it. |
| `WEBHOOK_URL` | Public HTTPS base URL or full `/telegram/webhook` URL. Defaults to `RENDER_EXTERNAL_URL` on Render. |
| `PORT` | HTTP port; defaults to `10000`. Render supplies it. |
| `TELEGRAM_ALLOWED_USERS` | Optional comma-separated IDs. Empty allows anyone in private chats. `/id` works before access is granted. |
| `RJS_COOKIES_FILE` | Optional absolute path to Netscape `cookies.txt`. |
| `RJS_FORMAT` | Optional video quality, e.g. `720`; empty picks the best compatible quality. |

The app loads `rjs-bot/.env` from the repository root, or `.env` from inside
`rjs-bot`. Shell environment variables take priority. `.env` is Git-ignored;
the Docker build copies only manifests and code, not the bot's `.env`.

Login cookies belong to the operator and are shared with allowed users. Restrict
access when using them. On Render, supply a cookie file as a secret file and set
`RJS_COOKIES_FILE` to its mounted path; don't commit it or bake it into the image.

## Behavior and limits

- Private chats only; `/start`, `/help`, `/id`.
- Up to 3 links per message and 20 files per link. Profiles and boards are rejected.
- One download job at a time; 32 pending jobs maximum. A full queue returns `503`
  so Telegram retries instead of silently dropping new updates.
- The endpoint checks Telegram's secret header, limits request bodies to 64 KB,
  and remembers 2048 update IDs to avoid duplicate replies during retries.
- Telegram receives an immediate acknowledgment after queueing. The queue and
  duplicate cache are in memory: a restart can lose accepted jobs or allow a
  duplicate. This personal-use version does not promise durable delivery.
- Each message has a 10-minute processing limit. Temporary files are removed
  after sending, errors, timeouts, Ctrl+C, and SIGTERM. A forced kill can leave
  temporary files until the instance is replaced.
- Files are sent uncompressed, subject to Telegram's
  [50 MB document upload limit](https://core.telegram.org/bots/api#senddocument).
  That is an upload check, not a disk quota for unknown-size downloads.
- [Render Free](https://render.com/docs/free) sleeps after 15 minutes without
  incoming traffic and may take about a minute to wake. Telegram retries
  unsuccessful webhook deliveries. Restarts or sleep can interrupt pending jobs;
  send the link again if it wasn't delivered. Heavy network traffic can trigger
  suspension. Use this plan for light personal use.

## Checks

```bash
cargo test -p rjs-bot
cargo clippy -p rjs-bot --all-targets -- -D warnings
```

Tests use local mock Telegram responses and webhook requests. No real bot token
is needed. A live Telegram test needs a public HTTPS URL and your token.
