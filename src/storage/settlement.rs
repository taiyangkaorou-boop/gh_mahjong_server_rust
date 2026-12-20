//! 先提交牌局切换和结算任务，再归档四份回放与积分。写入受阻时按场次有序重试。
use super::{MatchRecord, Store, journal::conflict};
use crate::{
    proto::{Cmd, Code, Envelope, S2cDeal, S2cSettle},
    room::round::Header,
    tile::Tile,
};
use futures_util::{StreamExt, stream};
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::{Row, types::Json};
use std::time::Duration;

fn decode<T: Message + Default>(bytes: &[u8], cmd: Cmd) -> Result<T, sqlx::Error> {
    let env = Envelope::decode(bytes).map_err(|_| conflict())?;
    if env.cmd != cmd as i32 || env.code != Code::Ok as i32 {
        return Err(conflict());
    }
    env.decode_body().map_err(|_| conflict())
}

impl MatchRecord {
    /// 四个视角必须属于同一场次，时间轴对齐，结算内容一致。
    fn checked_result(&self) -> Result<S2cSettle, sqlx::Error> {
        let first = &self.frames[0];
        if first.len() < 2
            || first.windows(2).any(|p| p[0].at_ms > p[1].at_ms)
            || self.scores.into_iter().map(i64::from).sum::<i64>() != 0
            || self
                .players
                .iter()
                .enumerate()
                .any(|(s, &p)| p == 0 || self.players[..s].contains(&p))
        {
            return Err(conflict());
        }
        let last = first.len() - 1;
        let result: S2cSettle = decode(&first[last].envelope, Cmd::S2cSettle)?;
        if result.match_id != self.id
            || result.scores != self.scores
            || result.fan != self.fan
            || result.hu_kind != self.hu_kind
        {
            return Err(conflict());
        }
        for (seat, frames) in self.frames.iter().enumerate() {
            if frames.len() != first.len()
                || frames[last].envelope != first[last].envelope
                || decode::<S2cDeal>(&frames[0].envelope, Cmd::S2cDeal)?.seat != seat as u32
                || frames.iter().zip(first).any(|(f, reference)| {
                    f.at_ms != reference.at_ms
                        || f.envelope.is_empty()
                        || f.private_tile.is_some_and(|raw| {
                            !Tile::try_from(u32::from(raw)).is_ok_and(|t| !t.is_flower())
                        })
                })
            {
                return Err(conflict());
            }
        }
        Ok(result)
    }
}

fn group(result: &S2cSettle) -> (&str, i16) {
    result
        .competition
        .as_ref()
        .map_or((&result.match_id, 1), |c| (&c.id, c.hand as i16))
}

fn unpack(row: &sqlx::postgres::PgRow) -> Result<(MatchRecord, S2cSettle), sqlx::Error> {
    let bytes: &[u8] = row.try_get("payload")?;
    if Sha256::digest(bytes).as_slice() != row.try_get::<&[u8], _>("digest")? {
        return Err(conflict());
    }
    let record: MatchRecord = super::codec::decode_match_record(bytes)?;
    let result = record.checked_result()?;
    if row.try_get::<&str, _>("match_id")? != record.id
        || (
            row.try_get::<&str, _>("group_id")?,
            row.try_get::<i16, _>("hand")?,
        ) != group(&result)
    {
        return Err(conflict());
    }
    Ok((record, result))
}

impl Store {
    pub(super) async fn pending_result(
        &self,
        id: &str,
        hand: u8,
    ) -> Result<Option<S2cSettle>, sqlx::Error> {
        let row = sqlx::query("SELECT * FROM settlement_jobs WHERE group_id=$1 AND hand=$2")
            .bind(id)
            .bind(i16::from(hand))
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref()
            .map(|r| unpack(r).map(|(_, result)| result))
            .transpose()
    }

    /// 先持久化再回包。健康数据库仍在返回前完成归档，兼容旧端立即请求战绩。
    pub(crate) async fn finish_hand(
        &self,
        m: &MatchRecord,
        result: &S2cSettle,
        between: Option<&Header>,
    ) -> Result<(), sqlx::Error> {
        self.stage_hand(m, result, between).await?;
        self.attempt_settlement(&m.id).await;
        Ok(())
    }

    async fn stage_hand(
        &self,
        m: &MatchRecord,
        result: &S2cSettle,
        between: Option<&Header>,
    ) -> Result<(), sqlx::Error> {
        if &m.checked_result()? != result
            || between.is_some() != result.competition.as_ref().is_some_and(|c| !c.complete)
        {
            return Err(conflict());
        }
        if let Some(h) = between
            && (h.room != m.room
                || h.seats != m.players
                || h.intermission().map_err(|_| conflict())?.as_ref() != Some(result))
        {
            return Err(conflict());
        }
        let payload = super::codec::encode_match_record(m);
        let digest = Sha256::digest(&payload).to_vec();
        let (series, hand) = group(result);
        let mut tx = self.pool.begin().await?;
        self.verify_writer(&mut tx).await?;
        // 响应丢失后的重提交只能复用完全相同的任务，不能覆盖已归档牌谱。
        if let Some(saved) = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT digest FROM settlement_jobs WHERE match_id=$1
             UNION ALL SELECT digest FROM settlement_receipts WHERE match_id=$1",
        )
        .bind(&m.id)
        .fetch_optional(&mut *tx)
        .await?
        {
            if saved != digest {
                return Err(conflict());
            }
            return tx.commit().await;
        }
        let Json(opening): Json<Header> = sqlx::query_scalar(
            "SELECT header FROM active_rooms WHERE room_id=$1 AND match_id=$2 FOR UPDATE",
        )
        .bind(&m.room)
        .bind(&m.id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(conflict)?;
        if opening.validate().is_err()
            || !opening.result.is_empty()
            || opening.seats != m.players
            || opening.room != m.room
            || opening.id != m.id
            || opening.mode != result.mode
            || between.is_some_and(|h| h.owner != opening.owner)
        {
            return Err(conflict());
        }
        let mut projected = opening.competition;
        if let Some(c) = &mut projected
            && !c.settle(m.scores)
        {
            return Err(conflict());
        }
        if projected.as_ref().map(|c| c.view()) != result.competition {
            return Err(conflict());
        }
        let saved = sqlx::query(
            "INSERT INTO settlement_jobs(match_id,group_id,hand,payload,digest)
                VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(&m.id)
        .bind(series)
        .bind(hand)
        .bind(payload)
        .bind(digest)
        .execute(&mut *tx)
        .await?;
        if saved.rows_affected() != 1 {
            return Err(conflict());
        }
        sqlx::query("DELETE FROM active_rooms WHERE room_id=$1 AND match_id=$2")
            .bind(&m.room)
            .bind(&m.id)
            .execute(&mut *tx)
            .await?;
        if let Some(h) = between {
            sqlx::query(
                "INSERT INTO active_rooms(room_id,match_id,header,in_play) VALUES($1,$2,$3,FALSE)",
            )
            .bind(&m.room)
            .bind(&m.id)
            .bind(Json(h))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }

    async fn archive_job(&self, id: &str) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL lock_timeout='400ms'")
            .execute(&mut *tx)
            .await?;
        self.verify_writer(&mut tx).await?;
        let row=sqlx::query(
            "SELECT * FROM settlement_jobs j WHERE match_id=$1
              AND NOT EXISTS(SELECT 1 FROM settlement_jobs p WHERE p.group_id=j.group_id AND p.hand<j.hand)
              FOR UPDATE SKIP LOCKED")
              .bind(id).fetch_optional(&mut *tx).await?;
        let Some(row) = row else {
            return tx.commit().await;
        };
        let (m, result) = unpack(&row)?;
        if !Self::insert_match_header(&mut tx, &m).await? {
            return Err(conflict());
        }
        if result.mode != 0 {
            sqlx::query("INSERT INTO match_modes(match_id,mode) VALUES($1,$2)")
                .bind(&m.id)
                .bind(result.mode as i16)
                .execute(&mut *tx)
                .await?;
        }
        // 在插入座位前写入玩法与赛制行，使统计触发器一次命中最终分类。
        self.archive_competition_hand(&mut tx, &m, &result).await?;
        Self::insert_match_seats(&mut tx, &m).await?;
        self.archive_competition_scores(&mut tx, &m, &result)
            .await?;
        sqlx::query("INSERT INTO settlement_receipts(match_id,digest) SELECT match_id,digest FROM settlement_jobs WHERE match_id=$1")
            .bind(id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM settlement_jobs WHERE match_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }

    async fn attempt_settlement(&self, id: &str) {
        let outcome = tokio::time::timeout(Duration::from_secs(2), self.archive_job(id)).await;
        match outcome {
            Ok(Ok(())) => return,
            Ok(Err(e)) => tracing::warn!(match_id=id,error=%e,"settlement pending"),
            Err(_) => tracing::warn!(match_id = id, "settlement timed out"),
        }
        self.incidents.push(
            crate::telemetry::operations::IncidentKind::Settlement,
            None,
            Some(id),
        );
        let backoff = sqlx::query(
            "UPDATE settlement_jobs SET attempts=attempts+1,
               next_try=now()+make_interval(secs=>1<<LEAST(6,attempts))
             WHERE match_id=$1 AND EXISTS(SELECT 1 FROM room_writer WHERE generation=$2 FOR SHARE)",
        )
        .bind(id)
        .bind(self.room_generation)
        .execute(&self.pool);
        // 退避写入不可用时仍有原任务，下次扫描会再次处理。
        if !matches!(
            tokio::time::timeout(Duration::from_millis(400), backoff).await,
            Ok(Ok(_))
        ) {
            tracing::warn!(match_id = id, "could not defer pending settlement");
        }
    }

    /// 启停各强制尝试一次；定时扫描优先处理到期任务，最多同时使用四个连接。
    pub(crate) async fn retry_settlements(&self, force: bool) -> Result<(), sqlx::Error> {
        let groups: Vec<Vec<String>> = sqlx::query_scalar(
            "SELECT array_agg(match_id ORDER BY hand) FROM settlement_jobs
             GROUP BY group_id HAVING $1 OR (array_agg(next_try ORDER BY hand))[1]<=now()
             ORDER BY min(created_at) LIMIT $2",
        )
        .bind(force)
        .bind((!force).then_some(32i64))
        .fetch_all(&self.pool)
        .await?;
        stream::iter(groups)
            .for_each_concurrent(4, |ids| async move {
                for id in ids {
                    self.attempt_settlement(&id).await;
                }
            })
            .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ReplayFrame;

    fn sample() -> MatchRecord {
        let id = "b".repeat(32);
        let result = S2cSettle {
            match_id: id.clone(),
            scores: vec![32, -16, -8, -8],
            hu_kind: 2,
            fan: 8,
            ..Default::default()
        };
        MatchRecord {
            id,
            room: "012345".into(),
            players: [1, 2, 3, 4],
            scores: [32, -16, -8, -8],
            hu_kind: 2,
            fan: 8,
            frames: std::array::from_fn(|seat| {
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
        }
    }

    #[test]
    fn queue_rejects_mixed_views_bad_timestamps_and_inconsistent_scores() {
        let mut m = sample();
        assert_eq!(m.checked_result().unwrap().scores, m.scores);
        m.frames.swap(1, 2);
        assert!(m.checked_result().is_err());
        let mut m = sample();
        m.frames[2][1].at_ms = 4;
        assert!(m.checked_result().is_err());
        let mut m = sample();
        m.frames[3][0].private_tile = Some(255);
        assert!(m.checked_result().is_err());
        let mut m = sample();
        m.scores[1] = 0;
        assert!(m.checked_result().is_err());
        let mut m = sample();
        m.frames[3].clear();
        assert!(m.checked_result().is_err());
        let mut m = sample();
        m.frames[0][1].envelope = vec![255];
        assert!(m.checked_result().is_err());
    }
}
