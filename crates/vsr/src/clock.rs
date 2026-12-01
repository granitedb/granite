//! Clock synchronisation (document 02 section 6): the samples of the peers'
//! wall clocks, and Marzullo's algorithm over them.
//!
//! Every replica pings every other one each [`PING_INTERVAL`]. A ping
//! carries the sender's monotonic clock; the pong echoes it with the
//! answering replica's wall clock. The round trip, measured on the
//! monotonic clock, bounds when the peer read its wall clock, so a pong
//! places the peer's wall clock within half the round trip of a value.
//! [`Clock`] keeps each peer's latest sample, as an offset from this
//! replica's monotonic clock, so that a step of this replica's wall clock
//! moves every sample with it; a sample older than [`WINDOW`] is not used.
//!
//! Each sample, and this replica's own clock, is an interval of offsets from
//! this replica's wall clock, widened by [`TOLERANCE`] either way.
//! Marzullo's algorithm finds the smallest interval within the most of them.
//! When a replication quorum of clocks agree on it, this replica's own
//! among them, the clock is synchronised, and the synchronised clock is the
//! wall clock moved into that interval. When a quorum agrees on it without
//! this replica's clock, that clock is outside: a primary then assigns no
//! timestamps and steps down.
//!
//! Only this module reads the wall clock (`tools/lint.py`); only the primary
//! asks it for the time, and the value travels in the prepare.
//!
//! shortcut: each replica samples its own peers, while document 02 has one
//! sampler per pair of nodes, shared read-only by the node's shards; share
//! it once a node hosts several groups (document 04).

use granite_io::Time;

const MILLISECOND: u64 = 1_000_000;
/// How often a replica pings each other replica.
pub const PING_INTERVAL: u64 = 100 * MILLISECOND;
/// How old a sample may be, on the monotonic clock, and still count.
pub const WINDOW: u64 = 10 * PING_INTERVAL;
/// How far apart two clocks may be and still agree, either way: well above
/// the sub-millisecond discipline of document 02 section 0, far below a
/// clock that is a second out.
pub const TOLERANCE: u64 = 10 * MILLISECOND;

/// The interval of offsets that `sources` of the intervals given contain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interval {
    pub lower: i128,
    pub upper: i128,
    pub sources: u32,
}

/// Marzullo's algorithm: the smallest interval within the most of the
/// closed `intervals`, as (lower, upper). Intervals that only touch agree.
/// `edges` is scratch space, so that a caller allocates nothing per call.
pub fn marzullo(intervals: &[(i128, i128)], edges: &mut Vec<(i128, bool)>) -> Interval {
    edges.clear();
    for &(lower, upper) in intervals {
        assert!(lower <= upper);
        edges.push((lower, false));
        edges.push((upper, true));
    }
    // At equal offsets lower edges, `false`, come first.
    edges.sort_unstable();
    let mut best = Interval {
        lower: 0,
        upper: 0,
        sources: 0,
    };
    let mut count = 0;
    for (i, &(offset, upper)) in edges.iter().enumerate() {
        if upper {
            count -= 1;
            continue;
        }
        count += 1;
        // The interval runs to the next edge: its own upper edge is later.
        let end = edges[i + 1].0;
        if count > best.sources || count == best.sources && end - offset < best.upper - best.lower {
            best = Interval {
                lower: offset,
                upper: end,
                sources: count,
            };
        }
    }
    best
}

/// Why a replica has no synchronised clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsynchronized {
    /// Fewer than a replication quorum of clocks agree.
    NoQuorum,
    /// A replication quorum of clocks agree on an interval that this
    /// replica's own clock is outside of.
    Outside,
}

/// A peer's wall clock, as one pong measured it.
#[derive(Clone, Copy, Debug)]
struct Sample {
    /// This replica's monotonic clock when the pong came.
    at: u64,
    /// The peer's wall clock then, less `at`.
    base: i128,
    /// Half the round trip: how far the peer's wall clock may be from
    /// `base + at` then.
    error: u64,
}

/// The samples of the peers' wall clocks of one replica.
pub struct Clock {
    replica: u8,
    /// By replica index; this replica's own entry stays empty.
    samples: Vec<Option<Sample>>,
    intervals: Vec<(i128, i128)>,
    edges: Vec<(i128, bool)>,
}

impl Clock {
    /// The clock of `replica` in a group of `replicas`, with no sample.
    pub fn new(replica: u8, replicas: u8) -> Self {
        assert!(replica < replicas);
        let n = usize::from(replicas);
        Clock {
            replica,
            samples: vec![None; n],
            intervals: Vec::with_capacity(n),
            edges: Vec::with_capacity(2 * n),
        }
    }

    /// A pong from replica `from`, which read its wall clock as `realtime`
    /// answering a ping sent at this replica's monotonic `sent`. A pong for
    /// a ping not sent within [`WINDOW`] is ignored.
    pub fn learn<T: Time>(&mut self, time: &T, from: u8, sent: u64, realtime: u64) {
        let now = time.monotonic();
        if from == self.replica || sent > now || now - sent > WINDOW {
            return;
        }
        let error = (now - sent).div_ceil(2);
        let base = i128::from(realtime) + i128::from(error) - i128::from(now);
        self.samples[usize::from(from)] = Some(Sample {
            at: now,
            base,
            error,
        });
    }

    /// This replica's wall clock, in nanoseconds since the epoch, moved into
    /// the interval that at least `quorum` clocks agree on, its own among
    /// them.
    pub fn realtime_synchronized<T: Time>(
        &mut self,
        time: &T,
        quorum: u32,
    ) -> Result<u64, Unsynchronized> {
        let (now, wall) = (time.monotonic(), i128::from(time.realtime()));
        let tolerance = i128::from(TOLERANCE);
        self.intervals.clear();
        self.intervals.push((-tolerance, tolerance));
        for s in self.samples.iter().flatten() {
            if now - s.at <= WINDOW {
                let offset = s.base + i128::from(now) - wall;
                let width = i128::from(s.error) + tolerance;
                self.intervals.push((offset - width, offset + width));
            }
        }
        // shortcut: of two disjoint intervals with as many sources, the
        // smaller wins, so in a group of six whose clocks split three and
        // three this clock may be outside though its half is a quorum too;
        // no answer is right then, and the cost is one view change.
        let agreed = marzullo(&self.intervals, &mut self.edges);
        if agreed.sources < quorum {
            return Err(Unsynchronized::NoQuorum);
        }
        // The interval has constant agreement, so it meets this replica's
        // own interval exactly when its own clock is one of its sources.
        if agreed.lower > tolerance || agreed.upper < -tolerance {
            return Err(Unsynchronized::Outside);
        }
        let synchronized = wall + 0.clamp(agreed.lower, agreed.upper);
        u64::try_from(synchronized).map_err(|_| Unsynchronized::NoQuorum)
    }
}

/// The wall clock a pong carries, in nanoseconds since the epoch; zero
/// before it.
pub fn pong_realtime<T: Time>(time: &T) -> u64 {
    u64::try_from(time.realtime()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(intervals: &[(i128, i128)]) -> Interval {
        marzullo(intervals, &mut Vec::new())
    }

    fn interval(lower: i128, upper: i128, sources: u32) -> Interval {
        Interval {
            lower,
            upper,
            sources,
        }
    }

    #[test]
    fn marzullo_of_agreeing_intervals_is_their_intersection() {
        assert_eq!(run(&[(0, 10), (2, 12), (-5, 8)]), interval(2, 8, 3));
        assert_eq!(run(&[(4, 4), (0, 10)]), interval(4, 4, 2));
        // Touching closed intervals agree at the point they share.
        assert_eq!(run(&[(0, 5), (5, 9)]), interval(5, 5, 2));
    }

    #[test]
    fn marzullo_of_partially_agreeing_intervals_takes_the_most_sources() {
        // Marzullo's example: [8, 12], [11, 13], [10, 12] agree on [11, 12].
        assert_eq!(run(&[(8, 12), (11, 13), (10, 12)]), interval(11, 12, 3));
        // An outlier is left out.
        assert_eq!(run(&[(0, 10), (2, 12), (100, 110)]), interval(2, 10, 2));
        // Two of five on one side, three on the other.
        let five = [(0, 4), (1, 5), (20, 30), (22, 28), (25, 40)];
        assert_eq!(run(&five), interval(25, 28, 3));
    }

    #[test]
    fn marzullo_of_disjoint_intervals_has_one_source_and_the_smallest_interval() {
        assert_eq!(run(&[(0, 10), (20, 25), (40, 60)]), interval(20, 25, 1));
        assert_eq!(run(&[]), interval(0, 0, 0));
    }

    /// A clock reading set by the test.
    struct At(u64, i64);

    impl Time for At {
        fn monotonic(&self) -> u64 {
            self.0
        }

        fn realtime(&self) -> i64 {
            self.1
        }
    }

    const MS: u64 = MILLISECOND;
    const WALL: i64 = 1_000_000 * MS as i64;

    #[test]
    fn a_quorum_that_agrees_synchronises_and_one_without_this_clock_puts_it_outside() {
        let mut clock = Clock::new(0, 3);
        let now = At(5 * MS, WALL);
        assert_eq!(
            clock.realtime_synchronized(&now, 2),
            Err(Unsynchronized::NoQuorum)
        );
        // Replica 1 reads 3 ms ahead; the round trip was 2 ms.
        clock.learn(&now, 1, 3 * MS, (WALL as u64) + 2 * MS);
        assert_eq!(clock.realtime_synchronized(&now, 2), Ok(WALL as u64));
        // With replicas 1 and 2 a second ahead, this clock is outside.
        let mut clock = Clock::new(0, 3);
        for peer in [1, 2] {
            clock.learn(&now, peer, 5 * MS, WALL as u64 + 1_000 * MS);
        }
        assert_eq!(
            clock.realtime_synchronized(&now, 2),
            Err(Unsynchronized::Outside)
        );
        // Two clocks that disagree with each other and with this one.
        let mut clock = Clock::new(0, 3);
        clock.learn(&now, 1, 5 * MS, WALL as u64 + 1_000 * MS);
        clock.learn(&now, 2, 5 * MS, WALL as u64 - 1_000 * MS);
        assert_eq!(
            clock.realtime_synchronized(&now, 2),
            Err(Unsynchronized::NoQuorum)
        );
    }

    #[test]
    fn the_synchronised_clock_moves_into_the_agreed_interval_and_samples_age_out() {
        let mut clock = Clock::new(0, 3);
        let now = At(0, WALL);
        // Both peers read 15 ms ahead: they agree on [5, 25] ms, which
        // meets this clock's [-10, 10] ms on [5, 10] ms.
        for peer in [1, 2] {
            clock.learn(&now, peer, 0, WALL as u64 + 15 * MS);
        }
        assert_eq!(
            clock.realtime_synchronized(&now, 3),
            Ok(WALL as u64 + 5 * MS)
        );
        // A step of this replica's wall clock moves the samples with it.
        let stepped = At(0, WALL + 60 * MS as i64);
        assert_eq!(
            clock.realtime_synchronized(&stepped, 2),
            Err(Unsynchronized::Outside)
        );
        // Past the window the samples no longer count.
        let later = At(WINDOW + 1, WALL);
        assert_eq!(
            clock.realtime_synchronized(&later, 2),
            Err(Unsynchronized::NoQuorum)
        );
        // A pong for a ping never sent, or from this replica, is ignored.
        let mut clock = Clock::new(0, 3);
        clock.learn(&now, 1, 1, WALL as u64);
        clock.learn(&now, 0, 0, WALL as u64);
        assert_eq!(
            clock.realtime_synchronized(&now, 2),
            Err(Unsynchronized::NoQuorum)
        );
    }
}
