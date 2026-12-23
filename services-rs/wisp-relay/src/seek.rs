//! Finding a relay's cursor for a point in time.
//!
//! Relays number events independently, so another relay's cursor means nothing
//! and a stored checkpoint is as old as that relay's last turn. A failover
//! searches for the time instead. Landing early only replays events, which is
//! harmless: site work re-reads the authoritative record.

use std::{future::Future, time::Duration};

use anyhow::{Result, ensure};
use tokio::time::Instant;

/// How far before the source relay's safe event time the target starts.
pub const FAILOVER_REWIND_MS: i64 = 5 * 60_000;

/// The first event a relay delivers after a cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub seq: u64,
    pub time_ms: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct SeekLimits {
    /// Accept a cursor at most this far behind the target.
    pub tolerance_ms: i64,
    pub max_probes: u32,
    /// Assumed event rate, used only to size the first step back.
    pub min_events_per_second: u64,
    pub deadline: Duration,
    pub probe_timeout: Duration,
}

impl Default for SeekLimits {
    fn default() -> Self {
        Self {
            tolerance_ms: 60_000,
            max_probes: 48,
            min_events_per_second: 100,
            // Well inside the 60 s liveness window.
            deadline: Duration::from_secs(30),
            probe_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    /// The relay delivers events after this sequence.
    pub cursor: u64,
    /// Time of the first event after `cursor`.
    pub time_ms: i64,
    pub probes: u32,
    /// The target time is no longer retained; `cursor` precedes the oldest event.
    pub beyond_retention: bool,
}

/// Find a cursor whose next event is at or before `target_ms`, as close to it
/// as the tolerance asks. Relay times are not strictly monotonic; the caller's
/// rewind margin absorbs small inversions.
pub async fn seek_by_time<P, F>(probe: P, target_ms: i64, limits: SeekLimits) -> Result<Found>
where
    P: Fn(Option<u64>, Duration) -> F,
    F: Future<Output = Result<Position>>,
{
    let deadline = Instant::now() + limits.deadline;
    let mut probes = 0;
    let mut at = async |cursor: Option<u64>| {
        ensure!(
            probes < limits.max_probes,
            "Relay seek exceeded its probe budget"
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "Relay seek exceeded its deadline");
        probes += 1;
        let position = probe(cursor, limits.probe_timeout.min(remaining)).await?;
        anyhow::Ok((position, probes))
    };

    let (head, used) = at(None).await?;
    if head.time_ms <= target_ms {
        return Ok(Found {
            cursor: head.seq.saturating_sub(1),
            time_ms: head.time_ms,
            probes: used,
            beyond_retention: false,
        });
    }

    // Step back, doubling, to a cursor at or before the target.
    let behind_ms = (head.time_ms - target_ms) as u64;
    let mut step = (behind_ms.saturating_mul(limits.min_events_per_second))
        .div_ceil(1_000)
        .max(1_000);
    let mut high = head.seq;
    let mut found = loop {
        let cursor = high.saturating_sub(step);
        let (position, used) = at(Some(cursor)).await?;
        // A cursor older than retention is answered from the oldest event.
        let jumped = position.seq.saturating_sub(cursor) > step;
        let reached = position.time_ms <= target_ms;
        if reached || jumped || cursor == 0 {
            let found = Found {
                cursor,
                time_ms: position.time_ms,
                probes: used,
                beyond_retention: !reached,
            };
            if !reached {
                return Ok(found);
            }
            break found;
        }
        high = cursor;
        step = step.saturating_mul(2);
    };

    while high - found.cursor > 1
        && target_ms - found.time_ms > limits.tolerance_ms
        && found.probes < limits.max_probes
        && Instant::now() < deadline
    {
        let middle = found.cursor + (high - found.cursor) / 2;
        let (position, used) = at(Some(middle)).await?;
        found.probes = used;
        if position.time_ms <= target_ms {
            found.cursor = middle;
            found.time_ms = position.time_ms;
        } else {
            high = middle;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const T0: i64 = 1_790_726_400_000;

    /// A relay retaining `oldest..=head`, with event `base` at `T0`.
    struct Simulated {
        base: u64,
        oldest: u64,
        head: u64,
        rate: u64,
        jitter_ms: i64,
        latency: Duration,
        probes: RefCell<Vec<Option<u64>>>,
    }

    impl Simulated {
        fn new(base: u64, oldest: u64, head: u64, rate: u64) -> Self {
            Self {
                base,
                oldest,
                head,
                rate,
                jitter_ms: 0,
                latency: Duration::ZERO,
                probes: RefCell::default(),
            }
        }

        fn time_of(&self, seq: u64) -> i64 {
            let jitter = ((seq * 7919) % 3) as i64 - 1;
            T0 + ((seq - self.base) * 1_000 / self.rate) as i64 + jitter * self.jitter_ms
        }

        async fn probe(&self, cursor: Option<u64>) -> Result<Position> {
            self.probes.borrow_mut().push(cursor);
            tokio::time::sleep(self.latency).await;
            let seq = cursor.map_or(self.head, |c| (c + 1).clamp(self.oldest, self.head));
            Ok(Position {
                seq,
                time_ms: self.time_of(seq),
            })
        }

        async fn seek(&self, target_ms: i64, limits: SeekLimits) -> Result<Found> {
            seek_by_time(|cursor, _| self.probe(cursor), target_ms, limits).await
        }
    }

    #[tokio::test]
    async fn lands_just_behind_the_target() {
        // 26 h at 300 events/s, like the secondary relay.
        let relay = Simulated::new(16_000_000_000, 16_000_000_000, 16_028_080_000, 300);
        let target = T0 + 20 * 3_600_000;
        let found = relay.seek(target, SeekLimits::default()).await.unwrap();
        assert!(!found.beyond_retention);
        assert!((0..=60_000).contains(&(target - found.time_ms)));
        assert_eq!(found.time_ms, relay.time_of(found.cursor + 1));
        assert_eq!(found.probes as usize, relay.probes.borrow().len());
    }

    #[tokio::test]
    async fn starts_from_the_head_of_a_relay_behind_the_target() {
        let relay = Simulated::new(1_000, 1_000, 2_000, 1);
        let head = relay.time_of(2_000);
        assert_eq!(
            relay
                .seek(head + 5_000, SeekLimits::default())
                .await
                .unwrap(),
            Found {
                cursor: 1_999,
                time_ms: head,
                probes: 1,
                beyond_retention: false
            }
        );
    }

    #[tokio::test]
    async fn reports_a_time_beyond_retention() {
        let relay = Simulated::new(0, 5_000_000, 6_000_000, 100);
        let found = relay.seek(T0 + 1_000, SeekLimits::default()).await.unwrap();
        assert!(found.beyond_retention);
        assert_eq!(found.time_ms, relay.time_of(5_000_000));
    }

    #[tokio::test]
    async fn jitter_never_puts_the_cursor_past_the_target() {
        let mut relay = Simulated::new(0, 0, 10_000_000, 400);
        relay.jitter_ms = 2_000;
        let target = T0 + 3 * 3_600_000;
        let limits = SeekLimits {
            tolerance_ms: 5_000,
            ..SeekLimits::default()
        };
        let found = relay.seek(target, limits).await.unwrap();
        assert!((0..=5_000).contains(&(target - found.time_ms)));
    }

    #[tokio::test]
    async fn fails_when_the_probe_budget_ends_first() {
        let endless = |cursor: Option<u64>, _| async move {
            Ok(Position {
                seq: cursor.unwrap_or(1_000_000_000_000) + 1,
                time_ms: T0 + 1_000_000_000,
            })
        };
        let limits = SeekLimits {
            max_probes: 4,
            ..SeekLimits::default()
        };
        let error = seek_by_time(endless, T0, limits).await.unwrap_err();
        assert!(error.to_string().contains("probe budget"));
    }

    #[tokio::test(start_paused = true)]
    async fn the_deadline_caps_probes_and_the_whole_search() {
        let limits = SeekLimits {
            deadline: Duration::from_millis(1_000),
            probe_timeout: Duration::from_secs(5),
            ..SeekLimits::default()
        };
        let slow = |cursor: Option<u64>, timeout: Duration| async move {
            assert!(timeout <= Duration::from_millis(1_000));
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok(Position {
                seq: cursor.unwrap_or(1_000_000_000) + 1,
                time_ms: T0 + 1_000_000_000,
            })
        };
        let error = seek_by_time(slow, T0, limits).await.unwrap_err();
        assert!(error.to_string().contains("deadline"));
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_the_best_cursor_when_the_deadline_ends_the_bisection() {
        let mut relay = Simulated::new(0, 0, 100_000_000, 300);
        relay.latency = Duration::from_secs(1);
        let target = T0 + 10 * 3_600_000;
        let limits = SeekLimits {
            tolerance_ms: 1,
            deadline: Duration::from_secs(6),
            ..SeekLimits::default()
        };
        let started = Instant::now();
        let found = relay.seek(target, limits).await.unwrap();
        assert!(found.time_ms <= target);
        assert!(started.elapsed() <= Duration::from_secs(7));
    }

    #[tokio::test]
    async fn propagates_probe_failures() {
        let down = |_, _| async { anyhow::bail!("relay unreachable") };
        let error = seek_by_time(down, T0, SeekLimits::default())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "relay unreachable");
    }
}
