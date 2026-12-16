//! 举报、风控复核和管理员操作。发现异常只写记录，只有 GM 显式决定时才封禁。
use super::{Store, StoreError};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub(crate) struct Decision {
    pub action: String,
    pub uid: i64,
    #[serde(default)]
    pub hours: i32,
    pub reason: String,
    pub review_id: Option<i64>,
}

fn valid_reason(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= 200 && !s.chars().any(char::is_control)
}
impl Store {
    pub(crate) async fn multi_login(&self, uid: i64) -> Result<(), sqlx::Error> {
        // 同一账号在连接抖动时可能多次替换，只保留每小时一条提示。
        sqlx::query("INSERT INTO reviews(kind,actor,target,context_id,detail)
            VALUES('multi_login',$1,$1,to_char(now() AT TIME ZONE 'UTC','YYYYMMDDHH24'),'新连接替换仍在线的同账号连接')
            ON CONFLICT DO NOTHING").bind(uid).execute(&self.pool).await?;
        Ok(())
    }

    pub(crate) async fn report(
        &self,
        uid: i64,
        target: i64,
        reason: &str,
        id: Option<&str>,
    ) -> Result<(), StoreError> {
        if uid == target || target <= 0 || !valid_reason(reason) {
            return Err(StoreError::InvalidRequest);
        }
        let context = if let Some(id) = id {
            let participants: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM match_seats WHERE match_id=$1 AND uid IN ($2,$3)",
            )
            .bind(id)
            .bind(uid)
            .bind(target)
            .fetch_one(&self.pool)
            .await?;
            if participants != 2 {
                return Err(StoreError::InvalidRequest);
            }
            Some(id)
        } else {
            None
        };
        let n = sqlx::query(
            "INSERT INTO reviews(kind,actor,target,context_id,detail)
            SELECT 'report',$1,$2,COALESCE($3,to_char(now() AT TIME ZONE 'UTC','YYYYMMDD')),$4
            WHERE EXISTS(SELECT 1 FROM accounts WHERE uid=$2) ON CONFLICT DO NOTHING",
        )
        .bind(uid)
        .bind(target)
        .bind(context)
        .bind(reason.trim())
        .execute(&self.pool)
        .await?
        .rows_affected();
        if n == 0 {
            return Err(StoreError::InvalidRequest);
        }
        Ok(())
    }

    pub(crate) async fn review_queue(
        &self,
        after: i64,
        kind: Option<&str>,
    ) -> Result<Value, sqlx::Error> {
        let mut reviews: Vec<Value> = sqlx::query_scalar(
            "SELECT to_jsonb(q) FROM (
            SELECT r.*,a.name AS actor_name,t.name AS target_name FROM reviews r
            JOIN accounts a ON a.uid=r.actor JOIN accounts t ON t.uid=r.target
            WHERE resolved_at IS NULL AND r.id>$1 AND ($2::text IS NULL OR r.kind=$2)
            ORDER BY r.id LIMIT 101) q",
        )
        .bind(after)
        .bind(kind)
        .fetch_all(&self.pool)
        .await?;
        let more = reviews.len() > 100;
        reviews.truncate(100);
        let bans: Vec<Value> = sqlx::query_scalar(
            "SELECT to_jsonb(q) FROM (
            SELECT uid,name,until_at,reason FROM bans JOIN accounts USING(uid)
            WHERE until_at>now() ORDER BY until_at DESC LIMIT 100) q",
        )
        .fetch_all(&self.pool)
        .await?;
        let history: Vec<Value> = sqlx::query_scalar(
            "SELECT to_jsonb(q) FROM (
            SELECT * FROM gm_actions ORDER BY id DESC LIMIT 50) q",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(json!({"reviews":reviews,"more":more,"bans":bans,"history":history}))
    }

    pub(crate) async fn moderate(&self, d: &Decision) -> Result<(), StoreError> {
        if d.uid <= 0
            || !valid_reason(&d.reason)
            || !matches!(d.action.as_str(), "ban" | "unban" | "dismiss")
            || (d.action == "ban" && !(1..=87600).contains(&d.hours))
            || (d.action == "dismiss" && d.review_id.is_none())
            || (d.action == "unban" && d.review_id.is_some())
        {
            return Err(StoreError::InvalidRequest);
        }
        let mut tx = self.pool.begin().await?;
        if sqlx::query("SELECT uid FROM accounts WHERE uid=$1 FOR UPDATE")
            .bind(d.uid)
            .fetch_optional(&mut *tx)
            .await?
            .is_none()
        {
            return Err(StoreError::InvalidRequest);
        }
        if let Some(id) = d.review_id {
            let n=sqlx::query("UPDATE reviews SET resolution=$1,resolved_at=now()
                WHERE id=$2 AND resolved_at IS NULL AND (target=$3 OR (kind NOT IN ('report') AND actor=$3))")
                .bind(&d.action).bind(id).bind(d.uid).execute(&mut *tx).await?.rows_affected();
            if n != 1 {
                return Err(StoreError::InvalidRequest);
            }
        }
        if d.action == "ban" {
            sqlx::query(
                "INSERT INTO bans(uid,until_at,reason) VALUES($1,now()+make_interval(hours=>$2),$3)
                ON CONFLICT(uid) DO UPDATE SET until_at=excluded.until_at,reason=excluded.reason",
            )
            .bind(d.uid)
            .bind(d.hours)
            .bind(d.reason.trim())
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM sessions WHERE uid=$1")
                .bind(d.uid)
                .execute(&mut *tx)
                .await?;
        } else if d.action == "unban"
            && sqlx::query("DELETE FROM bans WHERE uid=$1")
                .bind(d.uid)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                != 1
        {
            return Err(StoreError::InvalidRequest);
        }
        sqlx::query("INSERT INTO gm_actions(target,kind,reason,review_id) VALUES($1,$2,$3,$4)")
            .bind(d.uid)
            .bind(&d.action)
            .bind(d.reason.trim())
            .bind(d.review_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        tracing::info!(user_id=d.uid,action=%d.action,review_id=d.review_id,"GM decision committed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reason_length_is_in_characters_not_bytes() {
        assert!(valid_reason(&"牌".repeat(200)));
        for s in ["  ", "非法\r内容", &"字".repeat(201)] {
            assert!(!valid_reason(s));
        }
    }
    #[tokio::test]
    #[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
    async fn moderation_requires_explicit_review_and_unban_does_not_restore_token()
    -> anyhow::Result<()> {
        let store = Store::open(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
        let name = format!("b{:x}", rand::random::<u32>());
        let target = store.register(name.clone(), "testpass".into()).await?;
        let actor = store
            .register(format!("{name}_a"), "testpass".into())
            .await?;
        let login = || store.login(name.clone(), "testpass".into());
        let (_, token) = login().await?;
        store.multi_login(target).await?;
        assert!(store.report(actor, actor, "abuse", None).await.is_err());
        assert!(
            store
                .report(actor, target, "abuse", Some("unknown"))
                .await
                .is_err()
        );
        store.report(actor, target, "abuse", None).await?;
        assert!(
            store
                .report(actor, target, "duplicate", None)
                .await
                .is_err()
        );
        let id: i64 =
            sqlx::query_scalar("SELECT id FROM reviews WHERE target=$1 AND kind='report'")
                .bind(target)
                .fetch_one(&store.pool)
                .await?;
        let page = store.review_queue(id - 1, Some("report")).await?;
        assert_eq!(page["reviews"][0]["id"], id);
        assert!(
            store.review_queue(id, Some("report")).await?["reviews"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["id"] != id && r["kind"] == "report")
        );
        let mut decision = Decision {
            action: "ban".into(),
            uid: actor,
            reason: "reviewed".into(),
            hours: 24,
            review_id: Some(id),
        };
        assert!(store.moderate(&decision).await.is_err());
        assert_eq!(store.resolve(&token).await?.0, target);
        decision.uid = target;
        let (claimed, _, guard) = store.claim_session(&token).await?;
        assert_eq!(claimed, target);
        {
            let ban = store.moderate(&decision);
            tokio::pin!(ban);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), &mut ban)
                    .await
                    .is_err()
            );
            drop(guard);
            ban.await?;
        }
        assert!(store.resolve(&token).await.is_err());
        assert!(matches!(
            store.claim_session(&token).await,
            Err(StoreError::Auth)
        ));
        assert!(matches!(login().await, Err(StoreError::Banned)));
        assert!(store.moderate(&decision).await.is_err());
        assert!(store.review_queue(0, None).await?["bans"].is_array());
        decision.action = "unban".into();
        decision.review_id = None;
        store.moderate(&decision).await?;
        assert!(store.resolve(&token).await.is_err());
        assert_eq!(login().await?.0, target);
        Ok(())
    }
}
