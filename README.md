# clanker

A friendly AI bot for your Discord server, powered by the Claude CLI.

## Features

- Answers when it is @mentioned, or greeted by name ("hey clanker").
- One shared conversation, kept across restarts. `/clear-history` starts a fresh one.
- Sees images attached or embedded in messages, and the message being replied to.
- Can search the web. It has no other tools: no shell, file or code access.
- Replies can be deleted by the person who asked, with the Delete button.
- `/usage` shows messages, turns and tokens for the last 24 hours.

## Running it

You need Docker with Compose, a Discord bot token, and a Claude subscription.

1. Create a bot in the [Discord Developer Portal](https://discord.com/developers/applications), enable the
   **Message Content** intent, and invite it to your server.
2. Get a Claude token by running `claude setup-token` wherever you have Claude Code installed. Without Claude Code,
   run it from the image instead: `docker compose run --rm clanker claude setup-token`.
3. Copy `.env.example` to `.env` and fill it in.
4. Run `docker compose up -d --build`.

Slash commands are registered on startup. Logs: `docker compose logs -f`.

## Configuration

| Variable                  | Description                                                                        |
| ------------------------- | ---------------------------------------------------------------------------------- |
| `DISCORD_TOKEN`           | The bot's token.                                                                   |
| `CLAUDE_CODE_OAUTH_TOKEN` | Token from `claude setup-token`. Usage counts against that subscription's limits. |
| `CLAUDE_MODEL`            | `haiku`, `sonnet` (default), `opus`, or a full `claude-...` model ID.              |
| `CLAUDE_MAX_TURNS`        | Optional cap on agent turns per message (e.g. web search rounds). Empty = none.    |

The system prompt is in `assets/prompt.txt` and is built into the binary.

## How it works

The bot keeps one `claude` process running and talks to it over stdin/stdout as stream-json, so there is no start-up
cost per message. Messages are answered one at a time, in order. The session ID is saved in the `data` volume and
resumed after a restart; Claude Code compacts the conversation itself when it gets long.

Every reply is logged to `/data/usage.jsonl` in the volume:

```sh
docker compose exec clanker cat /data/usage.jsonl
```

## Security

Claude only has the `WebSearch` and `WebFetch` tools, ignores settings files and MCP servers, and never sees the
Discord token. As a second layer, the container runs as a non-root user with a read-only filesystem, no Linux
capabilities and `no-new-privileges`; only the `data` volume and `/tmp` are writable.

## Development

Run it without Docker with `cargo run`: the `claude` CLI must be on your `PATH`, and either be logged in or have
`CLAUDE_CODE_OAUTH_TOKEN` set. Data goes to `./data` (set `DATA_DIR` to change that).
