//! 管理面板只记录有限条脱敏事件，错误正文保留在受控的本地日志。
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

const LIMIT: usize = 40;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IncidentKind {
    Checkpoint,
    Settlement,
    Queue,
    RoomTimer,
    Rule,
    StorageProbe,
}

#[derive(Clone, Serialize)]
pub(crate) struct Incident {
    at_ms: u64,
    kind: IncidentKind,
    room_id: Option<String>,
    match_id: Option<String>,
}

/// 只在发生错误或管理员查询时获取短时锁。
#[derive(Default, Clone)]
pub(crate) struct Incidents(Arc<Mutex<VecDeque<Incident>>>);
impl Incidents {
    pub fn push(&self, kind: IncidentKind, room: Option<&str>, hand: Option<&str>) {
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut queue = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if queue.len() == LIMIT {
            queue.pop_back();
        }
        queue.push_front(Incident {
            at_ms,
            kind,
            room_id: room.map(str::to_owned),
            match_id: hand.map(str::to_owned),
        });
    }
    pub fn recent(&self) -> Vec<Incident> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn operations_log_is_bounded_shared_and_newest_first() {
        let events = Incidents::default();
        let source = events.clone();
        for id in 0..=LIMIT {
            source.push(IncidentKind::Checkpoint, Some(&id.to_string()), None);
        }
        let snapshot = events.recent();
        assert_eq!(snapshot.len(), LIMIT);
        assert_eq!(snapshot[0].room_id.as_ref().unwrap(), &LIMIT.to_string());
        assert_eq!(snapshot.last().unwrap().room_id.as_deref(), Some("1"));
        assert!(snapshot.iter().all(|e| e.match_id.is_none()));
    }
}
