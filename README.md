# visema-rust

Twitch Channel Points GIF/Sound overlay bot — Rust port of the Python
`visema` project. Viewers redeem Channel Points to show a GIF on the
broadcaster's stream or play a sound; the bot validates the input, queues
the media and broadcasts it to an OBS Browser Source overlay.

Unlike the Python original this is a **single headless binary**. No Twitch
SDK is used: the Device Code Flow, the Helix REST API and the EventSub
WebSocket protocol are spoken directly.

## Usage

```sh
visema           # run the bot
visema --bot     # dual-account mode: broadcaster + bot account
visema --verbose # debug logging
```

First launch: the terminal shows the Device Code Flow prompt (URL + code).
Open the URL in a browser and enter the code to authorize the broadcaster
account. In `--bot` mode you are prompted twice (broadcaster first, then
the bot account — the bot needs the `user:bot`, `user:read:chat` and
`user:write:chat` scopes to read another channel's chat and respond).

Tokens are stored as JSON (`{"token": ..., "refresh": ...}`) and reused on
the next start; expired access tokens are refreshed automatically.

## XDG layout

| Path | Contents |
|---|---|
| `~/.config/visema/config.yaml` | configuration (see `config.yaml.example`) |
| `~/.config/visema/.env` | optional `TWITCH_CLIENT_ID` override |
| `~/.local/state/argus/tokens/*.json` | OAuth tokens, shared store (shared store) |
| `~/.config/visema/rewards.json` | registry of reward IDs created by this app |
| `~/.local/share/visema/sounds/` | audio library (`.mp3`, `.ogg`, `.wav`) |

The `TWITCH_CLIENT_ID` environment variable overrides the built-in client
ID (a `.env` file in the config directory works too).

Tokens are not stored here. Every bot reads and writes the shared store owned
by the `twitch-auth` crate, `~/.local/state/argus/tokens/<account>.json`, and
refreshes through one lock, because Twitch rotates the refresh token on every
use. Log in with `twitch-auth login broadcaster` and `twitch-auth login bot`.

## OBS setup

Add a **Browser Source** with the URL:

```
http://localhost:9876/overlay
```

The overlay connects to the WebSocket endpoint automatically and renders
GIFs / plays sounds. `overlay.position` (`center`, `top-left`, …) and
`gif.size_percent` from `config.yaml` are applied to the served page.

## Chat commands

| Command | Effect |
|---|---|
| `!gif` | explains how to redeem a GIF |
| `!sound` | explains how to redeem a sound |
| `!soundlist` | lists the available sounds (or the configured text) |

## Notes on the Twitch protocol (2026)

- **EventSub WebSocket**: the current protocol has no in-band
  `EVENTSUB_AUTHORIZE`/`EVENTSUB_SUBSCRIBE` messages. The server sends a
  `session_welcome` (session ID at `payload.session.id`); subscriptions are
  created via REST `POST /helix/eventsub/subscriptions` with
  `transport.method = "websocket"` + the session ID; events arrive as
  `notification` messages (`metadata.subscription_type` +
  `payload.event`). Unsubscribed sessions are closed with 4003
  "connection unused" after ~10 s.
- **Channel Points rewards**: the endpoints moved from `/helix/rewards` to
  `/helix/channel_points/custom_rewards` (redemption status updates go to
  `.../custom_rewards/redemptions`); `broadcaster_id`/`reward_id`/`id` are
  query parameters, not body fields.

## Differences from the Python original

- Headless binary (the original was CLI-only).
- XDG paths instead of CWD-relative paths.
- `gif.allowed_domains` defaults to the Giphy CDN domains (the Python
  default was an empty list, which silently disabled GIF redemptions).
- `commands.gif_response` / `sound_response` default to example text
  (the Python default was an empty string).
- `overlay.position` and `gif.size_percent` are actually applied (the
  Python server never passed them to the overlay).
- The `gif_done` ack is sent by the overlay JS (the Python overlay never
  set the flag, so the queue always waited out the timeout for GIFs).
- No module-level singletons: the WebSocket manager, queue and handlers are
  constructed explicitly and shared via `Arc`.

## Development

```sh
cargo build          # build the workspace
cargo test           # run the test suite
cargo clippy         # lint
cargo fmt            # format
```

The overlay assets (`overlay/`) are embedded in the binary at compile time
(`include_str!`), so the release binary has no external file dependencies.