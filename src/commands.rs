use crate::common::Context;
use crate::db::entity::prelude::{Alias, Macro, MacroGroup};
use crate::db_interface::{self, GroupWithOwner};
use anyhow::{Result, anyhow, bail};
use sea_orm::ActiveValue::Set;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter};
use serenity::all::{
    Attachment, AuthorizingIntegrationOwner, ChannelId, CreateAllowedMentions, CreateAttachment,
    CreateEmbed, CreateEmbedAuthor, CreateEmbedFooter, InteractionContext, MessageId,
};

use crate::db_interface::{
    accessible_groups, all_subscribable_groups, display_group, find_accessible_group,
    find_group_ctx, find_macro_in_group, find_subscribable, get_or_create_owner, group_value,
    macro_name_taken, macro_value, macros_in_group, owned_groups, scope_ids, search_macros,
    subscribe, unsubscribe,
};

/// Show this help menu
#[poise::command(slash_command)]
pub async fn help(
    ctx: Context<'_>,
    #[description = "Specific command to show help about"]
    #[autocomplete = "poise::builtins::autocomplete_command"]
    command: Option<String>,
) -> Result<()> {
    poise::builtins::help(
        poise::Context::Application(ctx),
        command.as_deref(),
        poise::builtins::HelpConfiguration {
            extra_text_at_bottom: "Macros are invoked with `/macro <name>`. Name them however you like — `group/name` and `owner/group/name` also work.",
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// Owner ids that apply to this interaction (author + current guild, if any).
fn ids(ctx: &Context<'_>) -> Vec<i64> {
    scope_ids(ctx.author().id.get(), ctx.guild_id().map(|g| g.get()))
}

fn ellipsize(s: String, max: usize) -> String {
    let mut chars = s.chars();
    let short: String = chars.by_ref().take(max.saturating_sub(1)).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

/// Call a macro. Accepts `name`, `group/name` or `owner/group/name`.
#[poise::command(slash_command)]
pub async fn r#macro(
    ctx: Context<'_>,
    #[description = "macro name (optionally group/name or owner/group/name)"]
    #[autocomplete = "macro_autocomplete"]
    name: String,
) -> Result<()> {
    let matches = search_macros(&ctx.data().db, &ids(&ctx), &name, 25).await?;

    let Some(top) = matches.first() else {
        bail!("No macro found matching `{name}`.");
    };

    // If two results score the same, don't guess: ask.
    if matches.len() > 1 && matches[1].score == top.score {
        let list = matches
            .iter()
            .map(|m| format!("`{}`", db_interface::macro_display(m, &matches)))
            .collect::<Vec<_>>()
            .join(", ");
        ctx.reply(format!("Multiple macros match `{name}` — be more specific:\n{list}"))
            .await?;
        return Ok(());
    }

    let display = db_interface::macro_display(top, &matches);
    let creator = top
        .creator
        .as_ref()
        .map(|c| c.name.as_str())
        .unwrap_or("unknown");

    // The invoker is shown as the embed author with their avatar; in guild
    // contexts prefer the member's guild avatar/nickname over the global one.
    let invoker_member = ctx.author_member().await;
    let invoker_name = invoker_member
        .as_ref()
        .map(|m| m.display_name().to_owned())
        .unwrap_or_else(|| ctx.author().display_name().to_owned());
    let invoker_avatar = invoker_member
        .as_ref()
        .and_then(|m| m.avatar_url())
        .or_else(|| ctx.author().avatar_url())
        .unwrap_or_else(|| ctx.author().default_avatar_url());

    // Discord renders media in exactly three ways, and never puts an
    // arbitrary video inside an embed (`video` is a server-set embed field):
    //   1. embed `.image(url)`     — big image, attribution rides in the SAME embed.
    //   2. file *attachment*       — native video/GIF player; attachments
    //      coexist with embeds (only image *attachments* suppress an embed
    //      image, and we set none), so attribution shares the message.
    //   3. bare URL in content     — native preview, but a text line can ride
    //      along with it, which keeps even the fallback in ONE message.
    // Every path below is a single message: no double pings, ever.
    let contents = top.macro_.contents.trim().to_owned();
    let attribution_embed = CreateEmbed::default()
        .description(format!("**{display}** · by **{creator}**"))
        .author(CreateEmbedAuthor::new(invoker_name.clone()).icon_url(invoker_avatar.clone()));

    if let Some(url) = single_url(&contents) {
        // `cdn.discordapp.com/attachments/...` links carry a signed
        // `?ex=<hex unix expiry>` param: the URL *looks* dead once that
        // lapses, and is only truly dead if the source message was deleted.
        // So resolve Discord CDN links through the API first — a live
        // attachment hands us a freshly-signed URL, the authoritative
        // content-type, and the real size, which beats extension guessing
        // and never re-hosts a 404 body as a "video". When we can't resolve
        // (deleted, no access, or just an expired token on a link we can't
        // see), we post the canonical (query-stripped) URL: Discord re-signs
        // attachment URLs itself when embedding bare links.
        let live = resolve_discord_attachment(&ctx, url).await;
        let media_url = live
            .as_ref()
            .map(|a| a.url.clone())
            .unwrap_or_else(|| canonical_url(url));
        let content_type = live
            .as_ref()
            .and_then(|a| a.content_type.clone())
            .or_else(|| guess_content_type(url));
        let is_gif = content_type.as_deref() == Some("image/gif");
        let is_image = !is_gif && content_type.as_deref().is_some_and(|ct| ct.starts_with("image/"));
        let is_video = content_type.as_deref().is_some_and(|ct| ct.starts_with("video/"));
        let small_enough = live.as_ref().is_none_or(|a| u64::from(a.size) <= MAX_MEDIA_BYTES);

        if is_image {
            let embed = CreateEmbed::default()
                .url(media_url.clone())
                .image(media_url)
                .author(CreateEmbedAuthor::new(invoker_name).icon_url(invoker_avatar))
                .footer(CreateEmbedFooter::new(format!("{display} · by {creator}")));
            ctx.send(
                poise::CreateReply::default()
                    .allowed_mentions(CreateAllowedMentions::default())
                    .embed(embed),
            )
            .await?;
        } else if (is_video || is_gif) && small_enough {
            // GIFs render *static* inside embed images, and videos can't go
            // in embeds at all — but an attachment gets the native player and
            // coexists with the attribution embed in one message. Re-host the
            // bytes ourselves when they fit Discord's upload cap.
            let bytes = match &live {
                Some(a) => a.download().await.ok(),
                None => download_media(&media_url).await,
            };
            if let Some(bytes) = bytes {
                let filename = live
                    .as_ref()
                    .map(|a| a.filename.clone())
                    .unwrap_or_else(|| filename_from_url(url));
                let attachment = CreateAttachment::bytes(bytes, filename);
                ctx.send(
                    poise::CreateReply::default()
                        .attachment(attachment)
                        .allowed_mentions(CreateAllowedMentions::default())
                        .embed(attribution_embed),
                )
                .await?;
            } else {
                send_url_fallback(ctx, &media_url, &display, &creator).await?;
            }
        } else {
            // No preview we can attach (too big, not a video/gif, download
            // failed): the URL rides in content for Discord's native preview
            // and the attribution rides along as a small text line — still a
            // single message, since preview suppression is caused by *embeds*,
            // not by text.
            send_url_fallback(ctx, &media_url, &display, &creator).await?;
        }
    } else {
        ctx.send(
            poise::CreateReply::default()
                .content(ellipsize(contents, 1990))
                .allowed_mentions(CreateAllowedMentions::default())
                .embed(attribution_embed),
        )
        .await?;
    }
    Ok(())
}

/// If `contents` is exactly one http(s) URL, return it.
fn single_url(contents: &str) -> Option<&str> {
    if contents.contains(char::is_whitespace) {
        return None;
    }
    if contents.starts_with("http://") || contents.starts_with("https://") {
        Some(contents)
    } else {
        None
    }
}

/// Re-host size cap for videos: stay under Discord's 25MB bot upload limit.
const MAX_MEDIA_BYTES: u64 = 20 * 1024 * 1024;

/// If `url` is a Discord CDN attachment link
/// (`cdn.discordapp.com/attachments/{channel}/{message}/{filename}`), resolve
/// it through the HTTP API into a live `Attachment` object.
///
/// The signed `?ex=<hex unix expiry>` param baked into these URLs lapses
/// constantly, but the attachment itself only dies with its source message —
/// and a fetched message hands back freshly-signed URLs, the authoritative
/// content-type, and the real size. `None` if it isn't a CDN attachment link,
/// the source message was deleted, or we can't see the channel; in that case
/// the link is genuinely dead or unresolvable and callers fall back to
/// posting the bare URL (Discord re-signs attachment URLs itself when it
/// embeds bare links, if the attachment still exists).
async fn resolve_discord_attachment(
    ctx: &Context<'_>,
    url: &str,
) -> Option<Attachment> {
    let path = url.split_once(['?', '#']).map_or(url, |(p, _)| p);
    let mut segs = path
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/');
    if segs.next()? != "cdn.discordapp.com" || segs.next()? != "attachments" {
        return None;
    }
    let channel = ChannelId::new(segs.next()?.parse().ok()?);
    let message = MessageId::new(segs.next()?.parse().ok()?);
    let filename = percent_encoding::percent_decode_str(segs.next()?)
        .decode_utf8_lossy()
        .into_owned();
    let msg = ctx.http().get_message(channel, message).await.ok()?;
    msg.attachments.into_iter().find(|a| a.filename == filename)
}

/// Strip the query (signed `?ex=` etc.) and fragment from a URL so Discord's
/// own embed pipeline gets the canonical link and re-signs it as needed.
fn canonical_url(url: &str) -> String {
    url.split_once(['?', '#'])
        .map_or_else(|| url.to_owned(), |(p, _)| p.to_owned())
}

/// Best-effort MIME type from a URL's extension, used only when there is no
/// live attachment object to ask.
fn guess_content_type(url: &str) -> Option<String> {
    let path = url
        .split_once(['?', '#'])
        .map_or(url, |(p, _)| p)
        .to_lowercase();
    const EXTS: [(&str, &str); 8] = [
        (".png", "image/png"),
        (".jpg", "image/jpeg"),
        (".jpeg", "image/jpeg"),
        (".gif", "image/gif"),
        (".webp", "image/webp"),
        (".mp4", "video/mp4"),
        (".webm", "video/webm"),
        (".mov", "video/quicktime"),
    ];
    EXTS.iter()
        .find(|(ext, _)| path.ends_with(ext))
        .map(|(_, ct)| (*ct).to_owned())
}

/// Post the URL as a bare link (Discord renders the native preview) with the
/// attribution as a small text line in the SAME message — text doesn't
/// suppress link previews, only embeds do, so this stays single-message.
async fn send_url_fallback<'a>(
    ctx: Context<'a>,
    url: &str,
    display: &str,
    creator: &str,
) -> Result<()> {
    ctx.send(
        poise::CreateReply::default()
            .content(format!(
                "{url}\n-# **{display}** · by **{creator}** · invoked by <@{}>",
                ctx.author().id.get()
            ))
            .allowed_mentions(CreateAllowedMentions::default()),
    )
    .await?;
    Ok(())
}

/// Download a linked video or GIF so it can be *attached* (attachments
/// coexist with embeds, link previews don't). `None` if the response isn't a
/// video/gif, is too big, or the download fails — callers fall back to
/// posting the URL.
async fn download_media(url: &str) -> Option<Vec<u8>> {
    let resp = reqwest::get(url).await.ok()?.error_for_status().ok()?;
    // Dead links (e.g. 404'd Discord CDN attachments) return a tiny text body;
    // don't re-host that as a "video".
    if !resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("video/") || ct == "image/gif")
    {
        return None;
    }
    if resp.content_length().is_some_and(|len| len > MAX_MEDIA_BYTES) {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if bytes.len() as u64 > MAX_MEDIA_BYTES {
        return None;
    }
    Some(bytes.to_vec())
}

/// Attachment filename for a URL's tail (keeping the extension so Discord
/// knows what it is).
fn filename_from_url(url: &str) -> String {
    let path = url.split_once(['?', '#']).map_or(url, |(p, _)| p);
    let tail = path.rsplit('/').next().unwrap_or("video");
    if tail.contains('.') {
        tail.to_owned()
    } else {
        format!("{tail}.mp4")
    }
}

#[derive(Debug, Default, Clone, Copy, poise::ChoiceParameter)]
pub enum ContextType {
    #[default]
    User,
    Guild,
}

#[poise::command(slash_command, subcommands("add_macro", "delete_macro", "edit_macro", "move_macro", "alias_macro", "unalias_macro", "list_macros", "group"))]
pub async fn macros(_ctx: Context<'_>) -> Result<()> {
    bail!("Dummy parent command shouldn't ever be called directly.")
}

#[poise::command(slash_command, subcommands("add_group", "delete_group", "move_group", "copy_group", "list_groups", "subscribe_macro", "unsubscribe_macro"))]
pub async fn group(_ctx: Context<'_>) -> Result<()> {
    bail!("Dummy parent command shouldn't ever be called directly.")
}

/// Check the interaction is a guild interaction from an installed guild where the
/// acting member can manage it.
pub fn can_add_to_guild(ctx: &Context<'_>) -> Result<()> {
    if !matches!(
        ctx.interaction.context.ok_or(anyhow!("missing context"))?,
        InteractionContext::Guild
    ) {
        bail!("Command not ran in guild.");
    }

    // check if the bot is installed in the guild
    let aio = &ctx.interaction.authorizing_integration_owners.0;
    if !aio
        .iter()
        .any(|x| matches!(x, AuthorizingIntegrationOwner::GuildInstall(_)))
    {
        bail!("The bot is not installed in this guild.");
    }

    // check that the user has manage guild permissions
    if !ctx
        .interaction
        .member
        .clone()
        .ok_or(anyhow!("missing member"))?
        .permissions
        .ok_or(anyhow!("missing permissions"))?
        .manage_guild()
    {
        bail!("You need the Manage Server permission to edit this server's macros.");
    }
    Ok(())
}

/// Resolve a group the acting user may write to: either by reference among their
/// owned groups (guild groups require Manage Server), or their personal default.
async fn resolve_group(
    ctx: &Context<'_>,
    reference: Option<&str>,
) -> Result<GroupWithOwner> {
    let db = &ctx.data().db;
    match reference {
        Some(r) => {
            let g = find_group_ctx(db, &ids(ctx), r)
                .await?
                .ok_or_else(|| {
                    anyhow!("No group you own found matching `{r}`. Create one with /macros group add.")
                })?;
            if g.owner.is_server {
                can_add_to_guild(ctx)?;
            }
            Ok(g)
        }
        None => {
            let owner =
                get_or_create_owner(db, ctx.author().id.get() as i64, &ctx.author().name, false)
                    .await?;
            let group = db_interface::default_group(db, &owner).await?;
            Ok(GroupWithOwner {
                group,
                owner,
                owned: true,
            })
        }
    }
}

/// Find a macro by exact name/alias within the acting user's owned groups.
/// If multiple owned groups contain it, the group must be specified.
async fn find_writable_macro(
    ctx: &Context<'_>,
    name: &str,
    group_reference: Option<&str>,
) -> Result<(Macro::Model, GroupWithOwner)> {
    let db = &ctx.data().db;
    let groups = match group_reference {
        Some(r) => vec![resolve_group(ctx, Some(r)).await?],
        None => owned_groups(db, &ids(ctx)).await?,
    };

    let mut matches = vec![];
    for g in groups {
        if let Some(m) = find_macro_in_group(db, g.group.id, name).await? {
            matches.push((m, g));
        }
    }

    match matches.len() {
        0 => bail!(
            "No macro `{name}` found in {}.",
            if group_reference.is_some() { "that group" } else { "your groups" }
        ),
        1 => {
            let (m, g) = matches.pop().unwrap();
            if g.owner.is_server {
                can_add_to_guild(ctx)?;
            }
            Ok((m, g))
        }
        _ => {
            let where_ = matches
                .iter()
                .map(|(_, g)| format!("`{}`", group_value(g)))
                .collect::<Vec<_>>()
                .join(", ");
            bail!("`{name}` exists in multiple of your groups ({where_}) — pass the group explicitly.")
        }
    }
}

/// Add a macro.
#[poise::command(slash_command, rename = "add")]
pub async fn add_macro(
    ctx: Context<'_>,
    #[description = "The name of the macro"] name: String,
    #[description = "The contents of the macro (text or media *link*)"] contents: String,
    #[description = "The macro group to add to"]
    #[autocomplete = "owned_groups_autocomplete"]
    group: Option<String>,
    #[description = "Optional additional name for the macro"] alias: Option<String>,
) -> Result<()> {
    let name = name.trim();
    let contents = contents.trim();
    if name.is_empty() || contents.is_empty() {
        bail!("Macro name and contents can't be empty.");
    }
    if name.contains('/') {
        bail!("Macro names can't contain `/`.");
    }

    let db = &ctx.data().db;
    let g = resolve_group(&ctx, group.as_deref()).await?;
    if db_interface::macro_name_taken(db, g.group.id, name).await? {
        bail!("`{name}` already exists in `{}`.", group_value(&g));
    }

    let macro_ = Macro::ActiveModel {
        group_id: Set(g.group.id),
        creator_id: Set(ctx.author().id.get() as i64),
        name: Set(name.to_owned()),
        contents: Set(contents.to_owned()),
        ..Default::default()
    }
    .insert(db)
    .await?;

    if let Some(alias) = alias.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        if alias.contains('/') {
            bail!("Aliases can't contain `/`.");
        }
        if macro_name_taken(db, g.group.id, alias).await? {
            bail!("`{alias}` is already taken in `{}`.", group_value(&g));
        }
        Alias::ActiveModel {
            macro_id: Set(macro_.id),
            name: Set(alias.to_owned()),
            ..Default::default()
        }
        .insert(db)
        .await?;
    }

    ctx.reply(format!(
        "Added macro `{name}` to `{}`.",
        display_group(&g.group, &g.owner)
    ))
    .await?;
    Ok(())
}

/// Delete a macro.
#[poise::command(slash_command, rename = "delete")]
pub async fn delete_macro(
    ctx: Context<'_>,
    #[description = "The macro to delete"]
    #[autocomplete = "owned_macro_autocomplete"]
    name: String,
    #[description = "The group it's in (if you have it in more than one)"]
    #[autocomplete = "owned_groups_autocomplete"]
    group: Option<String>,
) -> Result<()> {
    let db = &ctx.data().db;
    let (m, g) = find_writable_macro(&ctx, &name, group.as_deref()).await?;
    Macro::Entity::delete_many()
        .filter(Macro::Column::Id.eq(m.id))
        .exec(db)
        .await?;
    ctx.reply(format!("Deleted `{}` from `{}`.", m.name, group_value(&g)))
        .await?;
    Ok(())
}

/// Edit a macro's contents and/or name.
#[poise::command(slash_command, rename = "edit")]
pub async fn edit_macro(
    ctx: Context<'_>,
    #[description = "The macro to edit"]
    #[autocomplete = "owned_macro_autocomplete"]
    name: String,
    #[description = "New contents (text or media *link*)"] contents: Option<String>,
    #[description = "New name"] new_name: Option<String>,
    #[description = "The group it's in"]
    #[autocomplete = "owned_groups_autocomplete"]
    group: Option<String>,
) -> Result<()> {
    if contents.is_none() && new_name.is_none() {
        bail!("Give at least one of contents or new_name.");
    }
    let db = &ctx.data().db;
    let (m, g) = find_writable_macro(&ctx, &name, group.as_deref()).await?;

    let mut am = m.clone().into_active_model();
    if let Some(n) = new_name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        if n.contains('/') {
            bail!("Macro names can't contain `/`.");
        }
        if macro_name_taken(db, g.group.id, n).await? {
            bail!("`{n}` is already taken in `{}`.", group_value(&g));
        }
        am.name = Set(n.to_owned());
    }
    if let Some(c) = contents.as_deref().map(str::trim) {
        if c.is_empty() {
            bail!("New contents can't be empty (use /macros delete instead).");
        }
        am.contents = Set(c.to_owned());
    }
    am.update(db).await?;

    ctx.reply(format!("Edited `{}` in `{}`.", m.name, group_value(&g)))
        .await?;
    Ok(())
}

/// Move a macro to another group (write access needed on both; aliases come with it)
#[poise::command(slash_command, rename = "move")]
pub async fn move_macro(
    ctx: Context<'_>,
    #[description = "The macro to move (name or alias)"]
    #[autocomplete = "owned_macro_autocomplete"]
    name: String,
    #[description = "The group to move it into"]
    #[autocomplete = "owned_groups_autocomplete"]
    to_group: String,
    #[description = "The group it's in now (if you have it in more than one)"]
    #[autocomplete = "owned_groups_autocomplete"]
    from_group: Option<String>,
    #[description = "Copy instead of move: leave the original in place"]
    copy: Option<bool>,
) -> Result<()> {
    let db = &ctx.data().db;
    // find_writable_macro enforces write perms on the source group (Manage
    // Server for guild groups); resolve_group does the same for the target.
    let (m, from) = find_writable_macro(&ctx, &name, from_group.as_deref()).await?;
    let to = resolve_group(&ctx, Some(&to_group)).await?;
    if to.group.id == from.group.id {
        bail!("`{}` is already in `{}`.", m.name, group_value(&from));
    }

    // names and aliases share the namespace within a group, so the whole
    // family of names must be free in the destination
    if macro_name_taken(db, to.group.id, &m.name).await? {
        bail!("`{}` already exists in `{}`.", m.name, group_value(&to));
    }
    let aliases = Alias::Entity::find()
        .filter(Alias::Column::MacroId.eq(m.id))
        .all(db)
        .await?;
    for alias in &aliases {
        if macro_name_taken(db, to.group.id, &alias.name).await? {
            bail!(
                "Alias `{}` (of `{}`) is already taken in `{}`.",
                alias.name,
                m.name,
                group_value(&to)
            );
        }
    }

    if copy.unwrap_or(false) {
        // Clone the macro (and its aliases) into the destination; the source
        // is untouched, so the copier becomes the new macro's creator.
        let copy_m = Macro::ActiveModel {
            group_id: Set(to.group.id),
            creator_id: Set(ctx.author().id.get() as i64),
            name: Set(m.name.clone()),
            contents: Set(m.contents.clone()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        for alias in &aliases {
            Alias::ActiveModel {
                macro_id: Set(copy_m.id),
                name: Set(alias.name.clone()),
                ..Default::default()
            }
            .insert(db)
            .await?;
        }
        ctx.reply(format!(
            "Copied `{}` into `{}`.",
            m.name,
            display_group(&to.group, &to.owner)
        ))
        .await?;
    } else {
        let mut am = m.clone().into_active_model();
        am.group_id = Set(to.group.id);
        am.update(db).await?;
        ctx.reply(format!(
            "Moved `{}` to `{}`.",
            m.name,
            display_group(&to.group, &to.owner)
        ))
        .await?;
    }
    Ok(())
}

/// Add an alias to a macro.
#[poise::command(slash_command, rename = "alias")]
pub async fn alias_macro(
    ctx: Context<'_>,
    #[description = "The macro to alias (name or existing alias)"]
    #[autocomplete = "owned_macro_autocomplete"]
    name: String,
    #[description = "The new alias"] alias: String,
    #[description = "The group it's in"]
    #[autocomplete = "owned_groups_autocomplete"]
    group: Option<String>,
) -> Result<()> {
    let db = &ctx.data().db;
    let (m, g) = find_writable_macro(&ctx, &name, group.as_deref()).await?;
    let alias = alias.trim();
    if alias.is_empty() || alias.contains('/') {
        bail!("Aliases must be non-empty and can't contain `/`.");
    }
    if macro_name_taken(db, g.group.id, alias).await? {
        bail!("`{alias}` is already taken in `{}`.", group_value(&g));
    }
    Alias::ActiveModel {
        macro_id: Set(m.id),
        name: Set(alias.to_owned()),
        ..Default::default()
    }
    .insert(db)
    .await?;
    ctx.reply(format!("Added alias `{alias}` to `{}`.", m.name))
        .await?;
    Ok(())
}

/// Remove an alias from a macro.
#[poise::command(slash_command, rename = "unalias")]
pub async fn unalias_macro(
    ctx: Context<'_>,
    #[description = "The macro to unalias (name or existing alias)"]
    #[autocomplete = "owned_macro_autocomplete"]
    name: String,
    #[description = "The alias to remove"] alias: String,
    #[description = "The group it's in"]
    #[autocomplete = "owned_groups_autocomplete"]
    group: Option<String>,
) -> Result<()> {
    let db = &ctx.data().db;
    let (m, _g) = find_writable_macro(&ctx, &name, group.as_deref()).await?;
    let want = alias.trim().to_lowercase();
    let aliases = Alias::Entity::find()
        .filter(Alias::Column::MacroId.eq(m.id))
        .all(db)
        .await?;
    let found = aliases
        .iter()
        .find(|a| a.name.to_lowercase() == want)
        .ok_or_else(|| anyhow!("`{name}` has no alias `{alias}`."))?;
    Alias::Entity::delete_many()
        .filter(Alias::Column::Id.eq(found.id))
        .exec(db)
        .await?;
    ctx.reply(format!("Removed alias `{alias}` from `{}`.", m.name))
        .await?;
    Ok(())
}

/// List your macros, or every macro in one group.
#[poise::command(slash_command, rename = "list")]
pub async fn list_macros(
    ctx: Context<'_>,
    #[description = "Group to list; omit for an overview of all your groups"]
    #[autocomplete = "accessible_groups_autocomplete"]
    group: Option<String>,
) -> Result<()> {
    let db = &ctx.data().db;
    let ids = ids(&ctx);
    let out = match group.as_deref() {
        Some(r) => {
            let g = find_accessible_group(db, &ids, r)
                .await?
                .ok_or_else(|| anyhow!("No accessible group found matching `{r}`."))?;
            let macros = macros_in_group(db, g.group.id).await?;
            if macros.is_empty() {
                bail!("`{}` is empty.", group_value(&g));
            }
            let mut s = format!(
                "**{}** — {} macro(s):\n",
                display_group(&g.group, &g.owner),
                macros.len()
            );
            for (m, aliases) in macros.into_iter().take(100) {
                let al = if aliases.is_empty() {
                    String::new()
                } else {
                    format!(
                        " _(also: {})_",
                        aliases
                            .iter()
                            .map(|a| format!("`{}`", a.name))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                s.push_str(&format!("• `{}`{al}\n", m.name));
            }
            s
        }
        None => {
            let groups = accessible_groups(db, &ids).await?;
            if groups.is_empty() {
                bail!("You have no macros yet! Create one with `/macros add`.");
            }
            let mut s = String::new();
            for g in groups {
                let count = Macro::Entity::find()
                    .filter(Macro::Column::GroupId.eq(g.group.id))
                    .count(db)
                    .await?;
                s.push_str(&format!(
                    "• `{}` — {} macro(s){}\n",
                    group_value(&g),
                    count,
                    if g.owned { "" } else { " (subscribed)" }
                ));
            }
            s
        }
    };
    ctx.reply(ellipsize(out, 4000)).await?;
    Ok(())
}

/// Create a new macro group.
#[poise::command(slash_command, rename = "add")]
pub async fn add_group(
    ctx: Context<'_>,
    #[description = "Name of the group"] name: String,
    #[description = "Create the group for yourself or for this server"] context: Option<ContextType>,
) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        bail!("Group names can't be empty (that's what your default group is for).");
    }
    if name.contains('/') {
        bail!("Group names can't contain `/`.");
    }

    let db = &ctx.data().db;
    let (owner_id, is_server, owner_name) = match context.unwrap_or_default() {
        ContextType::User => (
            ctx.author().id.get() as i64,
            false,
            ctx.author().name.clone(),
        ),
        ContextType::Guild => {
            can_add_to_guild(&ctx)?;
            (
                ctx.guild_id().ok_or(anyhow!("not in a guild"))?.get() as i64,
                true,
                ctx.guild()
                    .ok_or(anyhow!("not in a guild"))?
                    .name
                    .clone(),
            )
        }
    };

    let owner = get_or_create_owner(db, owner_id, &owner_name, is_server).await?;
    if MacroGroup::Entity::find()
        .filter(MacroGroup::Column::OwnerId.eq(owner.id))
        .filter(MacroGroup::Column::Name.eq(name))
        .one(db)
        .await?
        .is_some()
    {
        bail!("You already have a group named `{name}`.");
    }
    MacroGroup::ActiveModel {
        owner_id: Set(owner.id),
        name: Set(name.to_owned()),
        is_subscribable: Set(true),
        ..Default::default()
    }
    .insert(db)
    .await?;

    ctx.reply(format!("Added macro group `{name}` to `{owner_name}`!"))
        .await?;
    Ok(())
}

/// Delete a macro group and all of its macros.
#[poise::command(slash_command, rename = "delete")]
pub async fn delete_group(
    ctx: Context<'_>,
    #[description = "Group to delete (name or owner/name)"] name: String,
) -> Result<()> {
    let db = &ctx.data().db;
    let g = find_group_ctx(db, &ids(&ctx), &name)
        .await?
        .ok_or_else(|| anyhow!("No group you own found matching `{name}`."))?;
    if g.owner.is_server {
        can_add_to_guild(&ctx)?;
    }
    let count = Macro::Entity::find()
        .filter(Macro::Column::GroupId.eq(g.group.id))
        .count(db)
        .await?;
    MacroGroup::Entity::delete_many()
        .filter(MacroGroup::Column::Id.eq(g.group.id))
        .exec(db)
        .await?;
    ctx.reply(format!(
        "Deleted `{}` ({} macro(s) removed).",
        group_value(&g),
        count
    ))
    .await?;
    Ok(())
}

/// List all groups you own or are subscribed to.
#[poise::command(slash_command, rename = "list")]
pub async fn list_groups(ctx: Context<'_>) -> Result<()> {
    let groups = accessible_groups(&ctx.data().db, &ids(&ctx)).await?;
    if groups.is_empty() {
        bail!("No groups yet! Create one with `/macros group add`.");
    }
    let mut s = String::new();
    for g in groups {
        s.push_str(&format!(
            "• `{}`{}\n",
            group_value(&g),
            if g.owned { " (yours)" } else { " (subscribed)" }
        ));
    }
    ctx.reply(ellipsize(s, 4000)).await?;
    Ok(())
}

/// Move a whole group between you and this server. Macros come with it.
#[poise::command(slash_command, rename = "move")]
pub async fn move_group(
    ctx: Context<'_>,
    #[description = "Group to move (name or owner/name)"]
    #[autocomplete = "owned_groups_autocomplete"]
    group: String,
    #[description = "Who owns it afterwards: you or this server"] to: Option<ContextType>,
) -> Result<()> {
    let db = &ctx.data().db;
    let g = find_group_ctx(db, &ids(&ctx), &group)
        .await?
        .ok_or_else(|| anyhow!("No group you own found matching `{group}`."))?;
    if g.group.name.is_empty() {
        bail!("The default group can't be moved — it belongs to its owner by definition.");
    }

    let to = to.unwrap_or_default();
    let dest_is_server = matches!(to, ContextType::Guild);
    // Either direction touches the server's macro space (moving a server group
    // out is just as destructive as pushing one in), so require Manage Server
    // whenever a server is on either side of the move.
    if g.owner.is_server || dest_is_server {
        can_add_to_guild(&ctx)?;
    }

    let (dest_owner_id, dest_is_server, dest_name) = owner_from_context(&ctx, to).await?;
    if g.owner.id == dest_owner_id {
        bail!(
            "`{}` is already owned by {}.",
            group_value(&g),
            if dest_is_server { "this server" } else { "you" }
        );
    }
    if db_interface::group_name_taken(db, dest_owner_id, &g.group.name).await? {
        bail!(
            "{} already has a group named `{}` — rename it first, or use `/macros group copy`.",
            if dest_is_server { "This server" } else { "You" },
            g.group.name
        );
    }

    let src_label = display_group(&g.group, &g.owner);
    let dest = get_or_create_owner(db, dest_owner_id, &dest_name, dest_is_server).await?;
    let moved = db_interface::move_group(db, g.group.id, dest.id).await?;
    ctx.reply(format!(
        "Moved `{src_label}` to `{}`.",
        display_group(&moved, &dest)
    ))
    .await?;
    Ok(())
}

/// Copy a whole group (macros and aliases too) into you or this server.
#[poise::command(slash_command, rename = "copy")]
pub async fn copy_group(
    ctx: Context<'_>,
    #[description = "Group to copy (name or owner/name)"]
    #[autocomplete = "accessible_groups_autocomplete"]
    group: String,
    #[description = "Where to copy it: into your space or this server's"] to: Option<ContextType>,
    #[description = "Name for the copy (defaults to the original name)"] new_name: Option<String>,
) -> Result<()> {
    let db = &ctx.data().db;
    let g = find_accessible_group(db, &ids(&ctx), &group)
        .await?
        .ok_or_else(|| anyhow!("No accessible group found matching `{group}`."))?;

    let to = to.unwrap_or_default();
    let dest_is_server = matches!(to, ContextType::Guild);
    if dest_is_server {
        can_add_to_guild(&ctx)?;
    }

    let name = new_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(&g.group.name);
    if name.is_empty() {
        bail!("Give a name for the copy (the source is your default group).");
    }
    if name.contains('/') {
        bail!("Group names can't contain `/`.");
    }

    let (dest_owner_id, dest_is_server, dest_name) = owner_from_context(&ctx, to).await?;
    if db_interface::group_name_taken(db, dest_owner_id, name).await? {
        bail!("{} already has a group named `{name}`.", if dest_is_server { "This server" } else { "You" });
    }

    let dest = get_or_create_owner(db, dest_owner_id, &dest_name, dest_is_server).await?;
    let copied = db_interface::copy_group(db, &g.group, dest.id, name, ctx.author().id.get() as i64).await?;
    let count = Macro::Entity::find()
        .filter(Macro::Column::GroupId.eq(copied.id))
        .count(db)
        .await?;
    ctx.reply(format!(
        "Copied `{}` into `{}` ({} macro(s)).",
        group_value(&g),
        display_group(&copied, &dest),
        count
    ))
    .await?;
    Ok(())
}

/// Resolve a ContextType choice to (owner id, is_server, display name),
/// validating the guild case against the interaction.
async fn owner_from_context(
    ctx: &Context<'_>,
    to: ContextType,
) -> Result<(i64, bool, String)> {
    match to {
        ContextType::User => Ok((ctx.author().id.get() as i64, false, ctx.author().name.clone())),
        ContextType::Guild => Ok((
            ctx.guild_id().ok_or(anyhow!("not in a guild"))?.get() as i64,
            true,
            ctx.guild()
                .ok_or(anyhow!("not in a guild"))?
                .name
                .clone(),
        )),
    }
}

/// Subscribe to a macro group so its macros become callable by you (or this server).
#[poise::command(slash_command, rename = "subscribe")]
pub async fn subscribe_macro(
    ctx: Context<'_>,
    #[description = "Group to subscribe to (owner/group)"]
    #[autocomplete = "subscribable_groups_autocomplete"]
    group: String,
    #[description = "Subscribe as yourself or for this server"] context: Option<ContextType>,
) -> Result<()> {
    let db = &ctx.data().db;
    let (subscriber_id, is_server, subscriber_name) = match context.unwrap_or_default() {
        ContextType::User => (
            ctx.author().id.get() as i64,
            false,
            ctx.author().name.clone(),
        ),
        ContextType::Guild => {
            can_add_to_guild(&ctx)?;
            (
                ctx.guild_id().ok_or(anyhow!("not in a guild"))?.get() as i64,
                true,
                ctx.guild()
                    .ok_or(anyhow!("not in a guild"))?
                    .name
                    .clone(),
            )
        }
    };

    let g = find_subscribable(db, &group)
        .await?
        .ok_or_else(|| anyhow!("No subscribable group found matching `{group}`. Use `owner/group`."))?;
    let subscriber = get_or_create_owner(db, subscriber_id, &subscriber_name, is_server).await?;
    if g.owner.id == subscriber.id {
        bail!("You already own that group.");
    }
    if subscribe(db, subscriber.id, g.group.id).await? {
        ctx.reply(format!(
            "Subscribed {} to `{}`.",
            if is_server { "this server" } else { "you" },
            display_group(&g.group, &g.owner)
        ))
        .await?;
    } else {
        ctx.reply(format!(
            "Already subscribed to `{}`.",
            display_group(&g.group, &g.owner)
        ))
        .await?;
    }
    Ok(())
}

/// Unsubscribe from a macro group.
#[poise::command(slash_command, rename = "unsubscribe")]
pub async fn unsubscribe_macro(
    ctx: Context<'_>,
    #[description = "Group to unsubscribe from (owner/group)"]
    #[autocomplete = "subscribable_groups_autocomplete"]
    group: String,
    #[description = "Unsubscribe as yourself or for this server"] context: Option<ContextType>,
) -> Result<()> {
    let db = &ctx.data().db;
    let (subscriber_id, is_server, subscriber_name) = match context.unwrap_or_default() {
        ContextType::User => (
            ctx.author().id.get() as i64,
            false,
            ctx.author().name.clone(),
        ),
        ContextType::Guild => {
            can_add_to_guild(&ctx)?;
            (
                ctx.guild_id().ok_or(anyhow!("not in a guild"))?.get() as i64,
                true,
                ctx.guild()
                    .ok_or(anyhow!("not in a guild"))?
                    .name
                    .clone(),
            )
        }
    };

    let g = find_subscribable(db, &group)
        .await?
        .ok_or_else(|| anyhow!("No subscribable group found matching `{group}`."))?;
    let subscriber = get_or_create_owner(db, subscriber_id, &subscriber_name, is_server).await?;
    if unsubscribe(db, subscriber.id, g.group.id).await? {
        ctx.reply(format!("Unsubscribed from `{}`.", display_group(&g.group, &g.owner)))
            .await?;
    } else {
        ctx.reply(format!(
            "Weren't subscribed to `{}`.",
            display_group(&g.group, &g.owner)
        ))
        .await?;
    }
    Ok(())
}

// --- autocompletes --------------------------------------------------------

pub async fn macro_autocomplete(ctx: Context<'_>, partial: &str) -> Vec<String> {
    let ids = ids(&ctx);
    let Ok(matches) = search_macros(&ctx.data().db, &ids, partial, 25).await else {
        return vec![];
    };
    matches.iter().map(macro_value).collect()
}

pub async fn owned_groups_autocomplete(ctx: Context<'_>, partial: &str) -> Vec<String> {
    let ids = ids(&ctx);
    let Ok(groups) = owned_groups(&ctx.data().db, &ids).await else {
        return vec![];
    };
    filter_values(groups.iter().map(group_value), partial)
}

/// Macro names (and aliases) in the acting user's *writable* groups — used by
/// the management commands, which reject subscribed groups anyway. Bare names
/// are what `find_writable_macro` wants; ambiguity across groups is resolved
/// by its own "pass the group explicitly" error.
pub async fn owned_macro_autocomplete(ctx: Context<'_>, partial: &str) -> Vec<String> {
    let ids = ids(&ctx);
    let Ok(groups) = owned_groups(&ctx.data().db, &ids).await else {
        return vec![];
    };
    let mut names: Vec<String> = vec![];
    for g in &groups {
        let Ok(macros) = macros_in_group(&ctx.data().db, g.group.id).await else {
            continue;
        };
        for (m, aliases) in macros {
            names.push(m.name);
            names.extend(aliases.into_iter().map(|a| a.name));
        }
    }
    names.sort_unstable_by_key(|n| n.to_lowercase());
    names.dedup_by_key(|n| n.to_lowercase());
    filter_values(names.into_iter(), partial)
}

pub async fn accessible_groups_autocomplete(ctx: Context<'_>, partial: &str) -> Vec<String> {
    let ids = ids(&ctx);
    let Ok(groups) = accessible_groups(&ctx.data().db, &ids).await else {
        return vec![];
    };
    filter_values(groups.iter().map(group_value), partial)
}

pub async fn subscribable_groups_autocomplete(
    ctx: Context<'_>,
    partial: &str,
) -> Vec<String> {
    let ids = ids(&ctx);
    let Ok(groups) = all_subscribable_groups(&ctx.data().db).await else {
        return vec![];
    };
    filter_values(
        groups
            .iter()
            .filter(|g| !ids.contains(&g.owner.id))
            .map(group_value),
        partial,
    )
}

fn filter_values<I: Iterator<Item = String>>(values: I, partial: &str) -> Vec<String> {
    let partial = partial.to_lowercase();
    values
        .filter(|v| v.to_lowercase().contains(&partial))
        .take(25)
        .collect()
}

/// Re-register all slash commands with Discord.
#[poise::command(slash_command, owners_only)]
pub async fn register(ctx: Context<'_>) -> Result<()> {
    let reg = crate::common::sync_commands(
        ctx.as_ref(),
        ctx.framework().options.commands.as_slice(),
        true,
        ctx.data().guild_id,
    )
    .await?;
    ctx.say(format!("{} commands registered!", reg.len()))
        .await?;
    Ok(())
}

/// Import melutils macros from a melutils sqlite file (dev tool, re-runnable).
#[poise::command(slash_command, owners_only)]
pub async fn import_melutils(
    ctx: Context<'_>,
    #[description = "Path to the melutils sqlite database file"] path: String,
) -> Result<()> {
    let report = crate::melutils_import::import_melutils(
        &ctx.data().db,
        &ctx.serenity_context().http,
        &path,
    )
    .await;
    match report {
        Ok(report) => ctx.reply(ellipsize(report, 1990)).await?,
        Err(e) => ctx.reply(format!("Import failed: {e:#}")).await?,
    };
    Ok(())
}
