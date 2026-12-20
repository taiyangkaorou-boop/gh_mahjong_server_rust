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
    /// 读取增量维护的个人汇总表，仅访问最多 6 条玩法记录与 1 条整场记录。
    pub async fn player_stats(&self, uid: i64) -> Result<PlayerStats, sqlx::Error> {
        let rows = sqlx::query(
            "WITH personal AS (
                SELECT mode, hands, wins, self_draws, discard_wins, rob_kong_wins,
                       draws, dealt_in, robbed_kongs, false_hu, total_score, fan_sum, max_fan
                  FROM player_mode_stats
                 WHERE uid = $1 AND $1 > 0
            ), sections AS (
                SELECT mode,
                       COALESCE(sum(hands), 0)::bigint AS hands,
                       COALESCE(sum(wins), 0)::bigint AS wins,
                       COALESCE(sum(self_draws), 0)::bigint AS self_draws,
                       COALESCE(sum(discard_wins), 0)::bigint AS discard_wins,
                       COALESCE(sum(rob_kong_wins), 0)::bigint AS rob_kong_wins,
                       COALESCE(sum(draws), 0)::bigint AS draws,
                       COALESCE(sum(dealt_in), 0)::bigint AS dealt_in,
                       COALESCE(sum(robbed_kongs), 0)::bigint AS robbed_kongs,
                       COALESCE(sum(false_hu), 0)::bigint AS false_hu,
                       COALESCE(sum(total_score), 0)::bigint AS total_score,
                       COALESCE(sum(fan_sum), 0)::bigint AS fan_sum,
                       COALESCE(max(max_fan), 0)::integer AS max_fan
                  FROM personal
                 GROUP BY GROUPING SETS ((), (mode))
            ), competitions AS (
                SELECT COALESCE((SELECT completed_series FROM player_series_stats WHERE uid = $1 AND $1 > 0), 0)::bigint AS completed,
                       COALESCE((SELECT first_places FROM player_series_stats WHERE uid = $1 AND $1 > 0), 0)::bigint AS first_places
            )
            SELECT * FROM sections CROSS JOIN competitions ORDER BY mode NULLS FIRST",
        )
        .bind(uid)
        .fetch_all(&self.pool)
        .await?;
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
