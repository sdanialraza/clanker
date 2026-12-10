# Build the bot.
FROM rust:1-bookworm AS builder

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY assets assets
COPY src src
RUN cargo build --release --locked

# Run it next to the Claude CLI.
FROM node:22-bookworm-slim

# Pinned so an update can't change behaviour under you. Bump it deliberately.
ARG CLAUDE_CODE_VERSION=2.1.341

RUN npm install -g "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
	&& npm cache clean --force \
	&& mkdir /data \
	&& chown node:node /data

COPY --from=builder /build/target/release/clanker /usr/local/bin/clanker

# All state (Claude's session files, the saved session ID, usage.jsonl) lives in /data.
ENV DATA_DIR=/data \
	CLAUDE_CONFIG_DIR=/data/claude \
	DISABLE_AUTOUPDATER=1 \
	CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1

USER node
WORKDIR /data
VOLUME /data

CMD ["clanker"]
