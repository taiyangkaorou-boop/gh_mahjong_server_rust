//! PostgreSQL 账号、好友、战绩与玩家视角回放。
use crate::{
    config::Policy,
    proto::{FriendItem, S2cFriendSync},
};
mod archive;
mod codec;
mod journal;
mod ratings;
pub use ratings::{Rating, RatingChange, Tier};
pub(crate) mod moderation;
mod series;
mod settlement;
mod stats;
use rand::Rng;
use serde::{Deserialize, Serialize};
pub use series::{SeriesDetail, SeriesHand, SeriesSummary};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
pub use stats::{HandStats, PlayerStats};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Semaphore;

/// 存储、认证及好友操作的错误分类。
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("invalid username or password")]
    Invalid,
    #[error("exists")]
    Duplicate,
    #[error("auth failed")]
    Auth,
    #[error("account suspended")]
    Banned,
    #[error("invalid friend request")]
    InvalidRequest,
    #[error("database unavailable")]
    Database(#[from] sqlx::Error),
    #[error("password worker failed")]
    Worker,
}

/// 共享 PostgreSQL 连接池和有界密码计算并发额度。
#[derive(Clone)]
pub struct Store {
    pool: PgPool,
    password_slots: Arc<Semaphore>,
    policy: Policy,
    room_generation: i64,
    synchronous_commit: bool,
    pub(crate) incidents: crate::telemetry::operations::Incidents,
}

/// 同一数据库快照下的活动桌和未归档结算数量。
#[derive(Serialize)]
pub(crate) struct StorageHealth {
    checkpoints: i64,
    pending: i64,
    retrying: i64,
    oldest_pending_sec: i64,
}

/// 注册 WebSocket 时短暂持有会话行的共享锁，防止封禁恰好发生在鉴权与上线之间。
pub(crate) enum SessionGuard {
    Locked {
        _tx: sqlx::Transaction<'static, sqlx::Postgres>,
    },
    #[cfg(test)]
    Test,
}
const RESOLVE_SESSION: &str = "SELECT uid,name FROM sessions JOIN accounts USING(uid)
    WHERE token_hash=$1 AND expires_at>now()
    AND NOT EXISTS(SELECT 1 FROM bans b WHERE b.uid=sessions.uid AND b.until_at>now())";
pub(super) type StoredReplay = (Option<Vec<u8>>, sqlx::types::Json<Vec<ReplayFrame>>);

/// 一条可直接交给原客户端解码的 Protobuf 消息，时间相对开局。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayFrame {
    pub at_ms: u64,
    pub envelope: Vec<u8>,
    /// 该座位的庄家开局进张或暗杠牌值。旧牌谱没有此字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_tile: Option<u8>,
}
/// 完整单局由一个事务入库；match_id 使后台重试幂等。
#[derive(Serialize, Deserialize)]
pub struct MatchRecord {
    pub id: String,
    pub room: String,
    pub players: [i64; 4],
    pub scores: [i32; 4],
    pub hu_kind: i32,
    pub fan: i32,
    pub frames: [Vec<ReplayFrame>; 4],
}
/// 某一座位可见的历史战绩摘要。
#[derive(Serialize)]
pub struct MatchSummary {
    pub match_id: String,
    pub room_id: String,
    pub mode: i16,
    pub hu_kind: i32,
    pub fan: i32,
    pub seat: i16,
    pub score: i32,
    pub favorite: bool,
    pub has_share: bool,
    pub shared: bool,
    pub can_share: bool,
    pub competition_id: Option<String>,
    pub dissolved: bool,
    pub hand: Option<i16>,
    pub ranked: bool,
    pub total: Option<i32>,
    pub placement: Option<i16>,
    pub standard_twelfths: Option<i32>,
}

fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}
fn valid_credentials(name: &str, pass: &str) -> bool {
    (3..=16).contains(&name.len())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        && (4..=64).contains(&pass.len())
}
impl Store {
    /// 连接新库并在事务内初始化表。已有数据在重启时保留。
    pub async fn open(url: &str) -> Result<Self, sqlx::Error> {
        Self::open_with_pool(url, 32).await
    }
    /// 使用指定连接池上限连接数据库并在事务内初始化表。
    pub async fn open_with_pool(url: &str, max_connections: u32) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections.clamp(4, 512))
            .connect(url)
            .await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(294012248)")
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(include_str!("storage/schema.sql"))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Self {
            pool,
            password_slots: Arc::new(Semaphore::new(8)),
            policy: Policy::default(),
            room_generation: 0,
            synchronous_commit: true,
            incidents: Default::default(),
        })
    }
    pub(crate) fn with_synchronous_commit(mut self, enabled: bool) -> Self {
        self.synchronous_commit = enabled;
        self
    }
    pub(crate) async fn storage_health(&self) -> Result<StorageHealth, sqlx::Error> {
        let (checkpoints, pending, retrying, oldest_pending_sec) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM active_rooms) AS checkpoints, count(*) AS pending,
                count(*) FILTER (WHERE attempts>0) AS retrying,
                greatest(0,extract(epoch FROM now()-min(created_at)))::bigint AS oldest_pending_sec
             FROM settlement_jobs",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(StorageHealth {
            checkpoints,
            pending,
            retrying,
            oldest_pending_sec,
        })
    }
    pub(crate) fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }
    async fn password_work<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, StoreError> {
        let permit = self
            .password_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StoreError::Worker)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        })
        .await
        .map_err(|_| StoreError::Worker)
    }
    /// 校验凭据并写入 bcrypt 密码哈希，返回新账号 UID。
    pub async fn register(&self, name: String, pass: String) -> Result<i64, StoreError> {
        if !valid_credentials(&name, &pass) {
            return Err(StoreError::Invalid);
        }
        let hash = self
            .password_work(move || bcrypt::hash(pass, 10))
            .await?
            .map_err(|_| StoreError::Worker)?;
        sqlx::query_scalar("INSERT INTO accounts(name,pass_hash) VALUES($1,$2) ON CONFLICT(name) DO NOTHING RETURNING uid")
            .bind(name).bind(hash).fetch_optional(&self.pool).await?.ok_or(StoreError::Duplicate)
    }
    /// 验证密码并原子替换该账号上次登录的令牌。
    pub async fn login(&self, name: String, pass: String) -> Result<(i64, String), StoreError> {
        if !valid_credentials(&name, &pass) {
            return Err(StoreError::Auth);
        }
        let (uid, hash): (i64, String) =
            sqlx::query_as("SELECT uid,pass_hash FROM accounts WHERE name=$1")
                .bind(name)
                .fetch_optional(&self.pool)
                .await?
                .ok_or(StoreError::Auth)?;
        if !self
            .password_work(move || bcrypt::verify(pass, &hash))
            .await?
            .map_err(|_| StoreError::Worker)?
        {
            return Err(StoreError::Auth);
        }
        let bytes: [u8; 32] = rand::rng().random();
        let token = bytes.iter().map(|v| format!("{v:02x}")).collect::<String>();
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT uid FROM accounts WHERE uid=$1 FOR UPDATE")
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM bans WHERE uid=$1 AND until_at>now())",
        )
        .bind(uid)
        .fetch_one(&mut *tx)
        .await?
        {
            return Err(StoreError::Banned);
        }
        sqlx::query("INSERT INTO sessions(uid,token_hash,expires_at) VALUES($1,$2,now()+interval '72 hours')
            ON CONFLICT(uid) DO UPDATE SET token_hash=excluded.token_hash, expires_at=excluded.expires_at")
            .bind(uid).bind(token_hash(&token)).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok((uid, token))
    }
    /// 验证登录令牌及其有效期，返回连接应绑定的身份。
    pub async fn resolve(&self, token: &str) -> Result<(i64, String), StoreError> {
        if token.len() != 64 {
            return Err(StoreError::Auth);
        }
        sqlx::query_as(RESOLVE_SESSION)
            .bind(token_hash(token))
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::Auth)
    }
    pub(crate) async fn claim_session(
        &self,
        token: &str,
    ) -> Result<(i64, String, SessionGuard), StoreError> {
        if token.len() != 64 {
            return Err(StoreError::Auth);
        }
        let mut tx = self.pool.begin().await?;
        let query = format!("{RESOLVE_SESSION} FOR SHARE OF sessions");
        let (uid, name) = sqlx::query_as(&query)
            .bind(token_hash(token))
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::Auth)?;
        Ok((uid, name, SessionGuard::Locked { _tx: tx }))
    }
    /// 按无向关系查询两个账号是否为好友。
    pub async fn are_friends(&self, a: i64, b: i64) -> Result<bool, StoreError> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM friends WHERE lo=$1 AND hi=$2)")
                .bind(a.min(b))
                .bind(a.max(b))
                .fetch_one(&self.pool)
                .await?,
        )
    }
    /// 提交好友申请，或由收件人处理待决申请。
    pub async fn friend_request(
        &self,
        uid: i64,
        peer: i64,
        decision: Option<bool>,
    ) -> Result<(), StoreError> {
        if uid == peer || peer <= 0 {
            return Err(StoreError::InvalidRequest);
        }
        let (lo, hi) = (uid.min(peer), uid.max(peer));
        let mut tx = self.pool.begin().await?;
        // 按 uid 排序锁住这对账号，使交叉申请、接受和重试拥有相同顺序。
        let accounts: Vec<i64> = sqlx::query_scalar(
            "SELECT uid FROM accounts WHERE uid IN ($1,$2) ORDER BY uid FOR UPDATE",
        )
        .bind(lo)
        .bind(hi)
        .fetch_all(&mut *tx)
        .await?;
        if accounts.len() != 2 {
            return Err(StoreError::InvalidRequest);
        }
        let friends: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM friends WHERE lo=$1 AND hi=$2)")
                .bind(lo)
                .bind(hi)
                .fetch_one(&mut *tx)
                .await?;
        if !friends {
            if let Some(accept) = decision {
                let removed =
                    sqlx::query("DELETE FROM friend_requests WHERE sender=$1 AND recipient=$2")
                        .bind(peer)
                        .bind(uid)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected();
                if removed == 0 {
                    return Err(StoreError::InvalidRequest);
                }
                if accept {
                    sqlx::query("INSERT INTO friends VALUES($1,$2)")
                        .bind(lo)
                        .bind(hi)
                        .execute(&mut *tx)
                        .await?;
                    sqlx::query("DELETE FROM friend_requests WHERE sender=$1 AND recipient=$2")
                        .bind(uid)
                        .bind(peer)
                        .execute(&mut *tx)
                        .await?;
                }
            } else {
                sqlx::query("INSERT INTO friend_requests VALUES($1,$2) ON CONFLICT DO NOTHING")
                    .bind(uid)
                    .bind(peer)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
    /// 读取好友及收到的申请，在线状态由连接注册表填充。
    pub async fn friends(&self, uid: i64) -> Result<S2cFriendSync, StoreError> {
        let rows:Vec<(i64,String,bool)>=sqlx::query_as("SELECT a.uid,a.name,false FROM friends f JOIN accounts a
            ON a.uid=CASE WHEN f.lo=$1 THEN f.hi ELSE f.lo END WHERE f.lo=$1 OR f.hi=$1
            UNION ALL SELECT a.uid,a.name,true FROM friend_requests r JOIN accounts a ON a.uid=r.sender WHERE r.recipient=$1 ORDER BY 1")
            .bind(uid).fetch_all(&self.pool).await?;
        let mut result = S2cFriendSync::default();
        for (uid, name, pending) in rows {
            let list = if pending {
                &mut result.pending
            } else {
                &mut result.friends
            };
            list.push(FriendItem {
                uid,
                name,
                online: false,
            });
        }
        Ok(result)
    }
    pub(super) fn decode_seat_replay(
        bin: Option<Vec<u8>>,
        json: sqlx::types::Json<Vec<ReplayFrame>>,
    ) -> Result<Vec<ReplayFrame>, sqlx::Error> {
        match bin {
            Some(bytes) => codec::decode_replay(&bytes),
            None => Ok(json.0),
        }
    }
    /// 在同一事务中写入结算和四份回放，允许按对局编号重试。
    pub async fn save_match(&self, m: &MatchRecord) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        Self::insert_match(&mut tx, m).await?;
        tx.commit().await
    }
    async fn insert_match_header(
        tx: &mut sqlx::PgConnection,
        m: &MatchRecord,
    ) -> Result<bool, sqlx::Error> {
        let inserted = sqlx::query(
            "INSERT INTO matches(match_id,room_id,hu_kind,fan) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        )
        .bind(&m.id)
        .bind(&m.room)
        .bind(m.hu_kind)
        .bind(m.fan)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        Ok(inserted != 0)
    }
    async fn insert_match_seats(
        tx: &mut sqlx::PgConnection,
        m: &MatchRecord,
    ) -> Result<(), sqlx::Error> {
        for seat in 0..4 {
            let encoded = codec::encode_replay(&m.frames[seat]);
            sqlx::query(
                "INSERT INTO match_seats(match_id,uid,seat,score,replay,replay_bin) VALUES($1,$2,$3,$4,'[]'::jsonb,$5)",
            )
            .bind(&m.id)
            .bind(m.players[seat])
            .bind(seat as i16)
            .bind(m.scores[seat])
            .bind(encoded)
            .execute(&mut *tx)
            .await?;
        }
        Ok(())
    }
    async fn insert_match(
        tx: &mut sqlx::PgConnection,
        m: &MatchRecord,
    ) -> Result<bool, sqlx::Error> {
        let inserted = Self::insert_match_header(tx, m).await?;
        if inserted {
            Self::insert_match_seats(tx, m).await?;
        }
        Ok(inserted)
    }
    /// 读取该账号最近一百局的座位和得分。
    pub async fn history(&self, uid: i64) -> Result<Vec<MatchSummary>, sqlx::Error> {
        self.archive(uid, false, None).await
    }
    /// 按对局和账号读取该玩家视角的完整消息序列。
    pub async fn replay(
        &self,
        uid: i64,
        id: &str,
    ) -> Result<Option<Vec<ReplayFrame>>, sqlx::Error> {
        self.replay_for_seat(uid, id, None).await
    }

    /// 从已提交的同一局中核实参赛身份并读取指定座位。省略座位时读取本人记录。
    pub async fn replay_for_seat(
        &self,
        uid: i64,
        id: &str,
        seat: Option<u8>,
    ) -> Result<Option<Vec<ReplayFrame>>, sqlx::Error> {
        let row: Option<StoredReplay> = sqlx::query_as(
            "SELECT target.replay_bin, target.replay FROM match_seats AS member
                 JOIN match_seats AS target ON target.match_id = member.match_id
                   AND target.seat = COALESCE($3, member.seat)
                 WHERE member.match_id = $1 AND member.uid = $2",
        )
        .bind(id)
        .bind(uid)
        .bind(seat.map(i16::from))
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(bin, json)| Self::decode_seat_replay(bin, json))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usernames_are_ascii_and_password_limits_count_bytes() {
        assert!(valid_credentials("ab_", "1234"));
        assert!(!valid_credentials("ab", "1234"));
        assert!(!valid_credentials("麻将abc", "1234"));
        assert!(!valid_credentials("abc", &"你".repeat(22)));
    }
}
