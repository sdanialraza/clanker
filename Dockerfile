FROM rust:1-trixie AS builder

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY assets assets
COPY src src
RUN cargo build --release --locked

FROM node:lts-trixie-slim

ARG CLAUDE_CODE_VERSION=2.1.341

RUN npm install -g "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
	&& npm cache clean --force \
	&& mkdir /data \
	&& chown node:node /data

COPY --from=builder /build/target/release/clanker /usr/local/bin/clanker

ENV DATA_DIR=/data \
	CLAUDE_CONFIG_DIR=/data/claude \
	DISABLE_AUTOUPDATER=1 \
	CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1

USER node
WORKDIR /data
VOLUME /data

CMD ["clanker"]
