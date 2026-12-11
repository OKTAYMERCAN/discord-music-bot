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

/// Options every yt-dlp run shares.
fn common_args(command: &mut Command) {
    let tools = crate::setup::tools();
    command.env("PATH", &tools.path);
    if let Some(cookies) = &tools.cookies {
        command.arg("--cookies").arg(cookies);
    }
    command
        .args(["--no-playlist", "--no-warnings"])
        // Keeps non-English titles intact on Windows.
        .args(["--encoding", "utf-8"])
        // Only these sites, so users cannot point the bot at arbitrary addresses.
        .args(["--use-extractors", "youtube.*,soundcloud.*"])
        // YouTube needs a JavaScript runtime (Deno or Node 22+).
        .args(["--js-runtimes", "deno", "--js-runtimes", "node"]);
}

async fn ytdlp(extra: &[&str], query: &str) -> Result<Value, Error> {
    let mut command = Command::new(&crate::setup::tools().ytdlp);
    common_args(&mut command);
    let mut command = tokio::process::Command::from(command);
    let run = command
        .arg("-J")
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
        return Err(explain(String::from_utf8_lossy(&output.stderr).trim()).into());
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

/// Turns the usual yt-dlp failures into advice the user can act on.
/// Anything unknown is passed through unchanged.
fn explain(stderr: &str) -> String {
    let lower = stderr.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    let hint = if has(&["confirm your age", "age-restricted", "age restricted", "inappropriate for some users"]) {
        "This video is age-restricted. Put a cookies.txt from a signed-in YouTube account next to the bot (see the README)."
    } else if has(&["not a bot", "confirm you’re not", "confirm you're not"]) {
        "YouTube wants a sign-in check for this connection. Put a cookies.txt next to the bot (see the README), or try again later."
    } else if has(&["private video"]) {
        "This video is private."
    } else if has(&["members-only", "members only", "join this channel"]) {
        "This video is for channel members only."
    } else if has(&["not available in your country", "blocked it in your country", "geo-restrict", "geo restrict", "who has blocked it"]) {
        "This video is blocked in the country the bot runs in."
    } else if has(&["premieres in", "live event will begin", "this live event"]) {
        "This live stream or premiere has not started yet."
    } else if has(&["video unavailable", "has been removed", "no longer available", "account associated with this video has been terminated"]) {
        "This video was removed or is unavailable."
    } else if has(&["http error 429", "too many requests"]) {
        "YouTube is limiting requests from this connection. Wait a few minutes and try again."
    } else if has(&["requested format is not available", "only images are available"]) {
        "YouTube gave no playable audio. Restart the bot so yt-dlp updates; if it keeps happening, add cookies.txt (see the README)."
    } else {
        return stderr.to_string();
    };
    let detail = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    format!("{hint}\n(yt-dlp: {detail})")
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

/// yt-dlp downloads the audio itself and hands it to ffmpeg through a pipe.
/// Giving ffmpeg the stream address directly fails with "403 Forbidden" on many
/// videos, because YouTube only accepts the way yt-dlp requests the data.
pub async fn audio_input(song: &Song) -> Result<Input, Error> {
    let tools = crate::setup::tools();

    let mut download = Command::new(&tools.ytdlp);
    common_args(&mut download);
    download
        .args(["-q", "--no-progress", "-f", "bestaudio/best", "-o", "-", "--", &song.url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut download = download.spawn().map_err(|e| format!("could not run yt-dlp: {e}"))?;

    // yt-dlp reports problems (age limit, sign-in check...) here; show them in the log.
    if let Some(stderr) = download.stderr.take() {
        let title = song.title.clone();
        std::thread::spawn(move || {
            let text = std::io::read_to_string(stderr).unwrap_or_default();
            if !text.trim().is_empty() {
                tracing::warn!("yt-dlp for \"{title}\": {}", explain(text.trim()));
            }
        });
    }
    let audio = download.stdout.take().ok_or("could not read from yt-dlp")?;

    let mut convert = Command::new(&tools.ffmpeg);
    convert
        .args(["-nostdin", "-loglevel", "error", "-i", "pipe:0"])
        .args(["-vn", "-f", "wav", "-c:a", "pcm_f32le", "-ar", "48000", "-ac", "2", "pipe:1"])
        .stdin(Stdio::from(audio))
        .stdout(Stdio::piped());
    let convert = match convert.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = download.kill();
            let _ = download.wait();
            return Err(format!("could not run ffmpeg: {e}").into());
        }
    };

    // The last process is the audio source; songbird stops both when the song ends.
    Ok(ChildContainer::from(vec![download, convert]).into())
}

#[cfg(test)]
mod tests {
    use super::explain;

    #[test]
    fn known_errors_get_advice() {
        let age = explain("ERROR: [youtube] abc: Sign in to confirm your age. This video may be inappropriate for some users.");
        assert!(age.contains("age-restricted") && age.contains("yt-dlp:"));
        assert!(explain("ERROR: [youtube] x: Sign in to confirm you\u{2019}re not a bot").contains("sign-in check"));
        assert!(explain("ERROR: [youtube] x: Private video. Sign in if you've been granted access").contains("private"));
        assert!(explain("ERROR: HTTP Error 429: Too Many Requests").contains("limiting"));
        assert!(explain("ERROR: [youtube] x: Requested format is not available").contains("no playable audio"));
    }

    #[test]
    fn unknown_errors_pass_through() {
        assert_eq!(explain("ERROR: something new"), "ERROR: something new");
    }
}
