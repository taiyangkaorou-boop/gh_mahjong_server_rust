//! PostgreSQL 活动对局日志和结算事务，任一盘只会累计一次。
use super::{MatchRecord, Store};
use crate::{
    proto::S2cSettle,
    room::round::{Header, Move},
};
use serde::Serialize;
use sqlx::{PgConnection, Row, types::Json};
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

pub(super) fn conflict() -> sqlx::Error {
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
        // v0.2.0 没有单独的末步记录。在取得独占恢复权并隔离旧写入者之后只迁移一次，
        // 常规重启绝不能按现存动作重算末步，否则会掩盖日志尾部丢失。
        sqlx::query(
            "DO $$ BEGIN
                IF NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='active_rooms'::regclass
                               AND attname='last_step' AND NOT attisdropped) THEN
                    ALTER TABLE active_rooms ADD COLUMN last_step INTEGER NOT NULL DEFAULT 0
                        CHECK (last_step >= 0);
                    UPDATE active_rooms r SET last_step=m.final_step
                    FROM (SELECT match_id, max(step) AS final_step FROM active_moves GROUP BY match_id) m
                    WHERE r.match_id=m.match_id;
                END IF;
                IF NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='active_rooms'::regclass
                               AND attname='in_play' AND NOT attisdropped) THEN
                    ALTER TABLE active_rooms ADD COLUMN in_play BOOLEAN NOT NULL DEFAULT TRUE;
                    UPDATE active_rooms SET in_play = (header->'result' = '[]'::jsonb);
                END IF;
             END $$"
        ).execute(&mut conn).await?;
        Ok(conn)
    }

    pub(super) async fn verify_writer(&self, tx: &mut PgConnection) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT 1 FROM room_writer WHERE generation=$1 FOR SHARE")
            .bind(self.room_generation)
            .fetch_optional(tx)
            .await?
            .ok_or_else(conflict)?;
        Ok(())
    }

    pub(crate) async fn journals(&self) -> Result<Vec<(Header, Vec<Move>)>, sqlx::Error> {
        let rows: Vec<(String, String, Json<Header>, i32, bool)> = sqlx::query_as(
            "SELECT room_id,match_id,header,last_step,in_play FROM active_rooms ORDER BY room_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut result = Vec::with_capacity(rows.len());
        for (room, id, Json(h), last_step, in_play) in rows {
            if h.room != room
                || h.id != id
                || h.validate().is_err()
                || in_play != h.result.is_empty()
            {
                return Err(conflict());
            }
            self.check_competition_progress(&h).await?;
            let moves: Vec<(i32, Json<Move>)> = sqlx::query_as(
                "SELECT step,action FROM active_moves WHERE match_id=$1 ORDER BY step",
            )
            .bind(&id)
            .fetch_all(&self.pool)
            .await?;
            if usize::try_from(last_step).ok() != Some(moves.len())
                || moves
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

    /// 换座后必须按 UID 将累计分与上一盘核对，避免损坏的存档改变整场名次。
    async fn check_competition_progress(&self, h: &Header) -> Result<(), sqlx::Error> {
        let Some(c) = &h.competition else {
            return Ok(());
        };
        let played = if c.settled { c.hand } else { c.hand - 1 };
        if let Some(pending) = self.pending_result(&c.id, played).await? {
            let previous = pending.competition.as_ref().ok_or_else(conflict)?;
            let view = c.view();
            if previous.ranked != c.ranked
                || previous.total_hands != view.total_hands
                || previous.complete
                || view.players.iter().zip(&view.totals).any(|(uid, total)| {
                    previous
                        .players
                        .iter()
                        .position(|p| p == uid)
                        .and_then(|i| previous.totals.get(i))
                        != Some(total)
                })
                || c.settled && h.intermission().map_err(|_| conflict())?.as_ref() != Some(&pending)
            {
                return Err(conflict());
            }
            return Ok(());
        }
        let rows = sqlx::query(
            "SELECT h.match_id,h.hand,h.ranked,s.uid,s.total,m.score,COALESCE(f.total_hands,16::smallint) AS total_hands
             FROM competition_hands h JOIN competition_scores s USING(match_id)
             JOIN match_seats m USING(match_id,uid)
             LEFT JOIN competition_formats f USING(competition_id)
             WHERE h.competition_id=$1 AND h.hand >= $2",
        )
        .bind(&c.id)
        .bind(i16::from(played))
        .fetch_all(&self.pool)
        .await?;
        if rows.len() != if played == 0 { 0 } else { 4 } {
            return Err(conflict());
        }
        let previous = h.intermission().map_err(|_| conflict())?;
        let view = c.view();
        for row in rows {
            let uid: i64 = row.try_get("uid")?;
            let seat = h
                .seats
                .iter()
                .position(|&u| u == uid)
                .ok_or_else(conflict)?;
            if row.try_get::<i16, _>("hand")? != i16::from(played)
                || row.try_get::<i16, _>("total_hands")? != i16::from(c.total_hands())
                || row.try_get::<bool, _>("ranked")? != c.ranked
                || row.try_get::<i32, _>("total")? != view.totals[seat]
            {
                return Err(conflict());
            }
            if let Some(result) = &previous
                && (row.try_get::<&str, _>("match_id")? != h.id
                    || row.try_get::<i32, _>("score")? != result.scores[seat])
            {
                return Err(conflict());
            }
        }
        Ok(())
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
        let added=sqlx::query("INSERT INTO active_rooms(room_id,match_id,header,in_play) VALUES($1,$2,$3,TRUE) ON CONFLICT DO NOTHING")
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

    /// 投票只更新本盘私有存档。通过时保留已完成和已入队的盘，不凭空生成战绩。
    pub(crate) async fn persist_vote(
        &self,
        room: &str,
        hand: &str,
        competition: Option<&str>,
        ballot: &[u8],
        passed: bool,
        elapsed: Option<std::time::Duration>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        self.verify_writer(&mut tx).await?;
        if passed {
            if let Some(id) = competition {
                // 队列和归档共用一个读取快照，不会漏掉正在提交的第一盘。
                sqlx::query(
                    "INSERT INTO competition_dissolutions(competition_id)
                    SELECT $1 WHERE EXISTS(SELECT 1 FROM competition_hands WHERE competition_id=$1)
                        OR EXISTS(SELECT 1 FROM settlement_jobs WHERE group_id=$1)
                    ON CONFLICT DO NOTHING",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query("DELETE FROM active_rooms WHERE room_id=$1 AND match_id=$2")
                .bind(room)
                .bind(hand)
                .execute(&mut *tx)
                .await?;
        } else {
            let updated = sqlx::query(
                "UPDATE active_rooms SET header=header || jsonb_build_object(
                    'ballot',$3::jsonb,'vote_elapsed',$4::jsonb)
                    WHERE room_id=$1 AND match_id=$2",
            )
            .bind(room)
            .bind(hand)
            .bind(Json(ballot))
            .bind(elapsed.map(Json))
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 1 {
                return Err(conflict());
            }
        }
        tx.commit().await
    }

    /// 批量追加连续动作。无投票更新时跳过重写 header JSONB，减少写放大。
    pub(crate) async fn append_moves(
        &self,
        id: &str,
        step: i32,
        moves: &[Move],
        ballot: &[u8],
        update_header: bool,
    ) -> Result<(), sqlx::Error> {
        if step <= 0 || moves.is_empty() {
            return Err(conflict());
        }
        let count = i32::try_from(moves.len()).map_err(|_| conflict())?;
        let end_step = step.checked_add(count - 1).ok_or_else(conflict)?;
        let steps: Vec<i32> = (step..=end_step).collect();
        let actions: Vec<serde_json::Value> = moves
            .iter()
            .map(|m| serde_json::to_value(m).map_err(|_| conflict()))
            .collect::<Result<_, _>>()?;
        let touch_header = update_header || !ballot.is_empty();
        let ballot_json = (!ballot.is_empty()).then_some(Json(ballot));
        let sql = if touch_header {
            "WITH current_room AS (
                SELECT r.match_id,r.last_step FROM active_rooms r CROSS JOIN room_writer w
                WHERE r.match_id=$1 AND w.generation=$4 AND r.in_play
                FOR SHARE OF w FOR UPDATE OF r
            ), incoming AS (
                SELECT * FROM unnest($2::integer[],$3::jsonb[]) AS t(step,action)
            ), appended AS (
                INSERT INTO active_moves(match_id,step,action)
                SELECT r.match_id,i.step,i.action FROM current_room r CROSS JOIN incoming i
                WHERE r.last_step=$5-1
                RETURNING match_id
            ), progress AS (
                UPDATE active_rooms r SET last_step=$6,
                    header=CASE WHEN $8::jsonb IS NOT NULL THEN jsonb_set(r.header-'vote_elapsed','{ballot}',$8)
                                WHEN r.header ? 'vote_elapsed' THEN r.header-'vote_elapsed'
                                ELSE r.header END
                FROM (SELECT DISTINCT match_id FROM appended) a
                WHERE r.match_id=a.match_id RETURNING r.match_id
            )
            SELECT EXISTS(SELECT 1 FROM progress) OR EXISTS(
                SELECT 1 FROM current_room r
                WHERE r.last_step >= $6
                  AND (SELECT count(*) FROM active_moves m JOIN incoming i USING(step)
                       WHERE m.match_id=r.match_id AND m.action=i.action) = $7)"
        } else {
            "WITH current_room AS (
                SELECT r.match_id,r.last_step FROM active_rooms r CROSS JOIN room_writer w
                WHERE r.match_id=$1 AND w.generation=$4 AND r.in_play
                FOR SHARE OF w FOR UPDATE OF r
            ), incoming AS (
                SELECT * FROM unnest($2::integer[],$3::jsonb[]) AS t(step,action)
            ), appended AS (
                INSERT INTO active_moves(match_id,step,action)
                SELECT r.match_id,i.step,i.action FROM current_room r CROSS JOIN incoming i
                WHERE r.last_step=$5-1
                RETURNING match_id
            ), progress AS (
                UPDATE active_rooms r SET last_step=$6
                FROM (SELECT DISTINCT match_id FROM appended) a
                WHERE r.match_id=a.match_id RETURNING r.match_id
            )
            SELECT EXISTS(SELECT 1 FROM progress) OR EXISTS(
                SELECT 1 FROM current_room r
                WHERE r.last_step >= $6
                  AND (SELECT count(*) FROM active_moves m JOIN incoming i USING(step)
                       WHERE m.match_id=r.match_id AND m.action=i.action) = $7)"
        };
        let saved: bool = if self.synchronous_commit {
            let mut query = sqlx::query_scalar(sql)
                .bind(id)
                .bind(&steps)
                .bind(&actions)
                .bind(self.room_generation)
                .bind(step)
                .bind(end_step)
                .bind(i64::from(count));
            if touch_header {
                query = query.bind(ballot_json);
            }
            query.fetch_one(&self.pool).await?
        } else {
            let mut tx = self.pool.begin().await?;
            sqlx::query("SET LOCAL synchronous_commit = off")
                .execute(&mut *tx)
                .await?;
            let mut query = sqlx::query_scalar(sql)
                .bind(id)
                .bind(&steps)
                .bind(&actions)
                .bind(self.room_generation)
                .bind(step)
                .bind(end_step)
                .bind(i64::from(count));
            if touch_header {
                query = query.bind(ballot_json);
            }
            let ok: bool = query.fetch_one(&mut *tx).await?;
            if !ok {
                return Err(conflict());
            }
            tx.commit().await?;
            ok
        };
        if !saved {
            return Err(conflict());
        }
        Ok(())
    }

    /// 相同的步骤只允许重试相同内容。提交结果不明确时，重试不会覆盖另一动作。
    #[cfg(test)]
    pub(crate) async fn append_move(
        &self,
        id: &str,
        step: i32,
        m: &Move,
        ballot: &[u8],
    ) -> Result<(), sqlx::Error> {
        self.append_moves(id, step, std::slice::from_ref(m), ballot, true)
            .await
    }

    /// 在同一归档事务中先写入比赛场次行，使随后插入的座位直接命中最终玩法分类。
    pub(super) async fn archive_competition_hand(
        &self,
        tx: &mut PgConnection,
        m: &MatchRecord,
        result: &S2cSettle,
    ) -> Result<(), sqlx::Error> {
        if let Some(v) = &result.competition {
            let total = match v.total_hands {
                0 => 16,
                4 | 8 | 16 => v.total_hands,
                _ => return Err(conflict()),
            };
            if v.players != m.players
                || v.totals.len() != 4
                || v.ranks.len() != 4
                || !(1..=total).contains(&v.hand)
                || v.complete != (v.hand == total)
                || v.standard_twelfths.len() != if v.complete { 4 } else { 0 }
            {
                return Err(conflict());
            }
            if v.total_hands != 0 {
                let row = sqlx::query(
                    "INSERT INTO competition_formats AS f(competition_id,total_hands) VALUES($1,$2)
                     ON CONFLICT(competition_id) DO UPDATE SET total_hands=f.total_hands
                     WHERE f.total_hands=excluded.total_hands",
                )
                .bind(&v.id)
                .bind(total as i16)
                .execute(&mut *tx)
                .await?;
                if row.rows_affected() != 1 {
                    return Err(conflict());
                }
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
        }
        Ok(())
    }

    /// 写入比赛累计分与单向放铳复核项。
    pub(super) async fn archive_competition_scores(
        &self,
        tx: &mut PgConnection,
        m: &MatchRecord,
        result: &S2cSettle,
    ) -> Result<(), sqlx::Error> {
        if let Some(v) = &result.competition {
            for (s, uid) in m.players.iter().enumerate() {
                sqlx::query("INSERT INTO competition_scores(match_id,uid,total,placement,standard_twelfths) VALUES($1,$2,$3,$4,$5)")
                    .bind(&m.id).bind(uid).bind(v.totals[s]).bind(v.ranks[s] as i16)
                    .bind(v.standard_twelfths.get(s).map(|&n|n as i32)).execute(&mut *tx).await?;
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
            if let (Some(actor), Some(target)) = (source, winner) {
                let count:i64=sqlx::query_scalar("SELECT count(*) FROM competition_hands WHERE competition_id=$1 AND discarder=$2 AND winner=$3")
                    .bind(&v.id).bind(actor).bind(target).fetch_one(&mut *tx).await?;
                if count >= i64::from(self.policy.discards_per_game) {
                    Self::alert(
                        tx,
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
        Ok(())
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

    /// 后台定时清理超过 24 小时的同桌记录，避免阻塞开局事务。
    pub(crate) async fn prune_table_pairs(&self) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM table_pairs WHERE played_at < now()-interval '24 hours'")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn track_pairs(
        &self,
        db: &mut PgConnection,
        h: &Header,
        ips: [Option<IpAddr>; 4],
    ) -> Result<(), sqlx::Error> {
        let id = h.competition.as_ref().map_or(&h.id, |v| &v.id);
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

    /// 排行榜读取增量维护的汇总表，前百名外仍提供本人名次。
    pub(crate) async fn rankings(&self, uid: i64) -> Result<Vec<Ranking>, sqlx::Error> {
        let rows: Vec<(i64, String, i64, i64, i64)> = sqlx::query_as(
            "WITH leaders AS (
                SELECT uid, standard_twelfths, games,
                       rank() OVER (ORDER BY standard_twelfths DESC) AS place
                  FROM official_ranking_totals
                 ORDER BY standard_twelfths DESC, uid ASC
                 LIMIT 100
            ), self_row AS (
                SELECT o.uid, o.standard_twelfths, o.games,
                       1 + (SELECT count(*) FROM official_ranking_totals b
                             WHERE b.standard_twelfths > o.standard_twelfths) AS place
                  FROM official_ranking_totals o
                 WHERE o.uid = $1
            )
            SELECT uid, name, standard_twelfths, games, place
              FROM (SELECT * FROM leaders UNION SELECT * FROM self_row) q
              JOIN accounts USING(uid)
             ORDER BY place, uid",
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

    static WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    #[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
    async fn checkpoint_detects_a_missing_tail_and_rejects_step_gaps() -> anyhow::Result<()> {
        let _exclusive = WRITER.lock().await;
        let mut db = Store::open(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
        let _lease = db.acquire_rooms().await?;
        let h = Header {
            version: 1,
            room: format!("{:06}", rand::random::<u32>() % 1_000_000),
            owner: 1,
            seats: [1, -1, -2, -3],
            names: Default::default(),
            free_secs: 10,
            reserve_secs: 20,
            practice_test: true,
            bot_level: 0,
            mode: 0,
            competition: None,
            id: format!("{:032x}", rand::random::<u128>()),
            wall: Game::shuffled_wall(&mut rand::rng())
                .into_iter()
                .map(Tile::wire)
                .collect(),
            result: vec![],
            ballot: vec![],
            vote_elapsed: None,
            rules: None,
        };
        db.start_hand(&h, None, [None; 4]).await?;
        let action = Move {
            seat: 0,
            elapsed: Duration::from_secs(1),
            action: vec![8, 1, 16, 1],
        };
        db.append_move(&h.id, 1, &action, &[]).await?;
        db.append_move(&h.id, 1, &action, &[]).await?;
        let gap = db.append_move(&h.id, 3, &action, &[]).await;
        sqlx::query("DELETE FROM active_moves WHERE match_id=$1")
            .bind(&h.id)
            .execute(&db.pool)
            .await?;
        let missing = db.journals().await;
        sqlx::query("DELETE FROM active_rooms WHERE match_id=$1")
            .bind(&h.id)
            .execute(&db.pool)
            .await?;
        assert!(
            missing.is_err(),
            "the last acknowledged move disappeared silently"
        );
        assert!(gap.is_err(), "step 3 accepted without step 2");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
    async fn batched_moves_preserve_idempotency_fast_path_and_async_commit() -> anyhow::Result<()> {
        let _exclusive = WRITER.lock().await;
        let mut db = Store::open(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
        let _lease = db.acquire_rooms().await?;
        let h = Header {
            version: 1,
            room: format!("{:06}", rand::random::<u32>() % 1_000_000),
            owner: 1,
            seats: [1, -1, -2, -3],
            names: Default::default(),
            free_secs: 10,
            reserve_secs: 20,
            practice_test: true,
            bot_level: 0,
            mode: 0,
            competition: None,
            id: format!("{:032x}", rand::random::<u128>()),
            wall: Game::shuffled_wall(&mut rand::rng())
                .into_iter()
                .map(Tile::wire)
                .collect(),
            result: vec![],
            ballot: vec![],
            vote_elapsed: Some(Duration::from_secs(2)),
            rules: None,
        };
        db.start_hand(&h, None, [None; 4]).await?;
        let m = |seat: usize, secs: u64| Move {
            seat,
            elapsed: Duration::from_secs(secs),
            action: vec![8, 1, 16, seat as u8],
        };
        let batch = vec![m(1, 3), m(2, 3), m(3, 3)];
        db.append_moves(&h.id, 1, &batch, &[], false).await?;
        db.append_moves(&h.id, 1, &batch, &[], false).await?;
        let has_vote_elapsed: bool = sqlx::query_scalar(
            "SELECT header ? 'vote_elapsed' FROM active_rooms WHERE match_id=$1",
        )
        .bind(&h.id)
        .fetch_one(&db.pool)
        .await?;
        assert!(has_vote_elapsed);
        assert!(
            db.append_moves(&h.id, 5, &[m(0, 4)], &[], false)
                .await
                .is_err()
        );
        let async_db = db.clone().with_synchronous_commit(false);
        async_db
            .append_moves(&h.id, 4, &[m(0, 4)], &[], true)
            .await?;
        let cleared: bool = sqlx::query_scalar(
            "SELECT NOT (header ? 'vote_elapsed') FROM active_rooms WHERE match_id=$1",
        )
        .bind(&h.id)
        .fetch_one(&db.pool)
        .await?;
        assert!(cleared);
        sqlx::query("UPDATE active_rooms SET in_play=FALSE WHERE match_id=$1")
            .bind(&h.id)
            .execute(&db.pool)
            .await?;
        assert!(
            db.append_moves(&h.id, 5, &[m(1, 5)], &[], false)
                .await
                .is_err()
        );
        sqlx::query("DELETE FROM active_rooms WHERE match_id=$1")
            .bind(&h.id)
            .execute(&db.pool)
            .await?;
        db.prune_table_pairs().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
    async fn recovery_atomic_results_ranked_only_and_detects_pairs() -> anyhow::Result<()> {
        let _exclusive = WRITER.lock().await;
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
                    mode: 0,
                    competition: Some(c.clone()),
                    id: format!("{:032x}", rand::random::<u128>()),
                    wall: Game::shuffled_wall(&mut rand::rng())
                        .into_iter()
                        .map(Tile::wire)
                        .collect(),
                    result: vec![],
                    ballot: vec![],
                    vote_elapsed: None,
                    rules: None,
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
                        stale.append_move(&h.id, 1, &step, &[]).await,
                        Err(sqlx::Error::Protocol(_))
                    ));
                    db.append_move(&h.id, 1, &step, &[]).await?;
                    db.append_move(&h.id, 1, &step, &[]).await?;
                    assert!(
                        db.journals()
                            .await?
                            .iter()
                            .any(|(a, m)| a.id == h.id && *m == [step.clone()])
                    );
                    step.seat = 2;
                    assert!(db.append_move(&h.id, 1, &step, &[]).await.is_err());
                }
                let by_user = |uid| h.seats.iter().position(|&u| u == uid).unwrap() as u32;
                let scores = h.seats.map(|u| if u == users[0] { 3 } else { -1 });
                c.settle(scores);
                let result = S2cSettle {
                    competition: Some(c.view()),
                    match_id: h.id.clone(),
                    hu_kind: 2,
                    scores: scores.to_vec(),
                    fan: 10,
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
                    frames: std::array::from_fn(|seat| {
                        use crate::proto::{Cmd, Code, Envelope, S2cDeal};
                        use crate::storage::ReplayFrame;
                        let deal = S2cDeal {
                            seat: seat as u32,
                            ..Default::default()
                        };
                        [
                            Envelope::with_body(0, Cmd::S2cDeal, Code::Ok, &deal),
                            Envelope::with_body(0, Cmd::S2cSettle, Code::Ok, &result),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(n, env)| ReplayFrame {
                            at_ms: n as u64,
                            envelope: env.encode_to_vec(),
                            private_tile: None,
                        })
                        .collect()
                    }),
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
                    let mut changed: MatchRecord =
                        serde_json::from_value(serde_json::to_value(&record)?)?;
                    for frames in &mut changed.frames {
                        frames[1].at_ms += 1;
                    }
                    assert!(db.finish_hand(&changed, &result, between).await.is_err());
                }
                if n == 1 {
                    opening.clone_from(&record.id);
                    assert!(
                        db.journals()
                            .await?
                            .iter()
                            .any(|(a, m)| a.id == h.id && a.result == h.result && m.is_empty())
                    );
                    // 即使存档自身的四家分数相加为零，也必须与正式归档逐人相符。
                    sqlx::query(
                        "UPDATE competition_scores SET total=total+1 WHERE match_id=$1 AND uid=$2",
                    )
                    .bind(&record.id)
                    .bind(users[0])
                    .execute(&db.pool)
                    .await?;
                    let damaged = db.journals().await;
                    sqlx::query(
                        "UPDATE competition_scores SET total=total-1 WHERE match_id=$1 AND uid=$2",
                    )
                    .bind(&record.id)
                    .bind(users[0])
                    .execute(&db.pool)
                    .await?;
                    assert!(
                        damaged.is_err(),
                        "recovery ignored conflicting recorded totals"
                    );
                    let limited = crate::lobby::Lobby::new(crate::room::actor::Backend::Memory, 0);
                    assert!(limited.restore(&db).await.is_err());
                    assert!(limited.overview().await.rooms.is_empty());
                }
                if n < 16 {
                    assert_eq!(db.rating(users[0]).await?.rated_series, 0);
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
        for (uid, delta) in users.into_iter().zip([24, -8, -8, -8]) {
            let rating = db.rating(uid).await?;
            assert_eq!((rating.rating, rating.rated_series), (1500 + delta, 1));
            assert_eq!(rating.recent.len(), 1);
            assert_eq!(
                (rating.recent[0].before, rating.recent[0].delta),
                (1500, delta)
            );
        }
        let stats = db.player_stats(users[0]).await?;
        assert_eq!(stats.overall.hands, 48);
        assert_eq!((stats.completed_series, stats.first_places), (3, 3));
        assert_eq!(stats.series_win_rate, 1.0);
        assert_eq!(
            stats
                .by_mode
                .iter()
                .map(|s| (s.mode, s.hands))
                .collect::<Vec<_>>(),
            [(Some(1), 32), (Some(5), 16)]
        );
        assert_eq!(db.player_stats(users[1]).await?.first_places, 0);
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
