//! Source ownership for continuous capture.
//!
//! The supervisor never treats a PID as proof of identity. A restart must match
//! the approved source shape, and a reused PID with a new creation time needs
//! review instead of silently replacing the source.

use crate::archive::SourceKind;

const RETRY_BASE_MS: i64 = 1_000;
const RETRY_MAX_MS: i64 = 30_000;
const OPENING_TIMEOUT_MS: i64 = 5_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceIdentity {
    pub kind: SourceKind,
    pub endpoint: Option<String>,
    pub exe: Option<String>,
}

impl SourceIdentity {
    pub fn process(exe: impl Into<String>) -> Self {
        Self {
            kind: SourceKind::Process,
            endpoint: None,
            exe: Some(exe.into()),
        }
    }

    pub fn microphone(endpoint: impl Into<String>) -> Self {
        Self {
            kind: SourceKind::Microphone,
            endpoint: Some(endpoint.into()),
            exe: None,
        }
    }

    pub fn system() -> Self {
        Self {
            kind: SourceKind::System,
            endpoint: None,
            exe: None,
        }
    }

    fn matches(&self, candidate: &Candidate) -> bool {
        if self.kind != candidate.identity.kind {
            return false;
        }
        match (&self.endpoint, &candidate.identity.endpoint) {
            (Some(left), Some(right)) if left.eq_ignore_ascii_case(right) => {}
            (Some(_), _) => return false,
            (None, Some(_)) => return false,
            (None, None) => {}
        }
        match (&self.exe, &candidate.identity.exe) {
            (Some(left), Some(right)) if left.eq_ignore_ascii_case(right) => {}
            (Some(_), _) => return false,
            (None, Some(_)) => return false,
            (None, None) => {}
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub identity: SourceIdentity,
    pub pid: Option<u32>,
    pub created: Option<i64>,
}

impl Candidate {
    pub fn process(exe: impl Into<String>, pid: u32, created: i64) -> Self {
        Self {
            identity: SourceIdentity::process(exe),
            pid: Some(pid),
            created: Some(created),
        }
    }

    pub fn microphone(endpoint: impl Into<String>) -> Self {
        Self {
            identity: SourceIdentity::microphone(endpoint),
            pid: None,
            created: None,
        }
    }

    pub fn system() -> Self {
        Self {
            identity: SourceIdentity::system(),
            pid: None,
            created: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceState {
    Waiting,
    Opening { started_ms: i64 },
    Active,
    Backoff { until_ms: i64, attempts: u32 },
    NeedsReview { candidates: usize },
    Stopped,
}

impl SourceState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Opening { .. } => "opening",
            Self::Active => "active",
            Self::Backoff { .. } => "backoff",
            Self::NeedsReview { .. } => "needs review",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SourceStatus {
    pub identity: SourceIdentity,
    pub label: String,
    pub state: SourceState,
    pub generation: u64,
    pub pid: Option<u32>,
    pub created: Option<i64>,
    pub last_active_ms: Option<i64>,
    pub gap_ms: i64,
}

pub struct CapturePolicy {
    continuous: bool,
    paused: bool,
    stopped: bool,
    epoch: u64,
    sources: Vec<SourceStatus>,
}

impl CapturePolicy {
    pub fn new(sources: Vec<(SourceIdentity, String)>) -> Self {
        Self {
            continuous: true,
            paused: false,
            stopped: false,
            epoch: 0,
            sources: sources
                .into_iter()
                .map(|(identity, label)| SourceStatus {
                    identity,
                    label,
                    state: SourceState::Waiting,
                    generation: 0,
                    pid: None,
                    created: None,
                    last_active_ms: None,
                    gap_ms: 0,
                })
                .collect(),
        }
    }

    pub fn continuous(&self) -> bool {
        self.continuous
    }

    pub fn set_continuous(&mut self, continuous: bool) {
        self.continuous = continuous;
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    pub fn stop(&mut self) {
        self.stopped = true;
        for source in &mut self.sources {
            source.state = SourceState::Stopped;
        }
    }

    pub fn resume(&mut self) {
        self.stopped = false;
        for source in &mut self.sources {
            if matches!(source.state, SourceState::Stopped) {
                source.state = SourceState::Waiting;
            }
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn statuses(&self) -> &[SourceStatus] {
        &self.sources
    }

    /// Mark the active sources as interrupted and start a new capture epoch.
    pub fn suspend(&mut self, now_ms: i64) {
        self.epoch = self.epoch.saturating_add(1);
        for source in &mut self.sources {
            if matches!(source.state, SourceState::Active) {
                let last = source.last_active_ms.unwrap_or(now_ms);
                source.gap_ms = source.gap_ms.saturating_add((now_ms - last).max(0));
                source.state = SourceState::Backoff {
                    until_ms: now_ms,
                    attempts: 1,
                };
            }
        }
    }

    /// Confirm that capture opened for a source.
    pub fn activated(&mut self, index: usize, now_ms: i64) {
        if let Some(source) = self.sources.get_mut(index) {
            source.state = SourceState::Active;
            source.last_active_ms = Some(now_ms);
        }
    }

    /// Mark every approved source active at capture start.
    pub fn activate_all(&mut self, now_ms: i64) {
        for source in &mut self.sources {
            source.state = SourceState::Active;
            source.last_active_ms = Some(now_ms);
        }
    }

    /// Run one supervisor tick. Returns the source indexes that should start.
    pub fn tick(&mut self, now_ms: i64, candidates: &[Candidate]) -> Vec<usize> {
        let mut starts = Vec::new();
        if self.stopped || self.paused {
            return starts;
        }
        for (index, source) in self.sources.iter_mut().enumerate() {
            if matches!(&source.state, SourceState::Stopped) {
                continue;
            }
            if matches!(&source.state, SourceState::Active) {
                let current = candidates.iter().any(|candidate| {
                    source.identity.matches(candidate)
                        && candidate.pid == source.pid
                        && candidate.created == source.created
                });
                if current {
                    source.last_active_ms = Some(now_ms);
                    continue;
                }
                let last = source.last_active_ms.unwrap_or(now_ms);
                source.gap_ms = source.gap_ms.saturating_add((now_ms - last).max(0));
                source.state = SourceState::Backoff {
                    until_ms: now_ms.saturating_add(RETRY_BASE_MS),
                    attempts: 1,
                };
            }
            if let SourceState::Opening { started_ms } = &source.state {
                if now_ms.saturating_sub(*started_ms) < OPENING_TIMEOUT_MS {
                    continue;
                }
                source.state = SourceState::Backoff {
                    until_ms: now_ms.saturating_add(RETRY_BASE_MS),
                    attempts: 1,
                };
            }
            if let SourceState::Backoff { until_ms, .. } = &source.state
                && now_ms < *until_ms
            {
                continue;
            }
            let matches = candidates
                .iter()
                .filter(|candidate| source.identity.matches(candidate))
                .collect::<Vec<_>>();
            if matches.len() > 1 {
                source.state = SourceState::NeedsReview {
                    candidates: matches.len(),
                };
                continue;
            }
            let Some(candidate) = matches.first() else {
                let attempts = match &source.state {
                    SourceState::Backoff { attempts, .. } => attempts.saturating_add(1),
                    _ => 1,
                };
                source.state = SourceState::Backoff {
                    until_ms: now_ms.saturating_add(retry_delay(attempts)),
                    attempts,
                };
                continue;
            };
            if source.pid.is_some()
                && candidate.pid == source.pid
                && candidate.created != source.created
            {
                source.state = SourceState::NeedsReview { candidates: 1 };
                continue;
            }
            source.generation = source.generation.saturating_add(1);
            source.pid = candidate.pid;
            source.created = candidate.created;
            source.state = SourceState::Opening { started_ms: now_ms };
            starts.push(index);
        }
        starts
    }
}

fn retry_delay(attempts: u32) -> i64 {
    let shift = attempts.saturating_sub(1).min(5);
    RETRY_BASE_MS
        .saturating_mul(1_i64 << shift)
        .min(RETRY_MAX_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> CapturePolicy {
        CapturePolicy::new(vec![(
            SourceIdentity::process("Teams.exe"),
            "Microsoft Teams".into(),
        )])
    }

    fn start_first(policy: &mut CapturePolicy, now: i64, pid: u32, created: i64) {
        let starts = policy.tick(now, &[Candidate::process("Teams.exe", pid, created)]);
        assert_eq!(starts, vec![0]);
        policy.activated(0, now);
    }

    #[test]
    fn verified_restart_creates_new_generation() {
        let mut policy = policy();
        start_first(&mut policy, 1_000, 10, 100);
        assert_eq!(policy.statuses()[0].generation, 1);

        assert!(policy.tick(2_000, &[]).is_empty());
        assert_eq!(
            policy.statuses()[0].state,
            SourceState::Backoff {
                until_ms: 3_000,
                attempts: 1
            }
        );
        let starts = policy.tick(3_000, &[Candidate::process("Teams.exe", 11, 200)]);
        assert_eq!(starts, vec![0]);
        assert_eq!(policy.statuses()[0].generation, 2);
        assert_eq!(policy.statuses()[0].pid, Some(11));
        assert_eq!(policy.statuses()[0].gap_ms, 1_000);
    }

    #[test]
    fn pid_reuse_does_not_match() {
        let mut policy = policy();
        start_first(&mut policy, 1_000, 10, 100);
        policy.tick(2_000, &[]);
        assert!(
            policy
                .tick(3_000, &[Candidate::process("Teams.exe", 10, 200)])
                .is_empty()
        );
        assert_eq!(
            policy.statuses()[0].state,
            SourceState::NeedsReview { candidates: 1 }
        );
    }

    #[test]
    fn ambiguous_restart_needs_review() {
        let mut policy = policy();
        start_first(&mut policy, 1_000, 10, 100);
        policy.tick(2_000, &[]);
        let starts = policy.tick(
            3_000,
            &[
                Candidate::process("Teams.exe", 11, 200),
                Candidate::process("Teams.exe", 12, 201),
            ],
        );
        assert!(starts.is_empty());
        assert_eq!(
            policy.statuses()[0].state,
            SourceState::NeedsReview { candidates: 2 }
        );
    }

    #[test]
    fn missing_mic_never_selects_default() {
        let mut policy = CapturePolicy::new(vec![(
            SourceIdentity::microphone("mic-a"),
            "Microphone A".into(),
        )]);
        let starts = policy.tick(1_000, &[Candidate::microphone("mic-b")]);
        assert!(starts.is_empty());
        assert_eq!(
            policy.statuses()[0].state,
            SourceState::Backoff {
                until_ms: 2_000,
                attempts: 1
            }
        );
    }

    #[test]
    fn suspend_creates_gap_and_new_epoch() {
        let mut policy = policy();
        start_first(&mut policy, 1_000, 10, 100);
        policy.activated(0, 1_500);
        policy.suspend(2_500);
        assert_eq!(policy.epoch(), 1);
        assert_eq!(policy.statuses()[0].gap_ms, 1_000);
        let starts = policy.tick(2_500, &[Candidate::process("Teams.exe", 11, 200)]);
        assert_eq!(starts, vec![0]);
        assert_eq!(policy.statuses()[0].generation, 2);
    }

    #[test]
    fn stop_survives_restart() {
        let mut policy = policy();
        start_first(&mut policy, 1_000, 10, 100);
        policy.stop();
        assert!(
            policy
                .tick(2_000, &[Candidate::process("Teams.exe", 11, 200)])
                .is_empty()
        );
        assert_eq!(policy.statuses()[0].state, SourceState::Stopped);
        assert!(policy.stopped());
    }
}
