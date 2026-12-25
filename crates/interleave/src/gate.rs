//! The gate (phase 5): hold one copy of a request before its write until the
//! other copy reaches the same write (D-111 to D-117).
//!
//! The attack arms the gate with a hold point (the write's SQL and which run of
//! it). Each app connection asks the gate at the first message of every batch:
//!
//! - the first connection to reach the hold point **waits**;
//! - the second one **releases** it and goes on (both reads are done);
//! - a waiting connection also goes on after a **lock wait** (someone waits on
//!   a lock the held copy owns, D-007) or the **hard timeout**.
//!
//! The gate is one-shot: after a release, everything passes until the next `arm`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::locks::Monitor;

/// A connection's Postgres backend pid, from `BackendKeyData` (0 = not seen).
/// Written by the server-to-app loop, read by the app-to-server loop.
pub type BackendPid = Arc<AtomicU32>;

/// Where to hold: before the batch that runs a statement like `sql` for the
/// `occurrence`-th time on a connection (1 = the first time). "Like" means the
/// same pg_query fingerprint, which ignores constants: an ORM that puts values
/// in the SQL text (a new `updated_at` on every run) still matches (D-130).
/// With an empty `fingerprint`, only the exact text matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldPoint {
    pub sql: String,
    pub fingerprint: String,
    pub occurrence: u32,
}

impl HoldPoint {
    /// Does a run of `sql` count as a run of this hold point?
    fn matches(&self, sql: &str) -> bool {
        if sql == self.sql {
            return true;
        }
        if self.fingerprint.is_empty() {
            return false;
        }
        // Only called while the gate is armed, so the parse cost is paid
        // only during a gated run. A statement that does not parse never
        // matches.
        pg_query::fingerprint(sql, 0, pg_query::FingerprintOptions::FULL_RELNAME)
            .is_ok_and(|f| f.hex == self.fingerprint)
    }
}

/// Why a held copy was let go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Release {
    /// The other copy reached the same write: both reads are done.
    SecondCopy,
    /// Someone waited on a lock the held copy owns, so the other copy could
    /// never arrive (D-007, D-072).
    LockWait,
    /// Nothing else happened within the hard timeout.
    Timeout,
    /// The held connection closed (the app or Postgres dropped it) before any
    /// release. Seen when the second copy arrives, or at `disarm`.
    Closed,
}

/// What happened between `arm` and `disarm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outcome {
    /// A copy was held. False if no copy reached the hold point at a batch start.
    pub held: bool,
    /// How the hold ended. `None` if nothing was held, or the hold was still
    /// open at `disarm` (the proxy stopped).
    pub release: Option<Release>,
    /// From the start of the hold to its release.
    pub held_for: Duration,
    /// A connection ran the hold point inside a batch, where the gate never
    /// holds (AGENTS.md: never inside a pipeline).
    pub pipelined: bool,
}

/// What a connection must do at a batch start.
pub enum Arrival {
    /// Go on.
    Pass,
    /// Wait for the release: hand this to [`Gate::wait`].
    Wait(Waiter),
}

/// A held connection's ticket: the release signal.
pub struct Waiter {
    released: oneshot::Receiver<()>,
}

/// Shared by every connection and the attack driver. Clones share one state.
#[derive(Clone)]
pub struct Gate {
    state: Arc<Mutex<State>>,
    /// The hard timeout for one hold (D-114).
    pub hold_timeout: Duration,
    /// The lock watcher's settings; `None` means timeout only (tests).
    pub monitor: Option<Arc<Monitor>>,
}

#[derive(Default)]
struct State {
    point: Option<HoldPoint>,
    /// Runs of the hold point's SQL per connection since `arm`.
    counts: HashMap<u64, u32>,
    /// Connections that reached the hold point at a batch start.
    arrived: HashSet<u64>,
    /// The held connection's release signal; taken by whoever releases it.
    release_tx: Option<oneshot::Sender<()>>,
    held_since: Option<Instant>,
    outcome: Outcome,
    /// True after a release: the gate is spent until the next `arm`.
    done: bool,
}

impl Gate {
    pub fn new(hold_timeout: Duration, monitor: Option<Monitor>) -> Self {
        Gate {
            state: Arc::new(Mutex::new(State::default())),
            hold_timeout,
            monitor: monitor.map(Arc::new),
        }
    }

    /// Lock the state. A panic while the lock was held cannot leave the state
    /// half-changed in a way that matters here, so a poisoned lock is used as is.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start a new attack pair: forget the last one and hold at `point`.
    pub fn arm(&self, point: HoldPoint) {
        *self.state() = State {
            point: Some(point),
            ..State::default()
        };
    }

    /// End the pair: stop holding and return what happened. A connection still
    /// waiting is let go (its signal is dropped).
    pub fn disarm(&self) -> Outcome {
        let mut state = self.state();
        // A hold whose waiter is gone: its connection closed mid-hold.
        if !state.done && state.release_tx.as_ref().is_some_and(|tx| tx.is_closed()) {
            finish(&mut state, Release::Closed);
        }
        let outcome = state.outcome;
        *state = State::default();
        outcome
    }

    /// A connection is about to forward the first message of a batch, and that
    /// message runs (or prepares) `sql`.
    pub fn arrive(&self, conn: u64, sql: &str) -> Arrival {
        let mut state = self.state();
        let state = &mut *state;
        let Some(point) = &state.point else {
            return Arrival::Pass;
        };
        if state.done || !point.matches(sql) {
            return Arrival::Pass;
        }
        let ran = state.counts.get(&conn).copied().unwrap_or(0);
        if ran + 1 != point.occurrence || !state.arrived.insert(conn) {
            return Arrival::Pass;
        }
        match state.release_tx.take() {
            // The second copy: let the first one go, and go on. If the send
            // fails, the held copy's connection already closed.
            Some(tx) => {
                let release = match tx.send(()) {
                    Ok(()) => Release::SecondCopy,
                    Err(()) => Release::Closed,
                };
                finish(state, release);
                Arrival::Pass
            }
            // The first copy: hold it.
            None => {
                let (tx, rx) = oneshot::channel();
                state.release_tx = Some(tx);
                state.held_since = Some(Instant::now());
                state.outcome.held = true;
                Arrival::Wait(Waiter { released: rx })
            }
        }
    }

    /// A connection forwarded a run of `sql` (a Query or an Execute).
    pub fn ran(&self, conn: u64, sql: &str) {
        let mut state = self.state();
        let state = &mut *state;
        let Some(point) = &state.point else {
            return;
        };
        if !point.matches(sql) {
            return;
        }
        let count = state.counts.entry(conn).or_insert(0);
        *count += 1;
        // It reached the hold point without arriving at a batch start: it was
        // pipelined, so the gate could not hold it.
        if *count == point.occurrence && !state.arrived.contains(&conn) && !state.done {
            state.outcome.pipelined = true;
        }
    }

    /// Wait until the held connection may go on: the second copy arrived,
    /// `lock_wait` finished (someone waits on this copy's lock), or the hard
    /// timeout passed. Cancel-safe: dropping this future (shutdown) just stops
    /// the hold.
    pub async fn wait(&self, waiter: Waiter, lock_wait: impl Future<Output = ()>) -> Release {
        let release = tokio::select! {
            // An error means the signal was dropped: `disarm` ended the pair.
            // Either way, go on.
            _ = waiter.released => return Release::SecondCopy,
            () = lock_wait => Release::LockWait,
            () = tokio::time::sleep(self.hold_timeout) => Release::Timeout,
        };
        let mut state = self.state();
        // The second copy may have arrived at the same moment; it already
        // recorded its release.
        if !state.done {
            state.release_tx = None;
            finish(&mut state, release);
        }
        release
    }
}

/// Record the release and spend the gate.
fn finish(state: &mut State, release: Release) {
    state.done = true;
    state.outcome.release = Some(release);
    if let Some(since) = state.held_since {
        state.outcome.held_for = since.elapsed();
    }
}

/// Read a connection's backend pid; `None` until `BackendKeyData` was seen.
pub fn pid_of(pid: &BackendPid) -> Option<u32> {
    match pid.load(Ordering::SeqCst) {
        0 => None,
        pid => Some(pid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;

    const WRITE: &str = "UPDATE coupons SET used = true WHERE code = $1";

    fn armed(timeout_s: u64) -> Gate {
        let gate = Gate::new(Duration::from_secs(timeout_s), None);
        gate.arm(HoldPoint {
            sql: WRITE.into(),
            fingerprint: String::new(),
            occurrence: 1,
        });
        gate
    }

    fn must_wait(arrival: Arrival) -> Waiter {
        match arrival {
            Arrival::Wait(w) => w,
            Arrival::Pass => panic!("expected to wait"),
        }
    }

    fn passes(arrival: Arrival) -> bool {
        matches!(arrival, Arrival::Pass)
    }

    #[tokio::test(start_paused = true)]
    async fn the_second_copy_releases_the_first() {
        let gate = armed(3);
        assert!(passes(
            gate.arrive(1, "SELECT used FROM coupons WHERE code = $1")
        ));
        let waiter = must_wait(gate.arrive(1, WRITE));
        let held = tokio::spawn({
            let gate = gate.clone();
            async move { gate.wait(waiter, pending()).await }
        });
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(passes(gate.arrive(2, WRITE)), "the second copy goes on");
        assert_eq!(held.await.expect("task"), Release::SecondCopy);
        let outcome = gate.disarm();
        assert_eq!(
            outcome,
            Outcome {
                held: true,
                release: Some(Release::SecondCopy),
                held_for: Duration::from_millis(250),
                pipelined: false,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lock_wait_releases_the_first() {
        let gate = armed(3);
        let waiter = must_wait(gate.arrive(1, WRITE));
        let lock_wait = tokio::time::sleep(Duration::from_millis(40));
        assert_eq!(gate.wait(waiter, lock_wait).await, Release::LockWait);
        // Spent: a later copy is not held.
        assert!(passes(gate.arrive(2, WRITE)));
        let outcome = gate.disarm();
        assert_eq!(outcome.release, Some(Release::LockWait));
        assert_eq!(outcome.held_for, Duration::from_millis(40));
    }

    #[tokio::test(start_paused = true)]
    async fn the_hard_timeout_releases_the_first() {
        let gate = armed(3);
        let waiter = must_wait(gate.arrive(1, WRITE));
        let start = Instant::now();
        assert_eq!(gate.wait(waiter, pending()).await, Release::Timeout);
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        assert_eq!(gate.disarm().release, Some(Release::Timeout));
    }

    #[tokio::test(start_paused = true)]
    async fn disarm_lets_a_waiting_copy_go() {
        let gate = armed(3);
        let waiter = must_wait(gate.arrive(1, WRITE));
        let outcome = gate.disarm();
        assert_eq!(outcome.release, None);
        let start = Instant::now();
        gate.wait(waiter, pending()).await;
        assert_eq!(start.elapsed(), Duration::ZERO, "no timeout needed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_copy_that_closes_is_reported_as_closed() {
        // The held connection drops mid-hold: its wait future is cancelled.
        let gate = armed(3);
        let waiter = must_wait(gate.arrive(1, WRITE));
        let held = tokio::spawn({
            let gate = gate.clone();
            async move { gate.wait(waiter, pending()).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        held.abort();
        let _ = held.await;
        // The second copy still goes on, but did not release anything.
        assert!(passes(gate.arrive(2, WRITE)));
        let outcome = gate.disarm();
        assert!(outcome.held);
        assert_eq!(outcome.release, Some(Release::Closed));

        // Closed with no second copy: `disarm` sees it too.
        let gate = armed(3);
        drop(must_wait(gate.arrive(1, WRITE)));
        assert_eq!(gate.disarm().release, Some(Release::Closed));
    }

    #[tokio::test]
    async fn occurrence_counts_runs_per_connection() {
        let gate = Gate::new(Duration::from_secs(3), None);
        gate.arm(HoldPoint {
            sql: WRITE.into(),
            fingerprint: String::new(),
            occurrence: 2,
        });
        // Connection 1 runs the write once: not yet the hold point.
        assert!(passes(gate.arrive(1, WRITE)));
        gate.ran(1, WRITE);
        // Another connection's first run is not its 2nd either.
        assert!(passes(gate.arrive(2, WRITE)));
        // Connection 1's second run is.
        let _waiter = must_wait(gate.arrive(1, WRITE));
    }

    #[test]
    fn unarmed_or_other_sql_passes() {
        let gate = Gate::new(Duration::from_secs(3), None);
        assert!(passes(gate.arrive(1, WRITE)), "not armed");
        let gate = armed(3);
        assert!(passes(gate.arrive(1, "UPDATE other SET a = 1")));
        assert!(!gate.disarm().held);
    }

    #[test]
    fn the_same_connection_never_releases_itself() {
        let gate = armed(3);
        let _waiter = must_wait(gate.arrive(1, WRITE));
        // A second batch start from the same connection (it cannot happen
        // while it waits, but the gate must not count it as the other copy).
        assert!(passes(gate.arrive(1, WRITE)));
        assert_eq!(gate.disarm().release, None);
    }

    #[test]
    fn a_run_inside_a_batch_is_reported_as_pipelined() {
        let gate = armed(3);
        // Connection 1 ran the write without a batch start (no arrive call).
        gate.ran(1, WRITE);
        let outcome = gate.disarm();
        assert!(outcome.pipelined && !outcome.held);
        // A run after arriving at a batch start is not pipelined.
        let gate = armed(3);
        let _waiter = must_wait(gate.arrive(1, WRITE));
        gate.ran(1, WRITE);
        assert!(!gate.disarm().pipelined);
    }

    /// Medusa (MikroORM) puts values in the SQL text, and `updated_at` is new
    /// on every run, so the exact text never comes back (D-130).
    #[test]
    fn a_new_constant_still_matches_by_fingerprint() {
        let recorded = "update promotion set used = 1, updated_at = '2026-12-23T21:34:11.427Z' where id = 'p1'";
        let fingerprint =
            pg_query::fingerprint(recorded, 0, pg_query::FingerprintOptions::FULL_RELNAME)
                .expect("parses")
                .hex;
        let gate = Gate::new(Duration::from_secs(3), None);
        gate.arm(HoldPoint {
            sql: recorded.into(),
            fingerprint,
            occurrence: 2,
        });
        let first = "update promotion set used = 1, updated_at = '2026-12-23T21:34:27.881Z' where id = 'p1'";
        let second = "update promotion set used = 2, updated_at = '2026-12-23T21:34:28.002Z' where id = 'p1'";
        // The first run of the shape on connection 1 is not the 2nd.
        assert!(passes(gate.arrive(1, first)));
        gate.ran(1, first);
        // Another table or another column list is another shape.
        assert!(passes(
            gate.arrive(1, "update cart set used = 1 where id = 'c1'")
        ));
        assert!(passes(
            gate.arrive(1, "update promotion set used = 1 where id = 'p1'")
        ));
        assert!(passes(gate.arrive(1, "not sql at all")));
        let _waiter = must_wait(gate.arrive(1, second));
    }
}
