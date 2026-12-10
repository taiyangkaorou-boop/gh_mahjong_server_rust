use anyhow::Result;
use gh_mahjong_server_rust::storage::{MatchRecord, ReplayFrame, Store, StoreError};

#[tokio::test]
#[ignore = "requires GBMJ_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn historical_seat_views_are_visible_to_participants_only_after_commit() -> Result<()> {
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let store = Store::open(&url).await?;
    let id = format!("{:032x}", rand::random::<u128>());
    let uid = store
        .register(format!("p{}", &id[..12]), "sample-pass".into())
        .await?;
    let writer = sqlx::PgPool::connect(&url).await?;
    let mut tx = writer.begin().await?;
    sqlx::query("INSERT INTO matches(match_id,room_id,hu_kind,fan) VALUES($1,'000321',0,0)")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    for (seat, player) in [-1, -2, uid, -3].into_iter().enumerate() {
        // 直接写入旧 JSON 格式，覆盖没有 private_tile 的历史记录。
        let replay = serde_json::json!([{ "at_ms": 0, "envelope": [16,82,34,2,8,seat] }]);
        sqlx::query(
            "INSERT INTO match_seats(match_id,uid,seat,score,replay) VALUES($1,$2,$3,0,$4)",
        )
        .bind(&id)
        .bind(player)
        .bind(seat as i16)
        .bind(replay)
        .execute(&mut *tx)
        .await?;
    }
    assert!(store.replay_for_seat(uid, &id, Some(3)).await?.is_none());
    tx.commit().await?;
    let frames = store.replay_for_seat(uid, &id, Some(3)).await?.unwrap();
    assert_eq!(frames[0].envelope.last(), Some(&3));
    assert_eq!(frames[0].private_tile, None);
    assert_eq!(
        store.replay(uid, &id).await?.unwrap()[0].envelope.last(),
        Some(&2)
    );
    assert!(store.replay_for_seat(0, &id, Some(3)).await?.is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires GBMJ_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn token_rotation_and_atomic_idempotent_match_writes() -> Result<()> {
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let store = Store::open(&url).await?;
    let name = format!("db{:08x}", rand::random::<u32>());
    let pass = "sample-pass".to_owned();
    let uid = store.register(name.clone(), pass.clone()).await?;
    assert!(matches!(
        store.register(name.clone(), pass.clone()).await,
        Err(StoreError::Duplicate)
    ));
    let (_, first) = store.login(name.clone(), pass.clone()).await?;
    let (_, second) = store.login(name, pass).await?;
    assert!(matches!(store.resolve(&first).await, Err(StoreError::Auth)));
    assert_eq!(store.resolve(&second).await?.0, uid);
    let mut m = MatchRecord {
        id: format!("{:032x}", rand::random::<u128>()),
        room: "000123".into(),
        players: [uid, uid, -2, -3],
        scores: [0; 4],
        hu_kind: 0,
        fan: 0,
        frames: std::array::from_fn(|seat| {
            vec![ReplayFrame {
                at_ms: 0,
                envelope: vec![16, 82],
                private_tile: (seat == 1).then_some(0x19),
            }]
        }),
    };
    // 第二个座位违反唯一约束，前面的对局及第一条座位记录必须一起回滚。
    assert!(store.save_match(&m).await.is_err());
    assert!(store.history(uid).await?.is_empty());
    assert!(store.replay_for_seat(uid, &m.id, Some(1)).await?.is_none());
    m.players[1] = -1;
    store.save_match(&m).await?;
    store.save_match(&m).await?;
    let reopened = Store::open(&url).await?;
    assert_eq!(reopened.history(uid).await?.len(), 1);
    assert_eq!(
        reopened.replay(uid, &m.id).await?.unwrap()[0].envelope,
        [16, 82]
    );
    let other = reopened
        .replay_for_seat(uid, &m.id, Some(1))
        .await?
        .unwrap();
    assert_eq!(other[0].private_tile, Some(0x19));
    assert!(
        reopened.replay(uid, &m.id).await?.unwrap()[0]
            .private_tile
            .is_none()
    );
    Ok(())
}
