//! Linearizable read policy selection (#5389): ReadIndex (default) vs the
//! opt-in openraft leader-lease fast path.
//!
//! [`MvccRaftNode::query_linearizable`](crate::MvccRaftNode::query_linearizable)
//! routes every linearizable read through the policy configured in
//! [`RaftTuning::read_policy`](crate::RaftTuning::read_policy):
//!
//! - [`LinearizableReadPolicy::ReadIndex`] (**default**): each read confirms leadership with a
//!   fresh quorum heartbeat round. Clock-free: no clock behaviour can make it return stale data.
//! - [`LinearizableReadPolicy::LeaseRead`] (**opt-in**): a read reuses a quorum acknowledgement
//!   that is younger than the *read lease* (`election_timeout_max − lease_read_safety_margin_ms`)
//!   and skips the round. If the latest acknowledgement is older than that, the read falls back to
//!   exactly the ReadIndex behaviour: broadcast a heartbeat and wait for a quorum. A leader that
//!   cannot reach a quorum is therefore still fenced once its lease runs out.
//!
//! The lease timing is **openraft's**, not ours. `ensure_linearizable` with a
//! non-zero `max_quorum_ack_age` compares the leader's quorum-ack *send*
//! timestamp against the engine's monotonic clock (`tokio::time::Instant`).
//! Followers refuse to vote for anyone else until `election_timeout_max` after
//! they last heard from the leader. Hand-rolling a lease outside the engine was
//! rejected: it would need its own ack bookkeeping that can drift from the
//! engine's vote lease, reintroducing the classic failure where a deposed leader
//! keeps serving reads past expiry. See the module docs of
//! `crate::mvcc_raft` ("Clock skew") and ADR-0004.
//!
//! **Clock assumption.** LeaseRead is safe while each node's monotonic clock
//! runs at roughly the right *rate*. The absolute offset between nodes does
//! not matter. Within one lease window the leader's clock must not run more than
//! `margin / election_timeout_max` slower than any follower's. Wall-clock (NTP)
//! steps do not move the monotonic clock, but they indicate that clock
//! discipline is misbehaving. A node with lease reads enabled therefore runs a
//! small [clock-step monitor](spawn_clock_step_monitor) that warns when wall
//! time and monotonic time diverge. A forward divergence is also the signature
//! of a host suspend or VM freeze, which is the real lease hazard: most
//! platforms' monotonic clocks stop while the host is suspended.

use std::{
    fmt,
    str::FromStr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

use openraft::LinearizerOption;
use serde::{Deserialize, Serialize};

/// How [`MvccRaftNode::query_linearizable`](crate::MvccRaftNode::query_linearizable)
/// confirms leadership before serving a read. Engine-agnostic on purpose
/// (ADR-0004): consumers never see openraft's `ReadPolicy`.
///
/// Serialized as `"read_index"` / `"lease_read"` (server config surface).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinearizableReadPolicy {
    /// One quorum heartbeat round per read. Clock-free. The default.
    #[default]
    ReadIndex,
    /// Serve from the leader lease while a quorum ack is fresh, falling back
    /// to a quorum round otherwise. Assumes bounded clock *rate* drift; see
    /// the [module docs](self).
    LeaseRead,
}

impl fmt::Display for LinearizableReadPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ReadIndex => "read_index",
            Self::LeaseRead => "lease_read",
        })
    }
}

impl FromStr for LinearizableReadPolicy {
    type Err = String;

    /// Accepts `read_index` / `lease_read`, case-insensitively, with `-`
    /// accepted for `_`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "read_index" | "readindex" => Ok(Self::ReadIndex),
            "lease_read" | "leaseread" | "lease" => Ok(Self::LeaseRead),
            other => Err(format!(
                "unknown linearizable read policy {other:?} (expected \"read_index\" or \
                 \"lease_read\")"
            )),
        }
    }
}

/// Default margin subtracted from `election_timeout_max` to get the read
/// lease. With the crate's 200–400 ms election timeouts this gives a 200 ms
/// read lease, equal to `election_timeout_min`. That is half the follower-side
/// vote lease, and four heartbeat intervals.
pub const DEFAULT_LEASE_READ_SAFETY_MARGIN_MS: u64 = 200;

/// Translate the policy into the engine's per-read option. `lease` is the
/// validated read lease (`election_timeout_max − margin`). It is only used
/// for [`LinearizableReadPolicy::LeaseRead`].
pub(crate) fn linearizer_option(
    policy: LinearizableReadPolicy,
    lease: Duration,
) -> LinearizerOption {
    match policy {
        // Exactly openraft's ReadIndex: zero ack age (a fresh round per
        // read), heartbeat immediately, wait up to one engine lease.
        LinearizableReadPolicy::ReadIndex => openraft::ReadPolicy::ReadIndex.into(),
        // Reuse an ack younger than `lease`. Otherwise broadcast a heartbeat
        // and wait for one (the ReadIndex fallback). This deliberately differs
        // from openraft's bare `ReadPolicy::LeaseRead`, which uses the full
        // engine lease (no margin) and fails at once when the lease is stale.
        LinearizableReadPolicy::LeaseRead => LinearizerOption::new(Some(lease), true),
    }
}

/// How often the clock-step monitor samples wall vs monotonic time.
pub(crate) const CLOCK_STEP_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Divergence between wall-clock and monotonic elapsed time, within one
/// sample interval, that counts as a step. NTP *slewing* is bounded at
/// 500 ppm (0.5 ms per 1 s sample), so anything this large is a step, a
/// suspend, or a VM freeze.
pub(crate) const CLOCK_STEP_WARN_THRESHOLD: Duration = Duration::from_millis(50);

/// Signed wall-minus-monotonic divergence in milliseconds over one sample:
/// positive when the wall clock jumped forward (or the monotonic clock
/// stopped, e.g. during a host suspend), negative when the wall clock was
/// stepped back.
pub(crate) fn clock_divergence_ms(
    prev_wall: SystemTime,
    prev_mono: Instant,
    now_wall: SystemTime,
    now_mono: Instant,
) -> i128 {
    let wall_ms = match now_wall.duration_since(prev_wall) {
        Ok(d) => d.as_millis() as i128,
        Err(e) => -(e.duration().as_millis() as i128),
    };
    let mono_ms = now_mono.saturating_duration_since(prev_mono).as_millis() as i128;
    wall_ms - mono_ms
}

/// Spawn the clock-step monitor for a lease-read node. Every
/// [`CLOCK_STEP_SAMPLE_INTERVAL`] it compares wall-clock elapsed time with
/// `std::time::Instant` elapsed time. When they diverge by more than
/// [`CLOCK_STEP_WARN_THRESHOLD`], it logs a `WARN` and bumps `steps`.
///
/// This is a warning only. The lease itself runs on the monotonic clock, which
/// an NTP step does not move. But a step means time discipline on this host is
/// off, and a forward jump can mean the host was suspended while the monotonic
/// clock stood still. Operators who see this should prefer `read_index`.
/// `std::time::Instant` is used rather than the tokio clock so that paused
/// tokio test time cannot fake a step.
pub(crate) fn spawn_clock_step_monitor(
    node_id: u64,
    steps: Arc<AtomicU64>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut prev = (SystemTime::now(), Instant::now());
        loop {
            tokio::time::sleep(CLOCK_STEP_SAMPLE_INTERVAL).await;
            let now = (SystemTime::now(), Instant::now());
            let divergence = clock_divergence_ms(prev.0, prev.1, now.0, now.1);
            if divergence.unsigned_abs() > CLOCK_STEP_WARN_THRESHOLD.as_millis() {
                steps.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    node_id,
                    divergence_ms = divergence as i64,
                    "wall clock diverged from the monotonic clock by {divergence} ms in one \
                     {CLOCK_STEP_SAMPLE_INTERVAL:?} sample (NTP step, host suspend, or VM \
                     freeze). Lease-based linearizable reads assume bounded clock-rate drift; \
                     consider linearizable_read_policy = \"read_index\" if this recurs"
                );
            }
            prev = now;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_read_index() {
        assert_eq!(LinearizableReadPolicy::default(), LinearizableReadPolicy::ReadIndex);
    }

    #[test]
    fn policy_parses_and_round_trips_through_serde_and_display() {
        for (text, policy) in [
            ("read_index", LinearizableReadPolicy::ReadIndex),
            ("ReadIndex", LinearizableReadPolicy::ReadIndex),
            ("lease_read", LinearizableReadPolicy::LeaseRead),
            ("lease-read", LinearizableReadPolicy::LeaseRead),
            (" LEASE ", LinearizableReadPolicy::LeaseRead),
        ] {
            assert_eq!(text.parse::<LinearizableReadPolicy>().unwrap(), policy, "{text}");
        }
        assert!("quorum".parse::<LinearizableReadPolicy>().is_err());

        for policy in [LinearizableReadPolicy::ReadIndex, LinearizableReadPolicy::LeaseRead] {
            let json = serde_json::to_string(&policy).unwrap();
            assert_eq!(json, format!("\"{policy}\""));
            assert_eq!(serde_json::from_str::<LinearizableReadPolicy>(&json).unwrap(), policy);
        }
    }

    #[test]
    fn read_index_maps_to_a_fresh_quorum_round_and_lease_read_to_the_capped_lease() {
        let lease = Duration::from_millis(200);
        let read_index = linearizer_option(LinearizableReadPolicy::ReadIndex, lease).to_string();
        assert!(read_index.contains("max_quorum_ack_age: Some(0ns)"), "{read_index}");
        assert!(read_index.contains("heartbeat_if_quorum_ack_stale: true"), "{read_index}");

        let lease_read = linearizer_option(LinearizableReadPolicy::LeaseRead, lease).to_string();
        assert!(lease_read.contains("max_quorum_ack_age: Some(200ms)"), "{lease_read}");
        // A stale lease falls back to a heartbeat round instead of failing fast.
        assert!(lease_read.contains("heartbeat_if_quorum_ack_stale: true"), "{lease_read}");
        assert!(lease_read.contains("wait_timeout: None"), "{lease_read}");
    }

    #[test]
    fn clock_divergence_detects_forward_and_backward_wall_steps() {
        let mono0 = Instant::now();
        let wall0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mono1 = mono0 + Duration::from_secs(1);

        // Steady clocks: no divergence.
        assert_eq!(clock_divergence_ms(wall0, mono0, wall0 + Duration::from_secs(1), mono1), 0);
        // NTP stepped the wall clock forward 5 s (or the host slept 5 s).
        assert_eq!(clock_divergence_ms(wall0, mono0, wall0 + Duration::from_secs(6), mono1), 5000);
        // NTP stepped the wall clock back 2 s.
        assert_eq!(clock_divergence_ms(wall0, mono0, wall0 - Duration::from_secs(1), mono1), -2000);
    }
}
