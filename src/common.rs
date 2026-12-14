use sea_orm::DatabaseConnection;
use anyhow::Error;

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

pub async fn sync_commands(
    ctx: &serenity::all::Context,
    cmd_list: &[poise::Command<Data, Error>],
    force: bool,
    guild_id: Option<u64>,
) -> anyhow::Result<Vec<serenity::all::Command>> {
    let create_commands: Vec<serenity::all::CreateCommand> =
        poise::builtins::create_application_commands(cmd_list)
            .into_iter()
            // poise 0.6.1 predates app-installations; make every command usable
            // both guild-installed and user-installed (the app itself is marked
            // installable via PATCH /applications/@me, see README).
            .map(|cmd| {
                cmd.integration_types(vec![
                    serenity::all::InstallationContext::Guild,
                    serenity::all::InstallationContext::User,
                ])
            })
            .collect();

    match guild_id {
        Some(gid) => {
            let gid = serenity::all::GuildId::from(gid);
            let existing_commands = ctx.http.get_guild_commands(gid).await?;

            if existing_commands.len() != create_commands.len() || force {
                println!("Syncing {} guild commands to {gid}...", create_commands.len());
                Ok(gid.set_commands(ctx, create_commands).await?)
            } else {
                println!("Not syncing guild commands. run /register to force.");
                Ok(existing_commands)
            }
        }
        None => {
            let existing_commands = serenity::all::Command::get_global_commands(ctx).await?;

            if existing_commands.len() != create_commands.len() || force {
                println!("Syncing {} global commands...", create_commands.len());
                Ok(serenity::all::Command::set_global_commands(ctx, create_commands).await?)
            } else {
                println!("Not syncing commands. run /register to force.");
                Ok(existing_commands)
            }
        }
    }
}
