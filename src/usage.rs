use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

const SUMMARY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Serialize, Deserialize)]
pub struct Usage {
	pub author: String,
	pub model: String,
	pub ok: bool,
	pub turns: u64,
	pub duration_ms: u64,
	pub input_tokens: u64,
	pub cache_read_tokens: u64,
	pub cache_write_tokens: u64,
	pub output_tokens: u64,
	pub web_searches: u64,
	pub api_equivalent_usd: f64,
}

#[derive(Serialize, Deserialize)]
struct Entry {
	time: u64,
	#[serde(flatten)]
	usage: Usage,
}

#[derive(Clone)]
pub struct UsageLog {
	path: PathBuf,
}

fn unix_now() -> Duration {
	SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

impl UsageLog {
	pub fn new(data_dir: &Path) -> Self {
		Self {
			path: data_dir.join("usage.jsonl"),
		}
	}

	pub async fn record(&self, usage: Usage) {
		let entry = Entry {
			time: unix_now().as_secs(),
			usage,
		};

		let Ok(line) = serde_json::to_string(&entry) else {
			return;
		};

		println!("usage: {line}");

		let appended = async {
			let mut file = OpenOptions::new().create(true).append(true).open(&self.path).await?;
			file.write_all(format!("{line}\n").as_bytes()).await
		};

		if let Err(error) = appended.await {
			eprintln!("Could not write to {}: {error}", self.path.display());
		}
	}

	pub async fn summary(&self) -> String {
		let since = unix_now().saturating_sub(SUMMARY_WINDOW).as_secs();
		let log = fs::read_to_string(&self.path).await.unwrap_or_default();

		let recent: Vec<Usage> = log
			.lines()
			.filter_map(|line| serde_json::from_str::<Entry>(line).ok())
			.filter(|entry| entry.time >= since)
			.map(|entry| entry.usage)
			.collect();

		let total = |field: fn(&Usage) -> u64| recent.iter().map(field).sum::<u64>();
		let most_turns = recent.iter().map(|usage| usage.turns).max().unwrap_or(0);
		let cost: f64 = recent.iter().map(|usage| usage.api_equivalent_usd).sum();

		format!(
			"**Last 24 hours**\nMessages: {}\nTurns: {} total, {most_turns} max for one message\nWeb searches: {}\nTokens: {} in, {} cached, {} out\nAPI-equivalent cost: ${cost:.3} (covered by the subscription)",
			recent.len(),
			total(|usage| usage.turns),
			total(|usage| usage.web_searches),
			total(|usage| usage.input_tokens + usage.cache_write_tokens),
			total(|usage| usage.cache_read_tokens),
			total(|usage| usage.output_tokens),
		)
	}
}
