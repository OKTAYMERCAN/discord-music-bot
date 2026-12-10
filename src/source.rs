//! Finds songs with yt-dlp and streams audio with ffmpeg.

use std::process::{Command, Stdio};

use serde_json::Value;
use songbird::input::{ChildContainer, Input};

use crate::Error;

#[derive(Clone)]
pub struct Song {
    /// Tells apart two entries of the same song.
    pub id: u64,
    pub title: String,
    pub url: String,
    pub requester: String,
}

async fn ytdlp(extra: &[&str], query: &str) -> Result<Value, Error> {
    let tools = crate::setup::tools();
    let run = tokio::process::Command::new(&tools.ytdlp)
        .env("PATH", &tools.path)
        .args(["-J", "--no-playlist", "--no-warnings"])
        // Keeps non-English titles intact on Windows.
        .args(["--encoding", "utf-8"])
        // Only these sites, so users cannot point the bot at arbitrary addresses.
        .args(["--use-extractors", "youtube.*,soundcloud.*"])
        // YouTube needs a JavaScript runtime (Deno or Node 22+).
        .args(["--js-runtimes", "deno", "--js-runtimes", "node"])
        .args(extra)
        .arg("--")
        .arg(query)
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(std::time::Duration::from_secs(60), run)
        .await
        .map_err(|_| "yt-dlp timed out")?
        .map_err(|e| format!("could not run yt-dlp: {e}"))?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string().into());
    }

    let mut info: Value = serde_json::from_slice(&output.stdout)?;
    if let Some(entries) = info.get("entries").and_then(Value::as_array) {
        info = entries
            .iter()
            .find(|e| !e.is_null())
            .cloned()
            .ok_or("No results found.")?;
    }
    Ok(info)
}

pub async fn find_song(query: &str, id: u64, requester: String) -> Result<Song, Error> {
    let query = if query.starts_with("http://") || query.starts_with("https://") {
        query.to_string()
    } else {
        format!("ytsearch1:{query}")
    };
    let info = ytdlp(&["--flat-playlist"], &query).await?;
    let url = info["webpage_url"]
        .as_str()
        .or_else(|| info["url"].as_str())
        .ok_or("The result has no address.")?
        .to_string();
    let title = info["title"].as_str().unwrap_or(&url).to_string();
    Ok(Song { id, title, url, requester })
}

/// Stream addresses expire, so they are fetched right before playing.
pub async fn audio_input(song: &Song) -> Result<Input, Error> {
    let info = ytdlp(&["-f", "bestaudio/best"], &song.url).await?;
    let address = info["url"].as_str().ok_or("Could not get the audio address.")?;

    let mut command = Command::new(&crate::setup::tools().ffmpeg);
    command.args(["-nostdin", "-loglevel", "error"]);
    command.args(["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "5"]);
    if let Some(headers) = info["http_headers"].as_object() {
        let text: String = headers
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|v| format!("{k}: {v}\r\n")))
            .collect();
        command.args(["-headers", &text]);
    }
    command
        .args(["-i", address, "-vn", "-f", "wav", "-c:a", "pcm_f32le", "-ar", "48000", "-ac", "2", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped());

    let child = command.spawn().map_err(|e| format!("could not run ffmpeg: {e}"))?;
    Ok(ChildContainer::from(child).into())
}
