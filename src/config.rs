//! 文件配置和部署环境变量。
use serde::Deserialize;
use std::{net::SocketAddr, path::Path};

/// 运营阈值。只影响段位展示和送交人工复核的告警，不会自动处罚。
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub rank_thresholds: [i32; 6],
    pub tables_per_day: i32,
    pub discards_per_game: i32,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            rank_thresholds: [0, 10, 30, 60, 100, 160],
            tables_per_day: 3,
            discards_per_game: 3,
        }
    }
}
impl Policy {
    /// 排名使用未取整的标准分，门槛以整分配置。
    pub fn level(&self, twelfths: i64) -> usize {
        self.rank_thresholds
            .partition_point(|&x| i64::from(x) * 12 <= twelfths)
    }
}

/// 部署配置，可通过 TOML 和环境变量设置。
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub database_url: String,
    pub gm_token: String,
    pub max_rooms: usize,
    pub max_connections: usize,
    pub auto_pass_ms: u64,
    pub db_max_connections: u32,
    pub db_synchronous_commit: bool,
    pub policy: Policy,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            listen: ([0, 0, 0, 0], 8080).into(),
            database_url: String::new(),
            gm_token: String::new(),
            max_rooms: 2000,
            max_connections: 10000,
            auto_pass_ms: 250,
            db_max_connections: 32,
            db_synchronous_commit: true,
            policy: Policy::default(),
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
            self.policy.rank_thresholds[0] == 0
                && self.policy.rank_thresholds.windows(2).all(|w| w[0] < w[1])
                && self.policy.tables_per_day > 0
                && (1..=16).contains(&self.policy.discards_per_game),
            "invalid rank thresholds or review limits"
        );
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
        anyhow::ensure!(self.auto_pass_ms <= 5_000, "invalid auto_pass_ms");
        anyhow::ensure!(
            (4..=512).contains(&self.db_max_connections),
            "invalid db_max_connections"
        );
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn respects_fractional_rank_boundaries_and_validates_policy() {
        let mut cfg = Config {
            database_url: "test".into(),
            ..Default::default()
        };
        for (points, level) in [
            (0, 1),
            (119, 1),
            (120, 2),
            (360, 3),
            (720, 4),
            (1200, 5),
            (1920, 6),
        ] {
            assert_eq!(cfg.policy.level(points), level);
        }
        cfg.policy.tables_per_day = 0;
        assert!(cfg.validate().is_err());
        cfg.policy.tables_per_day = 4;
        cfg.policy.rank_thresholds[1] = 0;
        assert!(cfg.validate().is_err());
    }
    #[test]
    fn configuration_rejects_unknown_fields_and_invalid_limits() {
        let mut cfg: Config =
            toml::from_str("database_url='postgres://localhost/mahjong'").unwrap();
        assert!(cfg.validate().is_ok());
        cfg.max_rooms = 0;
        assert!(cfg.validate().is_err());
        assert!(toml::from_str::<Config>("max_room=20").is_err());
    }
    #[test]
    fn performance_settings_use_safe_defaults_and_validate_ranges() {
        let mut cfg: Config =
            toml::from_str("database_url='postgres://localhost/mahjong'").unwrap();
        assert_eq!(cfg.auto_pass_ms, 250);
        assert_eq!(cfg.db_max_connections, 32);
        assert!(cfg.db_synchronous_commit);
        for ms in [0, 250, 5_000] {
            cfg.auto_pass_ms = ms;
            assert!(cfg.validate().is_ok());
        }
        cfg.auto_pass_ms = 5_001;
        assert!(cfg.validate().is_err());
        cfg.auto_pass_ms = 250;
        for pool in [4, 32, 512] {
            cfg.db_max_connections = pool;
            assert!(cfg.validate().is_ok());
        }
        for pool in [0, 3, 513] {
            cfg.db_max_connections = pool;
            assert!(cfg.validate().is_err());
        }
        let custom: Config = toml::from_str(
            "database_url='postgres://localhost/mahjong'\nauto_pass_ms=0\ndb_max_connections=64\ndb_synchronous_commit=false",
        )
        .unwrap();
        assert!(custom.validate().is_ok());
        assert_eq!(custom.auto_pass_ms, 0);
        assert_eq!(custom.db_max_connections, 64);
        assert!(!custom.db_synchronous_commit);
    }
}
