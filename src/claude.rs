use std::path::PathBuf;
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// The only tools Claude gets. No shell, file or code tools.
const TOOLS: &str = "WebSearch,WebFetch";

pub struct Config {
	pub model: String,
	pub max_turns: Option<u32>,
	pub data_dir: PathBuf,
}

/// A content block of a user message, in the Messages API format the CLI accepts on stdin.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
	Text { text: String },
	Image { source: ImageSource },
}

#[derive(Serialize)]
pub struct ImageSource {
	#[serde(rename = "type")]
	kind: &'static str,
	media_type: String,
	data: String,
}

impl Block {
	pub fn text(text: impl Into<String>) -> Self {
		Self::Text { text: text.into() }
	}

	pub fn image(media_type: String, data: String) -> Self {
		Self::Image {
			source: ImageSource {
				kind: "base64",
				media_type,
				data,
			},
		}
	}
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
	Result(ResultEvent),
	#[serde(other)]
	Other,
}

#[derive(Deserialize)]
struct ResultEvent {
	is_error: bool,
	subtype: String,
	result: Option<String>,
	session_id: Option<String>,
	num_turns: u32,
	duration_ms: u64,
	#[serde(default)]
	total_cost_usd: f64,
	#[serde(default)]
	usage: Value,
	#[serde(default)]
	errors: Vec<String>,
	startup_failure_reason: Option<String>,
}

struct Process {
	child: Child,
	stdin: ChildStdin,
	stdout: Lines<BufReader<ChildStdout>>,
}

/// One long-lived `claude` process holding the bot's single, global conversation.
///
/// Messages are written to its stdin as stream-json and answered one at a time, so the
/// conversation stays in order. The session ID is saved to disk so a restart resumes it.
pub struct Claude {
	config: Config,
	system_prompt: String,
	process: Option<Process>,
	session_id: Option<String>,
}

impl Claude {
	pub async fn new(config: Config) -> Result<Self> {
		fs::create_dir_all(&config.data_dir)
			.await
			.with_context(|| format!("Could not create {}", config.data_dir.display()))?;

		let session_id = fs::read_to_string(config.data_dir.join("session"))
			.await
			.ok()
			.map(|id| id.trim().to_owned())
			.filter(|id| !id.is_empty());

		Ok(Self {
			config,
			system_prompt: String::new(),
			process: None,
			session_id,
		})
	}

	/// Fills in the bot's identity. Takes effect the next time the process starts.
	pub fn set_identity(&mut self, name: &str, id: &str) {
		self.system_prompt = include_str!("../assets/prompt.txt")
			.replace("$name", name)
			.replace("$id", id);
	}

	/// Sends one user message and returns Claude's reply.
	pub async fn send(&mut self, blocks: &[Block], author: &str) -> Result<String> {
		let line = json!({
			"type": "user",
			"message": { "role": "user", "content": blocks },
		})
		.to_string();

		// A second attempt covers a crashed process or a saved session that no longer exists.
		for attempt in 0..2 {
			if self.process.is_none() {
				self.spawn()?;
			}

			let result = match self.request(&line).await {
				Ok(result) => result,
				Err(error) if attempt == 0 => {
					eprintln!("Claude process failed, restarting it: {error:#}");
					self.kill().await;
					continue;
				}
				Err(error) => return Err(error),
			};

			if let Some(reason) = &result.startup_failure_reason
				&& self.session_id.is_some()
				&& attempt == 0
			{
				eprintln!("Could not resume the saved session ({reason}), starting a new one");
				self.reset().await;
				continue;
			}

			if let Some(id) = &result.session_id
				&& self.session_id.as_ref() != Some(id)
			{
				self.save_session(id.clone()).await;
			}

			self.log_usage(&result, author).await;

			if result.is_error {
				let detail = if result.errors.is_empty() {
					result.result.unwrap_or(result.subtype)
				} else {
					result.errors.join("; ")
				};

				anyhow::bail!("Claude error: {detail}");
			}

			return Ok(result.result.unwrap_or_default());
		}

		anyhow::bail!("Could not reach Claude, try again")
	}

	/// Forgets the conversation: the next message starts a new session.
	pub async fn reset(&mut self) {
		self.kill().await;
		self.session_id = None;

		if let Err(error) = fs::remove_file(self.config.data_dir.join("session")).await
			&& error.kind() != std::io::ErrorKind::NotFound
		{
			eprintln!("Could not delete the saved session: {error}");
		}
	}

	fn spawn(&mut self) -> Result<()> {
		let workdir = self.config.data_dir.join("workdir");
		std::fs::create_dir_all(&workdir)?;

		let mut command = Command::new("claude");

		command
			.args(["--print", "--verbose"])
			.args(["--input-format", "stream-json", "--output-format", "stream-json"])
			.args(["--model", &self.config.model])
			.args(["--system-prompt", &self.system_prompt])
			.args(["--tools", TOOLS, "--allowedTools", TOOLS])
			// Ignore any settings, hooks or MCP servers that might be lying around.
			.args(["--setting-sources", "", "--strict-mcp-config"])
			.current_dir(&workdir)
			// Claude has no tool that could read it, but it has no reason to see the token either.
			.env_remove("DISCORD_TOKEN")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit())
			.kill_on_drop(true);

		if let Some(max_turns) = self.config.max_turns {
			command.args(["--max-turns", &max_turns.to_string()]);
		}

		if let Some(id) = &self.session_id {
			command.args(["--resume", id]);
		}

		let mut child = command
			.spawn()
			.context("Could not start the claude CLI, is it installed?")?;

		let stdin = child.stdin.take().context("No stdin for claude")?;
		let stdout = child.stdout.take().context("No stdout for claude")?;

		self.process = Some(Process {
			child,
			stdin,
			stdout: BufReader::new(stdout).lines(),
		});

		Ok(())
	}

	async fn request(&mut self, line: &str) -> Result<ResultEvent> {
		let process = self.process.as_mut().context("Claude is not running")?;

		process.stdin.write_all(line.as_bytes()).await?;
		process.stdin.write_all(b"\n").await?;
		process.stdin.flush().await?;

		while let Some(line) = process.stdout.next_line().await? {
			if let Ok(Event::Result(result)) = serde_json::from_str(&line) {
				return Ok(result);
			}
		}

		anyhow::bail!("claude exited unexpectedly")
	}

	async fn kill(&mut self) {
		if let Some(mut process) = self.process.take() {
			let _ = process.child.kill().await;
		}
	}

	async fn save_session(&mut self, id: String) {
		if let Err(error) = fs::write(self.config.data_dir.join("session"), &id).await {
			eprintln!("Could not save the session ID: {error}");
		}

		self.session_id = Some(id);
	}

	/// Appends one line per message to `usage.jsonl`, for working out sensible limits.
	async fn log_usage(&self, result: &ResultEvent, author: &str) {
		let usage = &result.usage;

		let entry = json!({
			"time": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default(),
			"author": author,
			"model": self.config.model,
			"ok": !result.is_error,
			"turns": result.num_turns,
			"duration_ms": result.duration_ms,
			"input_tokens": usage["input_tokens"],
			"cache_read_tokens": usage["cache_read_input_tokens"],
			"cache_write_tokens": usage["cache_creation_input_tokens"],
			"output_tokens": usage["output_tokens"],
			"web_searches": usage["server_tool_use"]["web_search_requests"],
			"api_equivalent_usd": result.total_cost_usd,
		});

		println!("usage: {entry}");

		let file = OpenOptions::new()
			.create(true)
			.append(true)
			.open(self.config.data_dir.join("usage.jsonl"))
			.await;

		let written = match file {
			Ok(mut file) => file.write_all(format!("{entry}\n").as_bytes()).await,
			Err(error) => Err(error),
		};

		if let Err(error) = written {
			eprintln!("Could not write usage log: {error}");
		}
	}
}

/// Totals from `usage.jsonl` over the last 24 hours.
pub async fn usage_summary(data_dir: &std::path::Path) -> String {
	let since = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_secs().saturating_sub(24 * 60 * 60))
		.unwrap_or_default();

	let log = fs::read_to_string(data_dir.join("usage.jsonl"))
		.await
		.unwrap_or_default();

	let entries: Vec<Value> = log
		.lines()
		.filter_map(|line| serde_json::from_str::<Value>(line).ok())
		.filter(|entry| entry["time"].as_u64().is_some_and(|time| time >= since))
		.collect();

	let sum = |key: &str| entries.iter().filter_map(|entry| entry[key].as_u64()).sum::<u64>();
	let max_turns = entries
		.iter()
		.filter_map(|entry| entry["turns"].as_u64())
		.max()
		.unwrap_or(0);
	let cost: f64 = entries
		.iter()
		.filter_map(|entry| entry["api_equivalent_usd"].as_f64())
		.sum();

	format!(
		"**Last 24 hours**\nMessages: {}\nTurns: {} total, {max_turns} max for one message\nWeb searches: {}\nTokens: {} in, {} cached, {} out\nAPI-equivalent cost: ${cost:.3} (covered by the subscription)",
		entries.len(),
		sum("turns"),
		sum("web_searches"),
		sum("input_tokens") + sum("cache_write_tokens"),
		sum("cache_read_tokens"),
		sum("output_tokens"),
	)
}
