//! Query layer between the bot commands and the database.
//!
//! Macro search is deliberately done in Rust rather than SQLite FTS5: the FTS5
//! approach (see the abandoned migration/ + searchspec.md notes) is painful to mix
//! with non-text data and sea-orm, and the dataset a single bot sees per-query is
//! tiny (macros visible to one user + guild), so a full scan + scored ranking in
//! Rust is simpler, faster to iterate on, and lets us use fuzzy matching.

use crate::db::entity::prelude::*;
use anyhow::Result;
use sea_orm::ActiveValue::Set;
use sea_orm::entity::prelude::{ChronoUtc, DateTimeUtc};
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, IntoActiveModel, QueryFilter,
};
use std::collections::{HashMap, HashSet};
use strsim::normalized_levenshtein;

/// Owner ids that apply in the current context: the acting user, plus the current
/// guild if the interaction is happening in one.
pub fn scope_ids(user_id: u64, guild_id: Option<u64>) -> Vec<i64> {
    let mut ids = vec![user_id as i64];
    if let Some(gid) = guild_id {
        let gid = gid as i64;
        if !ids.contains(&gid) {
            ids.push(gid);
        }
    }
    ids
}

/// Get or create an owner record, always refreshing the cached name.
pub async fn get_or_create_owner(
    db: &DatabaseConnection,
    id: i64,
    name: &str,
    is_server: bool,
) -> Result<Owner::Model> {
    Ok(Owner::Entity::insert(Owner::ActiveModel {
        id: Set(id),
        name: Set(name.to_owned()),
        is_server: Set(is_server),
    })
    .on_conflict(
        OnConflict::column(Owner::Column::Id)
            .update_column(Owner::Column::Name)
            .to_owned(),
    )
    .exec_with_returning(db)
    .await?)
}

/// A macro group together with its owner, and whether the group is owned by the
/// acting scope (vs. subscribed to).
#[derive(Debug, Clone)]
pub struct GroupWithOwner {
    pub group: MacroGroup::Model,
    pub owner: Owner::Model,
    pub owned: bool,
}

async fn owners_by_id(db: &DatabaseConnection, ids: HashSet<i64>) -> Result<HashMap<i64, Owner::Model>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(Owner::Entity::find()
        .filter(Owner::Column::Id.is_in(ids.into_iter().collect::<Vec<_>>()))
        .all(db)
        .await?
        .into_iter()
        .map(|o| (o.id, o))
        .collect())
}

async fn with_owners(
    db: &DatabaseConnection,
    groups: Vec<MacroGroup::Model>,
    owned: bool,
) -> Result<Vec<GroupWithOwner>> {
    let owners = owners_by_id(
        db,
        groups.iter().map(|g| g.owner_id).collect(),
    )
    .await?;
    Ok(groups
        .into_iter()
        .filter_map(|g| {
            let owner = owners.get(&g.owner_id)?.clone();
            Some(GroupWithOwner {
                group: g,
                owner,
                owned,
            })
        })
        .collect())
}

/// Groups owned by any of the given owner ids.
pub async fn owned_groups(
    db: &DatabaseConnection,
    ids: &[i64],
) -> Result<Vec<GroupWithOwner>> {
    let groups = MacroGroup::Entity::find()
        .filter(MacroGroup::Column::OwnerId.is_in(ids.to_vec()))
        .all(db)
        .await?;
    with_owners(db, groups, true).await
}

/// All groups usable by the given owner ids: owned groups + groups subscribed to.
pub async fn accessible_groups(
    db: &DatabaseConnection,
    ids: &[i64],
) -> Result<Vec<GroupWithOwner>> {
    let mut out = owned_groups(db, ids).await?;
    let owned_ids: HashSet<i64> = out.iter().map(|g| g.group.id).collect();

    let subs = Subscription::Entity::find()
        .filter(Subscription::Column::SubscriberId.is_in(ids.to_vec()))
        .all(db)
        .await?;
    let sub_ids: Vec<i64> = subs
        .into_iter()
        .map(|s| s.group_id)
        .filter(|id| !owned_ids.contains(id))
        .collect();
    if !sub_ids.is_empty() {
        let groups = MacroGroup::Entity::find()
            .filter(MacroGroup::Column::Id.is_in(sub_ids))
            .filter(MacroGroup::Column::IsSubscribable.eq(true))
            .all(db)
            .await?;
        out.extend(with_owners(db, groups, false).await?);
    }
    Ok(out)
}

/// Every group that anyone could subscribe to (for /macros subscribe autocomplete).
pub async fn all_subscribable_groups(
    db: &DatabaseConnection,
) -> Result<Vec<GroupWithOwner>> {
    let groups = MacroGroup::Entity::find()
        .filter(MacroGroup::Column::IsSubscribable.eq(true))
        .all(db)
        .await?;
    with_owners(db, groups, false).await
}

/// Get or create the owner's default group (the one with the empty name).
pub async fn default_group(
    db: &DatabaseConnection,
    owner: &Owner::Model,
) -> Result<MacroGroup::Model> {
    if let Some(g) = MacroGroup::Entity::find()
        .filter(MacroGroup::Column::OwnerId.eq(owner.id))
        .filter(MacroGroup::Column::Name.eq(""))
        .one(db)
        .await?
    {
        return Ok(g);
    }
    Ok(MacroGroup::ActiveModel {
        owner_id: Set(owner.id),
        name: Set(String::new()),
        is_subscribable: Set(true),
        ..Default::default()
    }
    .insert(db)
    .await?)
}

/// Human-readable group label: `owner/group`, with `owner (default)` for the
/// unnamed default group.
pub fn display_group(group: &MacroGroup::Model, owner: &Owner::Model) -> String {
    if group.name.is_empty() {
        format!("{} (default)", owner.name)
    } else {
        format!("{}/{}", owner.name, group.name)
    }
}

/// Canonical `owner/group` value for autocomplete (default group → `default`).
pub fn group_value(g: &GroupWithOwner) -> String {
    format!(
        "{}/{}",
        g.owner.name,
        if g.group.name.is_empty() {
            "default"
        } else {
            &g.group.name
        }
    )
}

/// Resolve a group reference (`name` or `owner/name`) to one of the owner's groups.
pub async fn find_group(
    db: &DatabaseConnection,
    ids: &[i64],
    reference: &str,
) -> Result<Option<MacroGroup::Model>> {
    Ok(find_group_ctx(db, ids, reference).await?.map(|g| g.group))
}

/// Same as [`find_group`] but keeps owner + ownership info.
pub async fn find_group_ctx(
    db: &DatabaseConnection,
    ids: &[i64],
    reference: &str,
) -> Result<Option<GroupWithOwner>> {
    let groups = owned_groups(db, ids).await?;
    Ok(match_group(&groups, reference).cloned())
}

/// Resolve a group reference against groups the scope can *use* (owned or
/// subscribed), for read-only commands like listing.
pub async fn find_accessible_group(
    db: &DatabaseConnection,
    ids: &[i64],
    reference: &str,
) -> Result<Option<GroupWithOwner>> {
    let groups = accessible_groups(db, ids).await?;
    Ok(match_group(&groups, reference).cloned())
}

/// Resolve a group reference to *any* subscribable group, owned or not (for
/// subscribe/unsubscribe).
pub async fn find_subscribable(
    db: &DatabaseConnection,
    reference: &str,
) -> Result<Option<GroupWithOwner>> {
    let groups = all_subscribable_groups(db).await?;
    Ok(match_group(&groups, reference).cloned())
}

/// Match a `name` / `owner/name` style reference within a set of groups.
/// `default` matches the unnamed default group.
fn match_group<'a>(groups: &'a [GroupWithOwner], reference: &str) -> Option<&'a GroupWithOwner> {
    let reference = reference.trim().to_lowercase();
    let (owner_part, group_part) = match reference.rsplit_once('/') {
        Some((o, g)) => (Some(o.trim()), g.trim()),
        None => (None, reference.as_str()),
    };
    if group_part.is_empty() {
        return None;
    }
    groups
        .iter()
        .filter(|g| {
            g.group.name.to_lowercase() == group_part
                || (group_part == "default" && g.group.name.is_empty())
        })
        .find(|g| match owner_part {
            Some(o) => g.owner.name.to_lowercase() == o || g.owner.id.to_string() == o,
            None => true,
        })
}

/// Subscribe an owner to a group. Returns true if a new subscription was created.
pub async fn subscribe(
    db: &DatabaseConnection,
    subscriber_id: i64,
    group_id: i64,
) -> Result<bool> {
    let existing = Subscription::Entity::find()
        .filter(Subscription::Column::SubscriberId.eq(subscriber_id))
        .filter(Subscription::Column::GroupId.eq(group_id))
        .one(db)
        .await?;
    if existing.is_some() {
        return Ok(false);
    }
    Subscription::ActiveModel {
        subscriber_id: Set(subscriber_id),
        group_id: Set(group_id),
    }
    .insert(db)
    .await?;
    Ok(true)
}

/// Unsubscribe an owner from a group. Returns true if a subscription was removed.
pub async fn unsubscribe(
    db: &DatabaseConnection,
    subscriber_id: i64,
    group_id: i64,
) -> Result<bool> {
    let res = Subscription::Entity::delete_many()
        .filter(Subscription::Column::SubscriberId.eq(subscriber_id))
        .filter(Subscription::Column::GroupId.eq(group_id))
        .exec(db)
        .await?;
    Ok(res.rows_affected > 0)
}

/// Whether a group with this name already exists in an owner's namespace.
pub async fn group_name_taken(
    db: &DatabaseConnection,
    owner_id: i64,
    name: &str,
) -> Result<bool> {
    Ok(MacroGroup::Entity::find()
        .filter(MacroGroup::Column::OwnerId.eq(owner_id))
        .filter(MacroGroup::Column::Name.eq(name))
        .one(db)
        .await?
        .is_some())
}

/// Reparent a group to a different owner. Macros, aliases and subscriptions
/// come along untouched — only the group's owner changes.
pub async fn move_group(
    db: &DatabaseConnection,
    group_id: i64,
    new_owner_id: i64,
) -> Result<MacroGroup::Model> {
    let g = MacroGroup::Entity::find_by_id(group_id)
        .one(db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("group {group_id} vanished mid-move"))?;
    let mut am = g.into_active_model();
    am.owner_id = Set(new_owner_id);
    Ok(am.update(db).await?)
}

/// Deep-copy a group and all of its macros (and their aliases) into a new
/// group owned by `dest_owner_id`. `copier_id` is credited as creator of the
/// copies, mirroring how `/macros move copy` attributes copied macros.
pub async fn copy_group(
    db: &DatabaseConnection,
    src: &MacroGroup::Model,
    dest_owner_id: i64,
    new_name: &str,
    copier_id: i64,
) -> Result<MacroGroup::Model> {
    let dest = MacroGroup::ActiveModel {
        owner_id: Set(dest_owner_id),
        name: Set(new_name.to_owned()),
        is_subscribable: Set(src.is_subscribable),
        ..Default::default()
    }
    .insert(db)
    .await?;
    for (m, aliases) in macros_in_group(db, src.id).await? {
        let copy = Macro::ActiveModel {
            group_id: Set(dest.id),
            creator_id: Set(copier_id),
            name: Set(m.name),
            contents: Set(m.contents),
            ..Default::default()
        }
        .insert(db)
        .await?;
        for alias in aliases {
            Alias::ActiveModel {
                macro_id: Set(copy.id),
                name: Set(alias.name),
                ..Default::default()
            }
            .insert(db)
            .await?;
        }
    }
    Ok(dest)
}

/// A single macro, fully joined with its group/owner/creator/aliases, plus the
/// score it received in a search.
#[derive(Debug, Clone)]
pub struct MacroMatch {
    pub macro_: Macro::Model,
    pub group: MacroGroup::Model,
    pub owner: Owner::Model,
    pub creator: Option<Owner::Model>,
    pub aliases: Vec<Alias::Model>,
    /// Whether the matched group is owned by the searching scope.
    pub owned: bool,
    pub score: u64,
    /// Set if the query matched via an alias rather than the macro's own name.
    pub matched_alias: Option<String>,
}

// --- scoring ------------------------------------------------------------

const EXACT: u64 = 100;
const PREFIX: u64 = 80;
const WORD_START: u64 = 70;
const SUBSTRING: u64 = 60;
const FUZZY_CAP: u64 = 50;
const OWNED_BONUS: u64 = 20;

/// Score a single query segment against one text (name, alias, group or owner).
/// `q` is already lowercased. Returns 0 if it doesn't match at all.
fn score_text(q: &str, target: &str) -> u64 {
    let t = target.to_lowercase();
    if q == t {
        EXACT
    } else if t.starts_with(q) {
        PREFIX
    } else if t.split([' ', '-', '_', ':']).any(|w| w == q) {
        WORD_START
    } else if t.contains(q) {
        SUBSTRING
    } else if q.len() >= 3 && t.len() >= 3 {
        let sim = normalized_levenshtein(q, &t);
        if sim > 0.7 {
            (sim * FUZZY_CAP as f64) as u64
        } else {
            0
        }
    } else {
        0
    }
}

fn owner_score(q: &str, owner: &Owner::Model) -> u64 {
    if let Ok(id) = q.parse::<i64>()
        && id == owner.id
    {
        return EXACT;
    }
    score_text(q, &owner.name)
}

/// The unnamed default group is referred to as `default` in queries.
fn group_segment_score(segment: &str, group: &MacroGroup::Model) -> u64 {
    if group.name.is_empty() {
        if segment == "default" {
            EXACT
        } else {
            0
        }
    } else {
        score_text(segment, &group.name)
    }
}

// --- search -------------------------------------------------------------

/// Search every macro visible to the given owner ids.
///
/// The query is slash-segmented per searchspec.md: the last segment matches the
/// macro name/alias, the second-to-last the group, the third-to-last the owner.
/// Single-segment queries are name/alias searches (with a weak fallback to group
/// and owner names so that typing e.g. a group name still finds something).
pub async fn search_macros(
    db: &DatabaseConnection,
    ids: &[i64],
    query: &str,
    limit: usize,
) -> Result<Vec<MacroMatch>> {
    let query = query.trim().to_lowercase();
    let segments: Vec<&str> = query
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    // A blank query means "show me my macros" (autocomplete with the field
    // empty): every visible macro matches, ranked below by recent use instead
    // of relevance.
    let name_segment = segments.last().copied().unwrap_or("");
    let group_segment = if segments.len() >= 2 {
        Some(segments[segments.len() - 2])
    } else {
        None
    };
    let owner_segment = if segments.len() >= 3 {
        Some(segments[segments.len() - 3])
    } else {
        None
    };

    let groups = accessible_groups(db, ids).await?;
    if groups.is_empty() {
        return Ok(vec![]);
    }
    let group_map: HashMap<i64, &GroupWithOwner> =
        groups.iter().map(|g| (g.group.id, g)).collect();
    let group_ids: Vec<i64> = groups.iter().map(|g| g.group.id).collect();

    let macros = Macro::Entity::find()
        .filter(Macro::Column::GroupId.is_in(group_ids))
        .all(db)
        .await?;
    if macros.is_empty() {
        return Ok(vec![]);
    }
    let macro_ids: Vec<i64> = macros.iter().map(|m| m.id).collect();
    let mut alias_map: HashMap<i64, Vec<Alias::Model>> = HashMap::new();
    for a in Alias::Entity::find()
        .filter(Alias::Column::MacroId.is_in(macro_ids))
        .all(db)
        .await?
    {
        alias_map.entry(a.macro_id).or_default().push(a);
    }
    let creator_map = owners_by_id(db, macros.iter().map(|m| m.creator_id).collect()).await?;

    let mut out: Vec<MacroMatch> = vec![];
    for m in macros {
        let Some(gwo) = group_map.get(&m.group_id) else {
            continue;
        };
        let aliases = alias_map.remove(&m.id).unwrap_or_default();

        // name / alias scoring (skipped for a blank query: everything matches)
        let mut score = 0;
        let mut matched_alias = None;
        if !segments.is_empty() {
            score = score_text(name_segment, &m.name);
            for a in &aliases {
                let s = score_text(name_segment, &a.name);
                if s.saturating_sub(5) > score {
                    score = s.saturating_sub(5); // alias match, slightly behind a name match
                    matched_alias = Some(a.name.clone());
                }
            }

            if let Some(gs) = group_segment {
                // explicit group constraint: must match
                let s = group_segment_score(gs, &gwo.group);
                if s == 0 {
                    continue;
                }
                score += s;
            } else if score == 0 {
                // no slashes in the query: weak fallback to group name matches
                // (single-segment queries are name/alias searches per searchspec.md,
                // but typing a group name should still surface the group's macros)
                score = group_segment_score(name_segment, &gwo.group) / 4;
                if score == 0 {
                    continue;
                }
            }

            if let Some(os) = owner_segment {
                // explicit owner constraint: must match
                let s = owner_score(os, &gwo.owner);
                if s == 0 {
                    continue;
                }
                score += s;
            }
        }

        if gwo.owned {
            score += OWNED_BONUS;
        }

        let creator = creator_map.get(&m.creator_id).cloned();
        out.push(MacroMatch {
            macro_: m,
            group: gwo.group.clone(),
            owner: gwo.owner.clone(),
            creator,
            aliases,
            owned: gwo.owned,
            score,
            matched_alias,
        });
    }

    // Usage-aware ordering (ids[0] is always the acting user per scope_ids).
    let usage = usage_for_user(db, ids[0]).await?;
    let last_used = |m: &MacroMatch| usage.get(&m.macro_.id).map(|u| u.last_used);
    let use_count = |m: &MacroMatch| usage.get(&m.macro_.id).map(|u| u.use_count).unwrap_or(0);

    out.sort_by(|a, b| {
        b.score.cmp(&a.score).then_with(|| {
            if segments.is_empty() {
                // Blank query: most recently used first; never-used macros
                // fall to the bottom in creation order (id asc).
                last_used(b)
                    .cmp(&last_used(a))
                    .then_with(|| use_count(b).cmp(&use_count(a)))
                    .then_with(|| a.macro_.id.cmp(&b.macro_.id))
            } else {
                // Equal relevance: prefer the more-used macro, then the more
                // recently used, then alphabetical.
                use_count(b)
                    .cmp(&use_count(a))
                    .then_with(|| last_used(b).cmp(&last_used(a)))
                    .then_with(|| {
                        a.macro_
                            .name
                            .to_lowercase()
                            .cmp(&b.macro_.name.to_lowercase())
                    })
            }
        })
    });
    out.truncate(limit);
    Ok(out)
}

/// Look up a macro by exact (case-insensitive) name or alias within one group.
pub async fn find_macro_in_group(
    db: &DatabaseConnection,
    group_id: i64,
    name: &str,
) -> Result<Option<Macro::Model>> {
    let name = name.trim().to_lowercase();
    let macros = Macro::Entity::find()
        .filter(Macro::Column::GroupId.eq(group_id))
        .all(db)
        .await?;
    if let Some(m) = macros.iter().find(|m| m.name.to_lowercase() == name) {
        return Ok(Some(m.clone()));
    }
    let ids: Vec<i64> = macros.iter().map(|m| m.id).collect();
    if ids.is_empty() {
        return Ok(None);
    }
    let aliases = Alias::Entity::find()
        .filter(Alias::Column::MacroId.is_in(ids))
        .all(db)
        .await?;
    let macro_id = aliases.iter().find(|a| a.name.to_lowercase() == name).map(|a| a.macro_id);
    Ok(macros.into_iter().find(|m| Some(m.id) == macro_id))
}

/// Is `name` (or an alias) already taken within this group? (names and aliases
/// share a namespace within a group so lookups stay unambiguous)
pub async fn macro_name_taken(
    db: &DatabaseConnection,
    group_id: i64,
    name: &str,
) -> Result<bool> {
    Ok(find_macro_in_group(db, group_id, name).await?.is_some())
}

/// List every macro in a group, with its aliases.
pub async fn macros_in_group(
    db: &DatabaseConnection,
    group_id: i64,
) -> Result<Vec<(Macro::Model, Vec<Alias::Model>)>> {
    let macros = Macro::Entity::find()
        .filter(Macro::Column::GroupId.eq(group_id))
        .all(db)
        .await?;
    if macros.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<i64> = macros.iter().map(|m| m.id).collect();
    let mut alias_map: HashMap<i64, Vec<Alias::Model>> = HashMap::new();
    for a in Alias::Entity::find()
        .filter(Alias::Column::MacroId.is_in(ids))
        .all(db)
        .await?
    {
        alias_map.entry(a.macro_id).or_default().push(a);
    }
    Ok(macros
        .into_iter()
        .map(|m| {
            let aliases = alias_map.remove(&m.id).unwrap_or_default();
            (m, aliases)
        })
        .collect())
}

/// Canonical query form for a match: `owner/group/name` — what autocomplete hands
/// back so the chosen value always resolves unambiguously.
pub fn macro_value(m: &MacroMatch) -> String {
    format!(
        "{}/{}/{}",
        m.owner.name,
        if m.group.name.is_empty() {
            "default"
        } else {
            &m.group.name
        },
        m.macro_.name
    )
}

/// Display form for a match, disambiguated only as far as needed given the set of
/// results it's shown alongside (see searchspec.md).
pub fn macro_display(m: &MacroMatch, all: &[MacroMatch]) -> String {
    let name_ci = m.macro_.name.to_lowercase();
    let name_clashes = all.iter().any(|o| {
        o.macro_.name.to_lowercase() == name_ci && (o.group.id != m.group.id || o.owner.id != m.owner.id)
    });
    if !name_clashes {
        return m.macro_.name.clone();
    }
    let group_ci = m.group.name.to_lowercase();
    let group_clashes = all.iter().any(|o| {
        o.group.name.to_lowercase() == group_ci
            && o.group.id != m.group.id
            && o.owner.id != m.owner.id
    });
    if !group_clashes && !m.group.name.is_empty() {
        return format!("{}/{}", m.group.name, m.macro_.name);
    }
    macro_value(m)
}

// --- tests --------------------------------------------------------------

// ---------------------------------------------------------------------------
// Usage tracking (powers autocomplete recency + search tiebreakers)
// ---------------------------------------------------------------------------

/// Record one invocation of `macro_id` by `user_id`: creates the owner row if
/// needed (the FK wants it and it keeps owner names fresh), bumps `use_count`,
/// and stamps `last_used`. Best-effort at call sites — a failed record should
/// never fail an invocation.
pub async fn record_usage(
    db: &DatabaseConnection,
    user_id: i64,
    user_name: &str,
    macro_id: i64,
) -> Result<()> {
    get_or_create_owner(db, user_id, user_name, false).await?;
    let now = ChronoUtc::now();
    let existing = MacroUsage::Entity::find()
        .filter(MacroUsage::Column::UserId.eq(user_id))
        .filter(MacroUsage::Column::MacroId.eq(macro_id))
        .one(db)
        .await?;
    if let Some(u) = existing {
        let count = u.use_count + 1;
        let mut am = u.into_active_model();
        am.use_count = Set(count);
        am.last_used = Set(now);
        am.update(db).await?;
    } else {
        MacroUsage::ActiveModel {
            user_id: Set(user_id),
            macro_id: Set(macro_id),
            use_count: Set(1),
            last_used: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await?;
    }
    Ok(())
}

/// The user's usage rows, keyed by macro id.
pub async fn usage_for_user(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<HashMap<i64, MacroUsage::Model>> {
    let rows = MacroUsage::Entity::find()
        .filter(MacroUsage::Column::UserId.eq(user_id))
        .all(db)
        .await?;
    Ok(rows.into_iter().map(|u| (u.macro_id, u)).collect())
}

// ---------------------------------------------------------------------------
// Dynamic (per-macro) Discord slash commands
// ---------------------------------------------------------------------------

/// Insert a macro and return it (used by the context-menu "Save as macro" flow;
/// the slash command path in `commands.rs` builds its own with alias support).
pub async fn add_macro(
    db: &DatabaseConnection,
    group_id: i64,
    creator: i64,
    name: &str,
    contents: &str,
) -> Result<Macro::Model> {
    Ok(Macro::ActiveModel {
        group_id: Set(group_id),
        creator_id: Set(creator),
        name: Set(name.to_owned()),
        contents: Set(contents.to_owned()),
        ..Default::default()
    }
    .insert(db)
    .await?)
}

/// All macro groups accessible to the user (owned + subscribed).
pub async fn macro_accessible(
    db: &DatabaseConnection,
    ids: &[i64],
    macro_id: i64,
) -> Result<bool> {
    let macro_ = Macro::Entity::find_by_id(macro_id).one(db).await?;
    let Some(macro_) = macro_ else { return Ok(false) };
    let accessible = accessible_groups(db, ids).await?;
    Ok(accessible.iter().any(|g| g.group.id == macro_.group_id))
}

/// A macro with its group and both owners (group owner, macro creator).
pub async fn macro_with_group_and_owner(
    db: &DatabaseConnection,
    macro_id: i64,
) -> Result<Option<(Macro::Model, MacroGroup::Model, Option<Owner::Model>, Option<Owner::Model>)>>
{
    let macro_ = Macro::Entity::find_by_id(macro_id).one(db).await?;
    let Some(macro_) = macro_ else { return Ok(None) };
    // Plain find_by_id hops (sea-orm 2.0 rc has no model.find_related here).
    let group = MacroGroup::Entity::find_by_id(macro_.group_id).one(db).await?;
    let Some(group) = group else { return Ok(None) };
    let owner = Owner::Entity::find_by_id(group.owner_id).one(db).await?;
    let creator = Owner::Entity::find_by_id(macro_.creator_id).one(db).await?;
    Ok(Some((macro_, group, owner, creator)))
}

pub async fn find_dynamic_command(
    db: &DatabaseConnection,
    command_id: i64,
) -> Result<Option<DiscordCommand::Model>> {
    Ok(DiscordCommand::Entity::find()
        .filter(DiscordCommand::Column::CommandId.eq(command_id))
        .one(db)
        .await?)
}

pub async fn find_dynamic_command_by_name(
    db: &DatabaseConnection,
    guild_id: i64,
    name: &str,
) -> Result<Option<DiscordCommand::Model>> {
    Ok(DiscordCommand::Entity::find()
        .filter(DiscordCommand::Column::GuildId.eq(guild_id))
        .filter(DiscordCommand::Column::Name.eq(name))
        .one(db)
        .await?)
}

pub async fn dynamic_commands_in_guild(
    db: &DatabaseConnection,
    guild_id: i64,
) -> Result<Vec<DiscordCommand::Model>> {
    Ok(DiscordCommand::Entity::find()
        .filter(DiscordCommand::Column::GuildId.eq(guild_id))
        .all(db)
        .await?)
}

pub async fn insert_dynamic_command(
    db: &DatabaseConnection,
    guild_id: i64,
    command_id: i64,
    name: &str,
    macro_id: i64,
    creator_id: i64,
) -> Result<DiscordCommand::Model> {
    Ok(DiscordCommand::ActiveModel {
        guild_id: Set(guild_id),
        command_id: Set(command_id),
        name: Set(name.to_owned()),
        macro_id: Set(macro_id),
        creator_id: Set(creator_id),
        ..Default::default()
    }
    .insert(db)
    .await?)
}

pub async fn delete_dynamic_command(db: &DatabaseConnection, id: i64) -> Result<()> {
    DiscordCommand::Entity::delete_by_id(id).exec(db).await?;
    Ok(())
}

/// Discord command ids of all dynamic commands (so static sync never wipes them).
pub async fn all_dynamic_command_ids(db: &DatabaseConnection) -> Result<HashSet<u64>> {
    let rows = DiscordCommand::Entity::find().all(db).await?;
    Ok(rows.into_iter().map(|r| r.command_id as u64).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_db;
    use sea_orm::{ActiveModelTrait, Set};

    async fn fresh_db(tag: &str) -> DatabaseConnection {
        let path = std::env::temp_dir().join(format!(
            "melmacros-test-{}-{tag}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        init_db(format!(
            "sqlite://{}?mode=rwc",
            path.display()
        ))
        .await
        .expect("init db")
    }

    async fn add_macro(db: &DatabaseConnection, group_id: i64, creator: i64, name: &str, contents: &str) {
        Macro::ActiveModel {
            group_id: Set(group_id),
            creator_id: Set(creator),
            name: Set(name.to_owned()),
            contents: Set(contents.to_owned()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn group_move_and_copy() {
        let db = fresh_db("group_move").await;
        let alice: i64 = 111;
        let bob: i64 = 222;
        get_or_create_owner(&db, alice, "alice", false).await.unwrap();
        get_or_create_owner(&db, bob, "bob", false).await.unwrap();

        // Build a named group with one macro + an alias.
        let g = MacroGroup::ActiveModel {
            owner_id: Set(alice),
            name: Set("memes".to_owned()),
            is_subscribable: Set(true),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        add_macro(&db, g.id, alice, "hello", "hi").await;
        let m = find_macro_in_group(&db, g.id, "hello").await.unwrap().unwrap();
        Alias::ActiveModel {
            macro_id: Set(m.id),
            name: Set("hey".to_owned()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        // copy it into bob's space
        let copy = copy_group(&db, &g, bob, "memes", alice).await.unwrap();
        assert_eq!(copy.owner_id, bob);
        let copied = macros_in_group(&db, copy.id).await.unwrap();
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].0.name, "hello");
        assert_eq!(copied[0].0.creator_id, alice);
        assert_eq!(copied[0].1.len(), 1);
        assert_eq!(copied[0].1[0].name, "hey");
        // the source is untouched
        assert!(find_macro_in_group(&db, g.id, "hello").await.unwrap().is_some());
        // name collisions within an owner's namespace are detected
        assert!(group_name_taken(&db, bob, "memes").await.unwrap());
        assert!(!group_name_taken(&db, bob, "other").await.unwrap());

        // reparent the copy from bob back to alice (the command checks for a
        // name collision first; here bob's "memes" moves onto free ground…
        // it does collide with alice's "memes", which is exactly what the
        // command bails on — so move under bob's *other* copy instead)
        let g2 = MacroGroup::ActiveModel {
            owner_id: Set(bob),
            name: Set("stuff".to_owned()),
            is_subscribable: Set(false),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let moved = move_group(&db, g2.id, alice).await.unwrap();
        assert_eq!(moved.owner_id, alice);
        assert_eq!(moved.name, "stuff");
        assert!(!moved.is_subscribable);
    }

    #[tokio::test]
    async fn full_round_trip() {
        let db = fresh_db("round_trip").await;
        let alice: i64 = 111;
        let bob: i64 = 222;
        let guild: i64 = 333;

        // owner upsert + rename
        let owner = get_or_create_owner(&db, alice, "alice", false).await.unwrap();
        assert_eq!(owner.name, "alice");
        let owner = get_or_create_owner(&db, alice, "alice-renamed", false).await.unwrap();
        assert_eq!(owner.name, "alice-renamed");

        // default group is the empty-named one
        let g = default_group(&db, &owner).await.unwrap();
        assert_eq!(g.name, "");
        let g2 = default_group(&db, &owner).await.unwrap();
        assert_eq!(g.id, g2.id);

        // second default_group call for a named group path + collision detection
        let named = MacroGroup::ActiveModel {
            owner_id: Set(alice),
            name: Set("memes".to_owned()),
            is_subscribable: Set(true),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        add_macro(&db, g.id, alice, "hello", "hi there").await;
        add_macro(&db, named.id, alice, "cool meme", "https://cdn.discord/cool.png").await;
        assert!(macro_name_taken(&db, g.id, "hello").await.unwrap());
        assert!(macro_name_taken(&db, g.id, "HELLO").await.unwrap());
        assert!(!macro_name_taken(&db, g.id, "nope").await.unwrap());

        // alias shares the name namespace
        let m = find_macro_in_group(&db, g.id, "hello").await.unwrap().unwrap();
        Alias::ActiveModel {
            macro_id: Set(m.id),
            name: Set("hey".to_owned()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        assert!(macro_name_taken(&db, g.id, "hey").await.unwrap());
        let via_alias = find_macro_in_group(&db, g.id, "hey").await.unwrap().unwrap();
        assert_eq!(via_alias.id, m.id);

        // bob sees nothing yet
        get_or_create_owner(&db, bob, "bob", false).await.unwrap();
        assert!(search_macros(&db, &scope_ids(bob as u64, None), "hello", 10).await.unwrap().is_empty());

        // bob subscribes to alice's default group (note: owner was renamed above,
        // name references always track the latest name)
        let sub = find_subscribable(&db, "alice-renamed/default").await.unwrap();
        assert!(sub.is_some());
        assert!(subscribe(&db, bob, g.id).await.unwrap());
        assert!(!subscribe(&db, bob, g.id).await.unwrap()); // idempotent
        let hits = search_macros(&db, &scope_ids(bob as u64, None), "hello", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].macro_.contents, "hi there");
        assert!(!hits[0].owned);
        assert_eq!(hits[0].creator.as_ref().unwrap().id, alice);

        // bob unsubscribes
        assert!(unsubscribe(&db, bob, g.id).await.unwrap());
        assert!(!unsubscribe(&db, bob, g.id).await.unwrap());
        assert!(search_macros(&db, &scope_ids(bob as u64, None), "hello", 10).await.unwrap().is_empty());

        // slash grammar: owner/group/name from alice's perspective
        let hits = search_macros(&db, &scope_ids(alice as u64, None), "alice/memes/cool", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].macro_.name, "cool meme");

        // fuzzy typo still finds it
        let hits = search_macros(&db, &scope_ids(alice as u64, None), "helo", 10).await.unwrap();
        assert_eq!(hits[0].macro_.name, "hello");

        // guild macro visible only in that guild's context
        let gowner = get_or_create_owner(&db, guild, "Test Guild", true).await.unwrap();
        let gg = default_group(&db, &gowner).await.unwrap();
        add_macro(&db, gg.id, alice, "serveronly", "guild contents").await;
        let hits = search_macros(&db, &scope_ids(alice as u64, None), "serveronly", 10).await.unwrap();
        assert!(hits.is_empty());
        let hits = search_macros(&db, &scope_ids(alice as u64, Some(guild as u64)), "serveronly", 10).await.unwrap();
        assert_eq!(hits.len(), 1);

        // macro_display only disambiguates when needed
        let hits = search_macros(&db, &scope_ids(alice as u64, Some(guild as u64)), "hello", 10).await.unwrap();
        assert_eq!(macro_display(&hits[0], &hits), "hello");

        // canonical value for autocomplete
        assert_eq!(macro_value(&hits[0]), "alice-renamed/default/hello");
    }

    #[tokio::test]
    async fn usage_tracking() {
        let db = fresh_db("usage").await;
        let alice: i64 = 111;
        let bob: i64 = 222;
        let owner = get_or_create_owner(&db, alice, "alice", false).await.unwrap();
        get_or_create_owner(&db, bob, "bob", false).await.unwrap();
        let g = default_group(&db, &owner).await.unwrap();
        add_macro(&db, g.id, alice, "alpha", "1").await;
        add_macro(&db, g.id, alice, "beta", "2").await;
        let alpha = find_macro_in_group(&db, g.id, "alpha").await.unwrap().unwrap();
        let beta = find_macro_in_group(&db, g.id, "beta").await.unwrap().unwrap();

        record_usage(&db, alice, "alice", alpha.id).await.unwrap();
        record_usage(&db, alice, "alice", beta.id).await.unwrap();
        record_usage(&db, alice, "alice", beta.id).await.unwrap();

        let usage = usage_for_user(&db, alice).await.unwrap();
        assert_eq!(usage[&alpha.id].use_count, 1);
        assert_eq!(usage[&beta.id].use_count, 2);

        // blank-query search lists everything the user can see, most-recent
        // first (beta was used last)
        let hits = search_macros(&db, &scope_ids(alice as u64, None), "", 25)
            .await
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].macro_.id, beta.id);
        assert_eq!(hits[1].macro_.id, alpha.id);

        // bob still sees nothing (and his blank-query autocomplete is empty)
        assert!(
            search_macros(&db, &scope_ids(bob as u64, None), "", 25)
                .await
                .unwrap()
                .is_empty()
        );

        // recording works for any user with an owner row (bob's was made above)
        record_usage(&db, bob, "bob", alpha.id).await.unwrap();
        assert!(usage_for_user(&db, bob).await.unwrap().contains_key(&alpha.id));
    }

    #[tokio::test]
    async fn dynamic_commands() {
        let db = fresh_db("dynamic").await;
        let alice: i64 = 111;
        let bob: i64 = 222;
        let owner = get_or_create_owner(&db, alice, "alice", false).await.unwrap();
        get_or_create_owner(&db, bob, "bob", false).await.unwrap();
        let g = default_group(&db, &owner).await.unwrap();
        add_macro(&db, g.id, alice, "hello", "hi").await;
        let m = find_macro_in_group(&db, g.id, "hello").await.unwrap().unwrap();

        let row = insert_dynamic_command(&db, 999, 5001, "hello", m.id, alice)
            .await
            .unwrap();
        assert_eq!(
            find_dynamic_command(&db, 5001).await.unwrap().unwrap().macro_id,
            m.id
        );
        assert_eq!(
            find_dynamic_command_by_name(&db, 999, "hello")
                .await
                .unwrap()
                .unwrap()
                .id,
            row.id
        );
        assert!(
            find_dynamic_command_by_name(&db, 1000, "hello")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(dynamic_commands_in_guild(&db, 999).await.unwrap().len(), 1);

        let (m2, g2, owner2, creator2) = macro_with_group_and_owner(&db, m.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m2.id, m.id);
        assert_eq!(g2.id, g.id);
        assert_eq!(owner2.unwrap().id, alice);
        assert_eq!(creator2.unwrap().id, alice);

        // accessible to the owner, not to a stranger
        assert!(macro_accessible(&db, &scope_ids(alice as u64, None), m.id).await.unwrap());
        assert!(!macro_accessible(&db, &scope_ids(bob as u64, None), m.id).await.unwrap());

        let ids = all_dynamic_command_ids(&db).await.unwrap();
        assert!(ids.contains(&5001u64));

        delete_dynamic_command(&db, row.id).await.unwrap();
        assert!(find_dynamic_command(&db, 5001).await.unwrap().is_none());
    }
}
