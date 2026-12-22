//! One lane's two directions, without I/O: [`Outbound`] turns queued jobs into frames as pacing
//! allows, [`Inbound`] turns received bytes into frames, and ACK, PING and PONG run between them
//! (D5–D8).

use std::collections::VecDeque;
use std::time::Duration;

use acola_proto::wire::{Body, Reader};
use acola_proto::{Ack, Class, Frame, LocalMsg, Message, Ping, Pong};

use crate::codec::{self, Codec, Decoder, Encoded, Encoder};
use crate::pace::{Limit, Pacer};
use crate::sched::{Job, Piece, Scheduler};
use crate::{Error, Result};

/// Frame types of the lane's own messages, the same in both directions (a test checks them
/// against the protocol's tables).
pub mod ty {
    pub const ACK: u8 = 0x02;
    pub const PING: u8 = 0x03;
    pub const PONG: u8 = 0x04;
}

/// The receiver acknowledges every 16 KiB or 5 ms (D8).
pub(crate) const ACK_BYTES: u64 = 16 << 10;
pub(crate) const ACK_DELAY: Duration = Duration::from_millis(5);
/// Without an RTT sample for this long, the sender pings.
const PING_EVERY: Duration = Duration::from_secs(2);
/// One `poll` makes at most about this much body data, so one write stays short.
const MAX_BATCH: usize = 512 << 10;

/// The lane's own messages, as the other direction delivers them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    Ack(Ack),
    Ping(Ping),
    Pong(Pong),
}

/// What [`Inbound::feed`] found.
#[derive(Debug)]
pub enum Event<'a> {
    /// A frame for the session, decompressed.
    Frame { ty: u8, body: &'a [u8] },
    /// ACK, PING or PONG: for this side's [`Outbound::on_control`].
    Control(Control),
}

/// Counters per class (D15).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    /// Bytes on the wire.
    pub wire: [u64; Class::ALL.len()],
    pub zstd: u64,
    pub lz4: u64,
    pub raw: u64,
}

impl Stats {
    fn count(&mut self, class: Class, wire: usize, codec: Option<Codec>) {
        self.wire[class as usize] += wire as u64;
        match codec {
            Some(Codec::Zstd) => self.zstd += 1,
            Some(Codec::Lz4) => self.lz4 += 1,
            None => self.raw += 1,
        }
    }
}

/// Settings of one lane.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub lane: u32,
    /// This side is the local side: it sends C classes and receives U classes.
    pub local: bool,
    pub codec: codec::Config,
}

impl Config {
    /// Lane 0 of a session.
    pub fn new(local: bool, codec: codec::Config) -> Config {
        Config {
            lane: 0,
            local,
            codec,
        }
    }
}

/// What the receiving direction has to acknowledge.
#[derive(Debug, Default)]
struct AckDue {
    received: u64,
    /// Bytes not acknowledged yet that ask for an ACK (everything but ACK frames).
    pending: u64,
    since: Option<Duration>,
    rate: u64,
}

/// A body [`Outbound::next`] cut, to encode outside the lane's lock: one writer encodes in the
/// order it cuts, so a zstd stream's order is the wire's.
#[derive(Debug)]
pub struct Cut {
    pub piece: Piece,
    /// Send it raw: the body does not compress, or a probe phase sends raw.
    pub raw: bool,
    /// The link rate the codec rule uses, in bytes/s.
    pub link: f64,
}

/// What one batch of frames is cut with, fixed when it starts.
#[derive(Debug, Clone, Copy)]
struct Batch {
    cut: usize,
    link: f64,
    raw_probe: bool,
    /// Body bytes cut so far.
    made: usize,
}

/// The sending direction of a lane. Its frames are encoded by an [`Encoder`] the caller owns.
pub struct Outbound {
    cfg: Config,
    sched: Scheduler,
    pacer: Pacer,
    /// Decompression rates the peer reported, per codec, for the encoder.
    peer_rates: Vec<(Codec, u64)>,
    batch: Batch,
    ack: AckDue,
    pongs: VecDeque<Pong>,
    ping_seq: u64,
    pings: VecDeque<(u64, Duration)>,
    last_ping: Option<Duration>,
    ping_every: Duration,
    /// Ends of compressed frames, to tell which codec an ACK's decompression rate is for.
    compressed: VecDeque<(u64, Codec)>,
    stats: Stats,
}

impl Outbound {
    pub fn new(cfg: Config) -> Outbound {
        Outbound {
            sched: Scheduler::new(),
            pacer: Pacer::new(),
            peer_rates: Vec::new(),
            batch: Batch {
                cut: 0,
                link: 0.0,
                raw_probe: false,
                made: 0,
            },
            ack: AckDue::default(),
            pongs: VecDeque::new(),
            ping_seq: 0,
            pings: VecDeque::new(),
            last_ping: None,
            ping_every: PING_EVERY,
            compressed: VecDeque::new(),
            stats: Stats::default(),
            cfg,
        }
    }

    /// Queues a job. A job of the other direction's classes is a programming error.
    pub fn send(&mut self, job: Job) {
        debug_assert_eq!(job.class().is_local_to_remote(), self.cfg.local, "{job:?}");
        self.sched.push(job);
    }

    /// Nothing queued: every job has been written.
    pub fn is_idle(&self) -> bool {
        self.sched.is_empty() && self.pongs.is_empty()
    }

    pub fn pacer(&self) -> &Pacer {
        &self.pacer
    }

    pub fn pacer_mut(&mut self) -> &mut Pacer {
        &mut self.pacer
    }

    /// Pings after `every` without an RTT sample (separate-flows F3).
    pub fn set_ping_every(&mut self, every: Duration) {
        self.ping_every = every;
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Bytes the receiving direction has received.
    pub fn received_bytes(&self) -> u64 {
        self.ack.received
    }

    /// Drops the jobs queued in `class` that no frame has been cut from yet.
    pub fn discard(&mut self, class: Class) {
        self.sched.discard(class);
    }

    /// Bytes still queued in `class`.
    pub fn queued(&self, class: Class) -> usize {
        self.sched.queued(class)
    }

    /// The receiving direction got `fed`: schedules the ACK.
    pub fn received(&mut self, now: Duration, fed: Fed) {
        self.ack.received = fed.received;
        self.ack.rate = fed.decompress_rate;
        if fed.ask > 0 {
            self.ack.since.get_or_insert(now);
            self.ack.pending += fed.ask;
        }
    }

    /// An ACK, PING or PONG from the peer.
    pub fn on_control(&mut self, now: Duration, c: Control) {
        match c {
            Control::Ack(a) if a.lane == self.cfg.lane => {
                self.pacer.on_ack(now, a.received);
                let mut codec = None;
                while self
                    .compressed
                    .front()
                    .is_some_and(|&(end, _)| end <= a.received)
                {
                    codec = self.compressed.pop_front().map(|c| c.1);
                }
                if let Some(c) = codec {
                    self.peer_rates.push((c, a.decompress_rate));
                }
            }
            Control::Ack(_) => {}
            Control::Ping(p) => self.pongs.push_back(Pong {
                seq: p.seq,
                echo: p.time,
                time: nanos(now),
            }),
            Control::Pong(p) => {
                while let Some(&(seq, at)) = self.pings.front() {
                    if seq > p.seq {
                        break;
                    }
                    self.pings.pop_front();
                    if seq == p.seq {
                        self.pacer.on_rtt(now, now.saturating_sub(at));
                    }
                }
            }
        }
    }

    /// Writes an ACK, PING or PONG (the same frame in both directions).
    fn put_control(&mut self, now: Duration, m: LocalMsg<'_>, out: &mut Vec<u8>) {
        let start = out.len();
        m.encode_frame(out).expect("control frames are small");
        let wire = out.len() - start;
        if matches!(m, LocalMsg::Ack(_)) {
            self.pacer.on_send_ack(now, wire);
        } else {
            self.pacer.on_send(now, wire, false);
        }
        let class = if self.cfg.local { Class::C0 } else { Class::U0 };
        self.stats.count(class, wire, None);
    }

    fn ack_due(&self, now: Duration) -> Option<Duration> {
        let since = self.ack.since?;
        Some(if self.ack.pending >= ACK_BYTES {
            now
        } else {
            since + ACK_DELAY
        })
    }

    fn ping_due(&self) -> Duration {
        match (self.last_ping, self.pacer.last_sample()) {
            (None, _) => Duration::ZERO,
            (Some(p), s) => p.max(s.unwrap_or(Duration::ZERO)) + self.ping_every,
        }
    }

    /// Appends to `out` every frame due at `now`, encoded by `enc`, and returns when to call
    /// again; `None` waits for the peer or for a new job. The composition of
    /// [`Outbound::poll_control`], [`Outbound::next`], [`Outbound::sent`] and
    /// [`Outbound::finish`], which a writer calls itself to encode without holding a lock.
    pub fn poll(
        &mut self,
        enc: &mut Encoder,
        now: Duration,
        out: &mut Vec<u8>,
    ) -> Result<Option<Duration>> {
        self.poll_control(now, out);
        while let Some(c) = self.next(now) {
            self.peer_rates_to(enc);
            let e = enc.encode(c.piece.ty, &c.piece.body, c.raw, c.link, out)?;
            self.sent(now, &c, e);
        }
        Ok(self.finish(now))
    }

    /// Starts a batch at `now`: appends the ACK, PONG and PING due to `out`.
    pub fn poll_control(&mut self, now: Duration, out: &mut Vec<u8>) {
        if self.ack_due(now).is_some_and(|t| t <= now) {
            let ack = Ack {
                lane: self.cfg.lane,
                received: self.ack.received,
                decompress_rate: self.ack.rate,
            };
            self.put_control(now, LocalMsg::Ack(ack), out);
            self.ack.pending = 0;
            self.ack.since = None;
        }
        while let Some(p) = self.pongs.pop_front() {
            self.put_control(now, LocalMsg::Pong(p), out);
        }
        if self.ping_due() <= now {
            self.ping_seq += 1;
            let ping = Ping {
                seq: self.ping_seq,
                time: nanos(now),
            };
            self.pings.push_back((ping.seq, now));
            self.last_ping = Some(now);
            self.put_control(now, LocalMsg::Ping(ping), out);
        }
        self.batch = Batch {
            cut: self.pacer.cut(),
            link: self.pacer.link_rate(),
            // While making frames, not the path, is the limit, probe phases send raw: the
            // path's rate is learned only from frames that fill it (D6, D8).
            raw_probe: self.pacer.limit() == Limit::Cpu && self.pacer.probing(now),
            made: 0,
        };
    }

    /// The next body pacing lets go in this batch; `None` when the batch is full or nothing may
    /// go.
    pub fn next(&mut self, now: Duration) -> Option<Cut> {
        if self.batch.made >= MAX_BATCH {
            return None;
        }
        let pacer = &self.pacer;
        let allow = |c: Class| {
            if c.is_bulk() {
                pacer.bulk_allowed(now)
            } else {
                pacer.demand_allowed()
            }
        };
        let piece = self.sched.pop(allow, self.batch.cut)?;
        Some(Cut {
            raw: piece.raw || self.batch.raw_probe,
            link: self.batch.link,
            piece,
        })
    }

    /// The body `cut` by [`Outbound::next`] went into the batch as `e`.
    pub fn sent(&mut self, now: Duration, cut: &Cut, e: Encoded) {
        self.batch.made += cut.piece.body.len();
        self.pacer.on_send(now, e.wire, true);
        if let Some(c) = e.codec {
            self.compressed.push_back((self.pacer.sent(), c));
        }
        self.stats.count(cut.piece.class, e.wire, e.codec);
    }

    /// Ends a batch; returns when to call again, as [`Outbound::poll`].
    pub fn finish(&mut self, now: Duration) -> Option<Duration> {
        let made = self.batch.made;
        let mut wake = self.ack_due(now).into_iter().chain([self.ping_due()]).min();
        let limit = match self.sched.first_class() {
            None => Limit::Idle,
            Some(_) if made >= MAX_BATCH => {
                wake = Some(now);
                Limit::Cpu
            }
            Some(c) => {
                if c.is_bulk()
                    && let Some(w) = self.pacer.bulk_wake()
                {
                    wake = Some(wake.map_or(w, |x| x.min(w)));
                }
                Limit::Link
            }
        };
        self.pacer.set_limit(limit);
        wake
    }

    /// Hands the decompression rates the peer reported since the last call to `enc` (D6).
    pub fn peer_rates_to(&mut self, enc: &mut Encoder) {
        for (c, rate) in self.peer_rates.drain(..) {
            enc.peer_decompress(c, rate);
        }
    }
}

/// Nanoseconds of a lane clock, for PING and PONG.
fn nanos(t: Duration) -> i64 {
    i64::try_from(t.as_nanos()).unwrap_or(i64::MAX)
}

/// What one [`Inbound::feed`] received, for [`Outbound::received`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Fed {
    /// Bytes received on the lane since it opened.
    pub received: u64,
    /// Bytes of the frames completed by this feed that ask for an ACK (all but ACK frames).
    pub ask: u64,
    /// Decompression rate to report (D6).
    pub decompress_rate: u64,
}

/// The receiving direction of a lane.
pub struct Inbound {
    buf: Vec<u8>,
    dec: Decoder,
    received: u64,
}

impl Inbound {
    pub fn new(measure: bool) -> Result<Inbound> {
        Ok(Inbound {
            buf: Vec::new(),
            dec: Decoder::new(measure)?,
            received: 0,
        })
    }

    /// Takes bytes read from the lane and hands every complete frame to `f`. An error (from a
    /// malformed frame or from `f`) ends the lane.
    pub fn feed(&mut self, data: &[u8], mut f: impl FnMut(Event<'_>) -> Result<()>) -> Result<Fed> {
        self.received += data.len() as u64;
        let mut ask = 0;
        self.buf.extend_from_slice(data);
        let mut pos = 0;
        while let Some((frame, n)) = Frame::split(&self.buf[pos..])? {
            let body = self.dec.decode(frame.flags, frame.body)?;
            if frame.ty != ty::ACK {
                ask += n as u64;
            }
            match frame.ty {
                ty::ACK => f(Event::Control(Control::Ack(decode(body)?)))?,
                ty::PING => f(Event::Control(Control::Ping(decode(body)?)))?,
                ty::PONG => f(Event::Control(Control::Pong(decode(body)?)))?,
                ty => f(Event::Frame { ty, body })?,
            }
            pos += n;
        }
        self.buf.drain(..pos);
        Ok(Fed {
            received: self.received,
            ask,
            decompress_rate: self.dec.rate(),
        })
    }
}

fn decode<'a, T: Body<'a>>(body: &'a [u8]) -> Result<T> {
    T::decode_body(&mut Reader::new(body)).map_err(Error::Proto)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sched::DataOut;
    use acola_proto::NodeRef;

    fn cfg() -> Config {
        Config::new(
            true,
            codec::Config {
                measure: false,
                ..Default::default()
            },
        )
    }

    fn pair() -> (Outbound, Encoder, Inbound) {
        let cfg = cfg();
        (
            Outbound::new(cfg),
            Encoder::new(cfg.codec).unwrap(),
            Inbound::new(false).unwrap(),
        )
    }

    #[test]
    fn frames_arrive_whole_whatever_the_reads() {
        let (mut o, mut e, mut i) = pair();
        for n in [0usize, 100, 70_000] {
            o.send(Job::data(DataOut {
                req: Some(n as u64),
                node: NodeRef(1),
                version: 1,
                offset: 0,
                eof: true,
                raw: false,
                bytes: b"int main(void) { return 0; }\n".repeat(n / 29 + 1)[..n].to_vec(),
            }));
        }
        let mut wire = Vec::new();
        o.poll(&mut e, Duration::ZERO, &mut wire).unwrap();
        let mut got = 0usize;
        let mut pings = 0;
        for chunk in wire.chunks(7) {
            i.feed(chunk, |e| {
                match e {
                    Event::Frame { ty, body } => match LocalMsg::decode(ty, body).unwrap() {
                        LocalMsg::Data(d) => got += d.bytes.len(),
                        m => panic!("{m:?}"),
                    },
                    Event::Control(Control::Ping(_)) => pings += 1,
                    Event::Control(c) => panic!("{c:?}"),
                }
                Ok(())
            })
            .unwrap();
        }
        assert_eq!((got, pings), (70_100, 1));
    }

    /// Messages, data that compresses, data that does not, and data flagged raw.
    fn jobs() -> Vec<Job> {
        let data = |req, bytes: Vec<u8>, raw| {
            Job::data(DataOut {
                req: Some(req),
                node: NodeRef(req),
                version: 1,
                offset: 0,
                eof: true,
                raw,
                bytes,
            })
        };
        let source = b"fn main() { println!(\"hello\"); }\n".repeat(20_000);
        vec![
            Job::message(&LocalMsg::Bye(acola_proto::Bye {})),
            data(1, source.clone(), false),
            data(2, crate::bench::random(300_000, 3), false),
            data(3, source[..100_000].to_vec(), true),
            data(4, source[..2_000].to_vec(), false),
        ]
    }

    fn fnv(h: &mut u64, bytes: &[u8]) {
        for b in bytes {
            *h ^= u64::from(*b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }

    /// FNV-64 of the bytes and the statistics `poll` writes for [`jobs`], acknowledged a
    /// millisecond after each poll.
    fn wire_hash(codec: codec::Config) -> u64 {
        let cfg = Config::new(true, codec);
        let (mut o, mut enc) = (Outbound::new(cfg), Encoder::new(cfg.codec).unwrap());
        for j in jobs() {
            o.send(j);
        }
        let mut w = Vec::new();
        let ms = Duration::from_millis(1);
        let mut now = Duration::ZERO;
        while !o.is_idle() {
            assert!(now < Duration::from_secs(10), "drains");
            o.poll(&mut enc, now, &mut w).unwrap();
            now += ms;
            let ack = Ack {
                lane: 0,
                received: w.len() as u64,
                decompress_rate: 1 << 30,
            };
            o.on_control(now, Control::Ack(ack));
        }
        let mut h = 0xcbf2_9ce4_8422_2325;
        fnv(&mut h, &w);
        fnv(&mut h, format!("{:?}", o.stats()).as_bytes());
        h
    }

    /// The frames are those `poll` wrote before it was split into steps: the constants were
    /// computed with the earlier `poll`. A new zstd or lz4_flex in Cargo.lock may change them
    /// on purpose; then check the change is the codec's and set them again.
    #[test]
    fn poll_writes_the_bytes_it_wrote_before_the_split() {
        let fixed = codec::Config {
            measure: false,
            ..Default::default()
        };
        let mut lz4 = fixed;
        lz4.start.lz4.compress = 1e15;
        lz4.start.lz4.decompress = 1e15;
        let mut zstd = fixed;
        zstd.lz4 = false;
        for z in &mut zstd.start.zstd {
            z.compress = 1e15;
            z.decompress = 1e15;
        }
        assert_eq!(
            wire_hash(fixed),
            0x8ff2_75d3_cf6e_e43a,
            "starting estimates"
        );
        assert_eq!(wire_hash(lz4), 0xc120_8c3c_2358_b1c4, "LZ4 favoured");
        assert_eq!(wire_hash(zstd), 0x8fa6_baca_45f1_b0bb, "zstd favoured");
    }

    #[test]
    fn acks_every_16_kib_or_5_ms_and_not_for_acks() {
        let (mut o, mut e, _) = pair();
        let t = Duration::from_secs(1);
        let mut out = Vec::new();
        o.poll(&mut e, Duration::ZERO, &mut out).unwrap(); // the first PING
        out.clear();
        o.received(
            t,
            Fed {
                received: 100,
                ask: 100,
                decompress_rate: 0,
            },
        );
        assert_eq!(o.poll(&mut e, t, &mut out).unwrap(), Some(t + ACK_DELAY));
        assert!(out.is_empty());
        o.poll(&mut e, t + ACK_DELAY, &mut out).unwrap();
        let (f, _) = Frame::split(&out).unwrap().unwrap();
        assert_eq!(f.ty, ty::ACK);
        out.clear();
        o.received(
            t,
            Fed {
                received: 20_000,
                ask: ACK_BYTES,
                decompress_rate: 0,
            },
        );
        o.poll(&mut e, t, &mut out).unwrap();
        assert!(!out.is_empty());
        out.clear();
        // Only ACK frames arrived: nothing to acknowledge.
        o.received(
            t,
            Fed {
                received: 20_010,
                ask: 0,
                decompress_rate: 0,
            },
        );
        o.poll(&mut e, t + Duration::from_millis(500), &mut out)
            .unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn ping_pong_gives_an_rtt() {
        let (mut a, mut ea, _) = pair();
        let (mut b, mut eb, _) = pair();
        let mut out = Vec::new();
        a.poll(&mut ea, Duration::ZERO, &mut out).unwrap();
        let (f, _) = Frame::split(&out).unwrap().unwrap();
        let ping: Ping = decode(f.body).unwrap();
        b.on_control(Duration::from_millis(3), Control::Ping(ping));
        let mut back = Vec::new();
        b.poll(&mut eb, Duration::from_millis(3), &mut back)
            .unwrap();
        let (f, _) = Frame::split(&back).unwrap().unwrap();
        assert_eq!(f.ty, ty::PONG);
        a.on_control(
            Duration::from_millis(50),
            Control::Pong(decode(f.body).unwrap()),
        );
        assert_eq!(a.pacer().rtt(), Some(Duration::from_millis(50)));
    }

    #[test]
    fn malformed_input_is_an_error() {
        let (_, _, mut i) = pair();
        assert!(i.feed(&[1, 2, 3], |_| Ok(())).is_err());
        let (_, _, mut i) = pair();
        assert!(
            i.feed(&[2, ty::ACK, 0], |_| Ok(())).is_err(),
            "empty ACK body"
        );
        let (_, _, mut i) = pair();
        let mut frame = Vec::new();
        LocalMsg::Bye(acola_proto::Bye {})
            .encode_frame(&mut frame)
            .unwrap();
        let err = i.feed(&frame, |_| Err(Error::Peer("unexpected BYE".into())));
        assert!(matches!(err, Err(Error::Peer(_))));
    }

    #[test]
    fn control_types_match_the_protocol() {
        use acola_proto::RemoteMsg;
        let ack = Ack {
            lane: 0,
            received: 0,
            decompress_rate: 0,
        };
        let ping = Ping { seq: 0, time: 0 };
        let pong = Pong {
            seq: 0,
            echo: 0,
            time: 0,
        };
        assert_eq!(LocalMsg::Ack(ack.clone()).ty(), ty::ACK);
        assert_eq!(RemoteMsg::Ack(ack).ty(), ty::ACK);
        assert_eq!(LocalMsg::Ping(ping.clone()).ty(), ty::PING);
        assert_eq!(RemoteMsg::Ping(ping).ty(), ty::PING);
        assert_eq!(LocalMsg::Pong(pong.clone()).ty(), ty::PONG);
        assert_eq!(RemoteMsg::Pong(pong).ty(), ty::PONG);
    }
}
