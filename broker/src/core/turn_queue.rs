use crate::core::model::{new_turn_id, BrokerError, Result, Turn, TurnMode, TurnStatus};
use crate::core::store::BrokerStore;
use chrono::Utc;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct TurnQueueManager {
    store: BrokerStore,
    max_queued_turns: usize,
    queues: Arc<Mutex<HashMap<String, VecDeque<Turn>>>>,
}

impl TurnQueueManager {
    pub fn new(store: BrokerStore, max_queued_turns: usize) -> Self {
        Self {
            store,
            max_queued_turns,
            queues: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn enqueue(&self, session_id: &str, mode: TurnMode, prompt: String) -> Result<Turn> {
        let turn = Turn {
            turn_id: new_turn_id(),
            session_id: session_id.to_string(),
            mode,
            prompt,
            status: TurnStatus::Queued,
            exit_code: None,
            started_at: None,
            finished_at: None,
            created_at: Utc::now(),
        };
        let mut map = self.queues.lock().unwrap();
        let queue = map.entry(session_id.to_string()).or_default();
        if queue.len() >= self.max_queued_turns {
            return Err(BrokerError::CapacityExceeded(format!(
                "session {session_id} turn queue full (max {})",
                self.max_queued_turns
            )));
        }
        self.store.insert_turn(&turn)?;
        match mode {
            TurnMode::Queue => queue.push_back(turn.clone()),
            TurnMode::Steer | TurnMode::Interrupt => queue.push_front(turn.clone()),
        }
        Ok(turn)
    }

    pub fn pop_next(&self, session_id: &str) -> Option<Turn> {
        let mut map = self.queues.lock().unwrap();
        map.get_mut(session_id).and_then(|q| q.pop_front())
    }

    pub fn queued_len(&self, session_id: &str) -> usize {
        self.queues
            .lock()
            .unwrap()
            .get(session_id)
            .map(|q| q.len())
            .unwrap_or(0)
    }

    pub fn clear_queue(&self, session_id: &str) -> Result<usize> {
        let drained: Vec<Turn> = {
            let mut map = self.queues.lock().unwrap();
            map.remove(session_id)
                .map(|q| q.into_iter().collect())
                .unwrap_or_default()
        };
        let count = drained.len();
        for t in drained {
            self.store
                .update_turn_status(&t.turn_id, TurnStatus::Cancelled, None)?;
        }
        Ok(count)
    }
}
