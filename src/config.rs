//! 文件配置和部署环境变量。
use serde::Deserialize;
use std::{net::SocketAddr, path::Path};

/// 部署配置，可通过 TOML 和环境变量设置。
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub database_url: String,
    pub gm_token: String,
    pub max_rooms: usize,
    pub max_connections: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            listen: ([0, 0, 0, 0], 8080).into(),
            database_url: String::new(),
            gm_token: String::new(),
            max_rooms: 2000,
            max_connections: 10000,
        }
    }
}
impl Config {
    /// 加载可选文件并应用部署环境变量。
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let mut cfg: Self = if let Some(path) = path {
            let contents = std::fs::read_to_string(path)?;
            toml::from_str(&contents).map_err(|error: toml::de::Error| {
                // TOML 的默认错误显示会带上原文，其中可能有数据库密码或 GM 令牌。
                anyhow::anyhow!(
                    "invalid configuration in {} at bytes {:?}",
                    path.display(),
                    error.span()
                )
            })?
        } else {
            Self::default()
        };
        if let Ok(url) = std::env::var("DATABASE_URL") {
            cfg.database_url = url;
        }
        if let Ok(addr) = std::env::var("GBMJ_LISTEN") {
            cfg.listen = addr.parse()?;
        }
        if let Ok(token) = std::env::var("GBMJ_GM_TOKEN") {
            cfg.gm_token = token;
        }
        cfg.validate()?;
        Ok(cfg)
    }
    /// 检查数据库配置和连接、房间数量上限。
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.database_url.trim().is_empty(),
            "set DATABASE_URL or database_url"
        );
        anyhow::ensure!(
            (1..=1_000_000).contains(&self.max_rooms),
            "max_rooms must fit the six-digit room ID space"
        );
        anyhow::ensure!(
            (1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.max_connections),
            "invalid max_connections"
        );
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn configuration_rejects_unknown_fields_and_invalid_limits() {
        let mut cfg: Config =
            toml::from_str("database_url='postgres://localhost/mahjong'").unwrap();
        assert!(cfg.validate().is_ok());
        cfg.max_rooms = 0;
        assert!(cfg.validate().is_err());
        assert!(toml::from_str::<Config>("max_room=20").is_err());
    }
}
