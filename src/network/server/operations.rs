//! 需要登录的比赛服务与独立的 GM 复核接口。
use super::*;
use crate::storage::moderation::Decision;

fn private(data: impl serde::Serialize) -> Response {
    ([("Cache-Control", "private, no-store")], Json(data)).into_response()
}
fn invalid(e: StoreError) -> Response {
    match e {
        StoreError::InvalidRequest => {
            failure(StatusCode::BAD_REQUEST, "invalid or duplicate request")
        }
        _ => internal(e),
    }
}

#[derive(Deserialize)]
pub(super) struct Report {
    uid: i64,
    reason: String,
    match_id: Option<String>,
}
pub(super) async fn report(
    State(s): State<Server>,
    h: HeaderMap,
    Json(data): Json<Report>,
) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    match s
        .store
        .report(uid, data.uid, &data.reason, data.match_id.as_deref())
        .await
    {
        Ok(()) => private(json!({"ok":true})),
        Err(e) => invalid(e),
    }
}

pub(super) async fn rankings(State(s): State<Server>, h: HeaderMap) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    match s.store.rankings(uid).await {
        Ok(rows) => private(rows),
        Err(e) => internal(e),
    }
}
pub(super) async fn favorites(State(s): State<Server>, h: HeaderMap) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    match s.store.archive(uid, true, None).await {
        Ok(rows) => private(rows),
        Err(e) => internal(e),
    }
}
#[derive(Deserialize)]
pub(super) struct Save {
    match_id: String,
    favorite: bool,
    code: Option<String>,
}
pub(super) async fn favorite(
    State(s): State<Server>,
    h: HeaderMap,
    Json(data): Json<Save>,
) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    match s
        .store
        .favorite(uid, &data.match_id, data.favorite, data.code.as_deref())
        .await
    {
        Ok(()) => private(json!({"ok":true})),
        Err(e) => invalid(e),
    }
}
#[derive(Deserialize)]
pub(super) struct Share {
    match_id: String,
    #[serde(default)]
    revoke: bool,
}
pub(super) async fn share(
    State(s): State<Server>,
    h: HeaderMap,
    Json(data): Json<Share>,
) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    match s.store.share(uid, &data.match_id, data.revoke).await {
        Ok(code) => private(json!({"code":code})),
        Err(StoreError::InvalidRequest) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => internal(e),
    }
}
#[derive(Deserialize)]
pub(super) struct Access {
    code: String,
}
pub(super) async fn open_share(
    State(s): State<Server>,
    h: HeaderMap,
    Json(data): Json<Access>,
) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    match s.store.archive(uid, false, Some(&data.code)).await {
        Ok(mut rows) => match rows.pop() {
            Some(row) => private(row),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(e) => internal(e),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct ReviewFilter {
    #[serde(default)]
    after: i64,
    kind: Option<String>,
}
impl ReviewFilter {
    fn valid(&self) -> bool {
        self.after >= 0
            && matches!(
                self.kind.as_deref(),
                None | Some("report" | "same_ip" | "same_table" | "one_way" | "multi_login")
            )
    }
}
pub(super) async fn reviews(
    State(s): State<Server>,
    h: HeaderMap,
    Query(filter): Query<ReviewFilter>,
) -> Response {
    if !gm_allowed(&s, &h, &HashMap::new()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !filter.valid() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match s
        .store
        .review_queue(filter.after, filter.kind.as_deref())
        .await
    {
        Ok(data) => private(data),
        Err(e) => internal(e),
    }
}
pub(super) async fn decision(
    State(s): State<Server>,
    h: HeaderMap,
    Json(data): Json<Decision>,
) -> Response {
    if !gm_allowed(&s, &h, &HashMap::new()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match s.store.moderate(&data).await {
        Ok(()) => {
            if data.action == "ban"
                && let Some(p) = s.lobby.peer(data.uid).await
            {
                p.replace();
            }
            private(json!({"ok":true}))
        }
        Err(e) => invalid(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn review_filter_accepts_only_known_kinds_and_nonnegative_ids() {
        assert!(ReviewFilter::default().valid());
        assert!(
            ReviewFilter {
                after: 73,
                kind: Some("report".into())
            }
            .valid()
        );
        assert!(
            !ReviewFilter {
                after: -1,
                kind: None
            }
            .valid()
        );
        assert!(
            !ReviewFilter {
                after: 0,
                kind: Some("unknown".into())
            }
            .valid()
        );
    }
    #[test]
    fn explicit_save_and_numeric_report_target_are_required() {
        assert!(serde_json::from_str::<Save>(r#"{"match_id":"x"}"#).is_err());
        assert!(serde_json::from_str::<Report>(r#"{"uid":"3","reason":"x"}"#).is_err());
        assert!(serde_json::from_str::<Share>(r#"{"match_id":"x"}"#).is_ok());
        assert_eq!(
            private("secret").headers()["Cache-Control"],
            "private, no-store"
        );
    }
}
