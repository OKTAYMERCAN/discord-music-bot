//! Slash commands.

use std::sync::Arc;

use serenity::all::ChannelId;
use songbird::tracks::PlayMode;

use crate::player::{self, Player, QUEUE_LIMIT};
use crate::source::find_song;
use crate::{Context, Error};

/// Replies with a message only the caller can see.
async fn whisper(ctx: Context<'_>, text: &str) -> Result<(), Error> {
    ctx.send(poise::CreateReply::default().content(text).ephemeral(true)).await?;
    Ok(())
}

fn user_channel(ctx: Context<'_>) -> Option<ChannelId> {
    ctx.guild()?.voice_states.get(&ctx.author().id)?.channel_id
}

/// Is the caller in voice, and in the same channel as the bot?
async fn allowed_channel(ctx: Context<'_>) -> Result<Option<ChannelId>, Error> {
    let Some(channel) = user_channel(ctx) else {
        whisper(ctx, "Join a voice channel first.").await?;
        return Ok(None);
    };
    let bot_id = ctx.framework().bot_id();
    let bot_channel = ctx
        .guild()
        .and_then(|g| g.voice_states.get(&bot_id).and_then(|v| v.channel_id));
    if bot_channel.is_some_and(|b| b != channel) {
        whisper(ctx, "You need to be in my voice channel.").await?;
        return Ok(None);
    }
    Ok(Some(channel))
}

async fn active_player(ctx: Context<'_>) -> Result<Option<Arc<Player>>, Error> {
    if allowed_channel(ctx).await?.is_none() {
        return Ok(None);
    }
    let guild = ctx.guild_id().ok_or("Not in a server")?;
    let player = ctx.data().players.get(guild).await;
    if player.is_none() {
        whisper(ctx, "I am not playing anything.").await?;
    }
    Ok(player)
}

/// Play a song by name, or from a YouTube/SoundCloud link
#[poise::command(slash_command, guild_only)]
pub async fn play(
    ctx: Context<'_>,
    #[description = "Song name or link"] song: String,
) -> Result<(), Error> {
    if allowed_channel(ctx).await?.is_none() {
        return Ok(());
    }
    ctx.defer().await?;

    let found = match find_song(&song, ctx.id(), ctx.author().display_name().to_string()).await {
        Ok(found) => found,
        Err(e) => {
            let reason: String = e.to_string().chars().take(300).collect();
            ctx.say(format!("❌ Not found: {reason}")).await?;
            return Ok(());
        }
    };
    // The user may have left while we were searching.
    let Some(voice_channel) = user_channel(ctx) else {
        ctx.say("You left the voice channel.").await?;
        return Ok(());
    };

    let guild = ctx.guild_id().ok_or("Not in a server")?;
    let data = ctx.data();
    let manager = songbird::get(ctx.serenity_context()).await.ok_or("Songbird missing")?;
    let title = found.title.clone();

    let reply = {
        let slot = data.players.slot(guild);
        let mut content = slot.lock().await;

        if content.is_none() {
            match manager.join(guild, voice_channel).await {
                Ok(call) => {
                    let _ = call.lock().await.deafen(true).await;
                }
                Err(e) => {
                    let _ = manager.remove(guild).await;
                    ctx.say(format!("❌ Could not join the voice channel: {e}")).await?;
                    return Ok(());
                }
            }
        }
        let player = content.get_or_insert_with(|| {
            player::spawn(
                data.players.clone(),
                manager.clone(),
                ctx.serenity_context().http.clone(),
                guild,
                ctx.channel_id(),
            )
        });
        let mut state = player.state();
        if state.queue.len() >= QUEUE_LIMIT {
            "The queue is full.".to_string()
        } else {
            state.queue.push_back(found);
            player.added.notify_one();
            format!("➕ Added to the queue: **{title}**")
        }
    };
    ctx.say(reply).await?;
    Ok(())
}

/// Skip the current song
#[poise::command(slash_command, guild_only)]
pub async fn skip(ctx: Context<'_>) -> Result<(), Error> {
    if let Some(player) = active_player(ctx).await? {
        player.skip();
        ctx.say("⏭️ Skipped.").await?;
    }
    Ok(())
}

/// Pause the music
#[poise::command(slash_command, guild_only)]
pub async fn pause(ctx: Context<'_>) -> Result<(), Error> {
    if let Some(player) = active_player(ctx).await? {
        let track = player.state().track.clone();
        if let Some(track) = track {
            if track.pause().is_ok() {
                ctx.say("⏸️ Paused.").await?;
                return Ok(());
            }
        }
        whisper(ctx, "There is nothing to pause.").await?;
    }
    Ok(())
}

/// Resume paused music
#[poise::command(slash_command, guild_only)]
pub async fn resume(ctx: Context<'_>) -> Result<(), Error> {
    if let Some(player) = active_player(ctx).await? {
        let track = player.state().track.clone();
        if let Some(track) = track {
            let paused = matches!(track.get_info().await, Ok(i) if i.playing == PlayMode::Pause);
            if paused && track.play().is_ok() {
                ctx.say("▶️ Resumed.").await?;
                return Ok(());
            }
        }
        whisper(ctx, "Nothing is paused.").await?;
    }
    Ok(())
}

/// Show the song queue
#[poise::command(slash_command, guild_only)]
pub async fn queue(ctx: Context<'_>) -> Result<(), Error> {
    let guild = ctx.guild_id().ok_or("Not in a server")?;
    let mut lines = Vec::new();
    if let Some(player) = ctx.data().players.get(guild).await {
        let state = player.state();
        let short = |s: &str| s.chars().take(100).collect::<String>();
        if let Some(song) = &state.current {
            lines.push(format!("🎶 Now: **{}**", short(&song.title)));
        }
        for (i, song) in state.queue.iter().take(10).enumerate() {
            lines.push(format!("{}. {}", i + 1, short(&song.title)));
        }
        if state.queue.len() > 10 {
            lines.push(format!("... and {} more", state.queue.len() - 10));
        }
    }
    if lines.is_empty() {
        whisper(ctx, "The queue is empty.").await?;
    } else {
        ctx.say(lines.join("\n")).await?;
    }
    Ok(())
}

/// Set the volume (0-100)
#[poise::command(slash_command, guild_only)]
pub async fn volume(
    ctx: Context<'_>,
    #[description = "From 0 to 100"]
    #[min = 0]
    #[max = 100]
    level: u8,
) -> Result<(), Error> {
    if let Some(player) = active_player(ctx).await? {
        {
            let mut state = player.state();
            state.volume = f32::from(level) / 100.0;
            if let Some(track) = &state.track {
                let _ = track.set_volume(state.volume);
            }
        }
        ctx.say(format!("🔊 Volume: {level}%")).await?;
    }
    Ok(())
}

/// Turn repeating the current song on or off
#[poise::command(slash_command, guild_only, rename = "loop")]
pub async fn repeat(ctx: Context<'_>) -> Result<(), Error> {
    if let Some(player) = active_player(ctx).await? {
        let on = {
            let mut state = player.state();
            state.repeat = !state.repeat;
            state.repeat
        };
        ctx.say(if on { "🔁 Loop on." } else { "Loop off." }).await?;
    }
    Ok(())
}

/// Stop the music and clear the queue
#[poise::command(slash_command, guild_only)]
pub async fn stop(ctx: Context<'_>) -> Result<(), Error> {
    if let Some(player) = active_player(ctx).await? {
        player.state().queue.clear();
        player.skip();
        ctx.say("⏹️ Stopped.").await?;
    }
    Ok(())
}

/// Leave the voice channel
#[poise::command(slash_command, guild_only)]
pub async fn leave(ctx: Context<'_>) -> Result<(), Error> {
    if allowed_channel(ctx).await?.is_none() {
        return Ok(());
    }
    ctx.say("👋 Bye.").await?;
    let guild = ctx.guild_id().ok_or("Not in a server")?;
    let manager = songbird::get(ctx.serenity_context()).await.ok_or("Songbird missing")?;
    ctx.data().players.close(&manager, guild).await;
    Ok(())
}
