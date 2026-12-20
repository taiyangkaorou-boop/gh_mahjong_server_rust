//! 只在四人排位打完最后一盘时记账。段位从积分推导，避免分别更新产生分歧。
use super::Store;
use serde::Serialize;
use sqlx::{PgConnection, Row};

const INITIAL: i32 = 1500;

/// 个人段位，最低为青铜，最高为大师。
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Bronze,
    Silver,
    Gold,
    Platinum,
    Diamond,
    Master,
}

impl From<i32> for Tier {
    fn from(rating: i32) -> Self {
        match rating {
            ..=1499 => Self::Bronze,
            1500..=1649 => Self::Silver,
            1650..=1799 => Self::Gold,
            1800..=1999 => Self::Platinum,
            2000..=2199 => Self::Diamond,
            _ => Self::Master,
        }
    }
}

/// 一场排位的积分变动，可按 series_id 关联牌谱。
#[derive(Debug, Serialize)]
pub struct RatingChange {
    pub series_id: String,
    pub place: i16,
    pub before: i32,
    pub delta: i32,
    pub after: i32,
}

/// 本人当前积分和最近二十场排位记录。
#[derive(Debug, Serialize)]
pub struct Rating {
    pub rating: i32,
    pub tier: Tier,
    pub rated_series: i64,
    pub recent: Vec<RatingChange>,
}

impl Store {
    /// 排位匹配仅需当前积分，走主键直查。
    pub async fn current_rating(&self, uid: i64) -> Result<i32, sqlx::Error> {
        if uid <= 0 {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(
            sqlx::query_scalar::<_, i32>("SELECT rating FROM player_ratings WHERE uid=$1")
                .bind(uid)
                .fetch_optional(&self.pool)
                .await?
                .unwrap_or(INITIAL),
        )
    }

    /// 以触发器维护的汇总表读取个人当前积分和最近二十场排位变动。
    pub async fn rating(&self, uid: i64) -> Result<Rating, sqlx::Error> {
        let mut conn = self.pool.acquire().await?;
        rating_on(&mut conn, uid).await
    }
}

async fn rating_on(db: &mut PgConnection, uid: i64) -> Result<Rating, sqlx::Error> {
    if uid <= 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    let summary: Option<(i32, i64)> =
        sqlx::query_as("SELECT rating, rated_series FROM player_ratings WHERE uid=$1")
            .bind(uid)
            .fetch_optional(&mut *db)
            .await?;
    let (rating, rated_series) = summary.unwrap_or((INITIAL, 0));
    let rows = sqlx::query(
        "SELECT competition_id, placement, delta
           FROM player_rating_events
          WHERE uid=$1
          ORDER BY finished_at DESC, match_id DESC
          LIMIT 20",
    )
    .bind(uid)
    .fetch_all(&mut *db)
    .await?;
    let mut recent = Vec::with_capacity(rows.len());
    let mut after = rating;
    for row in rows {
        let delta: i32 = row.try_get("delta")?;
        let before = after
            .checked_sub(delta)
            .ok_or_else(super::journal::conflict)?;
        recent.push(RatingChange {
            series_id: row.try_get("competition_id")?,
            place: row.try_get("placement")?,
            before,
            delta,
            after,
        });
        after = before;
    }
    Ok(Rating {
        rating,
        tier: rating.into(),
        rated_series,
        recent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_boundaries_are_inclusive_and_separate_from_official_levels() {
        for (points, tier) in [
            (1499, Tier::Bronze),
            (1500, Tier::Silver),
            (1649, Tier::Silver),
            (1650, Tier::Gold),
            (1799, Tier::Gold),
            (1800, Tier::Platinum),
            (1999, Tier::Platinum),
            (2000, Tier::Diamond),
            (2199, Tier::Diamond),
            (2200, Tier::Master),
        ] {
            assert_eq!(Tier::from(points), tier);
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
    async fn chronological_ratings_keep_twenty_changes_but_count_all_complete_ranked_series()
    -> anyhow::Result<()> {
        let store = Store::open(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
        let mut tx = store.pool.begin().await?;
        let prefix = format!("rate{:012x}", rand::random::<u64>() >> 16);
        let mut players = Vec::new();
        for n in 0..4 {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO accounts(name,pass_hash) VALUES ($1,'!') RETURNING uid",
            )
            .bind(format!("{prefix}{n}"))
            .fetch_one(&mut *tx)
            .await?;
            players.push(id);
        }
        // 21 场有效，额外构造缺盘、好友赛与解散标记三种无效来源。测试事务最后回滚。
        sqlx::query(
            "WITH hands AS (
                SELECT g,n,$1::text||'-'||g AS series,$1::text||'-'||g||'-'||n AS id
                  FROM generate_series(1,24) g CROSS JOIN generate_series(1,16) n
                 WHERE g<>22 OR n=16
            ), records AS (
                INSERT INTO matches(match_id,room_id,finished_at,hu_kind,fan)
                  SELECT id,'123456',now()+g*interval '1 minute'+n*interval '1 second',0,0 FROM hands
                  RETURNING match_id
            )
            INSERT INTO competition_hands(match_id,competition_id,hand,ranked)
              SELECT h.id,h.series,h.n,h.g<>23 FROM hands h JOIN records r ON r.match_id=h.id"
        ).bind(&prefix).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO competition_scores(match_id,uid,total,placement,standard_twelfths)
             SELECT match_id,p.uid,(ARRAY[30,10,-10,-30])[p.n],p.n,(ARRAY[48,24,12,0])[p.n]
               FROM competition_hands CROSS JOIN unnest($2::bigint[]) WITH ORDINALITY AS p(uid,n)
              WHERE competition_id LIKE $1||'-%' AND hand=16",
        )
        .bind(&prefix)
        .bind(&players)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO competition_dissolutions(competition_id) VALUES($1)")
            .bind(format!("{prefix}-24"))
            .execute(&mut *tx)
            .await?;
        let mut total = 0;
        for (&uid, delta) in players.iter().zip([24, 8, -8, -24]) {
            let report = rating_on(&mut tx, uid).await?;
            assert_eq!((report.rated_series, report.recent.len()), (21, 20));
            assert_eq!(report.recent[0].series_id, format!("{prefix}-21"));
            assert_eq!(report.recent[19].before, INITIAL + delta);
            assert!(
                report
                    .recent
                    .iter()
                    .all(|v| v.delta == delta && v.before + delta == v.after)
            );
            assert_eq!(report.rating, INITIAL + delta * 21);
            total += report.rating;
        }
        assert_eq!(total, INITIAL * 4);
        assert!(rating_on(&mut tx, -1).await.is_err());
        tx.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
    async fn summary_tables_backfill_matches_live_triggers() -> anyhow::Result<()> {
        let store = Store::open(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
        let mut tx = store.pool.begin().await?;
        let prefix = format!("bf{:012x}", rand::random::<u64>() >> 16);
        let mut players = Vec::new();
        for n in 0..4 {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO accounts(name,pass_hash) VALUES ($1,'!') RETURNING uid",
            )
            .bind(format!("{prefix}{n}"))
            .fetch_one(&mut *tx)
            .await?;
            players.push(id);
        }
        // Build a complete 16-hand ranked series and verify live trigger output.
        for hand in 1..=16 {
            let mid = format!("{prefix}-h{hand}");
            sqlx::query(
                "INSERT INTO matches(match_id,room_id,hu_kind,fan) VALUES($1,'000001',1,8)",
            )
            .bind(&mid)
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO competition_hands(match_id,competition_id,hand,ranked) VALUES($1,$2,$3,TRUE)")
                .bind(&mid)
                .bind(format!("{prefix}-s1"))
                .bind(hand)
                .execute(&mut *tx)
                .await?;
            for (seat, (&uid, &score)) in players.iter().zip([24, -8, -8, -8].iter()).enumerate() {
                sqlx::query("INSERT INTO match_seats(match_id,uid,seat,score,replay) VALUES($1,$2,$3,$4,'[]'::jsonb)")
                    .bind(&mid)
                    .bind(uid)
                    .bind(seat as i16)
                    .bind(score)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("INSERT INTO competition_scores(match_id,uid,total,placement,standard_twelfths) VALUES($1,$2,$3,$4,$5)")
                    .bind(&mid)
                    .bind(uid)
                    .bind(score * hand)
                    .bind(if seat == 0 { 1i16 } else { 2i16 })
                    .bind((hand == 16).then_some(if seat == 0 { 48i32 } else { 12i32 }))
                    .execute(&mut *tx)
                    .await?;
            }
        }
        let live = rating_on(&mut tx, players[0]).await?;
        assert_eq!((live.rating, live.rated_series), (1524, 1));
        tx.rollback().await?;
        assert_eq!(
            store.current_rating(players[0]).await.unwrap_or(INITIAL),
            INITIAL
        );
        Ok(())
    }
}
