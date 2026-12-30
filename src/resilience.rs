//! Passive health is independent of active checks. An epoch prevents late
//! replies from requests started before a trip from re-opening the circuit.
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pingora::prelude::{Error, ErrorType, Session};

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub struct Policy {
    pub retries: u8,
    pub breaker: Option<Threshold>,
    pub dns_refresh: Option<Duration>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Threshold {
    pub failures: u16,
    pub cooldown: Duration,
}

#[derive(Debug, Default)]
struct State {
    epoch: u64,
    failures: u16,
    opened: Option<Instant>,
    testing: bool,
}

impl State {
    fn available(&self, threshold: Threshold) -> bool {
        !self.testing
            && self
                .opened
                .is_none_or(|t| t.elapsed() >= threshold.cooldown)
    }
}

#[derive(Default, Debug)]
pub struct Circuit(Mutex<State>);

impl Circuit {
    pub fn available(&self, threshold: Threshold) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available(threshold)
    }

    pub fn begin(&self, threshold: Threshold) -> Option<u64> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.available(threshold) {
            return None;
        }
        state.testing = state.opened.is_some();
        Some(state.epoch)
    }

    pub fn finish(&self, epoch: u64, threshold: Threshold, success: Option<bool>) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.epoch != epoch {
            return;
        }
        let half_open = state.testing;
        state.testing = false;
        match success {
            Some(true) => {
                state.opened = None;
                state.failures = 0;
            }
            Some(false) => {
                state.failures = state.failures.saturating_add(1);
                if half_open || state.failures >= threshold.failures {
                    state.opened = Some(Instant::now());
                    state.epoch = state.epoch.wrapping_add(1);
                }
            }
            None => {} // A cancelled trial must release the exclusive slot.
        }
    }
}

pub fn retryable(session: &mut Session, error: &Error) -> bool {
    let request = session.req_header();
    matches!(
        error.etype(),
        ErrorType::ConnectTimedout
            | ErrorType::ConnectRefused
            | ErrorType::ConnectNoRoute
            | ErrorType::ConnectError
    ) && matches!(request.method.as_str(), "GET" | "HEAD")
        && !request.headers.contains_key("upgrade")
        && !request.headers.contains_key("transfer-encoding")
        && !request.headers.contains_key("expect")
        && request
            .headers
            .get_all("content-length")
            .iter()
            .all(|len| len == "0")
        && session.response_written().is_none()
        && session.as_downstream_mut().is_body_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_one_half_open_trial_and_old_replies_cannot_clear_a_trip() {
        let policy = Threshold {
            failures: 2,
            cooldown: Duration::from_secs(5),
        };
        let c = Circuit::default();
        let epoch = c.begin(policy).unwrap();
        c.finish(epoch, policy, Some(false));
        c.finish(epoch, policy, Some(true));
        c.finish(epoch, policy, Some(false));
        assert!(c.available(policy));
        c.finish(epoch, policy, Some(false));
        c.finish(epoch, policy, Some(true));
        assert!(!c.available(policy));
        c.0.lock().unwrap().opened = Some(Instant::now() - policy.cooldown);
        let trial = c.begin(policy).unwrap();
        assert_eq!(c.begin(policy), None);
        c.finish(trial, policy, None);
        let trial = c.begin(policy).unwrap();
        c.finish(trial, policy, Some(false));
        assert!(!c.available(policy));
        c.0.lock().unwrap().opened = Some(Instant::now() - policy.cooldown);
        let trial = c.begin(policy).unwrap();
        c.finish(trial, policy, Some(true));
        assert!(c.available(policy));
        assert!(c.begin(policy).is_some());
        assert!(c.begin(policy).is_some());
    }
}
