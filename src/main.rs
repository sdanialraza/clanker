use std::env::var;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use dotenvy::dotenv;
use serenity::all::{ActivityData, Client, GatewayIntents};
use tokio::main;

mod claude;
mod handler;
mod usage;

use crate::claude::Claude;
use crate::handler::Handler;
use crate::usage::UsageLog;

#[main]
async fn main() -> Result<()> {
	let _ = dotenv();

	let token = var("DISCORD_TOKEN").context("DISCORD_TOKEN is not set")?;
	let model = claude::parse_model(&var("CLAUDE_MODEL").unwrap_or_else(|_| "sonnet".into()))?;
	let data_dir = PathBuf::from(var("DATA_DIR").unwrap_or_else(|_| "data".into()));

	let max_turns = var("CLAUDE_MAX_TURNS")
		.ok()
		.filter(|value| !value.trim().is_empty())
		.map(|value| value.trim().parse())
		.transpose()
		.context("CLAUDE_MAX_TURNS must be a whole number")?;

	let usage_log = UsageLog::new(&data_dir);
	let claude = Claude::new(model, max_turns, &data_dir, usage_log.clone()).await?;

	let intents = GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT;

	let mut client = Client::builder(token, intents)
		.activity(ActivityData::custom("Awaiting your prompts"))
		.event_handler(Handler::new(claude, usage_log)?)
		.await?;

	client.start().await?;

	Ok(())
}
