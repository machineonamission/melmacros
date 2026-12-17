//! One-time (but re-runnable) import of melutils' per-server macros.
//!
//! The melutils DB has a single `macros(server, name, content)` table. For each
//! server we create an owner (the guild itself) and a group named `melutils`,
//! then copy every macro into it. Re-running deletes the existing `melutils`
//! group first (cascading to its macros) and re-imports from scratch, so a
//! botched import is safe to retry.

use crate::db::entity::prelude::*;
use crate::db_interface::get_or_create_owner;
use anyhow::Result;
use poise::serenity_prelude as serenity;
use sea_orm::ActiveValue::Set;
use sea_orm::entity::prelude::*;
use sea_orm::{ConnectOptions, Database, QueryFilter};

/// Legacy melutils `macros` table (composite PK server+name, no aliases).
/// Defined outside `crate::db::entity` so it is NOT part of the schema-sync
/// registry — the melutils DB is only ever opened read-only.
#[sea_orm::model]
#[derive(Clone, Debug, DeriveEntityModel)]
#[sea_orm(table_name = "macros")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub server: i64,
    #[sea_orm(primary_key, auto_increment = false)]
    pub name: String,
    pub content: String,
}

impl ActiveModelBehavior for ActiveModel {}

/// Import report line per server.
struct ServerReport {
    label: String,
    imported: usize,
    renamed: usize,
    replaced: bool,
}

/// Import all melutils macros from `path` (a melutils sqlite file).
pub async fn import_melutils(
    db: &DatabaseConnection,
    http: &serenity::all::Http,
    path: &str,
) -> Result<String> {
    // Open the legacy DB read-only through the same sqlite driver we already use.
    let mut opt = ConnectOptions::new(format!("sqlite://{}?mode=ro", path));
    opt.sqlx_logging(false);
    let mdb = Database::connect(opt).await?;

    let rows = Entity::find().all(&mdb).await?;

    let mut by_server: std::collections::BTreeMap<i64, Vec<Model>> = Default::default();
    for row in rows {
        by_server.entry(row.server).or_default().push(row);
    }

    let mut reports = vec![];
    for (server_id, mut macros) in by_server {
        let guild = serenity::all::GuildId::from(server_id as u64);
        let guild_name = match guild.to_partial_guild(http).await {
            Ok(g) => g.name,
            Err(_) => format!("guild-{server_id}"),
        };

        let owner = get_or_create_owner(db, server_id, &guild_name, true).await?;

        // Re-runnable: blow away any previous import (cascades to macros).
        let existing = MacroGroup::Entity::find()
            .filter(MacroGroup::Column::OwnerId.eq(owner.id))
            .filter(MacroGroup::Column::Name.eq("melutils"))
            .one(db)
            .await?;
        let replaced = existing.is_some();
        if let Some(g) = existing {
            MacroGroup::Entity::delete_by_id(g.id).exec(db).await?;
        }

        let group = MacroGroup::ActiveModel {
            owner_id: Set(owner.id),
            name: Set("melutils".to_owned()),
            is_subscribable: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await?;

        // Macro names can't contain '/' (search grammar separator) — swap for '-'.
        let mut renamed = 0;
        for m in &mut macros {
            if m.name.contains('/') {
                m.name = m.name.replace('/', "-");
                renamed += 1;
            }
        }

        Macro::Entity::insert_many(macros.iter().map(|m| Macro::ActiveModel {
            group_id: Set(group.id),
            creator_id: Set(owner.id),
            name: Set(m.name.clone()),
            contents: Set(m.content.clone()),
            ..Default::default()
        }))
        .exec(db)
        .await?;

        reports.push(ServerReport {
            label: guild_name,
            imported: macros.len(),
            renamed,
            replaced,
        });
    }

    let total: usize = reports.iter().map(|r| r.imported).sum();
    let mut out = format!(
        "Imported {total} macros across {} server(s):",
        reports.len()
    );
    for r in &reports {
        let mut line = format!("\n**{}**: {} macro(s)", r.label, r.imported);
        if r.replaced {
            line.push_str(" (re-imported)");
        }
        if r.renamed > 0 {
            line.push_str(&format!(", {} name(s) sanitized", r.renamed));
        }
        out.push_str(&line);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_db;
    use sea_orm::PaginatorTrait;

    const SOURCE: &str = "/tmp/opencode/uploads/15c9e440-5581-43c6-829d-b9e608dc5431/database(1).sqlite";

    #[tokio::test]
    async fn import_real_melutils_file() {
        if !std::path::Path::new(SOURCE).exists() {
            return; // fixture only exists on the dev machine
        }
        let db = init_db(format!(
            "sqlite://{}?mode=rwc",
            std::env::temp_dir().join(format!("melmacros-import-{}.db", std::process::id())).display()
        ))
        .await
        .unwrap();
        let http = serenity::all::Http::new("bogus-token");

        let report = import_melutils(&db, &http, SOURCE).await.unwrap();
        assert!(report.starts_with("Imported 252 macros across 7 server(s)"));

        // re-run must replace, not duplicate
        let report2 = import_melutils(&db, &http, SOURCE).await.unwrap();
        assert!(report2.contains("re-imported"));

        let count = Macro::Entity::find().count(&db).await.unwrap();
        assert_eq!(count, 252);
        let groups = MacroGroup::Entity::find()
            .filter(MacroGroup::Column::Name.eq("melutils"))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(groups, 7);
        // guild fetch fails with the bogus token → fallback labels
        assert!(report.contains("guild-"));
    }
}
