//! 从已提交的战绩计算个人统计，兼容没有整场编号和对局类型的旧记录。
use super::Store;
use serde::Serialize;
use sqlx::{Row, postgres::PgRow};

/// 一种玩法的单盘统计。汇总项不含 mode，比例均为 0 到 1。
#[derive(Debug, Serialize)]
pub struct HandStats {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<i16>,
    pub hands: i64,
    pub wins: i64,
    pub self_draws: i64,
    pub discard_wins: i64,
    pub rob_kong_wins: i64,
    pub draws: i64,
    pub dealt_in: i64,
    pub robbed_kongs: i64,
    pub false_hu: i64,
    pub total_score: i64,
    pub max_winning_fan: i32,
    pub average_winning_fan: f64,
    pub win_rate: f64,
    pub deal_in_rate: f64,
    pub self_draw_share: f64,
}

/// 全历史统计，整场胜率只统计打完规定盘数的比赛，并列第一计为第一名。
#[derive(Debug, Serialize)]
pub struct PlayerStats {
    pub overall: HandStats,
    pub by_mode: Vec<HandStats>,
    pub completed_series: i64,
    pub first_places: i64,
    pub series_win_rate: f64,
}

fn ratio(n: i64, total: i64) -> f64 {
    if total == 0 {
        0.0
    } else {
        n as f64 / total as f64
    }
}
fn hand_stats(row: &PgRow) -> Result<HandStats, sqlx::Error> {
    let hands = row.try_get("hands")?;
    let wins = row.try_get("wins")?;
    let self_draws = row.try_get("self_draws")?;
    let dealt_in = row.try_get("dealt_in")?;
    Ok(HandStats {
        mode: row.try_get("mode")?,
        hands,
        wins,
        self_draws,
        dealt_in,
        discard_wins: row.try_get("discard_wins")?,
        rob_kong_wins: row.try_get("rob_kong_wins")?,
        draws: row.try_get("draws")?,
        robbed_kongs: row.try_get("robbed_kongs")?,
        false_hu: row.try_get("false_hu")?,
        total_score: row.try_get("total_score")?,
        max_winning_fan: row.try_get("max_fan")?,
        average_winning_fan: ratio(row.try_get("fan_sum")?, wins),
        win_rate: ratio(wins, hands),
        deal_in_rate: ratio(dealt_in, hands),
        self_draw_share: ratio(self_draws, wins),
    })
}

impl Store {
    /// 同一查询读取总计、按玩法拆分和整场名次，不加载手牌或回放正文。
    pub async fn player_stats(&self, uid: i64) -> Result<PlayerStats, sqlx::Error> {
        // 本服点和时另外两家只付 8 分，放铳者额外支付番数。错和补偿分不能当作和牌。
        let rows=sqlx::query("WITH personal AS (
            SELECT COALESCE(mm.mode,CASE WHEN h.ranked THEN 5 WHEN h.hand IS NOT NULL THEN 1 ELSE 0 END)::smallint AS mode,
                   hu_kind,fan,score,(hu_kind BETWEEN 1 AND 3 AND score>0) AS won
              FROM matches JOIN match_seats USING(match_id)
              LEFT JOIN match_modes mm USING(match_id)
              LEFT JOIN competition_hands h USING(match_id)
              WHERE uid=$1 AND $1>0
        ), sections AS (
            SELECT mode, count(*) AS hands, count(*) FILTER(WHERE won) AS wins,
                count(*) FILTER(WHERE won AND hu_kind=1) AS self_draws,
                count(*) FILTER(WHERE won AND hu_kind=2) AS discard_wins,
                count(*) FILTER(WHERE won AND hu_kind=3) AS rob_kong_wins,
                count(*) FILTER(WHERE hu_kind=0) AS draws,
                count(*) FILTER(WHERE hu_kind=2 AND score < -8) AS dealt_in,
                count(*) FILTER(WHERE hu_kind=3 AND score < -8) AS robbed_kongs,
                count(*) FILTER(WHERE hu_kind=4 AND score<0) AS false_hu,
                COALESCE(sum(score),0) AS total_score,
                COALESCE(sum(fan) FILTER(WHERE won),0) AS fan_sum,
                COALESCE(max(fan) FILTER(WHERE won),0) AS max_fan
                FROM personal GROUP BY GROUPING SETS ((),(mode))
        ), competitions AS (
            SELECT count(*) AS completed,
                   count(*) FILTER(WHERE placement=1) AS first_places
              FROM competition_scores WHERE uid=$1 AND $1>0 AND standard_twelfths IS NOT NULL
        )
        SELECT * FROM sections CROSS JOIN competitions ORDER BY mode NULLS FIRST")
            .bind(uid).fetch_all(&self.pool).await?;
        let (total, sections) = rows.split_first().ok_or(sqlx::Error::RowNotFound)?;
        let completed_series = total.try_get("completed")?;
        let first_places = total.try_get("first_places")?;
        Ok(PlayerStats {
            overall: hand_stats(total)?,
            by_mode: sections.iter().map(hand_stats).collect::<Result<_, _>>()?,
            completed_series,
            first_places,
            series_win_rate: ratio(first_places, completed_series),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rates_remain_finite_with_no_hands_and_keep_fractions() {
        assert_eq!(ratio(0, 0), 0.0);
        assert_eq!(ratio(0, 1), 0.0);
        assert_eq!(ratio(1, 3), 1.0 / 3.0);
        assert_eq!(ratio(12, 1), 12.0);
    }
}
