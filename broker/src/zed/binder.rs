use crate::core::model::{BrokerConfig, BrokerError, Result, Session, UiBindState};
use crate::core::store::BrokerStore;
use crate::zed::desktop::{
    default_desktop_probe, default_key_injector, evaluate_bind_gate, focus_diagnostic, BindGate,
    DesktopProbe, FocusDiagnostic, KeyInjector, SkipReason,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenPolicy {
    Defer,
    FocusSafeNow,
}

#[derive(Debug, Clone)]
pub struct BindWatchConfig {
    pub enabled: bool,
    pub idle_floor_ms: u64,
    pub poll_interval_ms: u64,
    pub claim_timeout_ms: u64,
    pub ticket_ttl_extra_ms: u64,
    pub backoff_base_secs: u64,
    pub backoff_max_secs: u64,
}

impl Default for BindWatchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_floor_ms: crate::core::model::DEFAULT_BIND_IDLE_MS,
            poll_interval_ms: 1000,
            claim_timeout_ms: 3500,
            ticket_ttl_extra_ms: 6000,
            backoff_base_secs: 3,
            backoff_max_secs: 30,
        }
    }
}

impl BindWatchConfig {
    pub fn from_config_and_env(cfg: &BrokerConfig) -> Self {
        let mut out = Self {
            enabled: cfg.bind_watch_enabled,
            idle_floor_ms: cfg.bind_idle_ms,
            ..Self::default()
        };
        if let Ok(v) = std::env::var("ZED_THREADS_BIND_WATCH") {
            match v.trim().to_ascii_lowercase().as_str() {
                "0" | "false" | "no" | "off" => out.enabled = false,
                "1" | "true" | "yes" | "on" => out.enabled = true,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("ZED_THREADS_BIND_IDLE_MS") {
            if let Ok(ms) = v.trim().parse::<u64>() {
                out.idle_floor_ms = ms;
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimOutcome {
    pub claimed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum BindAttemptOutcome {
    Bound { session_id: String },
    Skipped { reason: SkipReason },
    BackoffWait { session_id: String, attempts: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OpenOutcome {
    Bound {
        session_id: String,
    },
    Deferred {
        session_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<SkipReason>,
    },
}

struct ClaimTicket {
    ticket_id: u64,
    session_id: String,
    canonical_cwd: PathBuf,
    expires_at: Instant,
    claimed_notify: Arc<Notify>,
}

struct RetryBackoff {
    attempts: u32,
    next_try_at: Instant,
}

#[derive(Default)]
struct BinderState {
    next_ticket_id: u64,
    pending_claims: VecDeque<ClaimTicket>,
    backoff: HashMap<String, RetryBackoff>,
    last_claimed_session: Option<String>,
}

#[derive(Clone)]
pub struct UiBinder {
    store: BrokerStore,
    probe: Arc<dyn DesktopProbe>,
    injector: Arc<dyn KeyInjector>,
    config: BindWatchConfig,
    state: Arc<StdMutex<BinderState>>,
    trigger_lock: Arc<AsyncMutex<()>>,
    any_claim_notify: Arc<Notify>,
    claimed_counter: Arc<AtomicU64>,
}

impl UiBinder {
    pub fn with_defaults(store: BrokerStore, cfg: &BrokerConfig) -> Self {
        Self::new(
            store,
            default_desktop_probe(),
            default_key_injector(),
            BindWatchConfig::from_config_and_env(cfg),
        )
    }

    pub fn new(
        store: BrokerStore,
        probe: Arc<dyn DesktopProbe>,
        injector: Arc<dyn KeyInjector>,
        config: BindWatchConfig,
    ) -> Self {
        Self {
            store,
            probe,
            injector,
            config,
            state: Arc::new(StdMutex::new(BinderState::default())),
            trigger_lock: Arc::new(AsyncMutex::new(())),
            any_claim_notify: Arc::new(Notify::new()),
            claimed_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn config(&self) -> &BindWatchConfig {
        &self.config
    }

    pub async fn focus_diagnostic(&self) -> FocusDiagnostic {
        focus_diagnostic(
            self.probe.as_ref(),
            self.injector.as_ref(),
            self.config.idle_floor_ms,
            self.config.enabled,
        )
        .await
    }

    pub async fn startup_capability_warning(&self) -> Option<String> {
        if !self.config.enabled {
            return None;
        }
        let cap = self.injector.capability().await;
        if cap.can_inject {
            return None;
        }
        let detail = cap
            .detail
            .unwrap_or_else(|| "no synthetic key injection mechanism available".to_string());
        Some(format!(
            "[zed-threads] deferred UI auto-bind cannot inject shortcuts ({}): {detail}",
            cap.mechanism
        ))
    }

    pub fn claim_terminal_init(&self, term_cwd: &Path) -> ClaimOutcome {
        let canonical_term = fs::canonicalize(term_cwd).unwrap_or_else(|_| term_cwd.to_path_buf());
        let now = Instant::now();

        let matched = {
            let mut st = self.state.lock().unwrap();
            let mut valid_titles: HashMap<String, String> = HashMap::new();
            st.pending_claims.retain(|t| {
                if t.expires_at <= now {
                    return false;
                }
                match self.store.get_session(&t.session_id) {
                    Ok(Some(s)) if s.ui_bind == UiBindState::Pending => {
                        valid_titles.insert(s.session_id, s.title);
                        true
                    }
                    _ => false,
                }
            });

            if st.pending_claims.is_empty() {
                return ClaimOutcome {
                    claimed: false,
                    session_id: None,
                    title: None,
                };
            }

            let idx = select_claim_ticket(&st.pending_claims, &canonical_term);
            let ticket = st.pending_claims.remove(idx).expect("valid ticket index");
            st.backoff.remove(&ticket.session_id);
            st.last_claimed_session = Some(ticket.session_id.clone());
            let title = valid_titles
                .remove(&ticket.session_id)
                .unwrap_or_else(|| ticket.session_id.clone());
            (ticket, title)
        };

        let (ticket, title) = matched;
        let _ = self
            .store
            .update_session_ui_bind(&ticket.session_id, UiBindState::Bound);
        self.claimed_counter.fetch_add(1, Ordering::SeqCst);
        ticket.claimed_notify.notify_one();
        self.any_claim_notify.notify_waiters();

        ClaimOutcome {
            claimed: true,
            session_id: Some(ticket.session_id),
            title: Some(title),
        }
    }

    pub async fn defer_bind_once(&self) -> BindAttemptOutcome {
        if !self.config.enabled {
            return BindAttemptOutcome::Skipped {
                reason: SkipReason::Disabled,
            };
        }

        let candidates = match self.store.list_pending_ui_sessions() {
            Ok(c) => c,
            Err(_) => {
                return BindAttemptOutcome::Skipped {
                    reason: SkipReason::NoCandidate,
                };
            }
        };
        if candidates.is_empty() {
            return BindAttemptOutcome::Skipped {
                reason: SkipReason::NoCandidate,
            };
        }

        let now = Instant::now();
        let eligible = {
            let st = self.state.lock().unwrap();
            candidates.into_iter().find(|s| {
                st.backoff
                    .get(&s.session_id)
                    .is_none_or(|b| b.next_try_at <= now)
            })
        };
        let Some(candidate) = eligible else {
            return BindAttemptOutcome::Skipped {
                reason: SkipReason::AllInBackoff,
            };
        };

        let Ok(_trigger_guard) = self.trigger_lock.try_lock() else {
            return BindAttemptOutcome::Skipped {
                reason: SkipReason::AllInBackoff,
            };
        };

        let (snapshot, cap) = tokio::join!(self.probe.snapshot(), self.injector.capability());
        if let BindGate::Skip(reason) =
            evaluate_bind_gate(&snapshot, &cap, self.config.idle_floor_ms, false)
        {
            return BindAttemptOutcome::Skipped { reason };
        }

        self.try_trigger_and_wait_locked(&candidate).await
    }

    pub async fn open_session(&self, session_id: &str, policy: OpenPolicy) -> Result<OpenOutcome> {
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {session_id}")))?;

        {
            let mut st = self.state.lock().unwrap();
            st.backoff.remove(session_id);
        }
        let session = self
            .store
            .update_session_ui_bind(&session.session_id, UiBindState::Pending)?;

        if policy == OpenPolicy::Defer {
            return Ok(OpenOutcome::Deferred {
                session_id: session.session_id,
                reason: None,
            });
        }

        let _trigger_guard = self.trigger_lock.lock().await;
        let (snapshot, cap) = tokio::join!(self.probe.snapshot(), self.injector.capability());
        if let BindGate::Skip(reason) =
            evaluate_bind_gate(&snapshot, &cap, self.config.idle_floor_ms, true)
        {
            return Ok(OpenOutcome::Deferred {
                session_id: session.session_id,
                reason: Some(reason),
            });
        }

        match self.try_trigger_and_wait_locked(&session).await {
            BindAttemptOutcome::Bound {
                session_id: bound_id,
            } if bound_id == session.session_id => Ok(OpenOutcome::Bound {
                session_id: session.session_id,
            }),
            _ => {
                let bound_now = self
                    .store
                    .get_session(&session.session_id)?
                    .is_some_and(|s| s.ui_bind == UiBindState::Bound);
                if bound_now {
                    Ok(OpenOutcome::Bound {
                        session_id: session.session_id,
                    })
                } else {
                    Ok(OpenOutcome::Deferred {
                        session_id: session.session_id,
                        reason: None,
                    })
                }
            }
        }
    }

    pub fn mark_bound(&self, session_id: &str) {
        let notify_list: Vec<Arc<Notify>> = {
            let mut st = self.state.lock().unwrap();
            st.backoff.remove(session_id);
            let mut waiters = Vec::new();
            st.pending_claims.retain(|t| {
                if t.session_id == session_id {
                    waiters.push(t.claimed_notify.clone());
                    false
                } else {
                    true
                }
            });
            st.last_claimed_session = Some(session_id.to_string());
            waiters
        };
        let _ = self
            .store
            .update_session_ui_bind(session_id, UiBindState::Bound);
        self.claimed_counter.fetch_add(1, Ordering::SeqCst);
        for n in notify_list {
            n.notify_one();
        }
        self.any_claim_notify.notify_waiters();
    }

    pub fn cancel_session(&self, session_id: &str) {
        let mut st = self.state.lock().unwrap();
        st.backoff.remove(session_id);
        st.pending_claims.retain(|t| t.session_id != session_id);
    }

    pub async fn run_watch_loop(&self, mut stop_rx: watch::Receiver<bool>) {
        if !self.config.enabled {
            let _ = stop_rx.changed().await;
            return;
        }
        let mut interval =
            tokio::time::interval(Duration::from_millis(self.config.poll_interval_ms.max(50)));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let _ = self.defer_bind_once().await;
                }
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
            }
        }
    }

    async fn try_trigger_and_wait_locked(&self, session: &Session) -> BindAttemptOutcome {
        let canonical_cwd =
            fs::canonicalize(&session.cwd).unwrap_or_else(|_| session.cwd.clone());
        let ttl = Duration::from_millis(
            self.config
                .claim_timeout_ms
                .saturating_add(self.config.ticket_ttl_extra_ms),
        );
        let claimed_notify = Arc::new(Notify::new());
        let before_claims = self.claimed_counter.load(Ordering::SeqCst);

        // Register cross-session wakeup before sending the chord so a fast claim cannot slip between send and await.
        let any_fut = self.any_claim_notify.notified();
        tokio::pin!(any_fut);
        any_fut.as_mut().enable();

        let ticket_id = {
            let mut st = self.state.lock().unwrap();
            st.next_ticket_id = st.next_ticket_id.wrapping_add(1);
            let id = st.next_ticket_id;
            st.pending_claims.push_back(ClaimTicket {
                ticket_id: id,
                session_id: session.session_id.clone(),
                canonical_cwd,
                expires_at: Instant::now() + ttl,
                claimed_notify: claimed_notify.clone(),
            });
            id
        };

        if self.injector.send_new_terminal_chord().await.is_err() {
            let attempts = self.record_failure(&session.session_id, ticket_id);
            return BindAttemptOutcome::BackoffWait {
                session_id: session.session_id.clone(),
                attempts,
            };
        }

        if self.claimed_counter.load(Ordering::SeqCst) == before_claims {
            let wait_dur = Duration::from_millis(self.config.claim_timeout_ms);
            let _ = tokio::time::timeout(wait_dur, async {
                tokio::select! {
                    _ = claimed_notify.notified() => {}
                    _ = &mut any_fut => {}
                }
            })
            .await;
        }

        let after_claims = self.claimed_counter.load(Ordering::SeqCst);
        let (ticket_still_present, last_claimed) = {
            let mut st = self.state.lock().unwrap();
            let before_len = st.pending_claims.len();
            st.pending_claims.retain(|t| t.ticket_id != ticket_id);
            let removed = st.pending_claims.len() < before_len;
            (removed, st.last_claimed_session.clone())
        };

        if !ticket_still_present {
            return BindAttemptOutcome::Bound {
                session_id: session.session_id.clone(),
            };
        }

        // Another active ticket claimed the opened terminal; do not penalize this session with backoff.
        if after_claims > before_claims {
            let bound_id = last_claimed.unwrap_or_else(|| session.session_id.clone());
            return BindAttemptOutcome::Bound {
                session_id: bound_id,
            };
        }

        if self
            .store
            .get_session(&session.session_id)
            .ok()
            .flatten()
            .is_some_and(|s| s.ui_bind == UiBindState::Bound)
        {
            self.state.lock().unwrap().backoff.remove(&session.session_id);
            return BindAttemptOutcome::Bound {
                session_id: session.session_id.clone(),
            };
        }

        let attempts = self.record_failure(&session.session_id, ticket_id);
        BindAttemptOutcome::BackoffWait {
            session_id: session.session_id.clone(),
            attempts,
        }
    }

    fn record_failure(&self, session_id: &str, ticket_id: u64) -> u32 {
        let mut st = self.state.lock().unwrap();
        st.pending_claims.retain(|t| t.ticket_id != ticket_id);
        let entry = st
            .backoff
            .entry(session_id.to_string())
            .or_insert_with(|| RetryBackoff {
                attempts: 0,
                next_try_at: Instant::now(),
            });
        entry.attempts = entry.attempts.saturating_add(1);
        let shift = entry.attempts.saturating_sub(1).min(10);
        let delay_secs = self
            .config
            .backoff_base_secs
            .saturating_mul(1u64 << shift)
            .min(self.config.backoff_max_secs);
        entry.next_try_at = Instant::now() + Duration::from_secs(delay_secs);
        entry.attempts
    }
}

fn select_claim_ticket(tickets: &VecDeque<ClaimTicket>, canonical_term: &Path) -> usize {
    if let Some((idx, _)) = tickets
        .iter()
        .enumerate()
        .find(|(_, t)| t.canonical_cwd == canonical_term)
    {
        return idx;
    }

    let mut best_rel: Option<(usize, usize)> = None;
    for (idx, t) in tickets.iter().enumerate() {
        if canonical_term.starts_with(&t.canonical_cwd)
            || t.canonical_cwd.starts_with(canonical_term)
        {
            let score = t.canonical_cwd.as_os_str().len();
            if best_rel.is_none_or(|(_, best_score)| score > best_score) {
                best_rel = Some((idx, score));
            }
        }
    }
    if let Some((idx, _)) = best_rel {
        return idx;
    }

    0
}
