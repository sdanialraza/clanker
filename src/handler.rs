use std::time::Duration;

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serenity::all::{
	ButtonStyle, Command, CommandInteraction, ComponentInteraction, Context, CreateAllowedMentions, CreateButton,
	CreateCommand, CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage, EditInteractionResponse,
	EventHandler, Interaction, InteractionContext, Message, MessageFlags, Ready, async_trait,
};
use tokio::sync::Mutex;

use crate::claude::{Block, Claude};
use crate::usage::UsageLog;

const DISCORD_MESSAGE_LIMIT: usize = 2000;
const GREETINGS: [&str; 3] = ["hello", "hey", "hi"];

const MAX_IMAGES_PER_MESSAGE: usize = 4;
const CLAUDE_MAX_BASE64_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = CLAUDE_MAX_BASE64_IMAGE_BYTES / 4 * 3;
const IMAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const SUPPORTED_IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

pub struct Handler {
	claude: Mutex<Claude>,
	usage_log: UsageLog,
	http: reqwest::Client,
}

fn text_after_greeting(content: &str) -> Option<String> {
	let content = content.to_lowercase();

	GREETINGS.iter().find_map(|greeting| {
		content
			.strip_prefix(greeting)
			.filter(|rest| rest.starts_with([',', ' ']))
			.map(|rest| rest.trim_start_matches([',', ' ']).to_owned())
	})
}

fn starts_with_name(text: &str, name: &str) -> bool {
	text.strip_prefix(&name.to_lowercase())
		.is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
}

async fn is_addressed_to_bot(context: &Context, message: &Message) -> bool {
	let (id, name) = {
		let user = context.cache.current_user();
		(user.id, user.name.clone())
	};

	if message.mentions_user_id(id) {
		return true;
	}

	let Some(text) = text_after_greeting(&message.content) else {
		return false;
	};

	if starts_with_name(&text, &name) {
		return true;
	}

	let Some(guild_id) = message.guild_id else {
		return false;
	};

	guild_id
		.member(context, id)
		.await
		.ok()
		.and_then(|member| member.nick)
		.is_some_and(|nickname| starts_with_name(&text, &nickname))
}

fn author_name(message: &Message) -> &str {
	message
		.member
		.as_ref()
		.and_then(|member| member.nick.as_deref())
		.unwrap_or_else(|| message.author.display_name())
}

fn truncate(text: &str) -> String {
	if text.chars().count() <= DISCORD_MESSAGE_LIMIT {
		return text.to_owned();
	}

	let mut truncated: String = text.chars().take(DISCORD_MESSAGE_LIMIT - 1).collect();
	truncated.push('…');
	truncated
}

fn image_urls(message: &Message) -> impl Iterator<Item = &str> {
	let attachments = message
		.attachments
		.iter()
		.filter(|attachment| attachment.dimensions().is_some())
		.map(|attachment| attachment.url.as_str());

	let embeds = message.embeds.iter().flat_map(|embed| {
		let image = embed.image.as_ref().and_then(|image| image.proxy_url.as_deref());
		let thumbnail = embed
			.thumbnail
			.as_ref()
			.and_then(|thumbnail| thumbnail.proxy_url.as_deref());
		image.into_iter().chain(thumbnail)
	});

	attachments.chain(embeds).take(MAX_IMAGES_PER_MESSAGE)
}

async fn download_image(http: &reqwest::Client, url: &str) -> Result<Block> {
	let response = http.get(url).send().await?.error_for_status()?;

	let media_type = response
		.headers()
		.get(reqwest::header::CONTENT_TYPE)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.split(';').next())
		.map(|value| value.trim().to_lowercase())
		.filter(|value| SUPPORTED_IMAGE_TYPES.contains(&value.as_str()))
		.ok_or_else(|| anyhow::anyhow!("unsupported image type"))?;

	let bytes = response.bytes().await?;

	if bytes.len() > MAX_IMAGE_BYTES {
		anyhow::bail!("image is over {MAX_IMAGE_BYTES} bytes");
	}

	Ok(Block::base64_image(media_type, BASE64.encode(bytes)))
}

async fn reply(context: &Context, message: &Message, content: String) -> serenity::Result<Message> {
	let delete = CreateButton::new(message.author.id.to_string())
		.label("Delete")
		.style(ButtonStyle::Danger);

	let builder = CreateMessage::new()
		.allowed_mentions(CreateAllowedMentions::new())
		.button(delete)
		.content(content)
		.flags(MessageFlags::SUPPRESS_EMBEDS)
		.reference_message(message);

	message.channel_id.send_message(context, builder).await
}

impl Handler {
	pub fn new(claude: Claude, usage_log: UsageLog) -> Result<Self> {
		Ok(Self {
			claude: Mutex::new(claude),
			usage_log,
			http: reqwest::Client::builder().timeout(IMAGE_DOWNLOAD_TIMEOUT).build()?,
		})
	}

	async fn images(&self, message: &Message) -> Vec<Block> {
		let mut images = Vec::new();

		for url in image_urls(message) {
			match download_image(&self.http, url).await {
				Ok(image) => images.push(image),
				Err(error) => eprintln!("Skipped image {url}: {error}"),
			}
		}

		images
	}

	async fn command_create(&self, context: &Context, command: &CommandInteraction) -> Result<()> {
		match command.data.name.as_str() {
			"clear-history" => {
				command.defer(context).await?;
				self.claude.lock().await.reset().await;

				let response = EditInteractionResponse::new().content("Cleared the chat history!");
				command.edit_response(context, response).await?;
			}
			"usage" => {
				let message = CreateInteractionResponseMessage::new()
					.content(self.usage_log.summary().await)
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

	async fn message_create(&self, context: &Context, message: &Message) -> Result<()> {
		let _typing = message.channel_id.start_typing(&context.http);
		let mut blocks = Vec::new();

		if let Some(replied_to) = &message.referenced_message {
			blocks.push(Block::text(format!(
				"(Replying to {}: {})",
				author_name(replied_to),
				replied_to.content_safe(&context.cache)
			)));

			blocks.extend(self.images(replied_to).await);
		}

		let author = author_name(message);

		blocks.push(Block::text(format!(
			"{author}: {}",
			message.content_safe(&context.cache)
		)));
		blocks.extend(self.images(message).await);

		let response = self.claude.lock().await.send(&blocks, author).await?;

		let content = if response.trim().is_empty() {
			"-# (empty)".into()
		} else {
			truncate(&response)
		};

		reply(context, message, content).await?;

		Ok(())
	}
}

#[async_trait]
impl EventHandler for Handler {
	async fn interaction_create(&self, context: Context, interaction: Interaction) {
		let result = match &interaction {
			Interaction::Command(command) => self.command_create(&context, command).await,
			Interaction::Component(component) => Self::component_create(&context, component).await,
			_ => return,
		};

		let Err(error) = result else {
			return;
		};

		let message = CreateInteractionResponseMessage::new()
			.content(format!(":no_entry_sign: {error}"))
			.ephemeral(true);

		let response = CreateInteractionResponse::Message(message);

		let responded = match &interaction {
			Interaction::Command(command) => command.create_response(&context, response).await,
			Interaction::Component(component) => component.create_response(&context, response).await,
			_ => return,
		};

		if responded.is_err() {
			eprintln!("An error occurred: {error}");
		}
	}

	async fn message(&self, context: Context, message: Message) {
		if message.author.bot && message.webhook_id.is_none() {
			return;
		}

		if !is_addressed_to_bot(&context, &message).await {
			return;
		}

		if let Err(error) = self.message_create(&context, &message).await
			&& reply(&context, &message, truncate(&format!(":no_entry_sign: {error}")))
				.await
				.is_err()
		{
			eprintln!("An error occurred: {error}");
		}
	}

	async fn ready(&self, context: Context, ready: Ready) {
		self.claude
			.lock()
			.await
			.set_identity(&ready.user.name, &ready.user.id.to_string());

		let commands = vec![
			CreateCommand::new("clear-history")
				.add_context(InteractionContext::Guild)
				.description("Clears the chat history"),
			CreateCommand::new("usage")
				.add_context(InteractionContext::Guild)
				.description("Shows how much the bot was used in the last 24 hours"),
		];

		if let Err(error) = Command::set_global_commands(&context, commands).await {
			eprintln!("Could not register slash commands: {error}");
		}

		println!("{} is running!", ready.user.name);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn is_greeting(content: &str, name: &str) -> bool {
		text_after_greeting(content).is_some_and(|text| starts_with_name(&text, name))
	}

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

		let truncated = truncate(&"é".repeat(DISCORD_MESSAGE_LIMIT + 10));

		assert_eq!(truncated.chars().count(), DISCORD_MESSAGE_LIMIT);
		assert!(truncated.ends_with('…'));
	}
}
