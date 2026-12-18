//! 只返回本人参加的整场历史。牌桌阵容与累计分按最后一盘门风排序。
use super::Store;
use serde::Serialize;
use sqlx::Row;

/// 最近一盘正式入库后的比赛摘要。中途解散的比赛没有最终标准分。
#[derive(Serialize)]
pub struct SeriesSummary {
    pub series_id: String,
    pub room_id: String,
    pub ranked: bool,
    pub total_hands: i16,
    pub completed_hands: i16,
    pub finished: bool,
    pub dissolved: bool,
    pub players: Vec<i64>,
    pub totals: Vec<i32>,
    pub ranks: Vec<i16>,
    pub table_points_x12: Option<Vec<i32>>,
}

/// 单盘身份与本盘门风顺序下的成绩，seat 为查询者的位置。
#[derive(Serialize)]
pub struct SeriesHand {
    pub hand_no: i16,
    pub match_id: String,
    pub seat: i16,
    pub players: Vec<i64>,
    pub scores: Vec<i32>,
}

/// 一场比赛的全部已结算盘。
#[derive(Serialize)]
pub struct SeriesDetail {
    #[serde(flatten)]
    pub summary: SeriesSummary,
    pub hands: Vec<SeriesHand>,
}

impl Store {
    async fn summaries(
        &self,
        uid: i64,
        id: Option<&str>,
    ) -> Result<Vec<SeriesSummary>, sqlx::Error> {
        let rows=sqlx::query(
            "WITH latest AS (
                SELECT DISTINCT ON (h.competition_id) h.*,m.room_id,m.finished_at
                FROM match_seats s JOIN competition_hands h USING(match_id) JOIN matches m USING(match_id)
                WHERE s.uid=$1 AND $1>0 AND ($2::text IS NULL OR h.competition_id=$2)
                ORDER BY h.competition_id,h.hand DESC
            ) SELECT h.*,d.competition_id IS NOT NULL AS dissolved,COALESCE(f.total_hands,16::smallint) AS total_hands,
                 a.players,a.totals,a.ranks,a.points
              FROM latest h LEFT JOIN competition_dissolutions d USING(competition_id)
              LEFT JOIN competition_formats f USING(competition_id)
              CROSS JOIN LATERAL (
                SELECT array_agg(s.uid ORDER BY s.seat) AS players,
                       array_agg(c.total ORDER BY s.seat) AS totals,
                       array_agg(c.placement ORDER BY s.seat) AS ranks,
                       array_agg(c.standard_twelfths ORDER BY s.seat)
                           FILTER(WHERE c.standard_twelfths IS NOT NULL) AS points
                FROM competition_scores c JOIN match_seats s USING(match_id,uid)
                WHERE c.match_id=h.match_id
              ) a ORDER BY h.finished_at DESC,h.match_id LIMIT 100"
        ).bind(uid).bind(id).fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|r| {
                let table_points_x12: Option<Vec<i32>> = r.try_get("points")?;
                Ok(SeriesSummary {
                    series_id: r.try_get("competition_id")?,
                    room_id: r.try_get("room_id")?,
                    ranked: r.try_get("ranked")?,
                    total_hands: r.try_get("total_hands")?,
                    completed_hands: r.try_get("hand")?,
                    finished: table_points_x12.is_some(),
                    dissolved: r.try_get("dissolved")?,
                    players: r.try_get("players")?,
                    totals: r.try_get("totals")?,
                    ranks: r.try_get("ranks")?,
                    table_points_x12,
                })
            })
            .collect()
    }

    /// 最近一百场，已解散比赛保留已归档的盘。
    pub async fn series_history(&self, uid: i64) -> Result<Vec<SeriesSummary>, sqlx::Error> {
        self.summaries(uid, None).await
    }

    /// 按编号取本人参赛的历史，独立于最近一百场的列表上限。
    pub async fn series_detail(
        &self,
        uid: i64,
        id: &str,
    ) -> Result<Option<SeriesDetail>, sqlx::Error> {
        let Some(summary) = self.summaries(uid, Some(id)).await?.pop() else {
            return Ok(None);
        };
        let rows=sqlx::query(
            "SELECT h.hand,h.match_id,p.seat,array_agg(s.uid ORDER BY s.seat) AS players,
                  array_agg(s.score ORDER BY s.seat) AS scores
                FROM competition_hands h JOIN match_seats p USING(match_id) JOIN match_seats s USING(match_id)
                WHERE h.competition_id=$1 AND p.uid=$2 AND h.hand<=$3
                GROUP BY h.hand,h.match_id,p.seat ORDER BY h.hand"
        ).bind(id).bind(uid).bind(summary.completed_hands).fetch_all(&self.pool).await?;
        let hands = rows
            .into_iter()
            .map(|r| {
                Ok(SeriesHand {
                    hand_no: r.try_get("hand")?,
                    match_id: r.try_get("match_id")?,
                    seat: r.try_get("seat")?,
                    players: r.try_get("players")?,
                    scores: r.try_get("scores")?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        Ok(Some(SeriesDetail { summary, hands }))
    }
}
