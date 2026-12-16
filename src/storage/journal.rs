//! PostgreSQL 活动对局日志和结算事务，任一盘只会累计一次。
use super::{MatchRecord, Store};
use crate::{
    proto::S2cSettle,
    room::round::{Header, Move},
};
use serde::Serialize;
use sqlx::{PgConnection, types::Json};
use std::net::IpAddr;

#[derive(Serialize)]
pub(crate) struct Ranking {
    pub uid: i64,
    pub name: String,
    pub standard_twelfths: i64,
    pub games: i64,
    pub rank: i64,
    pub level: usize,
}

fn conflict() -> sqlx::Error {
    sqlx::Error::Protocol("invalid or conflicting room journal".into())
}

impl Store {
    /// 整个对局服务持有单一恢复权，禁止第二进程接管仍在运行的同一批房间。
    pub(crate) async fn acquire_rooms(&mut self) -> Result<PgConnection, sqlx::Error> {
        let mut conn = self.pool.acquire().await?.detach();
        if !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(294012249)")
            .fetch_one(&mut conn)
            .await?
        {
            return Err(sqlx::Error::Protocol(
                "another server owns this database".into(),
            ));
        }
        // 接管时等待已开始的写事务结束，随后再读取活动房间。连接池可能比守锁连接活得更久。
        self.room_generation = sqlx::query_scalar(
            "INSERT INTO room_writer(generation) VALUES(1)
             ON CONFLICT(singleton) DO UPDATE SET generation=room_writer.generation+1
             RETURNING generation",
        )
        .fetch_one(&mut conn)
        .await?;
        Ok(conn)
    }

    async fn verify_writer(&self, tx: &mut PgConnection) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT 1 FROM room_writer WHERE generation=$1 FOR SHARE")
            .bind(self.room_generation)
            .fetch_optional(tx)
            .await?
            .ok_or_else(conflict)?;
        Ok(())
    }

    pub(crate) async fn journals(&self) -> Result<Vec<(Header, Vec<Move>)>, sqlx::Error> {
        let rows: Vec<(String, String, Json<Header>)> =
            sqlx::query_as("SELECT room_id,match_id,header FROM active_rooms ORDER BY room_id")
                .fetch_all(&self.pool)
                .await?;
        let mut result = Vec::with_capacity(rows.len());
        for (room, id, Json(h)) in rows {
            if h.room != room || h.id != id || h.validate().is_err() {
                return Err(conflict());
            }
            let moves: Vec<(i32, Json<Move>)> = sqlx::query_as(
                "SELECT step,action FROM active_moves WHERE match_id=$1 ORDER BY step",
            )
            .bind(&id)
            .fetch_all(&self.pool)
            .await?;
            if moves
                .iter()
                .enumerate()
                .any(|(i, (step, _))| *step != i as i32 + 1)
                || !h.result.is_empty() && !moves.is_empty()
            {
                return Err(conflict());
            }
            result.push((h, moves.into_iter().map(|(_, m)| m.0).collect()));
        }
        Ok(result)
    }

    pub(crate) async fn start_hand(
        &self,
        h: &Header,
        previous: Option<&str>,
        ips: [Option<IpAddr>; 4],
    ) -> Result<(), sqlx::Error> {
        h.validate().map_err(|_| conflict())?;
        let mut tx = self.pool.begin().await?;
        self.verify_writer(&mut tx).await?;
        if let Some(id) = previous {
            sqlx::query("DELETE FROM active_rooms WHERE room_id=$1 AND match_id=$2")
                .bind(&h.room)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        let added=sqlx::query("INSERT INTO active_rooms(room_id,match_id,header) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
            .bind(&h.room).bind(&h.id).bind(Json(h)).execute(&mut *tx).await?.rows_affected();
        if added == 0 {
            let same:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM active_rooms WHERE room_id=$1 AND match_id=$2 AND header=$3)")
                .bind(&h.room).bind(&h.id).bind(Json(h)).fetch_one(&mut *tx).await?;
            if !same {
                return Err(conflict());
            }
        } else if h.competition.as_ref().is_none_or(|c| c.hand == 1) {
            self.track_pairs(&mut tx, h, ips).await?;
        }
        tx.commit().await
    }

    /// 相同的步骤只允许重试相同内容。提交结果不明确时，重试不会覆盖另一动作。
    pub(crate) async fn append_move(
        &self,
        id: &str,
        step: i32,
        m: &Move,
    ) -> Result<(), sqlx::Error> {
        // 校验与写入共用一条语句，避免为每个动作额外往返数据库。
        let n=sqlx::query("INSERT INTO active_moves(match_id,step,action)
                SELECT $1,$2,$3 FROM room_writer WHERE generation=$4 FOR SHARE
                ON CONFLICT(match_id,step) DO UPDATE SET action=excluded.action WHERE active_moves.action=excluded.action")
            .bind(id).bind(step).bind(Json(m)).bind(self.room_generation).execute(&self.pool).await?.rows_affected();
        if n != 1 {
            return Err(conflict());
        }
        Ok(())
    }

    /// 结算、段位、牌谱和清理活动日志共同提交，局间保留下一盘所需的名单与积分。
    pub(crate) async fn finish_hand(
        &self,
        m: &MatchRecord,
        result: &S2cSettle,
        between: Option<&Header>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        self.verify_writer(&mut tx).await?;
        if Self::insert_match(&mut tx, m).await? {
            if let Some(v) = &result.competition {
                if v.players != m.players
                    || v.totals.len() != 4
                    || v.ranks.len() != 4
                    || v.complete != (v.hand == 16)
                    || v.complete && v.standard_twelfths.len() != 4
                    || v.complete == between.is_some()
                {
                    return Err(conflict());
                }
                let ron = matches!(result.hu_kind, 2 | 3);
                let winner = m
                    .players
                    .get(result.winner as usize)
                    .copied()
                    .filter(|_| ron);
                let source = m
                    .players
                    .get(result.discarder as usize)
                    .copied()
                    .filter(|_| ron);
                sqlx::query("INSERT INTO competition_hands(match_id,competition_id,hand,ranked,winner,discarder) VALUES($1,$2,$3,$4,$5,$6)")
                    .bind(&m.id).bind(&v.id).bind(v.hand as i16).bind(v.ranked).bind(winner).bind(source).execute(&mut *tx).await?;
                for (s, uid) in m.players.iter().enumerate() {
                    sqlx::query("INSERT INTO competition_scores(match_id,uid,total,placement,standard_twelfths) VALUES($1,$2,$3,$4,$5)")
                        .bind(&m.id).bind(uid).bind(v.totals[s]).bind(v.ranks[s] as i16)
                        .bind(v.standard_twelfths.get(s).map(|&n|n as i32)).execute(&mut *tx).await?;
                }
                if let (Some(actor), Some(target)) = (source, winner) {
                    let count:i64=sqlx::query_scalar("SELECT count(*) FROM competition_hands WHERE competition_id=$1 AND discarder=$2 AND winner=$3")
                        .bind(&v.id).bind(actor).bind(target).fetch_one(&mut *tx).await?;
                    if count >= i64::from(self.policy.discards_per_game) {
                        Self::alert(
                            &mut tx,
                            "one_way",
                            actor,
                            target,
                            &v.id,
                            &format!("同场向同一玩家放铳 {count} 次"),
                        )
                        .await?;
                    }
                }
            }
            let removed = sqlx::query("DELETE FROM active_rooms WHERE room_id=$1 AND match_id=$2")
                .bind(&m.room)
                .bind(&m.id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if removed != 1 {
                return Err(conflict());
            }
            if let Some(h) = between {
                h.intermission()
                    .map_err(|_| conflict())?
                    .ok_or_else(conflict)?;
                sqlx::query("INSERT INTO active_rooms(room_id,match_id,header) VALUES($1,$2,$3)")
                    .bind(&m.room)
                    .bind(&m.id)
                    .bind(Json(h))
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await
    }

    async fn alert(
        db: &mut PgConnection,
        kind: &str,
        actor: i64,
        target: i64,
        id: &str,
        detail: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO reviews(kind,actor,target,context_id,detail) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING")
            .bind(kind).bind(actor).bind(target).bind(id).bind(detail).execute(db).await?;
        Ok(())
    }

    async fn track_pairs(
        &self,
        db: &mut PgConnection,
        h: &Header,
        ips: [Option<IpAddr>; 4],
    ) -> Result<(), sqlx::Error> {
        let id = h.competition.as_ref().map_or(&h.id, |v| &v.id);
        sqlx::query("DELETE FROM table_pairs WHERE played_at < now()-interval '24 hours'")
            .execute(&mut *db)
            .await?;
        for (i, &a) in h.seats.iter().enumerate() {
            for (j, &b) in h.seats.iter().enumerate().skip(i + 1) {
                if a <= 0 || b <= 0 {
                    continue;
                }
                let (lo, hi) = (a.min(b), a.max(b));
                if ips[i].is_some() && ips[i] == ips[j] {
                    Self::alert(db, "same_ip", lo, hi, id, "同一地址入座").await?;
                }
                sqlx::query("INSERT INTO table_pairs(game_id,lo,hi) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
                    .bind(id).bind(lo).bind(hi).execute(&mut *db).await?;
                let count:i64=sqlx::query_scalar("SELECT count(*) FROM table_pairs WHERE lo=$1 AND hi=$2 AND played_at>=now()-interval '24 hours'")
                    .bind(lo).bind(hi).fetch_one(&mut *db).await?;
                if count >= i64::from(self.policy.tables_per_day) {
                    Self::alert(
                        db,
                        "same_table",
                        lo,
                        hi,
                        id,
                        &format!("24 小时同桌 {count} 场"),
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// 排行榜仅统计四真人匹配整场结算，前百名外仍提供本人名次。
    pub(crate) async fn rankings(&self, uid: i64) -> Result<Vec<Ranking>, sqlx::Error> {
        let rows: Vec<(i64, String, i64, i64, i64)> = sqlx::query_as(
            "WITH totals AS (
            SELECT s.uid,sum(s.standard_twelfths)::bigint AS points,count(*) AS games
            FROM competition_scores s JOIN competition_hands h USING(match_id)
            WHERE h.ranked AND h.hand=16 AND s.standard_twelfths IS NOT NULL GROUP BY s.uid
        ), ranked AS (SELECT *,rank() OVER (ORDER BY points DESC) AS place FROM totals),
        leaders AS (SELECT * FROM ranked ORDER BY place,uid LIMIT 100)
        SELECT uid,name,points,games,place FROM
        (SELECT * FROM leaders UNION SELECT * FROM ranked WHERE uid=$1) q JOIN accounts USING(uid)
        ORDER BY place,uid",
        )
        .bind(uid)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(uid, name, standard_twelfths, games, rank)| Ranking {
                uid,
                name,
                standard_twelfths,
                games,
                rank,
                level: self.policy.level(standard_twelfths),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::{competition::Competition, state_machine::Game};
    use crate::tile::Tile;
    use prost::Message;
    use std::time::Duration;

    #[tokio::test]
    #[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
    async fn recovery_atomic_results_ranked_only_and_detects_pairs() -> anyhow::Result<()> {
        let mut db = Store::open(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
        let first = db.acquire_rooms().await?;
        assert!(db.acquire_rooms().await.is_err());
        let stale = db.clone();
        sqlx::Connection::close(first).await?;
        let _lease = db.acquire_rooms().await?;
        assert_ne!(db.room_generation, stale.room_generation);
        let mut users = [0; 4];
        for uid in &mut users {
            *uid = sqlx::query_scalar(
                "INSERT INTO accounts(name,pass_hash) VALUES ($1,'!') RETURNING uid",
            )
            .bind(format!("j{:012x}", rand::random::<u64>() >> 16))
            .fetch_one(&db.pool)
            .await?;
        }
        let ips = [Some(IpAddr::from([127, 0, 0, 1])); 4];
        for rated in [false, false, true] {
            let mut c = Competition::new(users, rated);
            let mut previous = None;
            let mut opening = String::new();
            let room = format!("{:06}", rand::random::<u32>() % 1_000_000);
            for n in 1..=16 {
                let mut h = Header {
                    version: 1,
                    room: room.clone(),
                    owner: users[0],
                    seats: c.seats(),
                    names: Default::default(),
                    free_secs: 10,
                    reserve_secs: 20,
                    practice_test: false,
                    bot_level: 0,
                    competition: Some(c.clone()),
                    id: format!("{:032x}", rand::random::<u128>()),
                    wall: Game::shuffled_wall(&mut rand::rng())
                        .into_iter()
                        .map(Tile::wire)
                        .collect(),
                    result: vec![],
                };
                if n == 1 {
                    assert!(matches!(
                        stale.start_hand(&h, None, ips).await,
                        Err(sqlx::Error::Protocol(_))
                    ));
                }
                db.start_hand(&h, previous.as_deref(), ips).await?;
                if n == 1 {
                    let mut step = Move {
                        seat: 0,
                        elapsed: Duration::from_secs(1),
                        action: vec![0],
                    };
                    assert!(matches!(
                        stale.append_move(&h.id, 1, &step).await,
                        Err(sqlx::Error::Protocol(_))
                    ));
                    db.append_move(&h.id, 1, &step).await?;
                    db.append_move(&h.id, 1, &step).await?;
                    assert!(
                        db.journals()
                            .await?
                            .iter()
                            .any(|(a, m)| a.id == h.id && *m == [step.clone()])
                    );
                    step.seat = 2;
                    assert!(db.append_move(&h.id, 1, &step).await.is_err());
                }
                let by_user = |uid| h.seats.iter().position(|&u| u == uid).unwrap() as u32;
                let scores = h.seats.map(|u| if u == users[0] { 3 } else { -1 });
                c.settle(scores);
                let result = S2cSettle {
                    competition: Some(c.view()),
                    match_id: h.id.clone(),
                    hu_kind: 2,
                    winner: by_user(users[0]),
                    discarder: by_user(users[1]),
                    ..Default::default()
                };
                let record = MatchRecord {
                    id: h.id.clone(),
                    room: room.clone(),
                    players: h.seats,
                    scores,
                    hu_kind: 2,
                    fan: 10,
                    frames: Default::default(),
                };
                h.wall.clear();
                h.competition = Some(c.clone());
                h.result = result.encode_to_vec();
                let between = (!c.complete()).then_some(&h);
                if n == 1 {
                    assert!(matches!(
                        stale.finish_hand(&record, &result, between).await,
                        Err(sqlx::Error::Protocol(_))
                    ));
                }
                db.finish_hand(&record, &result, between).await?;
                db.finish_hand(&record, &result, between).await?;
                if n == 1 {
                    opening.clone_from(&record.id);
                    assert!(
                        db.journals()
                            .await?
                            .iter()
                            .any(|(a, m)| a.id == h.id && a.result == h.result && m.is_empty())
                    );
                }
                if n < 16 {
                    // 参赛者可以复盘已结算的盘，但在整场结束前不能将它分享给外部玩家。
                    assert!(matches!(
                        db.share(users[0], &opening, false).await,
                        Err(crate::storage::StoreError::InvalidRequest)
                    ));
                    assert!(
                        db.read_archive(users[0], &opening, Some(3), None)
                            .await?
                            .is_some()
                    );
                    assert!(
                        db.rankings(users[0])
                            .await?
                            .iter()
                            .all(|p| p.uid != users[0])
                    );
                }
                previous = Some(h.id);
                c.advance();
            }
            assert!(db.journals().await?.iter().all(|(a, _)| a.room != room));
            let completed = db.history(users[0]).await?;
            assert!(
                completed
                    .iter()
                    .any(|h| h.match_id == opening && h.can_share)
            );
            assert!(db.share(users[0], &opening, false).await?.is_some());
        }
        let board = db.rankings(users[0]).await?;
        let leader = board.iter().find(|r| r.uid == users[0]).unwrap();
        assert_eq!(
            (leader.standard_twelfths, leader.games, leader.level),
            (48, 1, 1)
        );
        let flags: Vec<(String, i64)> =
            sqlx::query_as("SELECT kind,count(*) FROM reviews WHERE actor=ANY($1) GROUP BY kind")
                .bind(users.as_slice())
                .fetch_all(&db.pool)
                .await?;
        for (kind, n) in [("same_ip", 18), ("same_table", 6), ("one_way", 3)] {
            assert!(flags.contains(&(kind.into(), n)));
        }
        Ok(())
    }
}
