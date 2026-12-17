use std::collections::HashSet;

use anyhow::Error;
use sea_orm::DatabaseConnection;

// Types used by all command functions
pub type Context<'a> = poise::ApplicationContext<'a, Data, Error>;

// Custom user data passed to all command functions
pub struct Data {
    pub db: DatabaseConnection,
    /// If set, slash commands are registered guild-locally in this guild instead
    /// of globally (instant propagation, and won't clobber another bot's global
    /// commands while developing with a shared test bot token).
    pub guild_id: Option<u64>,
}

/// Number of the `kind` field on a serialized CreateCommand (absent = ChatInput).
fn create_kind(cmd: &serde_json::Value) -> i64 {
    cmd.get("type").and_then(|t| t.as_i64()).unwrap_or(1)
}

fn existing_kind(cmd: &serenity::all::Command) -> anyhow::Result<i64> {
    Ok(serde_json::to_value(cmd.kind)?.as_i64().unwrap_or(1))
}

/// Sync this bot's *static* commands with Discord. `dynamic_ids` are the ids
/// of the per-macro shortcut commands (see `/macros command add`), which live
/// in the same guild namespace and must survive every sync — which is why the
/// guild path upserts per command instead of using the bulk replace.
pub async fn sync_commands(
    ctx: &serenity::all::Context,
    cmd_list: &[poise::Command<Data, Error>],
    force: bool,
    guild_id: Option<u64>,
    dynamic_ids: &HashSet<u64>,
) -> anyhow::Result<Vec<serenity::all::Command>> {
    let create_commands: Vec<(serenity::all::CreateCommand, serde_json::Value)> =
        poise::builtins::create_application_commands(cmd_list)
            .into_iter()
            // poise 0.6.1 predates app-installations; make every command usable
            // both guild-installed and user-installed (the app itself is marked
            // installable via PATCH /applications/@me, see README).
            .map(|cmd| {
                let cmd = cmd.integration_types(vec![
                    serenity::all::InstallationContext::Guild,
                    serenity::all::InstallationContext::User,
                ]);
                let json = serde_json::to_value(&cmd)?;
                anyhow::Ok((cmd, json))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

    match guild_id {
        Some(gid) => {
            let gid = serenity::all::GuildId::from(gid);
            let existing = ctx.http.get_guild_commands(gid).await?;
            let (dynamic, statics): (Vec<_>, Vec<_>) = existing
                .into_iter()
                .partition(|c| dynamic_ids.contains(&c.id.get()));

            // (name, kind) of every command we want, and of what's already there.
            let wanted: Vec<(String, i64)> = create_commands
                .iter()
                .map(|(_, j)| {
                    (
                        j.get("name").and_then(|n| n.as_str()).unwrap_or("").to_owned(),
                        create_kind(j),
                    )
                })
                .collect();

            if force {
                println!(
                    "Force-syncing {} guild commands to {gid} (keeping {} dynamic shortcut(s))...",
                    create_commands.len(),
                    dynamic.len()
                );
            }

            // Drop statics that are stale (or, when forcing, all of them).
            let mut kept: Vec<serenity::all::Command> = Vec::new();
            for old in statics {
                let is_current =
                    !force && wanted.contains(&(old.name.clone(), existing_kind(&old)?));
                if is_current {
                    kept.push(old);
                } else {
                    ctx.http.delete_guild_command(gid, old.id).await?;
                }
            }

            // Create whatever's missing. (Never bulk-replace: that would wipe
            // the dynamic shortcuts, which aren't in our static command list.)
            let mut created: Vec<serenity::all::Command> = Vec::new();
            for (cmd, json) in &create_commands {
                let key = (
                    json.get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_owned(),
                    create_kind(json),
                );
                if kept
                    .iter()
                    .any(|c| c.name == key.0 && existing_kind(c).unwrap_or(1) == key.1)
                {
                    continue;
                }
                created.push(ctx.http.create_guild_command(gid, cmd).await?);
            }

            println!(
                "Guild commands synced to {gid}: {} up-to-date, {} created, {} dynamic kept.",
                kept.len(),
                created.len(),
                dynamic.len()
            );
            Ok([kept, created, dynamic].concat())
        }
        None => {
            let existing_commands = serenity::all::Command::get_global_commands(ctx).await?;

            if existing_commands.len() != create_commands.len() || force {
                println!("Syncing {} global commands...", create_commands.len());
                Ok(serenity::all::Command::set_global_commands(
                    ctx,
                    create_commands.iter().map(|(c, _)| c.clone()).collect::<Vec<_>>(),
                )
                .await?)
            } else {
                println!("Not syncing commands. run /register to force.");
                Ok(existing_commands)
            }
        }
    }
}
