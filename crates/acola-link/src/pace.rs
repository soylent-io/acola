//! Pacing (D8): RTT and delivery-rate estimates from ACKs and PONGs, the bulk window, the pacing
//! rate, probing, and the bulk frame size (D5).

use std::collections::VecDeque;
use std::time::Duration;

use crate::lane::{ACK_BYTES, ACK_DELAY};

/// Bulk window floor, and what control and demand may send beyond the window (D8).
pub const MIN_WINDOW: u64 = 64 << 10;
pub const DEMAND_EXTRA: u64 = 64 << 10;
/// Bulk frame size bounds (D5).
pub const MIN_CUT: usize = 8 << 10;
pub const MAX_CUT: usize = 256 << 10;
const CUT_TIME: Duration = Duration::from_millis(4);
/// The minimum RTT is the minimum over this window.
const RTT_WINDOW: Duration = Duration::from_secs(10);
/// The rate is the maximum over this many minimum RTTs, and at least `RATE_WINDOW_MIN`.
const RATE_ROUNDS: u32 = 10;
const RATE_WINDOW_MIN: Duration = Duration::from_millis(50);
/// Probing: every `CYCLE` minimum RTTs, `PROBE_GAIN` for a short phase, then as long at
/// `DRAIN_GAIN` to take the queue away again.
const CYCLE: u32 = 8;
const PROBE_GAIN: f64 = 1.25;
const DRAIN_GAIN: f64 = 0.75;
/// A probe phase lasts at most four bulk frames' time, so the queue it builds stays within one
/// bulk frame (0.25 × 4).
const PROBE_FRAMES: u32 = 4;
/// Start-up: pacing gain, and how many rounds without 25% growth end it.
const STARTUP_GAIN: f64 = 2.0;
const STARTUP_ROUNDS: u32 = 3;
const CWND_GAIN: f64 = 2.0;
/// Outside probing, a round trip longer than the minimum by more than a bulk frame and an ACK's
/// spacing means a queue: the pacing rate drops to this share of the estimate until it is gone,
/// so an estimate a little above the path's rate builds no standing queue (D8).
const QUEUE_GAIN: f64 = 0.9;
/// Bulk frames may go this much before their paced time: a thread's wake-up is not more precise,
/// and on a WAN link it is less than a frame.
const SLACK: Duration = Duration::from_micros(200);
/// Before the pipe has been found full, the codec rule assumes at least this rate: on a round
/// trip under 2 ms a LAN (D18), else a WAN link (D6).
const LAN_RTT: Duration = Duration::from_millis(2);
const LAN_RATE: f64 = 1e9;
const WAN_RATE: f64 = 6e6;

/// The minimum (or maximum) of samples over a sliding time window.
#[derive(Debug, Default)]
struct Filter<T> {
    samples: VecDeque<(Duration, T)>,
    max: bool,
}

impl<T: Copy + PartialOrd> Filter<T> {
    fn new(max: bool) -> Self {
        Filter {
            samples: VecDeque::new(),
            max,
        }
    }

    fn insert(&mut self, now: Duration, v: T) {
        let max = self.max;
        while let Some(&(_, last)) = self.samples.back() {
            if (max && last <= v) || (!max && last >= v) {
                self.samples.pop_back();
            } else {
                break;
            }
        }
        self.samples.push_back((now, v));
    }

    fn get(&mut self, now: Duration, window: Duration) -> Option<T> {
        while self.samples.len() > 1 && now.saturating_sub(self.samples[0].0) > window {
            self.samples.pop_front();
        }
        self.samples.front().map(|s| s.1)
    }

    fn peek(&self) -> Option<T> {
        self.samples.front().map(|s| s.1)
    }
}

/// A frame sent and not acknowledged yet, for RTT and delivery-rate samples.
#[derive(Debug, Clone, Copy)]
struct Sent {
    /// Bytes sent on the lane once this frame was written.
    end: u64,
    at: Duration,
    delivered: u64,
    delivered_at: Duration,
    app_limited: bool,
}

/// What held the sender back when it last stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// Nothing was queued.
    Idle,
    /// It stopped with frames it could have sent: making them (compression) is the limit.
    Cpu,
    /// The window or the pacing rate: the path.
    Link,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Startup,
    Drain,
    Cruise,
}

/// Pacing state of one lane direction.
#[derive(Debug)]
pub struct Pacer {
    mode: Mode,
    min_rtt: Filter<Duration>,
    max_rate: Filter<f64>,
    sent: u64,
    acked: u64,
    delivered_at: Duration,
    records: VecDeque<Sent>,
    /// ACK frames not acknowledged yet (end, bytes): the peer acknowledges them only with other
    /// bytes, so they do not count as in flight.
    acks: VecDeque<(u64, u64)>,
    ack_bytes: u64,
    next_send: Duration,
    /// The last frame's time, size and rate estimate, to re-space it when the estimate jumps.
    last_send: (Duration, usize, f64),
    limit: Limit,
    round_end: u64,
    full_rate: f64,
    full_rounds: u32,
    cycle_start: Duration,
    /// The last RTT sample: when it came, and the RTT.
    last_rtt: Option<(Duration, Duration)>,
    /// The empty path's RTT from [`Delay`], in place of the 10 s minimum (separate-flows F4).
    base_rtt: Option<Duration>,
    /// The bulk window [`Delay`] allows (F3).
    limit_window: Option<f64>,
    /// [`Delay`] probes the empty path: no bulk frame may go.
    hold: bool,
    /// Slow-path constants (separate-flows F3): a frame's real time, and a lower window floor.
    slow_path: bool,
}

impl Default for Pacer {
    fn default() -> Self {
        Pacer::new()
    }
}

impl Pacer {
    pub fn new() -> Pacer {
        Pacer {
            mode: Mode::Startup,
            min_rtt: Filter::new(false),
            max_rate: Filter::new(true),
            sent: 0,
            acked: 0,
            delivered_at: Duration::ZERO,
            records: VecDeque::new(),
            acks: VecDeque::new(),
            ack_bytes: 0,
            next_send: Duration::ZERO,
            last_send: (Duration::ZERO, 0, 0.0),
            limit: Limit::Idle,
            round_end: 0,
            full_rate: 0.0,
            full_rounds: 0,
            cycle_start: Duration::ZERO,
            last_rtt: None,
            base_rtt: None,
            limit_window: None,
            hold: false,
            slow_path: false,
        }
    }

    /// Uses the constants for slow paths (separate-flows F3).
    pub fn set_slow_path(&mut self) {
        self.slow_path = true;
    }

    /// The base RTT without a [`Delay`] (F4).
    pub fn set_base_rtt(&mut self, rtt: Duration) {
        self.base_rtt = Some(rtt);
    }

    /// A bulk frame's time: the smallest frame takes longer than D5's 4 ms on a slow path.
    fn frame_time(&self, rtt: Duration) -> Duration {
        match self.rate() {
            Some(rate) if self.slow_path => {
                cut_time(rtt).max(Duration::from_secs_f64(self.cut() as f64 / rate))
            }
            _ => cut_time(rtt),
        }
    }

    /// What the session's [`Delay`] allows this lane.
    pub fn set_delay(&mut self, d: &Delay, bulk: bool) {
        self.base_rtt = d.base;
        if bulk {
            self.limit_window = Some(d.window);
            self.hold = d.probe.is_some();
        }
    }

    /// The minimum RTT seen in the last 10 s, or the base RTT when there is one (F4).
    pub fn rtt(&self) -> Option<Duration> {
        self.base_rtt.or(self.min_rtt.peek())
    }

    /// The delivery rate in bytes per second: the maximum over the last 10 round trips.
    pub fn rate(&self) -> Option<f64> {
        self.max_rate.peek()
    }

    /// When the last RTT sample came.
    pub fn last_sample(&self) -> Option<Duration> {
        self.last_rtt.map(|(at, _)| at)
    }

    /// The last RTT sample: when it came, and the RTT.
    pub fn last_rtt(&self) -> Option<(Duration, Duration)> {
        self.last_rtt
    }

    /// Bytes acknowledged.
    pub fn acked(&self) -> u64 {
        self.acked
    }

    /// Bytes sent and not acknowledged, ACK frames aside.
    pub fn in_flight(&self) -> u64 {
        self.sent - self.acked - self.ack_bytes
    }

    pub fn sent(&self) -> u64 {
        self.sent
    }

    fn bdp(&self) -> Option<f64> {
        Some(self.rate()? * self.rtt()?.as_secs_f64())
    }

    /// The bulk window: 2 × BDP, at least 64 KiB; under a [`Delay`], at most what it allows and
    /// at least two smallest frames (F3).
    pub fn window(&self) -> u64 {
        let w = self.bdp().map_or(MIN_WINDOW as f64, |b| CWND_GAIN * b);
        if self.slow_path && self.limit_window.is_none() {
            return (w as u64).max(FLOOR);
        }
        match self.limit_window {
            Some(limit) if limit.is_finite() => (limit as u64).max(FLOOR),
            _ => (w as u64).max(MIN_WINDOW),
        }
    }

    fn gain(&self, now: Duration) -> f64 {
        match self.mode {
            Mode::Startup => STARTUP_GAIN,
            Mode::Drain => 1.0 / STARTUP_GAIN,
            Mode::Cruise => {
                let rtt = self.rtt().unwrap_or(Duration::from_millis(100));
                let cycle = rtt * CYCLE;
                let phase =
                    (now.saturating_sub(self.cycle_start)).as_nanos() % cycle.as_nanos().max(1);
                let frame = if self.slow_path {
                    self.frame_time(rtt)
                } else {
                    CUT_TIME
                };
                let probe = (frame * PROBE_FRAMES).min(rtt).as_nanos();
                if phase < probe {
                    PROBE_GAIN
                } else if phase < 2 * probe {
                    DRAIN_GAIN
                } else if self.queued() {
                    QUEUE_GAIN
                } else {
                    1.0
                }
            }
        }
    }

    /// Whether the last RTT sample shows a queue: longer than the minimum by more than a bulk
    /// frame's time and the time between two ACKs.
    fn queued(&self) -> bool {
        let (Some((_, last)), Some(min), Some(rate)) = (self.last_rtt, self.rtt(), self.rate())
        else {
            return false;
        };
        let spacing = Duration::from_secs_f64(ACK_BYTES as f64 / rate).min(ACK_DELAY);
        last > min + self.frame_time(min) + spacing
    }

    /// Bytes per second bulk frames are paced at; none before the first rate sample.
    pub fn pacing_rate(&self, now: Duration) -> Option<f64> {
        // Under a delay limit the window decides the rate: the estimate only follows what the
        // window let through, and a short probe phase never raises it on a slow path.
        if let (Some(w), Some(base)) = (self.limit_window.filter(|w| w.is_finite()), self.base_rtt)
        {
            return Some(PROBE_GAIN * w / base.as_secs_f64());
        }
        Some(self.rate()? * self.gain(now))
    }

    /// The bulk frame size: `clamp(rate × min(4 ms, RTT / 4), 8 KiB, 256 KiB)` (D5).
    pub fn cut(&self) -> usize {
        match (self.rate(), self.rtt()) {
            (Some(rate), Some(rtt)) => {
                let t = cut_time(rtt).as_secs_f64();
                ((rate * t) as usize).clamp(MIN_CUT, MAX_CUT)
            }
            _ => MIN_CUT,
        }
    }

    /// Whether a bulk frame may go now: within the window and the pacing rate.
    pub fn bulk_allowed(&self, now: Duration) -> bool {
        !self.hold && self.in_flight() < self.window() && now + SLACK >= self.next_send
    }

    /// Whether a control or demand frame may go now: the window plus 64 KiB.
    pub fn demand_allowed(&self) -> bool {
        self.in_flight() < self.window() + DEMAND_EXTRA
    }

    /// When the pacing rate lets the next bulk frame go; none when the window, not the rate,
    /// holds it (an ACK will).
    pub fn bulk_wake(&self) -> Option<Duration> {
        (!self.hold && self.in_flight() < self.window())
            .then(|| self.next_send.saturating_sub(SLACK))
    }

    /// Why the sender last stopped. Unless it was the path, samples taken now do not lower the
    /// rate estimate.
    pub fn set_limit(&mut self, limit: Limit) {
        self.limit = limit;
    }

    pub fn limit(&self) -> Limit {
        self.limit
    }

    /// Start-up, or a probe phase: the rate estimate may still grow.
    pub fn probing(&self, now: Duration) -> bool {
        self.mode == Mode::Startup || self.gain(now) == PROBE_GAIN
    }

    /// The link rate the codec rule uses (D6): the estimate once the path has been filled, and
    /// before that at least what a link of this round trip usually has.
    pub fn link_rate(&self) -> f64 {
        let est = self.rate().unwrap_or(0.0);
        if self.mode != Mode::Startup {
            return est;
        }
        let prior = match self.rtt() {
            Some(r) if r < LAN_RTT => LAN_RATE,
            _ => WAN_RATE,
        };
        est.max(prior)
    }

    /// `n` bytes were written. `sample` frames give RTT and rate samples when acknowledged;
    /// control frames that do not cause an ACK give none.
    pub fn on_send(&mut self, now: Duration, n: usize, sample: bool) {
        if self.records.is_empty() {
            // Idle time does not count as delivery time. (ACK frames are acknowledged only with
            // other bytes, so in-flight bytes are not a sign of activity.)
            self.delivered_at = now;
        }
        self.sent += n as u64;
        if sample {
            self.records.push_back(Sent {
                end: self.sent,
                at: now,
                delivered: self.acked,
                delivered_at: self.delivered_at,
                app_limited: self.limit != Limit::Link,
            });
        }
        if let Some(rate) = self.pacing_rate(now) {
            self.next_send = self.next_send.max(now) + Duration::from_secs_f64(n as f64 / rate);
        }
        self.last_send = (now, n, self.rate().unwrap_or(0.0));
    }

    /// An ACK frame of `n` bytes was written.
    pub fn on_send_ack(&mut self, now: Duration, n: usize) {
        let before = self.sent;
        self.on_send(now, n, false);
        match self.acks.back_mut() {
            // Back to back with the last one: one entry.
            Some(last) if last.0 == before => *last = (self.sent, last.1 + n as u64),
            _ => self.acks.push_back((self.sent, n as u64)),
        }
        self.ack_bytes += n as u64;
    }

    /// After the rate estimate at least doubled (an early one far too low): the last frame's
    /// spacing at the new pacing rate.
    fn respace(&mut self, now: Duration) {
        let (at, n, old) = self.last_send;
        if self.rate().is_none_or(|r| r < 2.0 * old) {
            return;
        }
        if let Some(rate) = self.pacing_rate(now) {
            self.next_send = self
                .next_send
                .min(at + Duration::from_secs_f64(n as f64 / rate));
        }
    }

    /// The peer has received `received` bytes of this lane.
    pub fn on_ack(&mut self, now: Duration, received: u64) {
        let received = received.min(self.sent);
        if received <= self.acked {
            return;
        }
        self.acked = received;
        while let Some(front) = self.acks.front_mut() {
            if front.0 <= received {
                self.ack_bytes -= front.1;
                self.acks.pop_front();
                continue;
            }
            let start = front.0 - front.1;
            if start < received {
                front.1 -= received - start;
                self.ack_bytes -= received - start;
            }
            break;
        }
        let mut newest = None;
        while self.records.front().is_some_and(|r| r.end <= received) {
            newest = self.records.pop_front();
        }
        self.delivered_at = now;
        let Some(r) = newest else {
            return;
        };
        let sample = now.saturating_sub(r.at);
        self.on_rtt(now, sample);
        let span = now.saturating_sub(r.delivered_at).as_secs_f64();
        if span > 0.0 {
            let rate = (received - r.delivered) as f64 / span;
            if !r.app_limited || self.rate().is_none_or(|m| rate > m) {
                self.max_rate.insert(now, rate);
            }
        }
        let window = self
            .rtt()
            .map_or(RATE_WINDOW_MIN, |r| (r * RATE_ROUNDS).max(RATE_WINDOW_MIN));
        self.max_rate.get(now, window);
        if received >= self.round_end {
            self.round_end = self.sent;
            self.end_round(now, r.app_limited);
        }
        if self.mode == Mode::Drain && self.bdp().is_some_and(|b| self.in_flight() as f64 <= b) {
            self.mode = Mode::Cruise;
            self.cycle_start = now;
        }
        self.respace(now);
    }

    /// An RTT sample, from ACK timing or a PING's PONG.
    pub fn on_rtt(&mut self, now: Duration, rtt: Duration) {
        self.min_rtt.insert(now, rtt);
        self.min_rtt.get(now, RTT_WINDOW);
        self.last_rtt = Some((now, rtt));
    }

    fn end_round(&mut self, now: Duration, app_limited: bool) {
        if self.mode != Mode::Startup || app_limited {
            return;
        }
        let rate = self.rate().unwrap_or(0.0);
        if rate >= self.full_rate * 1.25 {
            self.full_rate = rate;
            self.full_rounds = 0;
        } else {
            self.full_rounds += 1;
            if self.full_rounds >= STARTUP_ROUNDS {
                self.mode = Mode::Drain;
                self.cycle_start = now;
            }
        }
    }
}

/// The least a [`Delay`] leaves bulk data in flight: two smallest frames (separate-flows F3).
pub const FLOOR: u64 = 2 * MIN_CUT as u64;
/// Queueing delay bulk data may cause.
const TARGET: Duration = Duration::from_millis(25);
/// Above the target this long at the floor, the path itself may be longer: probe it (F4).
const PROBE_AFTER: Duration = Duration::from_secs(10);

/// Delay-based control of one session direction's bulk data (separate-flows F3, F4), fed with
/// the RTT samples of lane 0 and of the bulk lane. A prototype the simulator drives.
#[derive(Debug)]
pub struct Delay {
    base: Option<Duration>,
    window: f64,
    /// The last RTT of lane 0 and of the bulk lane, without the bulk frame's own time.
    last: [Option<Duration>; 2],
    /// No second cut before this time: one per round trip.
    cut_until: Duration,
    /// Above the target at the floor since.
    over_since: Option<Duration>,
    probe: Option<Probe>,
    pub probes: u32,
}

/// A pause of bulk data: from when lane 0's samples were sent after its last byte arrived.
#[derive(Debug, Default)]
struct Probe {
    drained: Option<Duration>,
}

impl Delay {
    /// `base`: the empty path's RTT other sessions to the host measured, if known.
    pub fn new(base: Option<Duration>) -> Delay {
        Delay {
            base,
            window: f64::INFINITY,
            last: [None; 2],
            cut_until: Duration::ZERO,
            over_since: None,
            probe: None,
            probes: 0,
        }
    }

    pub fn base(&self) -> Option<Duration> {
        self.base
    }

    /// An RTT sample of lane 0 (`lane` 0) or the bulk lane (1), whose pacer is `bulk`; `acked`
    /// bulk bytes were acknowledged with it.
    pub fn on_sample(
        &mut self,
        now: Duration,
        lane: usize,
        rtt: Duration,
        acked: u64,
        bulk: &Pacer,
    ) {
        let base = self.base.map_or(rtt, |b| b.min(rtt));
        self.base = Some(base);
        let frame = bulk.rate().map_or(Duration::ZERO, |r| {
            Duration::from_secs_f64(bulk.cut() as f64 / r)
        });
        let in_flight = bulk.in_flight();
        if let Some(p) = &mut self.probe {
            if lane == 0 {
                match p.drained {
                    // This sample may have been sent before the last bulk byte left the queue.
                    None if in_flight == 0 => p.drained = Some(now + rtt),
                    Some(t) if now >= t => {
                        self.base = Some(rtt);
                        self.probe = None;
                        self.over_since = None;
                        self.last = [None; 2];
                    }
                    _ => {}
                }
            }
            return;
        }
        self.last[lane] = Some(if lane == 0 {
            rtt
        } else {
            rtt.saturating_sub(frame)
        });
        let queue = self
            .last
            .iter()
            .flatten()
            .max()
            .unwrap()
            .saturating_sub(base)
            .as_secs_f64();
        let t = TARGET.max(frame).as_secs_f64();
        if queue > t {
            if now >= self.cut_until {
                let over = ((queue - t) / t).min(1.0);
                self.window =
                    (self.window.min(in_flight as f64) * (1.0 - 0.5 * over)).max(FLOOR as f64);
                self.cut_until = now + rtt;
            }
            if self.window <= 2.0 * FLOOR as f64 {
                let since = *self.over_since.get_or_insert(now);
                if now - since >= PROBE_AFTER {
                    self.probe = Some(Probe::default());
                    self.probes += 1;
                }
            }
        } else {
            self.over_since = None;
            if self.window.is_finite() {
                self.window += (t - queue) / t * acked as f64 * bulk.cut() as f64 / self.window;
            }
        }
    }
}

/// A bulk frame's time at the delivery rate (D5).
fn cut_time(rtt: Duration) -> Duration {
    CUT_TIME.min(rtt / 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn filters_keep_min_and_max_over_their_window() {
        let mut f = Filter::new(false);
        f.insert(Duration::ZERO, 5);
        f.insert(1 * MS, 7);
        f.insert(2 * MS, 3);
        f.insert(3 * MS, 4);
        assert_eq!(f.get(3 * MS, 10 * MS), Some(3));
        assert_eq!(f.get(13 * MS, 10 * MS), Some(4));
        let mut g = Filter::new(true);
        g.insert(Duration::ZERO, 1.0);
        g.insert(1 * MS, 3.0);
        g.insert(2 * MS, 2.0);
        assert_eq!(g.get(2 * MS, 10 * MS), Some(3.0));
        assert_eq!(g.get(12 * MS, 10 * MS), Some(2.0));
        // The last sample stays even when old.
        assert_eq!(g.get(100 * MS, 10 * MS), Some(2.0));
    }

    #[test]
    fn cut_follows_d5() {
        let mut p = Pacer::new();
        assert_eq!(p.cut(), MIN_CUT);
        p.on_rtt(Duration::ZERO, 121 * MS);
        p.max_rate.insert(Duration::ZERO, 6e6);
        assert_eq!(p.cut(), 24_000);
        p.on_rtt(Duration::ZERO, Duration::from_micros(100));
        p.max_rate.insert(Duration::ZERO, 1.25e9);
        assert_eq!(p.cut(), 31_250);
        p.max_rate.insert(Duration::ZERO, 100e9);
        assert_eq!(p.cut(), MAX_CUT);
    }

    /// A side that only receives sends only ACKs, which the peer never acknowledges alone: they
    /// must not fill the window and hold back its next demand frame.
    #[test]
    fn ack_frames_do_not_fill_the_window() {
        let mut p = Pacer::new();
        for i in 0..20_000 {
            p.on_send_ack(MS * i, 15);
        }
        assert_eq!(p.in_flight(), 0);
        assert!(p.demand_allowed() && p.bulk_allowed(Duration::from_secs(30)));
        p.on_send(Duration::from_secs(20), 100, true);
        assert_eq!(p.in_flight(), 100);
        assert_eq!(p.acks.len(), 1, "back-to-back ACK frames share an entry");
        p.on_ack(Duration::from_secs(21), p.sent() - 107);
        assert_eq!(p.in_flight(), 100);
        p.on_ack(Duration::from_secs(21), p.sent());
        assert_eq!((p.in_flight(), p.acks.len()), (0, 0));
    }

    #[test]
    fn window_is_twice_the_bdp() {
        let mut p = Pacer::new();
        assert_eq!(p.window(), MIN_WINDOW);
        p.on_rtt(Duration::ZERO, 100 * MS);
        p.max_rate.insert(Duration::ZERO, 6e6);
        assert_eq!(p.window(), 1_200_000);
        p.on_send(Duration::ZERO, 1_200_000, true);
        assert!(!p.bulk_allowed(Duration::from_secs(1)));
        assert!(p.demand_allowed());
        assert_eq!(p.bulk_wake(), None);
    }

    #[test]
    fn acks_give_rtt_and_rate() {
        let mut p = Pacer::new();
        let t0 = Duration::from_secs(1);
        for i in 0..10u64 {
            p.on_send(t0 + MS * i as u32, 10_000, true);
        }
        // Delivered 100 kB 50 ms after the first frame went: 100 kB over the 50 ms.
        p.on_ack(t0 + 50 * MS, 100_000);
        assert_eq!(p.rtt(), Some(41 * MS));
        let rate = p.rate().unwrap();
        assert!((rate - 2e6).abs() < 1.0, "{rate}");
        assert_eq!(p.in_flight(), 0);
    }

    #[test]
    fn pacing_spaces_bulk_frames() {
        let mut p = Pacer::new();
        p.on_rtt(Duration::ZERO, 100 * MS);
        p.max_rate.insert(Duration::ZERO, 1e6);
        p.mode = Mode::Cruise;
        p.cycle_start = Duration::ZERO;
        let t = 50 * MS; // past the probe and drain phases
        assert!(p.bulk_allowed(t));
        p.on_send(t, 10_000, true);
        assert!(!p.bulk_allowed(t + 9 * MS));
        assert!(p.bulk_allowed(t + 10 * MS - SLACK));
        assert_eq!(p.bulk_wake(), Some(t + 10 * MS - SLACK));
    }

    #[test]
    fn probe_phase_is_short() {
        let mut p = Pacer::new();
        p.on_rtt(Duration::ZERO, 120 * MS);
        p.max_rate.insert(Duration::ZERO, 1e6);
        p.mode = Mode::Cruise;
        assert_eq!(p.gain(Duration::ZERO), PROBE_GAIN);
        assert_eq!(p.gain(15 * MS), PROBE_GAIN);
        assert_eq!(p.gain(17 * MS), DRAIN_GAIN);
        assert_eq!(p.gain(33 * MS), 1.0);
        assert_eq!(p.gain(960 * MS), PROBE_GAIN);
        // On a short round trip the phase is one RTT.
        p.on_rtt(Duration::ZERO, 2 * MS);
        assert_eq!(p.gain(Duration::from_micros(2500)), DRAIN_GAIN);
    }
}
