use anyhow::Result;
use gh_mahjong_server_rust::storage::{MatchRecord, ReplayFrame, Store, StoreError};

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
        frames: std::array::from_fn(|_| {
            vec![ReplayFrame {
                at_ms: 0,
                envelope: vec![16, 82],
            }]
        }),
    };
    // 第二个座位违反唯一约束，前面的对局及第一条座位记录必须一起回滚。
    assert!(store.save_match(&m).await.is_err());
    assert!(store.history(uid).await?.is_empty());
    m.players[1] = -1;
    store.save_match(&m).await?;
    store.save_match(&m).await?;
    let reopened = Store::open(&url).await?;
    assert_eq!(reopened.history(uid).await?.len(), 1);
    assert_eq!(
        reopened.replay(uid, &m.id).await?.unwrap()[0].envelope,
        [16, 82]
    );
    Ok(())
}
