pub mod env;
pub mod governance;
pub mod model;
pub mod store;
pub mod turn_queue;
pub mod workspace;

use crate::core::governance::GovernanceBroker;
use crate::core::model::{BrokerConfig, Result};
use crate::core::store::BrokerStore;
use crate::core::turn_queue::TurnQueueManager;
use crate::core::workspace::WorkspaceManager;
use std::fs;
use std::path::Path;

#[derive(Clone)]
pub struct BrokerCore {
    pub config: BrokerConfig,
    pub store: BrokerStore,
    pub workspaces: WorkspaceManager,
    pub turns: TurnQueueManager,
    pub governance: GovernanceBroker,
}

impl BrokerCore {
    pub fn open(state_dir: &Path) -> Result<Self> {
        let config = Self::load_config(state_dir)?;
        let policy = GovernanceBroker::load_policy(state_dir)?;
        let store = BrokerStore::open(state_dir, config.max_log_bytes)?;
        let workspaces =
            WorkspaceManager::new(store.clone(), config.allowed_workspace_roots.clone());
        let turns = TurnQueueManager::new(store.clone(), config.max_queued_turns);
        let governance =
            GovernanceBroker::new(store.clone(), policy, config.on_approval_hook.clone());
        Ok(Self {
            config,
            store,
            workspaces,
            turns,
            governance,
        })
    }

    pub fn load_config(state_dir: &Path) -> Result<BrokerConfig> {
        let path = state_dir.join("config.json");
        if !path.exists() {
            return Ok(BrokerConfig::default());
        }
        let raw = fs::read_to_string(&path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn resolve_profile_args(&self, profile_name: Option<&str>) -> Result<Vec<String>> {
        match profile_name {
            None => Ok(Vec::new()),
            Some(name) => self.config.profiles.get(name).cloned().ok_or_else(|| {
                model::BrokerError::InvalidArgument(format!(
                    "unknown profile '{name}' (define named profiles in config.json)"
                ))
            }),
        }
    }
}
