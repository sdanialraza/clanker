use std::sync::Arc;

use anyhow::{Error, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serenity::all::{
	ButtonStyle, Command, CommandInteraction, ComponentInteraction, Context, CreateAllowedMentions, CreateButton,
	CreateCommand, CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage, EditInteractionResponse,
	EventHandler, Interaction, InteractionContext, Message, MessageFlags, Ready, async_trait,
};

use crate::claude::{Block, usage_summary};
use crate::{BotState, State};

/// Discord's message length limit, in characters.
const MAX_LENGTH: usize = 2000;

/// Images per Discord message that are passed on to Claude.
const MAX_IMAGES: usize = 4;

/// Claude accepts images up to 5 MB once base64-encoded, which is about 3.75 MB raw.
const MAX_IMAGE_BYTES: usize = 3_750_000;

const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

pub struct Handler;

async fn state(context: &Context) -> Result<Arc<BotState>> {
	context
		.data
		.read()
		.await
		.get::<State>()
		.cloned()
		.ok_or_else(|| Error::msg("Could not get the bot state!"))
}

/// Whether a message starts with a greeting followed by the bot's name, like "hey, clanker".
fn is_greeting(content: &str, name: &str) -> bool {
	let content = content.to_lowercase();
	let name = name.to_lowercase();

	["hello", "hey", "hi"].iter().any(|greeting| {
		content
			.strip_prefix(greeting)
			.filter(|rest| rest.starts_with([',', ' ']))
			.map(|rest| rest.trim_start_matches([',', ' ']))
			.and_then(|rest| rest.strip_prefix(&name))
			.is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
	})
}

/// The name people see: server nickname, then display name, then username.
fn author_name(message: &Message) -> &str {
	message
		.member
		.as_ref()
		.and_then(|member| member.nick.as_deref())
		.unwrap_or_else(|| message.author.display_name())
}

/// Cuts a reply down to Discord's limit. The prompt asks for short replies; this is the fallback.
fn truncate(text: &str) -> String {
	if text.chars().count() <= MAX_LENGTH {
		return text.to_owned();
	}

	let mut cut: String = text.chars().take(MAX_LENGTH - 1).collect();
	cut.push('…');
	cut
}

/// Downloads the images attached or embedded in a message, skipping any Claude can't take.
async fn images(http: &reqwest::Client, message: &Message) -> Vec<Block> {
	let attachments = message
		.attachments
		.iter()
		.filter(|attachment| attachment.dimensions().is_some())
		.map(|attachment| attachment.url.clone());

	let embeds = message.embeds.iter().flat_map(|embed| {
		let image = embed.image.as_ref().map(|image| image.url.clone());
		let thumbnail = embed.thumbnail.as_ref().map(|thumbnail| thumbnail.url.clone());
		image.into_iter().chain(thumbnail)
	});

	let mut blocks = Vec::new();

	for url in attachments.chain(embeds).take(MAX_IMAGES) {
		match download(http, &url).await {
			Ok(block) => blocks.push(block),
			Err(error) => eprintln!("Skipped image {url}: {error}"),
		}
	}

	blocks
}

async fn download(http: &reqwest::Client, url: &str) -> Result<Block> {
	let response = http.get(url).send().await?.error_for_status()?;

	let media_type = response
		.headers()
		.get(reqwest::header::CONTENT_TYPE)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.split(';').next())
		.map(|value| value.trim().to_lowercase())
		.filter(|value| IMAGE_TYPES.contains(&value.as_str()))
		.ok_or_else(|| Error::msg("not a supported image type"))?;

	if response
		.content_length()
		.is_some_and(|length| length > MAX_IMAGE_BYTES as u64)
	{
		anyhow::bail!("too large");
	}

	let bytes = response.bytes().await?;

	if bytes.len() > MAX_IMAGE_BYTES {
		anyhow::bail!("too large");
	}

	Ok(Block::image(media_type, BASE64.encode(bytes)))
}

impl Handler {
	async fn command_create(context: &Context, command: &CommandInteraction) -> Result<()> {
		let state = state(context).await?;

		match command.data.name.as_str() {
			"clear-history" => {
				// Waiting for an in-progress reply can take longer than Discord's 3 second window.
				command.defer(context).await?;

				state.claude.lock().await.reset().await;

				let response = EditInteractionResponse::new().content("Cleared the chat history!");
				command.edit_response(context, response).await?;
			}
			"usage" => {
				let message = CreateInteractionResponseMessage::new()
					.content(usage_summary(&state.data_dir).await)
					.ephemeral(true);

				command
					.create_response(context, CreateInteractionResponse::Message(message))
					.await?;
			}
			_ => {}
		}

		Ok(())
	}

	async fn component_create(context: &Context, component: &ComponentInteraction) -> Result<()> {
		if component.user.id.to_string() != component.data.custom_id {
			anyhow::bail!("{} did not reply to you!", context.cache.current_user().name);
		}

		component.message.delete(context).await?;

		Ok(())
	}

	async fn message_create(context: &Context, message: &Message) -> Result<()> {
		// Keeps showing "typing..." until dropped, however long Claude takes.
		let _typing = message.channel_id.start_typing(&context.http);

		let state = state(context).await?;
		let mut blocks = Vec::new();

		if let Some(reply) = &message.referenced_message {
			blocks.push(Block::text(format!(
				"(Replying to {}: {})",
				author_name(reply),
				reply.content_safe(&context.cache)
			)));

			blocks.extend(images(&state.http, reply).await);
		}

		let author = author_name(message);

		blocks.push(Block::text(format!(
			"{author}: {}",
			message.content_safe(&context.cache)
		)));
		blocks.extend(images(&state.http, message).await);

		let response = state.claude.lock().await.send(&blocks, author).await?;

		let response = if response.trim().is_empty() {
			"-# (empty)".into()
		} else {
			truncate(&response)
		};

		let button = CreateButton::new(message.author.id.to_string())
			.label("Delete")
			.style(ButtonStyle::Danger);

		let builder = CreateMessage::new()
			.allowed_mentions(CreateAllowedMentions::new())
			.button(button)
			.content(response)
			.flags(MessageFlags::SUPPRESS_EMBEDS)
			.reference_message(message);

		message.channel_id.send_message(context, builder).await?;

		Ok(())
	}
}

#[async_trait]
impl EventHandler for Handler {
	async fn interaction_create(&self, context: Context, interaction: Interaction) {
		let result = match &interaction {
			Interaction::Command(command) => Self::command_create(&context, command).await,
			Interaction::Component(component) => Self::component_create(&context, component).await,
			_ => return,
		};

		if let Err(error) = result {
			let message = CreateInteractionResponseMessage::new()
				.content(format!(":no_entry_sign: {error}"))
				.ephemeral(true);

			let response = CreateInteractionResponse::Message(message);

			let result = match &interaction {
				Interaction::Command(command) => command.create_response(&context, response).await,
				Interaction::Component(component) => component.create_response(&context, response).await,
				_ => return,
			};

			if result.is_err() {
				eprintln!("An error occurred: {error}");
			}
		}
	}

	async fn message(&self, context: Context, message: Message) {
		if message.author.bot && message.webhook_id.is_none() {
			return;
		}

		let (id, name) = {
			let user = context.cache.current_user();
			(user.id, user.name.clone())
		};

		if !message.mentions_user_id(id) && !is_greeting(&message.content, &name) {
			return;
		}

		if let Err(error) = Self::message_create(&context, &message).await {
			let button = CreateButton::new(message.author.id.to_string())
				.label("Delete")
				.style(ButtonStyle::Danger);

			let builder = CreateMessage::new()
				.allowed_mentions(CreateAllowedMentions::new())
				.button(button)
				.content(truncate(&format!(":no_entry_sign: {error}")))
				.flags(MessageFlags::SUPPRESS_EMBEDS)
				.reference_message(&message);

			if message.channel_id.send_message(&context, builder).await.is_err() {
				eprintln!("An error occurred: {error}");
			}
		}
	}

	async fn ready(&self, context: Context, ready: Ready) {
		match state(&context).await {
			Ok(state) => state
				.claude
				.lock()
				.await
				.set_identity(&ready.user.name, &ready.user.id.to_string()),
			Err(error) => eprintln!("{error}"),
		}

		let commands = [
			CreateCommand::new("clear-history")
				.add_context(InteractionContext::Guild)
				.description("Clears the chat history"),
			CreateCommand::new("usage")
				.add_context(InteractionContext::Guild)
				.description("Shows how much the bot was used in the last 24 hours"),
		];

		if let Err(error) = Command::set_global_commands(&context, commands.to_vec()).await {
			eprintln!("Could not register slash commands: {error}");
		}

		println!("{} is running!", ready.user.name);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn greetings() {
		assert!(is_greeting("hey clanker", "clanker"));
		assert!(is_greeting("Hi, Clanker!", "clanker"));
		assert!(is_greeting("hello   clanker, what's up", "clanker"));
		assert!(is_greeting("hey big bot how are you", "Big Bot"));
		assert!(!is_greeting("hey clankers", "clanker"));
		assert!(!is_greeting("hiclanker", "clanker"));
		assert!(!is_greeting("they clanker", "clanker"));
		assert!(!is_greeting("hey there clanker", "clanker"));
	}

	#[test]
	fn truncation() {
		assert_eq!(truncate("short"), "short");
		let long = "é".repeat(MAX_LENGTH + 10);
		let cut = truncate(&long);
		assert_eq!(cut.chars().count(), MAX_LENGTH);
		assert!(cut.ends_with('…'));
	}
}
