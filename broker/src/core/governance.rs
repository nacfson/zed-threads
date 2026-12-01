use crate::core::model::{
    new_approval_id, ApprovalRequest, ApprovalStatus, EventKind, PolicyConfig, Result, SessionEvent,
};
use crate::core::store::BrokerStore;
use chrono::{Duration, Utc};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Clone)]
pub struct GovernanceBroker {
    store: BrokerStore,
    policy: PolicyConfig,
    on_approval_hook: Option<String>,
}

impl GovernanceBroker {
    pub fn new(store: BrokerStore, policy: PolicyConfig, on_approval_hook: Option<String>) -> Self {
        Self {
            store,
            policy,
            on_approval_hook,
        }
    }

    pub fn load_policy(state_dir: &Path) -> Result<PolicyConfig> {
        let path = state_dir.join("policy.json");
        if !path.exists() {
            return Ok(PolicyConfig::default());
        }
        let raw = fs::read_to_string(&path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn policy(&self) -> &PolicyConfig {
        &self.policy
    }

    pub fn is_gated(&self, action: &str) -> bool {
        self.policy.gated_actions.iter().any(|pat| {
            if pat == "*" || pat == action {
                true
            } else if let Some(prefix) = pat.strip_suffix(".*") {
                action.starts_with(prefix) && action.as_bytes().get(prefix.len()) == Some(&b'.')
            } else {
                false
            }
        })
    }

    pub fn create_pending(
        &self,
        action: &str,
        session_id: Option<String>,
        summary: String,
        payload: serde_json::Value,
    ) -> Result<ApprovalRequest> {
        let now = Utc::now();
        let req = ApprovalRequest {
            approval_id: new_approval_id(),
            session_id: session_id.clone(),
            action: action.to_string(),
            summary: summary.clone(),
            payload_json: serde_json::to_string(&payload)?,
            status: ApprovalStatus::Pending,
            revision_note: None,
            expires_at: now + Duration::seconds(self.policy.default_ttl_secs as i64),
            created_at: now,
            resolved_at: None,
        };
        self.store.insert_approval(&req)?;

        let ev_payload = json!({
            "approval_id": req.approval_id,
            "action": req.action,
            "summary": req.summary,
            "expires_at": req.expires_at.to_rfc3339(),
        });
        if let Some(ref sid) = session_id {
            let _ = self
                .store
                .append_event(sid, None, EventKind::ApprovalRequested, ev_payload);
        } else {
            self.store.publish_global_event(SessionEvent {
                seq: 0,
                timestamp: now,
                session_id: String::new(),
                turn_id: None,
                kind: EventKind::ApprovalRequested,
                payload: ev_payload,
            });
        }

        if let Some(ref hook_cmd) = self.on_approval_hook {
            let hook = hook_cmd.clone();
            let aid = req.approval_id.clone();
            let act = req.action.clone();
            let sum = req.summary.clone();
            std::thread::spawn(move || {
                let _ = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(&hook)
                    .env("BROKER_APPROVAL_ID", aid)
                    .env("BROKER_APPROVAL_ACTION", act)
                    .env("BROKER_APPROVAL_SUMMARY", sum)
                    .status();
            });
        }

        Ok(req)
    }

    pub fn expire_overdue(&self) -> Result<Vec<ApprovalRequest>> {
        let expired = self.store.expire_overdue_approvals(Utc::now())?;
        for req in &expired {
            self.emit_resolved_event(req);
        }
        Ok(expired)
    }

    pub fn emit_resolved_event(&self, req: &ApprovalRequest) {
        let payload = json!({
            "approval_id": req.approval_id,
            "action": req.action,
            "status": req.status.as_str(),
            "revision_note": req.revision_note,
        });
        if let Some(ref sid) = req.session_id {
            let _ = self
                .store
                .append_event(sid, None, EventKind::ApprovalResolved, payload);
        } else {
            self.store.publish_global_event(SessionEvent {
                seq: 0,
                timestamp: Utc::now(),
                session_id: String::new(),
                turn_id: None,
                kind: EventKind::ApprovalResolved,
                payload,
            });
        }
    }

    pub fn list(&self, status: Option<ApprovalStatus>) -> Result<Vec<ApprovalRequest>> {
        let _ = self.expire_overdue();
        self.store.list_approvals(status)
    }
}
