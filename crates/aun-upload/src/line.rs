//! What the engine knows about the internet line: how big the next piece may be, whether the line
//! is slow, and how long an upload still takes.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

/// The first piece and the smallest one, unless the server asks for more.
pub(crate) const MIN_PIECE: u64 = 64 * 1024;
/// The biggest piece, whatever the server recommends.
pub(crate) const MAX_PIECE: u64 = 64 * 1024 * 1024;
/// A server may keep nothing of a piece whose connection broke, so all of it is sent again. On a line that
/// breaks, a piece takes at most this part of the time the line stays up: a break then costs little.
const PIECES_BETWEEN_BREAKS: u32 = 12;
/// How many of the last breaks tell how long the line stays up.
const BREAKS_KEPT: usize = 8;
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
    up: Uptime,
    /// The smallest piece.
    least: u64,
}

/// How long the line stays up. Kept across app starts, so that a resumed upload does not learn it again by
/// losing pieces.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Uptime {
    /// Milliseconds of sending before each of the last breaks.
    before_breaks: VecDeque<u64>,
    /// Milliseconds of sending since the last one.
    since: u64,
}

impl Uptime {
    fn sent(&mut self, took: Duration) {
        self.since = self.since.saturating_add(took.as_millis() as u64);
    }

    fn broke(&mut self) {
        self.before_breaks.push_back(std::mem::take(&mut self.since));
        while self.before_breaks.len() > BREAKS_KEPT {
            self.before_breaks.pop_front();
        }
    }

    /// `None` until it broke once. The middle of the last ones, so that one long good time does not count for
    /// much, and at least as long as it is up now: a line that became steady is trusted again soon.
    fn usual(&self) -> Option<Duration> {
        let mut known: Vec<u64> = self.before_breaks.iter().copied().collect();
        known.sort_unstable();
        let middle = *known.get(known.len().saturating_sub(1) / 2)?;
        Some(Duration::from_millis(middle.max(self.since)))
    }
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
            up: Uptime::default(),
            least: MIN_PIECE,
        }
    }

    /// What was learned in an earlier run of the app.
    pub fn remember(&mut self, up: Uptime) {
        self.up = up;
    }

    pub fn uptime(&self) -> &Uptime {
        &self.up
    }

    /// The smallest piece the server wants.
    pub fn at_least(&mut self, least: u64) {
        self.least = least.clamp(MIN_PIECE, MAX_PIECE);
        self.piece = self.piece.max(self.least);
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

    /// Measured, and well above slow. A line that was never measured is not known to be good.
    pub fn good(&self) -> bool {
        self.slow == Some(false)
    }

    /// How long a piece of `len` bytes may be silent on a line that works. The system takes bytes long
    /// before they are on the line, so that is up to as long as the whole piece takes.
    pub fn silence(&self, len: u64) -> Duration {
        let secs = match self.speed {
            Some(speed) => 2.0 * len as f64 / speed.max(1.0),
            // As if at 2.7 kB/s; the time scale of the tests is in `piece_time`
            None => 3.0 * len.min(4 * MIN_PIECE) as f64 / 8000.0 * self.piece_time.as_secs_f64() / 10.0,
        };
        Duration::from_secs_f64(secs.min(3600.0))
    }

    /// Another network: the speed measured on the old one does not count. How long the line stays up does:
    /// the same bad line that comes back is another network to the system. What the person is told changes
    /// only once the new one was measured.
    pub fn forget(&mut self) {
        *self = Self {
            told_slow: self.tells_slow(),
            last_accepted: self.last_accepted,
            up: self.up.clone(),
            least: self.least,
            ..Self::new(self.piece_time, self.slow_below, self.tell_after)
        };
        self.piece = self.piece.max(self.least);
    }

    /// A piece of `len` bytes was accepted `took` after its request began, while `active` uploads
    /// shared the line. `cap`: the bandwidth limit the person set, which is not the line's doing.
    pub fn accepted(&mut self, len: u64, took: Duration, active: usize, cap: Option<u64>) {
        self.up.sent(took / active.max(1) as u32);
        let secs = took.as_secs_f64().max(0.001);
        let speed = len as f64 / secs;
        self.speed = Some(speed);
        let time = self.next_piece_time();
        let wanted = (speed * time.as_secs_f64()) as u64 / MIN_PIECE * MIN_PIECE;
        let wanted = wanted.clamp(self.least, MAX_PIECE);
        if wanted > self.piece.saturating_add(self.piece / 2) {
            // Only a full piece says that the line takes more. One that was over in no time says
            // little, except that the line is far from its limit: the next is much bigger.
            if len >= self.piece {
                let step = if took < time / 10 { 16 } else { 4 };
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
        } else if line < limit && took >= self.piece_time / 4 {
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

    /// The piece that ends a file was accepted on a good line. The server answers it only when it has handed
    /// the whole file over, so its time is not the line's: everything measured before stays.
    pub fn file_answered(&mut self) {
        self.last_accepted = Some(Instant::now());
    }

    /// The connection broke or stood still, `after` the request of the piece on its way began, while `active`
    /// uploads shared the line.
    pub fn broke(&mut self, after: Duration, active: usize) {
        self.speed = None; // it may be much slower now
        self.up.sent(after / active.max(1) as u32);
        // Without internet a piece fails at once. That is no line that was up for a moment.
        if self.up.since as u128 > (self.piece_time / 40).as_millis() {
            self.up.broke();
        }
        self.piece = (self.piece / 2).max(self.least);
    }

    /// How long the next piece should take.
    fn next_piece_time(&self) -> Duration {
        self.up.usual().map_or(self.piece_time, |up| {
            (up / PIECES_BETWEEN_BREAKS).min(self.piece_time)
        })
    }
}

/// The time an upload still takes, steady enough to show.
#[derive(Debug, Default)]
pub(crate) struct TimeLeft {
    /// When how much was saved, over the last [`WINDOW`]. Moved on by every break, so that only time in which
    /// the upload could send lies between them.
    saved: VecDeque<(Instant, u64)>,
    /// How many of the first pieces came. `saved` begins with the end of the last of [`PROBES`].
    pieces: u32,
    end: Option<Instant>,
}

/// After a longer break the speed is measured again: it may be another line. Until then what was measured stays.
const GAP: Duration = Duration::from_secs(120);
const WINDOW: Duration = Duration::from_secs(600);
/// The first pieces only find out how much the line takes. They are small, and their time is mostly the wait for
/// a connection and an answer.
const PROBES: u32 = 2;
/// This many times `settle` must be measured before a new value only ever bends the one shown: about a minute.
const STEADY_AFTER: u32 = 15;

impl TimeLeft {
    /// The server was asked where to go on, at the start or after a break, and has `saved` bytes. Neither the
    /// time since the last piece nor the part of a piece that came through in it is the line's speed.
    pub fn resumed(&mut self, now: Instant, saved: u64) {
        let Some((last, before)) = self.saved.back().copied() else {
            self.saved.push_back((now, saved));
            return;
        };
        let gap = now.duration_since(last);
        if gap > GAP || saved < before {
            *self = Self::default();
            self.saved.push_back((now, saved));
            return;
        }
        for (at, bytes) in &mut self.saved {
            *at += gap;
            *bytes += saved - before;
        }
        self.end = self.end.map(|end| end + gap);
    }

    /// `saved` of `total` bytes are with the server. `settle`: how long to measure before saying anything.
    pub fn saved(&mut self, now: Instant, saved: u64, total: u64, settle: Duration) {
        let stale = self
            .saved
            .back()
            .is_some_and(|(at, before)| now.duration_since(*at) > GAP || saved < *before);
        if stale {
            *self = Self::default();
        }
        if self.pieces < PROBES && self.saved.back().is_some_and(|(_, before)| saved > *before) {
            // Counted as speed, a wait in one of them would show several times the real time
            self.pieces += 1;
            self.saved.clear();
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
        if self.pieces < PROBES {
            return;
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
        // A third of the way to the new value each time: it follows the line and does not jump. In the
        // first minute a value that is clearly off goes at once: one wait may have made it, and it would
        // stay for many pieces.
        let left = match shown {
            Some(shown) if took >= settle * STEADY_AFTER || (measured - shown).abs() <= shown / 4.0 => {
                shown + (measured - shown) / 3.0
            }
            _ => measured,
        };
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
        Line::new(Duration::from_secs(10), 250_000, Duration::from_secs(60))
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
    fn pieces_take_about_10_seconds_on_any_line() {
        for kbit in [128.0, 500.0, 1000.0, 5000.0, 15_000.0] {
            let mut l = line();
            let speed = kbit * 125.0;
            run(&mut l, speed, 12);
            let secs = l.piece(MAX) as f64 / speed;
            assert!((5.0..=15.0).contains(&secs), "{kbit} kbit/s: {secs} s");
        }
    }

    #[test]
    fn slowest_line_keeps_the_smallest_piece_and_a_fast_one_reaches_the_servers_size_in_three() {
        let mut l = line();
        assert_eq!(run(&mut l, 8000.0, 3), [MIN_PIECE; 3]);
        let mut l = line();
        assert_eq!(
            run(&mut l, 6_250_000.0, 4),
            [MIN_PIECE, MIB, 16 * MIB, 62_455_808]
        );
        assert_eq!(
            l.piece(5 * MIB),
            5 * MIB,
            "the server's recommendation is the limit"
        );
    }

    #[test]
    fn end_of_a_file_changes_nothing_that_was_measured() {
        let mut l = line();
        assert!(!l.good(), "nothing measured yet");
        run(&mut l, 1_000_000.0, 12);
        let (size, silence, up) = (l.piece(MAX), l.silence(MIB), l.uptime().clone());
        l.file_answered();
        assert!(l.good() && !l.tells_slow());
        assert_eq!((l.piece(MAX), l.silence(MIB), l.uptime()), (size, silence, &up));
        run(&mut l, 100_000.0, 3);
        assert!(!l.good());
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

    /// Sends for `up` seconds at `speed`, then the line breaks in the middle of a piece; returns the last size.
    fn run_and_break(line: &mut Line, speed: f64, up: f64) -> u64 {
        let mut sent = 0.0;
        loop {
            let len = line.piece(MAX);
            let took = len as f64 / speed;
            if sent + took >= up {
                line.broke(Duration::from_secs_f64(up - sent), 1);
                return len;
            }
            line.accepted(len, Duration::from_secs_f64(took), 1, None);
            sent += took;
        }
    }

    #[test]
    fn on_a_line_that_breaks_a_piece_is_a_small_part_of_the_time_it_stays_up() {
        for (speed, up) in [(32_000.0, 55.0), (125_000.0, 60.0), (1_000_000.0, 40.0)] {
            let mut l = line();
            let last = (0..10).map(|_| run_and_break(&mut l, speed, up)).last();
            let secs = last.unwrap() as f64 / speed;
            assert!(secs <= up / 10.0, "{speed} B/s, up {up} s: {secs} s");
        }
        let mut l = line();
        let last = (0..10).map(|_| run_and_break(&mut l, 16_000.0, 20.0)).last();
        assert_eq!(last, Some(MIN_PIECE), "never smaller");
    }

    #[test]
    fn a_line_that_became_steady_is_trusted_again_within_minutes() {
        let mut l = line();
        for _ in 0..10 {
            run_and_break(&mut l, 1_000_000.0, 30.0);
        }
        let mut secs = 0.0;
        while l.piece(MAX) < 9 * MIB {
            secs += run(&mut l, 1_000_000.0, 1)[0] as f64 / 1_000_000.0;
        }
        assert!(secs < 600.0, "{secs} s");
        // One break after that: it is not taken for a line that always holds
        l.broke(Duration::from_secs(5), 1);
        run(&mut l, 1_000_000.0, 1);
        assert!(l.piece(MAX) < 4 * MIB);
    }

    #[test]
    fn what_was_learned_outlives_the_app_and_a_change_of_network() {
        let mut l = line();
        for _ in 0..3 {
            run_and_break(&mut l, 16_000.0, 40.0);
        }
        let kept: Uptime = serde_json::from_str(&serde_json::to_string(l.uptime()).unwrap()).unwrap();
        let mut again = line();
        again.remember(kept);
        assert_eq!(again.piece(MAX), MIN_PIECE);
        again.forget();
        assert_eq!(again.piece(MAX), MIN_PIECE);
        run(&mut again, 16_000.0, 5);
        assert_eq!(again.piece(MAX), MIN_PIECE);

        let mut new = line();
        new.remember(Uptime::default());
        assert_eq!(new.piece(MAX), MIN_PIECE);
    }

    #[test]
    fn the_server_can_ask_for_bigger_pieces() {
        let mut l = line();
        l.at_least(128 * 1024);
        assert_eq!(l.piece(MAX), 128 * 1024);
        for _ in 0..10 {
            run_and_break(&mut l, 16_000.0, 20.0);
        }
        assert_eq!(l.piece(MAX), 128 * 1024);
        l.at_least(1);
        run(&mut l, 16_000.0, 1);
        assert_eq!(l.piece(MAX), MIN_PIECE, "not below our own");
    }

    #[test]
    fn no_internet_at_all_does_not_count_as_breaks() {
        let mut l = line();
        run(&mut l, 1_000_000.0, 12);
        for _ in 0..20 {
            l.broke(Duration::from_millis(5), 1);
        }
        assert_eq!(l.piece(MAX), MIN_PIECE);
        run(&mut l, 1_000_000.0, 6);
        assert!(l.piece(MAX) > 4 * MIB);
    }

    #[test]
    fn silence_allowed_follows_the_measured_speed() {
        let mut l = line();
        assert_eq!(l.silence(MIN_PIECE).as_secs(), 24);
        run(&mut l, 16_000.0, 1);
        assert_eq!(l.silence(MIN_PIECE).as_secs(), 8);
        l.broke(Duration::from_secs(5), 1);
        assert_eq!(l.silence(MIN_PIECE).as_secs(), 24);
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
        l.broke(Duration::from_secs(5), 1); // a break is not a good line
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

    /// The pieces of an upload on a line of 500 kbit/s, each after a wait: what is said and what it takes.
    fn told(from: u64, waits: [f64; 8]) -> Vec<(Option<f64>, f64)> {
        const KIB: u64 = 1024;
        let speed = 62_500.0;
        let total = 6 * MIB;
        let settle = Duration::from_secs(4);
        let mut t = TimeLeft::default();
        let mut now = Instant::now();
        let mut saved = from;
        t.resumed(now, saved);
        [64, 256, 576, 576, 576, 576, 576, 576]
            .into_iter()
            .zip(waits)
            .map(|(piece, wait)| {
                now += Duration::from_secs_f64(wait + (piece * KIB) as f64 / speed);
                saved += piece * KIB;
                t.saved(now, saved, total, settle);
                (
                    t.left(now).map(|d| d.as_secs_f64()),
                    (total - saved) as f64 / speed,
                )
            })
            .collect()
    }

    #[test]
    fn a_slow_start_does_not_count_for_the_time_left() {
        // An upload from the beginning and one that goes on
        for from in [0, MIB] {
            for (first, second) in [(0.0, 0.0), (4.0, 0.0), (0.0, 13.0), (13.0, 13.0), (60.0, 60.0)] {
                let told = told(from, [first, second, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
                assert_eq!(
                    (told[0].0, told[1].0),
                    (None, None),
                    "too little to tell the speed"
                );
                for (left, real) in &told[2..] {
                    let left = left.unwrap();
                    assert!(
                        (left - real).abs() < real * 0.05,
                        "waited {first} s and {second} s: says {left} s, takes {real} s"
                    );
                }
            }
        }
    }

    #[test]
    fn a_wait_early_on_does_not_stay_in_the_time_left() {
        let told = told(0, [0.0, 0.0, 12.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let (left, real) = told[4];
        // Two pieces later the 12 s are in the average, no more
        assert!(
            (left.unwrap() - real).abs() < real * 0.5,
            "says {left:?} s, takes {real} s"
        );
        let (left, real) = told[7];
        assert!(
            (left.unwrap() - real).abs() < 12.0,
            "says {left:?} s, takes {real} s"
        );
    }

    #[test]
    fn on_a_steady_line_the_time_left_only_goes_down() {
        const KIB: u64 = 1024;
        let settle = Duration::from_secs(4);
        // Pieces of about 10 s take up to 15 % more or less than usual, in different orders
        let orders: [[f64; 6]; 4] = [
            [1.15, 0.85, 1.15, 0.85, 1.15, 0.85],
            [0.85, 1.15, 0.85, 1.15, 0.85, 1.15],
            [1.0, 1.1, 0.9, 1.15, 0.95, 0.85],
            [0.85, 0.85, 0.9, 1.1, 1.15, 1.15],
        ];
        for order in orders {
            for kbit in [300.0, 500.0, 2000.0] {
                let speed = kbit * 125.0;
                let full = (speed * 10.0) as u64 / (64 * KIB) * 64 * KIB;
                let total = full * 30;
                let mut t = TimeLeft::default();
                let mut now = Instant::now();
                let mut saved = 0;
                t.resumed(now, 0);
                let mut before: Option<f64> = None;
                let slower = order.into_iter().cycle();
                for (i, (piece, slower)) in [64 * KIB, 256 * KIB]
                    .into_iter()
                    .chain(std::iter::repeat_n(full, 20))
                    .zip(slower)
                    .enumerate()
                {
                    now += Duration::from_secs_f64(piece as f64 / speed * slower);
                    saved += piece;
                    t.saved(now, saved, total, settle);
                    let Some(left) = t.left(now).map(|d| d.as_secs_f64()) else {
                        assert!(i < 2, "piece {i}");
                        continue;
                    };
                    let real = (total - saved) as f64 / speed;
                    assert!(
                        (left - real).abs() < real * 0.18,
                        "{kbit} kbit/s, piece {i}: says {left} s, takes {real} s"
                    );
                    // It may stand still for a piece, not go up and down
                    if let Some(before) = before {
                        assert!(
                            left < before + 5.0,
                            "{kbit} kbit/s, piece {i}: went up from {before} s to {left} s"
                        );
                    }
                    before = Some(left);
                }
            }
        }
    }

    #[test]
    fn a_break_does_not_count_for_the_time_left() {
        const KIB: u64 = 1024;
        let speed = 62_500.0; // 500 kbit/s
        let total = 20 * MIB;
        let settle = Duration::from_secs(4);
        // Whether the server kept a part of the piece that broke
        for kept in [0, 300 * KIB] {
            for gap in [5, 45, 110] {
                let mut t = TimeLeft::default();
                let mut now = Instant::now();
                let mut saved = 0;
                t.resumed(now, 0);
                for i in 1..=20 {
                    if i % 5 == 0 {
                        now += Duration::from_secs(gap);
                        saved += kept;
                        t.resumed(now, saved);
                    }
                    now += Duration::from_secs_f64((576 * KIB) as f64 / speed);
                    saved += 576 * KIB;
                    t.saved(now, saved, total, settle);
                    let real = (total - saved) as f64 / speed;
                    if let Some(left) = t.left(now).map(|d| d.as_secs_f64()) {
                        assert!(
                            (left - real).abs() < real * 0.1,
                            "{gap} s without a line, piece {i}: says {left} s, takes {real} s"
                        );
                    } else {
                        assert!(i <= PROBES, "piece {i}");
                    }
                }
                // After a long one it is measured again
                now += GAP + Duration::from_secs(1);
                t.resumed(now, saved);
                assert_eq!(t.left(now), None);
            }
        }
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
