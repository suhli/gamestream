//! Deterministic network impairment simulator (packet loss, base delay, jitter).

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Configurable network fault injection profile for test backends.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct NetworkFaultProfile {
    /// Probability of dropping a packet (`0.0..=1.0`).
    pub loss_rate: f32,
    /// Fixed one-way delay added before send (milliseconds).
    pub base_delay_ms: u32,
    /// Uniform random jitter range `0..=jitter_ms` added to `base_delay_ms`.
    pub jitter_ms: u32,
    /// Optional PRNG seed for reproducible tests.
    pub seed: u64,
}

impl Default for NetworkFaultProfile {
    fn default() -> Self {
        Self {
            loss_rate: 0.0,
            base_delay_ms: 0,
            jitter_ms: 0,
            seed: 42,
        }
    }
}

impl NetworkFaultProfile {
    pub fn is_disabled(&self) -> bool {
        self.loss_rate <= 0.0 && self.base_delay_ms == 0 && self.jitter_ms == 0
    }

    pub fn into_simulator(self) -> NetworkFaultSimulator {
        NetworkFaultSimulator {
            profile: self,
            rng: StdRng::seed_from_u64(self.seed),
        }
    }
}

/// Stateful per-stream network fault evaluator.
pub struct NetworkFaultSimulator {
    profile: NetworkFaultProfile,
    rng: StdRng,
}

impl NetworkFaultSimulator {
    /// Returns `None` if the packet should be dropped, or `Some(delay)` if it should be sent.
    pub fn next_action(&mut self) -> Option<Duration> {
        if self.profile.loss_rate > 0.0 && self.rng.gen::<f32>() < self.profile.loss_rate {
            return None;
        }
        let jitter = if self.profile.jitter_ms > 0 {
            self.rng.gen_range(0..=self.profile.jitter_ms)
        } else {
            0
        };
        Some(Duration::from_millis(
            (self.profile.base_delay_ms + jitter) as u64,
        ))
    }
}
