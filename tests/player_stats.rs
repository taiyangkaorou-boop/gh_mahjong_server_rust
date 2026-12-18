use anyhow::Result;
use gh_mahjong_server_rust::{
    proto::MatchMode,
    storage::{MatchRecord, ReplayFrame, Store},
};

#[tokio::test]
#[ignore = "requires GBMJ_TEST_DATABASE_URL pointing to an isolated PostgreSQL database"]
async fn player_statistics_use_full_history_and_split_discard_kong_and_false_hu() -> Result<()> {
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let store = Store::open(&url).await?;
    let uid = store
        .register(
            format!("ps{:08x}", rand::random::<u32>()),
            "sample-pass".into(),
        )
        .await?;
    let pool = sqlx::PgPool::connect(&url).await?;
    let empty = store.player_stats(uid).await?;
    assert!(empty.by_mode.is_empty());
    assert_eq!(empty.overall.hands, 0);
    assert_eq!(
        (empty.overall.win_rate, empty.overall.average_winning_fan),
        (0.0, 0.0)
    );
    let hands = [
        (1, 8, [48, -16, -16, -16]),
        (2, 12, [36, -20, -8, -8]),
        (3, 10, [34, -18, -8, -8]),
        (2, 10, [-18, 34, -8, -8]),
        (2, 8, [-8, -16, 32, -8]),
        (3, 14, [-22, 38, -8, -8]),
        (4, 0, [-30, 10, 10, 10]),
        (4, 0, [10, -30, 10, 10]),
        (1, 10, [-18, 54, -18, -18]),
    ];
    for n in 0..109 {
        let (hu_kind, fan, scores) = hands.get(n).copied().unwrap_or((0, 0, [0; 4]));
        let record = MatchRecord {
            id: format!("{:032x}", rand::random::<u128>()),
            room: "000789".into(),
            players: [uid, -1, -2, -3],
            scores,
            hu_kind,
            fan,
            frames: std::array::from_fn(|_| {
                vec![ReplayFrame {
                    at_ms: 0,
                    envelope: vec![16, 82],
                    private_tile: None,
                }]
            }),
        };
        store.save_match(&record).await?;
        let mode = if n < 9 {
            MatchMode::Mixed
        } else {
            MatchMode::Practice
        };
        sqlx::query("INSERT INTO match_modes(match_id,mode) VALUES($1,$2)")
            .bind(&record.id)
            .bind(mode as i16)
            .execute(&pool)
            .await?;
        if n == 0 {
            store.save_match(&record).await?;
        }
    }
    assert_eq!(store.history(uid).await?.len(), 100);
    let stats = store.player_stats(uid).await?;
    let all = stats.overall;
    assert_eq!((all.hands, all.wins, all.draws), (109, 3, 100));
    assert_eq!(
        (all.self_draws, all.discard_wins, all.rob_kong_wins),
        (1, 1, 1)
    );
    assert_eq!((all.dealt_in, all.robbed_kongs, all.false_hu), (1, 1, 1));
    assert_eq!((all.average_winning_fan, all.max_winning_fan), (10.0, 12));
    assert_eq!(all.total_score, 32);
    assert_eq!(all.win_rate, 3.0 / 109.0);
    assert_eq!(all.deal_in_rate, 1.0 / 109.0);
    assert_eq!(all.self_draw_share, 1.0 / 3.0);
    assert_eq!(stats.by_mode.len(), 2);
    assert_eq!(stats.by_mode[0].mode, Some(MatchMode::Practice as i16));
    assert_eq!(stats.by_mode[0].draws, 100);
    assert_eq!(stats.by_mode[1].hands, 9);
    assert_eq!(stats.by_mode[1].win_rate, 1.0 / 3.0);
    assert_eq!(stats.completed_series, 0);
    assert_eq!(stats.series_win_rate, 0.0);
    Ok(())
}
