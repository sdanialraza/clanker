use std::fmt::{self, Display, Formatter};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

use crate::usage::{Usage, UsageLog};

const ALLOWED_TOOLS: &str = "WebSearch";
const REPLY_TIMEOUT: Duration = Duration::from_secs(3 * 60);
const MODEL_ALIASES: [&str; 4] = ["haiku", "sonnet", "opus", "fable"];

pub fn parse_model(model: &str) -> Result<String> {
	let model = model.trim();
	let without_context_suffix = model.strip_suffix("[1m]").unwrap_or(model);

	if MODEL_ALIASES.contains(&without_context_suffix) || without_context_suffix.starts_with("claude-") {
		Ok(model.to_owned())
	} else {
		anyhow::bail!(
			"CLAUDE_MODEL must be a Claude model alias ({}) or ID (claude-...)",
			MODEL_ALIASES.join(", ")
		)
	}
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Block {
	Text { text: String },
	Image { source: ImageSource },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ImageSource {
	Base64 { media_type: String, data: String },
}

impl Block {
	pub fn text(text: impl Into<String>) -> Self {
		Self::Text { text: text.into() }
	}

	pub fn base64_image(media_type: String, data: String) -> Self {
		Self::Image {
			source: ImageSource::Base64 { media_type, data },
		}
	}
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutputLine {
	Result(TurnResult),
	#[serde(other)]
	Other,
}

#[derive(Deserialize)]
struct TurnResult {
	is_error: bool,
	subtype: String,
	result: Option<String>,
	session_id: Option<String>,
	num_turns: u64,
	duration_ms: u64,
	#[serde(default)]
	total_cost_usd: f64,
	#[serde(default)]
	usage: TokenUsage,
	#[serde(default)]
	errors: Vec<String>,
	startup_failure_reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TokenUsage {
	input_tokens: u64,
	output_tokens: u64,
	cache_read_input_tokens: u64,
	cache_creation_input_tokens: u64,
	server_tool_use: ServerToolUse,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ServerToolUse {
	web_search_requests: u64,
}

impl TurnResult {
	fn saved_session_is_gone(&self) -> bool {
		self.startup_failure_reason.as_deref() == Some("resume_target_not_found")
	}

	fn to_usage(&self, model: &str, author: &str) -> Usage {
		Usage {
			author: author.to_owned(),
			model: model.to_owned(),
			ok: !self.is_error,
			turns: self.num_turns,
			duration_ms: self.duration_ms,
			input_tokens: self.usage.input_tokens,
			cache_read_tokens: self.usage.cache_read_input_tokens,
			cache_write_tokens: self.usage.cache_creation_input_tokens,
			output_tokens: self.usage.output_tokens,
			web_searches: self.usage.server_tool_use.web_search_requests,
			api_equivalent_usd: self.total_cost_usd,
		}
	}

	fn into_reply(self) -> Result<String> {
		if !self.is_error {
			return Ok(self.result.unwrap_or_default());
		}

		let detail = if self.errors.is_empty() {
			self.result.unwrap_or(self.subtype)
		} else {
			self.errors.join("; ")
		};

		anyhow::bail!("Claude error: {detail}")
	}
}

#[derive(Debug)]
struct TimedOut;

impl Display for TimedOut {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		write!(
			formatter,
			"Claude took longer than {} seconds to reply",
			REPLY_TIMEOUT.as_secs()
		)
	}
}

impl std::error::Error for TimedOut {}

struct Process {
	_child: Child,
	stdin: ChildStdin,
	stdout: Lines<BufReader<ChildStdout>>,
}

impl Process {
	async fn exchange(&mut self, message: &str) -> Result<TurnResult> {
		self.stdin.write_all(format!("{message}\n").as_bytes()).await?;
		self.stdin.flush().await?;

		while let Some(line) = self.stdout.next_line().await? {
			if let Ok(OutputLine::Result(result)) = serde_json::from_str(&line) {
				return Ok(result);
			}
		}

		anyhow::bail!("claude exited unexpectedly")
	}
}

pub struct Claude {
	model: String,
	max_turns: Option<u32>,
	system_prompt: String,
	workdir: PathBuf,
	session_file: PathBuf,
	session_id: Option<String>,
	process: Option<Process>,
	usage_log: UsageLog,
}

impl Claude {
	pub async fn new(model: String, max_turns: Option<u32>, data_dir: &Path, usage_log: UsageLog) -> Result<Self> {
		let workdir = data_dir.join("workdir");

		fs::create_dir_all(&workdir)
			.await
			.with_context(|| format!("Could not create {}", workdir.display()))?;

		let session_file = data_dir.join("session");

		let session_id = fs::read_to_string(&session_file)
			.await
			.ok()
			.map(|id| id.trim().to_owned())
			.filter(|id| !id.is_empty());

		Ok(Self {
			model,
			max_turns,
			system_prompt: String::new(),
			workdir,
			session_file,
			session_id,
			process: None,
			usage_log,
		})
	}

	pub fn set_identity(&mut self, name: &str, id: &str) {
		self.system_prompt = include_str!("../assets/prompt.txt")
			.replace("$name", name)
			.replace("$id", id);
	}

	pub async fn send(&mut self, blocks: &[Block], author: &str) -> Result<String> {
		let message = json!({
			"type": "user",
			"message": { "role": "user", "content": blocks },
		})
		.to_string();

		let result = match self.exchange(&message).await {
			Ok(result) if result.saved_session_is_gone() => {
				eprintln!("The saved session no longer exists, starting a new one");
				self.reset().await;
				self.exchange(&message).await?
			}
			Ok(result) => result,
			Err(error) if error.is::<TimedOut>() => return Err(error),
			Err(error) => {
				eprintln!("claude crashed, restarting it: {error:#}");
				self.exchange(&message).await?
			}
		};

		if let Some(id) = &result.session_id {
			self.remember_session(id).await;
		}

		self.usage_log.record(result.to_usage(&self.model, author)).await;

		result.into_reply()
	}

	pub async fn reset(&mut self) {
		self.process = None;
		self.session_id = None;

		if let Err(error) = fs::remove_file(&self.session_file).await
			&& error.kind() != ErrorKind::NotFound
		{
			eprintln!("Could not delete {}: {error}", self.session_file.display());
		}
	}

	async fn exchange(&mut self, message: &str) -> Result<TurnResult> {
		let mut process = match self.process.take() {
			Some(process) => process,
			None => self.spawn()?,
		};

		let result = timeout(REPLY_TIMEOUT, process.exchange(message))
			.await
			.map_err(|_| TimedOut)??;

		self.process = Some(process);

		Ok(result)
	}

	fn spawn(&self) -> Result<Process> {
		let mut command = Command::new("claude");

		command
			.args(["--print", "--verbose"])
			.args(["--input-format", "stream-json", "--output-format", "stream-json"])
			.args(["--model", &self.model])
			.args(["--system-prompt", &self.system_prompt])
			.args(["--tools", ALLOWED_TOOLS, "--allowedTools", ALLOWED_TOOLS])
			.args(["--setting-sources", "", "--strict-mcp-config"])
			.current_dir(&self.workdir)
			.env_remove("DISCORD_TOKEN")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.kill_on_drop(true);

		if let Some(max_turns) = self.max_turns {
			command.args(["--max-turns", &max_turns.to_string()]);
		}

		if let Some(id) = &self.session_id {
			command.args(["--resume", id]);
		}

		let mut child = command
			.spawn()
			.context("Could not start the claude CLI, is it installed?")?;

		let stdin = child.stdin.take().context("claude has no stdin")?;
		let stdout = child.stdout.take().context("claude has no stdout")?;

		Ok(Process {
			_child: child,
			stdin,
			stdout: BufReader::new(stdout).lines(),
		})
	}

	async fn remember_session(&mut self, id: &str) {
		if self.session_id.as_deref() == Some(id) {
			return;
		}

		if let Err(error) = fs::write(&self.session_file, id).await {
			eprintln!("Could not write {}: {error}", self.session_file.display());
		}

		self.session_id = Some(id.to_owned());
	}
}
