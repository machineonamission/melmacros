use serde::Deserialize;
use anyhow::Result;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub token: String,
    pub database_url: String,
    /// When set, slash commands are registered only in this guild (recommended
    /// for development; see common::sync_commands).
    #[serde(default)]
    pub guild_id: Option<u64>,
}

pub async fn load_config() -> Result<Config> {
    let config_str = tokio::fs::read_to_string("config.toml")
        .await?;
    let conf = toml::from_str(&config_str)?;
    Ok(conf)
}
