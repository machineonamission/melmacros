mod db;

mod commands;
mod config;
mod common;
pub mod db_interface;
pub mod melutils_import;

use anyhow::{Error, Result};

use poise::serenity_prelude as serenity;
use common::Data;

async fn on_error(error: poise::FrameworkError<'_, Data, Error>) {
    // Slash interactions for per-macro shortcut commands aren't in poise's
    // static command tree, so they land here as UnknownInteraction — check
    // the dynamic command table before falling through to the default handler.
    if let poise::FrameworkError::UnknownInteraction {
        ctx,
        framework,
        interaction,
        ..
    } = &error
    {
        match commands::handle_dynamic(ctx, &framework.user_data.db, interaction).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => println!("Error handling dynamic command: {e:#}"),
        }
    }
    if let Err(e) = poise::builtins::on_error(error).await {
        println!("Error while handling error: {}", e)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    // FrameworkOptions contains all of poise's configuration option in one struct
    // Every option can be omitted to use its default value
    // Discord has no command aliases, so `/mm` and `/mms` are the same command
    // trees rebuilt under shorter names. (Discord counts top-level commands
    // against its limit regardless of subcommand count, so each alias costs
    // exactly one registration.)
    let mut mm = commands::r#macro();
    mm.name = "mm".into();
    let mut mms = commands::macros();
    mms.name = "mms".into();
    let options = poise::FrameworkOptions {
        commands: vec![
            commands::help(),
            commands::register(),
            commands::import_melutils(),
            commands::r#macro(),
            mm,
            commands::macros(),
            mms,
            commands::save_macro_text(),
            commands::save_macro_attachment(),
        ],
        // prefix_options: poise::PrefixFrameworkOptions {
        //     prefix: None,
        //     mention_as_prefix: true,
        //     ..Default::default()
        // },
        // The global error handler for all error cases that may occur
        on_error: |error| Box::pin(on_error(error)),
        // This code is run before every command
        pre_command: |ctx| {
            Box::pin(async move {
                println!("Executing command {}...", ctx.command().qualified_name);
            })
        },
        // This code is run after a command if it was successful (returned Ok)
        post_command: |ctx| {
            Box::pin(async move {
                println!("Executed command {}!", ctx.command().qualified_name);
            })
        },
        // Every command invocation must pass this check to continue execution
        // command_check: Some(|ctx| {
        //     Box::pin(async move {
        //         if ctx.author().id == 123456789 {
        //             return Ok(false);
        //         }
        //         Ok(true)
        //     })
        // }),
        // Enforce command checks even for owners (enforced by default)
        // Set to true to bypass checks, which is useful for testing
        // skip_checks_for_owners: false,
        // Modal submits (the "Save as macro" forms from the context menus)
        // aren't dispatched by poise — pick them up here.
        event_handler: |ctx, event, framework, _data| {
            Box::pin(async move {
                if let poise::serenity_prelude::FullEvent::InteractionCreate {
                    interaction: poise::serenity_prelude::Interaction::Modal(mi),
                } = event
                {
                    if let Err(e) =
                        commands::handle_save_modal(ctx, &framework.user_data.db, mi).await
                    {
                        println!("Error handling save-macro modal: {e:#}");
                    }
                }
                Ok(())
            })
        },
        ..Default::default()
    };

    let config = config::load_config().await?;
    let token = config.token;
    let guild_id = config.guild_id;

    let framework = poise::Framework::builder()
        .setup(move |ctx, _ready, framework| {
            Box::pin(async move {
                println!("Logged in as {}", _ready.user.name);

                // The db comes first: sync must know which guild commands are
                // dynamic per-macro shortcuts so it never clobbers them.
                let db = db::init_db(config.database_url).await?;
                let dynamic_ids = db_interface::all_dynamic_command_ids(&db).await?;
                common::sync_commands(
                    ctx,
                    framework.options().commands.as_slice(),
                    false,
                    guild_id,
                    &dynamic_ids,
                )
                .await?;
                Ok(Data { db, guild_id })
            })
        })
        .options(options)
        .build();

    let intents =
        serenity::GatewayIntents::non_privileged();

    let client = serenity::ClientBuilder::new(token, intents)
        .framework(framework)
        .await;

    client?.start().await?;
    Ok(())
}
