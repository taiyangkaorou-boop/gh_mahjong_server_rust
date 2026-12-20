//! 牌谱收藏和可撤销的分享授权。数据库只保存分享码摘要，所有读取均重新核验授权。
use super::{MatchSummary, ReplayFrame, Store, StoreError, token_hash};
use sqlx::Row;

const SHAREABLE:&str="(h.competition_id IS NULL OR EXISTS(
    SELECT 1 FROM competition_hands last_hand
      LEFT JOIN competition_formats f USING(competition_id)
      WHERE last_hand.competition_id=h.competition_id AND last_hand.hand=COALESCE(f.total_hands,16)))";

impl Store {
    pub(crate) async fn archive(
        &self,
        uid: i64,
        favorites: bool,
        code: Option<&str>,
    ) -> Result<Vec<MatchSummary>, sqlx::Error> {
        let sql=format!("SELECT m.match_id,m.room_id,m.hu_kind,m.fan,COALESCE(s.seat,0::smallint) AS seat,
            COALESCE(s.score,0) AS score,f.uid IS NOT NULL AS favorite,own.owner IS NOT NULL AS has_share,
            s.uid IS NULL AS shared, s.uid IS NOT NULL AND {SHAREABLE} AS can_share,
            h.competition_id,h.hand,COALESCE(h.ranked,false) AS ranked,c.total,c.placement,c.standard_twelfths,
            COALESCE(mm.mode,CASE WHEN h.ranked THEN 5 WHEN h.hand IS NOT NULL THEN 1 ELSE 0 END)::smallint AS mode,
            EXISTS(SELECT 1 FROM competition_dissolutions d WHERE d.competition_id=h.competition_id) AS dissolved
            FROM matches m
            LEFT JOIN match_seats s ON s.match_id=m.match_id AND s.uid=$1
            LEFT JOIN replay_favorites f ON f.match_id=m.match_id AND f.uid=$1
            LEFT JOIN replay_shares own ON own.match_id=m.match_id AND own.owner=$1
            LEFT JOIN competition_hands h ON h.match_id=m.match_id
            LEFT JOIN match_modes mm ON mm.match_id=m.match_id
            LEFT JOIN competition_scores c ON c.match_id=m.match_id AND c.uid=$1
            WHERE CASE WHEN $3::bytea IS NOT NULL THEN EXISTS(
                SELECT 1 FROM replay_shares a WHERE a.code_hash=$3 AND a.match_id=m.match_id)
                WHEN $2 THEN f.uid IS NOT NULL ELSE s.uid IS NOT NULL END
            ORDER BY CASE WHEN $2 THEN f.saved_at ELSE m.finished_at END DESC,m.match_id LIMIT 100");
        sqlx::query(&sql)
            .bind(uid)
            .bind(favorites)
            .bind(code.map(token_hash))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| {
                Ok(MatchSummary {
                    match_id: r.try_get("match_id")?,
                    room_id: r.try_get("room_id")?,
                    mode: r.try_get("mode")?,
                    hu_kind: r.try_get("hu_kind")?,
                    fan: r.try_get("fan")?,
                    seat: r.try_get("seat")?,
                    score: r.try_get("score")?,
                    favorite: r.try_get("favorite")?,
                    has_share: r.try_get("has_share")?,
                    shared: r.try_get("shared")?,
                    can_share: r.try_get("can_share")?,
                    competition_id: r.try_get("competition_id")?,
                    dissolved: r.try_get("dissolved")?,
                    hand: r.try_get("hand")?,
                    ranked: r.try_get("ranked")?,
                    total: r.try_get("total")?,
                    placement: r.try_get("placement")?,
                    standard_twelfths: r.try_get("standard_twelfths")?,
                })
            })
            .collect()
    }

    pub(crate) async fn share(
        &self,
        uid: i64,
        id: &str,
        revoke: bool,
    ) -> Result<Option<String>, StoreError> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "SELECT s.uid FROM match_seats s LEFT JOIN competition_hands h USING(match_id)
            WHERE s.match_id=$1 AND s.uid=$2 AND {SHAREABLE} FOR UPDATE OF s"
        );
        if sqlx::query(&sql)
            .bind(id)
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?
            .is_none()
        {
            return Err(StoreError::InvalidRequest);
        }
        sqlx::query("DELETE FROM replay_shares WHERE match_id=$1 AND owner=$2")
            .bind(id)
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        let mut issued = None;
        if !revoke {
            let code = format!("{:032x}", rand::random::<u128>());
            sqlx::query("INSERT INTO replay_shares(code_hash,match_id,owner) VALUES($1,$2,$3)")
                .bind(token_hash(&code))
                .bind(id)
                .bind(uid)
                .execute(&mut *tx)
                .await?;
            issued = Some(code);
        }
        tx.commit().await?;
        Ok(issued)
    }

    pub(crate) async fn favorite(
        &self,
        uid: i64,
        id: &str,
        save: bool,
        code: Option<&str>,
    ) -> Result<(), StoreError> {
        if !save {
            sqlx::query("DELETE FROM replay_favorites WHERE uid=$1 AND match_id=$2")
                .bind(uid)
                .bind(id)
                .execute(&self.pool)
                .await?;
            return Ok(());
        }
        // 非参赛者的收藏依赖签发者的那一份授权，撤销或换码时级联删除。
        let n=sqlx::query("INSERT INTO replay_favorites(uid,match_id,source_hash)
            SELECT $1,m.match_id,CASE WHEN s.uid IS NULL THEN a.code_hash END FROM matches m
            LEFT JOIN match_seats s ON s.match_id=m.match_id AND s.uid=$1
            LEFT JOIN replay_shares a ON a.match_id=m.match_id AND a.code_hash=$3
            WHERE m.match_id=$2 AND (s.uid IS NOT NULL OR a.owner IS NOT NULL)
            ON CONFLICT(uid,match_id) DO UPDATE SET source_hash=excluded.source_hash,saved_at=now()")
            .bind(uid).bind(id).bind(code.map(token_hash)).execute(&self.pool).await?.rows_affected();
        if n != 1 {
            return Err(StoreError::InvalidRequest);
        }
        Ok(())
    }

    pub(crate) async fn read_archive(
        &self,
        uid: i64,
        id: &str,
        seat: Option<u8>,
        code: Option<&str>,
    ) -> Result<Option<Vec<ReplayFrame>>, sqlx::Error> {
        let row: Option<super::StoredReplay> = sqlx::query_as(
            "SELECT target.replay_bin, target.replay FROM match_seats target
            LEFT JOIN match_seats member ON member.match_id=target.match_id AND member.uid=$2
            WHERE target.match_id=$1 AND target.seat=COALESCE($3,member.seat,0::smallint)
            AND (member.uid IS NOT NULL OR EXISTS(SELECT 1 FROM replay_shares a WHERE a.match_id=$1 AND a.code_hash=$4)
            OR EXISTS(SELECT 1 FROM replay_favorites f WHERE f.match_id=$1 AND f.uid=$2 AND f.source_hash IS NOT NULL))",
        )
        .bind(id)
        .bind(uid)
        .bind(seat.map(i16::from))
        .bind(code.map(token_hash))
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(bin, json)| Self::decode_seat_replay(bin, json))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MatchRecord;
    #[tokio::test]
    #[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
    async fn revoking_shares_removes_only_dependent_favorites_and_all_four_views()
    -> anyhow::Result<()> {
        let store = Store::open(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
        let id = format!("{:032x}", rand::random::<u128>());
        let owner = store
            .register(format!("a{}", &id[..10]), "testpass".into())
            .await?;
        let partner = store
            .register(format!("p{}", &id[..10]), "testpass".into())
            .await?;
        let guest = store
            .register(format!("g{}", &id[..10]), "testpass".into())
            .await?;
        assert!(store.share(owner, &id, false).await.is_err());
        store
            .save_match(&MatchRecord {
                id: id.clone(),
                room: "010101".into(),
                players: [owner, partner, -2, -3],
                scores: [0; 4],
                hu_kind: 0,
                fan: 0,
                frames: Default::default(),
            })
            .await?;
        assert!(store.share(guest, &id, false).await.is_err());
        assert!(store.favorite(guest, &id, true, None).await.is_err());
        store.favorite(owner, &id, true, None).await?;
        let code = store.share(owner, &id, false).await?.unwrap();
        let independent = store.share(partner, &id, false).await?.unwrap();
        assert_ne!(code, independent);
        let shared = store.archive(guest, false, Some(&code)).await?;
        assert!(shared[0].shared && !shared[0].can_share);
        assert_eq!(store.archive(guest, false, None).await?.len(), 0);
        for seat in 0..4 {
            assert!(
                store
                    .read_archive(guest, &id, Some(seat), None)
                    .await?
                    .is_none()
            );
            assert!(
                store
                    .read_archive(guest, &id, Some(seat), Some(&code))
                    .await?
                    .is_some()
            );
        }
        store.favorite(guest, &id, true, Some(&code)).await?;
        assert!(store.read_archive(guest, &id, None, None).await?.is_some());
        assert_eq!(store.archive(guest, true, None).await?.len(), 1);
        store.share(owner, &id, true).await?;
        assert!(store.archive(guest, true, None).await?.is_empty());
        assert!(store.archive(guest, false, Some(&code)).await?.is_empty());
        assert!(
            store
                .read_archive(guest, &id, None, Some(&code))
                .await?
                .is_none()
        );
        assert!(store.archive(owner, true, None).await?[0].favorite);
        // 一人的撤销不影响另一位参赛者独立签发的分享。换码后，依赖旧码的收藏失效。
        store.favorite(guest, &id, true, Some(&independent)).await?;
        let fresh = store.share(partner, &id, false).await?.unwrap();
        assert_ne!(fresh, independent);
        assert!(store.archive(guest, true, None).await?.is_empty());
        assert!(
            store
                .read_archive(guest, &id, None, Some(&independent))
                .await?
                .is_none()
        );
        assert!(
            store
                .read_archive(guest, &id, None, Some(&fresh))
                .await?
                .is_some()
        );
        Ok(())
    }
}
