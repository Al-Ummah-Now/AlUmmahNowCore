//! What the engine knows about the internet line: how big the next piece may be, whether the line
//! is slow, and how long an upload still takes.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

/// The smallest piece while a line works.
pub(crate) const MIN_PIECE: u64 = 256 * 1024;
/// The biggest piece, whatever the server recommends.
pub(crate) const MAX_PIECE: u64 = 64 * 1024 * 1024;
/// The smallest piece on a line that breaks before `MIN_PIECE` gets through, again and again.
const LAST_RESORT_PIECE: u64 = 64 * 1024;
/// Breaks in a row, without a byte accepted, before pieces go below [`MIN_PIECE`].
const FRUITLESS_BREAKS: u32 = 3;
/// What was said about the line is not said any more this long after the last piece.
const FORGOTTEN_AFTER: Duration = Duration::from_secs(600);

/// The line all uploads of an engine share.
#[derive(Debug)]
pub(crate) struct Line {
    /// How long sending one piece should take.
    piece_time: Duration,
    /// Below this many bytes per second the line is slow.
    slow_below: u64,
    piece: u64,
    /// Bytes per second of the last piece; `None` when nothing came through since a break.
    speed: Option<f64>,
    slow: Option<bool>,
    /// The person is told that the line is slow, or good again, after this much sending.
    tell_after: Duration,
    told_slow: bool,
    /// Time spent sending while the line was the opposite of what the person is told.
    otherwise: Duration,
    last_accepted: Option<Instant>,
    fruitless: u32,
}

impl Line {
    pub fn new(piece_time: Duration, slow_below: u64, tell_after: Duration) -> Self {
        Self {
            piece_time: piece_time.max(Duration::from_millis(1)),
            slow_below,
            piece: MIN_PIECE,
            speed: None,
            slow: None,
            tell_after,
            told_slow: false,
            otherwise: Duration::ZERO,
            last_accepted: None,
            fruitless: 0,
        }
    }

    /// The size of the next piece, at most `max` (the server's recommendation).
    pub fn piece(&self, max: u64) -> u64 {
        self.piece.min(max)
    }

    /// Whether to tell the person that the line is slow. Unlike [`Self::slow`] it follows the line only
    /// after `tell_after` of sending, so it does not come and go with every piece.
    pub fn tells_slow(&self) -> bool {
        self.told_slow
            && self
                .last_accepted
                .is_some_and(|at| at.elapsed() < FORGOTTEN_AFTER)
    }

    /// `None` until something was measured on this line.
    pub fn slow(&self) -> Option<bool> {
        self.slow
    }

    /// How long a piece of `len` bytes may be silent on a line that works. The system takes bytes long
    /// before they are on the line, so that is up to as long as the whole piece takes.
    pub fn silence(&self, len: u64) -> Duration {
        let secs = match self.speed {
            Some(speed) => 2.0 * len as f64 / speed.max(1.0),
            // As if at 2.7 kB/s; the time scale of the tests is in `piece_time`
            None => 3.0 * len.min(MIN_PIECE) as f64 / 8000.0 * self.piece_time.as_secs_f64() / 25.0,
        };
        Duration::from_secs_f64(secs.min(3600.0))
    }

    /// Another network: nothing measured on the old one counts. What the person is told changes only
    /// once the new one was measured.
    pub fn forget(&mut self) {
        *self = Self {
            told_slow: self.tells_slow(),
            last_accepted: self.last_accepted,
            ..Self::new(self.piece_time, self.slow_below, self.tell_after)
        };
    }

    /// A piece of `len` bytes was accepted `took` after its request began, while `active` uploads
    /// shared the line. `cap`: the bandwidth limit the person set, which is not the line's doing.
    pub fn accepted(&mut self, len: u64, took: Duration, active: usize, cap: Option<u64>) {
        self.fruitless = 0;
        let secs = took.as_secs_f64().max(0.001);
        let speed = len as f64 / secs;
        self.speed = Some(speed);
        let wanted = (speed * self.piece_time.as_secs_f64()) as u64 / MIN_PIECE * MIN_PIECE;
        let wanted = wanted.clamp(MIN_PIECE, MAX_PIECE);
        if wanted > self.piece.saturating_add(self.piece / 2) {
            // Only a full piece says that the line takes more. One that was over in no time says
            // little, except that the line is far from its limit: the next is much bigger.
            if len >= self.piece {
                let step = if took < self.piece_time / 10 { 16 } else { 2 };
                self.piece = wanted.min(self.piece.saturating_mul(step));
            }
        } else if wanted < self.piece - self.piece / 3 {
            self.piece = wanted;
        }

        let line = speed * active.max(1) as f64;
        let capped = cap.is_some_and(|cap| line > cap as f64 * 0.8);
        let limit = self.slow_below as f64;
        if capped || line > limit * 1.5 {
            self.slow = Some(false);
        } else if line < limit && took >= self.piece_time / 5 {
            // A short piece is mostly waiting for the answer: it does not show a slow line
            self.slow = Some(true);
        }

        self.told_slow = self.tells_slow();
        self.last_accepted = Some(Instant::now());
        if self.slow == Some(!self.told_slow) {
            // Uploads that send at the same time share it
            self.otherwise += took / active.max(1) as u32;
            if self.otherwise >= self.tell_after {
                self.told_slow = !self.told_slow;
                self.otherwise = Duration::ZERO;
            }
        } else {
            self.otherwise = Duration::ZERO;
        }
    }

    /// The connection broke or stood still. `moved`: the server had accepted bytes since the last break.
    pub fn broke(&mut self, moved: bool) {
        self.speed = None; // it may be much slower now
        self.fruitless = if moved { 1 } else { self.fruitless + 1 };
        let floor = if self.fruitless > FRUITLESS_BREAKS {
            LAST_RESORT_PIECE
        } else {
            MIN_PIECE
        };
        self.piece = (self.piece / 2).max(floor);
    }
}

/// The time an upload still takes, steady enough to show.
#[derive(Debug, Default)]
pub(crate) struct TimeLeft {
    /// When how much was saved, over the last [`WINDOW`].
    saved: VecDeque<(Instant, u64)>,
    end: Option<Instant>,
}

/// Breaks shorter than this are part of the speed; after longer ones it is measured again.
const GAP: Duration = Duration::from_secs(120);
const WINDOW: Duration = Duration::from_secs(600);

impl TimeLeft {
    /// `saved` of `total` bytes are with the server. `settle`: how long to measure before saying anything.
    pub fn saved(&mut self, now: Instant, saved: u64, total: u64, settle: Duration) {
        let stale = self
            .saved
            .back()
            .is_some_and(|(at, before)| now.duration_since(*at) > GAP || saved < *before);
        if stale {
            *self = Self::default();
        }
        self.saved.push_back((now, saved));
        while self.saved.len() > 3
            && self
                .saved
                .front()
                .is_some_and(|(at, _)| now.duration_since(*at) > WINDOW)
        {
            self.saved.pop_front();
        }
        let Some((from, first)) = self.saved.front().copied() else {
            return;
        };
        let took = now.duration_since(from);
        if took < settle || saved <= first {
            return;
        }
        let speed = (saved - first) as f64 / took.as_secs_f64();
        let measured = total.saturating_sub(saved) as f64 / speed;
        let shown = self
            .end
            .map(|end| end.saturating_duration_since(now).as_secs_f64());
        // A third of the way to the new value each time: it follows the line and does not jump
        let left = shown.map_or(measured, |shown| shown + (measured - shown) / 3.0);
        self.end = now.checked_add(Duration::from_secs_f64(left.clamp(0.0, 1e8)));
    }

    /// `None` while it cannot be told, or when nothing was saved for long.
    pub fn left(&self, now: Instant) -> Option<Duration> {
        let (last, _) = self.saved.back()?;
        if now.duration_since(*last) > GAP {
            return None;
        }
        Some(self.end?.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const MAX: u64 = MAX_PIECE;

    fn line() -> Line {
        Line::new(Duration::from_secs(25), 250_000, Duration::from_secs(60))
    }

    /// Sends pieces at `speed` until the size settles; returns the sizes.
    fn run(line: &mut Line, speed: f64, pieces: usize) -> Vec<u64> {
        (0..pieces)
            .map(|_| {
                let len = line.piece(MAX);
                line.accepted(len, Duration::from_secs_f64(len as f64 / speed), 1, None);
                len
            })
            .collect()
    }

    #[test]
    fn pieces_take_20_to_30_seconds_on_any_line() {
        for kbit in [128.0, 500.0, 1000.0, 5000.0, 15_000.0] {
            let mut l = line();
            let speed = kbit * 125.0;
            run(&mut l, speed, 12);
            let secs = l.piece(MAX) as f64 / speed;
            assert!((15.0..=38.0).contains(&secs), "{kbit} kbit/s: {secs} s");
        }
    }

    #[test]
    fn slowest_line_keeps_the_smallest_piece_and_a_fast_one_reaches_the_servers_size_in_three() {
        let mut l = line();
        assert_eq!(run(&mut l, 8000.0, 3), [MIN_PIECE; 3]);
        let mut l = line();
        assert_eq!(run(&mut l, 6_250_000.0, 4), [MIN_PIECE, 4 * MIB, MAX, MAX]);
        assert_eq!(
            l.piece(5 * MIB),
            5 * MIB,
            "the server's recommendation is the limit"
        );
    }

    #[test]
    fn size_stays_while_the_speed_wobbles_and_shrinks_at_once_when_the_line_gets_worse() {
        let mut l = line();
        run(&mut l, 1_200_000.0, 12);
        let size = l.piece(MAX);
        for speed in [1_000_000.0, 1_300_000.0, 900_000.0, 1_100_000.0] {
            run(&mut l, speed, 1);
            assert_eq!(l.piece(MAX), size);
        }
        run(&mut l, 50_000.0, 1);
        assert!(l.piece(MAX) <= 1_250_000);
        run(&mut l, 1_000_000.0, 1);
        assert!(l.piece(MAX) <= 32 * MIB, "grows step by step");
    }

    #[test]
    fn short_last_piece_does_not_make_pieces_bigger() {
        let mut l = line();
        l.accepted(1000, Duration::from_millis(1), 1, None);
        assert_eq!(l.piece(MAX), MIN_PIECE);
    }

    #[test]
    fn breaks_halve_the_piece_and_only_fruitless_ones_go_below_the_minimum() {
        let mut l = line();
        run(&mut l, 6_250_000.0, 4);
        l.broke(true);
        assert_eq!(l.piece(MAX), 32 * MIB);
        for _ in 0..20 {
            l.broke(true);
        }
        assert_eq!(l.piece(MAX), MIN_PIECE);
        for _ in 0..5 {
            l.broke(false);
        }
        assert_eq!(l.piece(MAX), LAST_RESORT_PIECE);
        run(&mut l, 100_000.0, 1);
        assert!(l.piece(MAX) > LAST_RESORT_PIECE);
    }

    #[test]
    fn silence_allowed_follows_the_measured_speed() {
        let mut l = line();
        assert_eq!(l.silence(MIN_PIECE).as_secs(), 98);
        run(&mut l, 16_000.0, 1);
        assert_eq!(l.silence(MIN_PIECE).as_secs(), 32);
        l.broke(true);
        assert_eq!(l.silence(MIN_PIECE).as_secs(), 98);
    }

    #[test]
    fn slow_is_said_only_when_measured_and_does_not_flicker() {
        let mut l = line();
        assert_eq!(l.slow(), None);
        l.accepted(MIN_PIECE, Duration::from_millis(1500), 1, None); // 170 kB/s, but over in no time
        assert_eq!(l.slow(), None);
        l.accepted(MIN_PIECE, Duration::from_secs(16), 1, None);
        assert_eq!(l.slow(), Some(true));
        l.accepted(3_000_000, Duration::from_secs(10), 1, None); // a little better
        assert_eq!(l.slow(), Some(true));
        l.accepted(5_000_000, Duration::from_secs(10), 1, None);
        assert_eq!(l.slow(), Some(false));
        l.accepted(3_000_000, Duration::from_secs(10), 1, None);
        assert_eq!(l.slow(), Some(false));
        // Three share a good line; the person's own limit is not a slow line
        l.accepted(2_000_000, Duration::from_secs(10), 3, None);
        assert_eq!(l.slow(), Some(false));
        l.accepted(1_000_000, Duration::from_secs(10), 1, Some(100_000));
        assert_eq!(l.slow(), Some(false));
        l.forget();
        assert_eq!(l.slow(), None);
    }

    #[test]
    fn person_is_told_after_a_minute_of_slow_sending_and_of_a_good_line() {
        let slow = |l: &mut Line, secs| l.accepted(16_000 * secs, Duration::from_secs(secs), 1, None);
        let good = |l: &mut Line, secs| l.accepted(1_000_000 * secs, Duration::from_secs(secs), 1, None);
        let mut l = line();
        slow(&mut l, 25);
        slow(&mut l, 25);
        assert_eq!((l.slow(), l.tells_slow()), (Some(true), false));
        good(&mut l, 5); // one good piece: the minute begins again
        slow(&mut l, 25);
        slow(&mut l, 25);
        assert!(!l.tells_slow());
        l.broke(true); // a break is not a good line
        slow(&mut l, 25);
        assert!(l.tells_slow());

        good(&mut l, 25);
        l.forget();
        assert!(l.tells_slow(), "another network is not known to be better");
        good(&mut l, 25);
        good(&mut l, 25);
        assert_eq!((l.slow(), l.tells_slow()), (Some(false), true));
        good(&mut l, 25);
        assert!(!l.tells_slow());

        // Three that send at the same time: 25 seconds, not 75
        let mut l = line();
        for _ in 0..3 {
            l.accepted(100_000, Duration::from_secs(25), 3, None);
        }
        assert!(!l.tells_slow());
    }

    #[test]
    fn time_left_is_steady_and_absent_while_it_cannot_be_told() {
        let settle = Duration::from_secs(10);
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut t = TimeLeft::default();
        assert_eq!(t.left(start), None);
        t.saved(start, 0, 10_000_000, settle);
        assert_eq!(t.left(start), None);
        // 10 kB/s, wobbling by half, for a file of 1000 s
        let mut saved = 0;
        let mut before: Option<f64> = None;
        for i in 1..=20_u64 {
            saved += if i % 2 == 0 { 375_000 } else { 125_000 };
            t.saved(at(i * 25), saved, 10_000_000, settle);
            let left = t.left(at(i * 25)).map(|d| d.as_secs_f64()).unwrap_or_default();
            let real = (10_000_000 - saved) as f64 / 10_000.0;
            if i > 4 {
                assert!((left - real).abs() / real < 0.35, "{i}: {left} for {real}");
            }
            if let Some(b) = before.filter(|_| i > 4) {
                assert!(
                    (left - (b - 25.0)).abs() < b * 0.15,
                    "{i}: jumped from {b} to {left}"
                );
            }
            before = Some(left);
        }
        // It counts down by itself, and is not shown after minutes without a byte
        let left = t.left(at(500)).unwrap_or_default();
        assert_eq!(left - t.left(at(510)).unwrap_or_default(), settle);
        assert_eq!(t.left(at(700)), None);
        t.saved(at(700), saved + 1, 10_000_000, settle);
        assert_eq!(t.left(at(700)), None, "measured again after a long break");
    }
}
