use std::env::var;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use dotenvy::dotenv;
use serenity::all::{ActivityData, Client, GatewayIntents};
use serenity::prelude::TypeMapKey;
use tokio::main;
use tokio::sync::Mutex;

mod claude;
mod handler;

use crate::claude::{Claude, Config};
use crate::handler::Handler;

struct State;

pub struct BotState {
	/// Locked for a whole request, so messages are answered one at a time and in order.
	claude: Mutex<Claude>,
	data_dir: PathBuf,
	http: reqwest::Client,
}

impl TypeMapKey for State {
	type Value = Arc<BotState>;
}

/// Accepts the CLI's model aliases (`sonnet`, `opus[1m]`, ...) or a full Claude model ID.
fn parse_model(model: &str) -> Result<String> {
	let model = model.trim();
	let base = model.strip_suffix("[1m]").unwrap_or(model);

	if matches!(base, "haiku" | "sonnet" | "opus" | "fable") || base.starts_with("claude-") {
		Ok(model.to_owned())
	} else {
		anyhow::bail!("CLAUDE_MODEL must be a Claude model alias (haiku, sonnet, opus, fable) or ID (claude-...)")
	}
}

#[main]
async fn main() -> Result<()> {
	let _ = dotenv();

	let token = var("DISCORD_TOKEN").context("DISCORD_TOKEN is not set")?;
	let intents = GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT;

	let model = parse_model(&var("CLAUDE_MODEL").unwrap_or_else(|_| "sonnet".into()))?;

	let max_turns = var("CLAUDE_MAX_TURNS")
		.ok()
		.filter(|value| !value.trim().is_empty())
		.map(|value| value.trim().parse())
		.transpose()
		.context("CLAUDE_MAX_TURNS must be a whole number")?;

	let data_dir = PathBuf::from(var("DATA_DIR").unwrap_or_else(|_| "data".into()));

	let config = Config {
		model,
		max_turns,
		data_dir: data_dir.clone(),
	};

	let state = BotState {
		claude: Mutex::new(Claude::new(config).await?),
		data_dir,
		http: reqwest::Client::builder().user_agent(env!("CARGO_PKG_NAME")).build()?,
	};

	let mut client = Client::builder(token, intents)
		.activity(ActivityData::custom("Awaiting your prompts"))
		.event_handler(Handler)
		.type_map_insert::<State>(Arc::new(state))
		.await?;

	client.start().await?;

	Ok(())
}
