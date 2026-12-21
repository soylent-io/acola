//! In-process link simulator (task 3.3): two lane cores joined by simulated paths with a rate,
//! a one-way delay, a send buffer (ssh's and TCP's) and loss, on a virtual clock.
//!
//! A lost segment is delivered one round trip late, and everything behind it waits for it, as
//! when TCP retransmits under ssh.

use std::collections::VecDeque;
use std::time::Duration;

use acola_proto::fuzz::Rng;

use crate::Result;
use crate::codec::Encoder;
use crate::lane::{Config, Event, Inbound, Outbound};

/// TCP segment size of the simulated path.
const SEGMENT: usize = 1448;

/// One direction of the simulated link.
#[derive(Debug, Clone, Copy)]
pub struct PathConfig {
    /// Bottleneck rate, bytes per second.
    pub rate: f64,
    /// One-way delay.
    pub delay: Duration,
    /// Bytes the sender's buffers hold before a write blocks.
    pub buffer: usize,
    /// Share of segments lost.
    pub loss: f64,
}

impl PathConfig {
    /// A WAN link like the one measured (D8): `rate` bytes/s, `rtt` round trip, 2 MiB buffered.
    pub fn wan(rate: f64, rtt: Duration) -> PathConfig {
        PathConfig {
            rate,
            delay: rtt / 2,
            buffer: 2 << 20,
            loss: 0.0,
        }
    }
}

struct Path {
    cfg: PathConfig,
    /// Written bytes not sent yet, and how many of the first chunk have gone.
    queue: VecDeque<Vec<u8>>,
    head: usize,
    queued: usize,
    budget: f64,
    flight: VecDeque<(Duration, Vec<u8>)>,
    rng: Rng,
}

impl Path {
    fn new(cfg: PathConfig, seed: u64) -> Path {
        Path {
            cfg,
            queue: VecDeque::new(),
            head: 0,
            queued: 0,
            budget: 0.0,
            flight: VecDeque::new(),
            rng: Rng(seed),
        }
    }

    fn room(&self) -> bool {
        self.queued < self.cfg.buffer
    }

    fn write(&mut self, data: &[u8]) {
        if !data.is_empty() {
            self.queued += data.len();
            self.queue.push_back(data.to_vec());
        }
    }

    /// Takes up to `n` bytes off the front of the queue.
    fn take(&mut self, n: usize) -> Vec<u8> {
        let mut seg = Vec::with_capacity(n);
        while seg.len() < n {
            let front = &self.queue[0];
            let k = (n - seg.len()).min(front.len() - self.head);
            seg.extend_from_slice(&front[self.head..self.head + k]);
            self.head += k;
            if self.head == front.len() {
                self.queue.pop_front();
                self.head = 0;
            }
        }
        self.queued -= n;
        seg
    }

    fn lost(&mut self) -> bool {
        (self.rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64 <= self.cfg.loss
    }

    fn transmit(&mut self, now: Duration, dt: Duration) {
        self.budget = (self.budget + self.cfg.rate * dt.as_secs_f64())
            .min(self.cfg.rate * dt.as_secs_f64() + SEGMENT as f64);
        if self.queued == 0 {
            self.budget = self.budget.min(SEGMENT as f64);
        }
        while self.queued > 0 {
            let n = SEGMENT.min(self.queued);
            if self.budget < n as f64 {
                break;
            }
            self.budget -= n as f64;
            let seg = self.take(n);
            let mut at = now + self.cfg.delay;
            if self.cfg.loss > 0.0 && self.lost() {
                at += 2 * self.cfg.delay;
            }
            // In order: a segment never overtakes a late one.
            if let Some(&(last, _)) = self.flight.back() {
                at = at.max(last);
            }
            self.flight.push_back((at, seg));
        }
    }

    fn arrived(&mut self, now: Duration) -> Option<Vec<u8>> {
        if self.flight.front().is_some_and(|f| f.0 <= now) {
            return self.flight.pop_front().map(|f| f.1);
        }
        None
    }
}

/// The session above a lane: receives frames and queues jobs.
pub trait App {
    fn frame(&mut self, now: Duration, ty: u8, body: &[u8], out: &mut Outbound) -> Result<()>;
    /// Called every step before the lane writes.
    fn tick(&mut self, _now: Duration, _out: &mut Outbound) {}
}

/// One end: its lane core and its session.
pub struct Side<A> {
    pub out: Outbound,
    enc: Encoder,
    inb: Inbound,
    pub app: A,
}

impl<A: App> Side<A> {
    fn new(cfg: Config, app: A) -> Result<Side<A>> {
        Ok(Side {
            out: Outbound::new(cfg),
            enc: Encoder::new(cfg.codec)?,
            inb: Inbound::new(cfg.codec.measure)?,
            app,
        })
    }

    fn deliver(&mut self, now: Duration, data: &[u8]) -> Result<()> {
        let Side { out, inb, app, .. } = self;
        let fed = inb.feed(data, |e| match e {
            Event::Frame { ty, body } => app.frame(now, ty, body, out),
            Event::Control(c) => {
                out.on_control(now, c);
                Ok(())
            }
        })?;
        out.received(now, fed);
        Ok(())
    }
}

/// The local side and the remote side, joined by `up` (local → remote) and `down`.
pub struct Sim<L, R> {
    pub now: Duration,
    pub step: Duration,
    pub local: Side<L>,
    pub remote: Side<R>,
    up: Path,
    down: Path,
    buf: Vec<u8>,
}

impl<L: App, R: App> Sim<L, R> {
    pub fn new(
        codec: crate::codec::Config,
        local: L,
        remote: R,
        up: PathConfig,
        down: PathConfig,
    ) -> Result<Self> {
        let cfg = |local| Config::new(local, codec);
        Ok(Sim {
            now: Duration::ZERO,
            step: Duration::from_micros(100),
            local: Side::new(cfg(true), local)?,
            remote: Side::new(cfg(false), remote)?,
            up: Path::new(up, 0x9e37_79b9),
            down: Path::new(down, 0x7f4a_7c15),
            buf: Vec::new(),
        })
    }

    fn write<A: App>(
        now: Duration,
        side: &mut Side<A>,
        path: &mut Path,
        buf: &mut Vec<u8>,
    ) -> Result<()> {
        side.app.tick(now, &mut side.out);
        if path.room() {
            buf.clear();
            side.out.poll(&mut side.enc, now, buf)?;
            path.write(buf);
        }
        Ok(())
    }

    /// Runs the simulation until `end`.
    pub fn run_until(&mut self, end: Duration) -> Result<()> {
        while self.now < end {
            let now = self.now;
            Self::write(now, &mut self.local, &mut self.up, &mut self.buf)?;
            Self::write(now, &mut self.remote, &mut self.down, &mut self.buf)?;
            self.up.transmit(now, self.step);
            self.down.transmit(now, self.step);
            while let Some(d) = self.up.arrived(now) {
                self.remote.deliver(now, &d)?;
            }
            while let Some(d) = self.down.arrived(now) {
                self.local.deliver(now, &d)?;
            }
            self.now += self.step;
        }
        Ok(())
    }
}

/// A connection's send buffers (ssh's channel window and TCP's) for one direction.
#[derive(Default)]
struct Buffer {
    queue: VecDeque<Vec<u8>>,
    head: usize,
    queued: usize,
}

impl Buffer {
    fn take(&mut self, n: usize) -> Vec<u8> {
        let mut seg = Vec::with_capacity(n);
        while seg.len() < n {
            let front = &self.queue[0];
            let k = (n - seg.len()).min(front.len() - self.head);
            seg.extend_from_slice(&front[self.head..self.head + k]);
            self.head += k;
            if self.head == front.len() {
                self.queue.pop_front();
                self.head = 0;
            }
        }
        self.queued -= n;
        seg
    }
}

/// One direction of a path several connections share: a bottleneck queue of at most `limit`
/// bytes, fed from the connections' send buffers in turn, sent at `rate` and delivered `delay`
/// later.
struct Bottleneck {
    rate: f64,
    delay: Duration,
    limit: usize,
    queue: VecDeque<(usize, Vec<u8>)>,
    queued: usize,
    budget: f64,
    flight: VecDeque<(Duration, usize, Vec<u8>)>,
}

impl Bottleneck {
    fn feed(&mut self, bufs: &mut [Buffer], next: &mut usize) {
        let n = bufs.len();
        let mut idle = 0;
        while idle < n {
            let i = *next % n;
            *next = (*next + 1) % n;
            let b = &mut bufs[i];
            let len = SEGMENT.min(b.queued);
            if len == 0 || self.queued + len > self.limit {
                idle += 1;
                continue;
            }
            idle = 0;
            self.queued += len;
            self.queue.push_back((i, b.take(len)));
        }
    }

    fn transmit(&mut self, now: Duration, dt: Duration) {
        self.budget = (self.budget + self.rate * dt.as_secs_f64())
            .min(self.rate * dt.as_secs_f64() + SEGMENT as f64);
        while let Some((_, seg)) = self.queue.front() {
            if self.budget < seg.len() as f64 {
                break;
            }
            let (i, seg) = self.queue.pop_front().unwrap();
            self.budget -= seg.len() as f64;
            self.queued -= seg.len();
            self.flight.push_back((now + self.delay, i, seg));
        }
        if self.queue.is_empty() {
            self.budget = self.budget.min(SEGMENT as f64);
        }
    }
}

/// A lane of the shared path: both ends, and when it starts.
pub struct NetLane<L, R> {
    pub local: Side<L>,
    pub remote: Side<R>,
    pub start: Duration,
}

/// Several lanes, each a connection of its own with its own send buffers, sharing one
/// bottleneck per direction (separate-flows task 1.2).
pub struct Net<L, R> {
    pub now: Duration,
    pub step: Duration,
    pub lanes: Vec<NetLane<L, R>>,
    buffer: usize,
    up_bufs: Vec<Buffer>,
    down_bufs: Vec<Buffer>,
    up: Bottleneck,
    down: Bottleneck,
    next: (usize, usize),
    buf: Vec<u8>,
}

impl<L: App, R: App> Net<L, R> {
    /// A path of `rate` bytes/s each way, round trip `rtt`, a bottleneck queue of `limit` bytes
    /// and `buffer` bytes of send buffers per connection and direction.
    pub fn new(rate: f64, rtt: Duration, limit: usize, buffer: usize) -> Self {
        let b = || Bottleneck {
            rate,
            delay: rtt / 2,
            limit,
            queue: VecDeque::new(),
            queued: 0,
            budget: 0.0,
            flight: VecDeque::new(),
        };
        Net {
            now: Duration::ZERO,
            step: Duration::from_micros(100),
            lanes: Vec::new(),
            buffer,
            up_bufs: Vec::new(),
            down_bufs: Vec::new(),
            up: b(),
            down: b(),
            next: (0, 0),
            buf: Vec::new(),
        }
    }

    pub fn add(
        &mut self,
        codec: crate::codec::Config,
        local: L,
        remote: R,
        start: Duration,
    ) -> Result<usize> {
        self.lanes.push(NetLane {
            local: Side::new(Config::new(true, codec), local)?,
            remote: Side::new(Config::new(false, codec), remote)?,
            start,
        });
        self.up_bufs.push(Buffer::default());
        self.down_bufs.push(Buffer::default());
        Ok(self.lanes.len() - 1)
    }

    fn write<A: App>(
        now: Duration,
        side: &mut Side<A>,
        b: &mut Buffer,
        cap: usize,
        buf: &mut Vec<u8>,
    ) -> Result<()> {
        side.app.tick(now, &mut side.out);
        if b.queued < cap {
            buf.clear();
            side.out.poll(&mut side.enc, now, buf)?;
            if !buf.is_empty() {
                b.queued += buf.len();
                b.queue.push_back(buf.clone());
            }
        }
        Ok(())
    }

    pub fn run_until(&mut self, end: Duration) -> Result<()> {
        while self.now < end {
            let now = self.now;
            for (i, l) in self.lanes.iter_mut().enumerate() {
                if now < l.start {
                    continue;
                }
                Self::write(
                    now,
                    &mut l.local,
                    &mut self.up_bufs[i],
                    self.buffer,
                    &mut self.buf,
                )?;
                Self::write(
                    now,
                    &mut l.remote,
                    &mut self.down_bufs[i],
                    self.buffer,
                    &mut self.buf,
                )?;
            }
            self.up.feed(&mut self.up_bufs, &mut self.next.0);
            self.down.feed(&mut self.down_bufs, &mut self.next.1);
            self.up.transmit(now, self.step);
            self.down.transmit(now, self.step);
            while self.up.flight.front().is_some_and(|f| f.0 <= now) {
                let (_, i, seg) = self.up.flight.pop_front().unwrap();
                self.lanes[i].remote.deliver(now, &seg)?;
            }
            while self.down.flight.front().is_some_and(|f| f.0 <= now) {
                let (_, i, seg) = self.down.flight.pop_front().unwrap();
                self.lanes[i].local.deliver(now, &seg)?;
            }
            self.now += self.step;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec;
    use crate::sched::{DataOut, Job, WDataOut};
    use acola_proto::{
        Attr, AttrReply, Class, GetAttr, Kind, LocalMsg, Message, NodeRef, RemoteMsg,
    };

    const MS: Duration = Duration::from_millis(1);
    const CHUNK: usize = 1 << 20;

    fn attr() -> Attr<'static> {
        Attr {
            kind: Kind::File,
            mode: 0o644,
            size: 1,
            mtime: 0,
            ctime: 0,
            nlink: 1,
            birth: None,
            target: &[],
        }
    }

    /// The local side: answers GETATTR at once, and keeps bulk data queued when `push`.
    struct Local {
        push: bool,
        content: Vec<u8>,
        raw: bool,
        node: u64,
        wdata: u64,
    }

    impl App for Local {
        fn frame(&mut self, _: Duration, ty: u8, body: &[u8], out: &mut Outbound) -> Result<()> {
            match RemoteMsg::decode(ty, body)? {
                RemoteMsg::GetAttr(g) => out.send(Job::message(&LocalMsg::Attr(AttrReply {
                    req: g.req,
                    node: g.node,
                    attr: attr(),
                }))),
                RemoteMsg::WData(w) => self.wdata += w.bytes.len() as u64,
                m => panic!("{m:?}"),
            }
            Ok(())
        }

        fn tick(&mut self, _: Duration, out: &mut Outbound) {
            while self.push && out.queued(Class::C4) < 4 * CHUNK {
                self.node += 1;
                out.send(Job::data(DataOut {
                    req: None,
                    node: NodeRef(self.node),
                    version: 1,
                    offset: 0,
                    eof: true,
                    raw: self.raw,
                    bytes: self.content.clone(),
                }));
            }
        }
    }

    /// The remote side: a GETATTR every `every` from `from`, recording round trips, and result
    /// data kept queued when `upload`.
    struct Remote {
        every: Duration,
        from: Duration,
        next: Duration,
        req: u64,
        sent: Vec<Duration>,
        rtts: Vec<Duration>,
        data: u64,
        data_from: u64,
        upload: bool,
        content: u64,
        checked: Vec<u8>,
        /// What uploads carry: zeros unless set.
        payload: Vec<u8>,
    }

    impl Remote {
        fn new(every: Duration, from: Duration) -> Remote {
            Remote {
                every,
                from,
                next: from,
                req: 0,
                sent: vec![],
                rtts: vec![],
                data: 0,
                data_from: 0,
                upload: false,
                content: 0,
                checked: vec![],
                payload: vec![0; CHUNK],
            }
        }
    }

    impl App for Remote {
        fn frame(&mut self, now: Duration, ty: u8, body: &[u8], _: &mut Outbound) -> Result<()> {
            match LocalMsg::decode(ty, body)? {
                LocalMsg::Attr(a) => self.rtts.push(now - self.sent[a.req as usize]),
                LocalMsg::Data(d) => {
                    self.data += d.bytes.len() as u64;
                    if now < self.from {
                        self.data_from = self.data;
                    }
                    if !self.checked.is_empty() {
                        let at = d.offset as usize;
                        assert_eq!(d.bytes, &self.checked[at..at + d.bytes.len()]);
                    }
                }
                m => panic!("{m:?}"),
            }
            Ok(())
        }

        fn tick(&mut self, now: Duration, out: &mut Outbound) {
            if now >= self.next {
                self.next += self.every;
                out.send(Job::message(&RemoteMsg::GetAttr(GetAttr {
                    req: self.req,
                    node: NodeRef(1),
                })));
                self.sent.push(now);
                self.req += 1;
            }
            while self.upload && out.queued(Class::U4) < 4 * CHUNK {
                self.content += 1;
                out.send(Job::wdata(WDataOut {
                    content: self.content,
                    offset: 0,
                    bytes: self.payload.clone(),
                }));
            }
        }
    }

    fn local(push: bool) -> Local {
        Local {
            push,
            content: vec![0; CHUNK],
            raw: true,
            node: 0,
            wdata: 0,
        }
    }

    fn fixed() -> codec::Config {
        codec::Config {
            measure: false,
            ..Default::default()
        }
    }

    /// Demand latency bound: RTT + 2 bulk frames (D5's cut takes min(4 ms, RTT / 4) of link
    /// time), plus the simulator's step.
    fn bound(rtt: Duration, step: Duration) -> Duration {
        rtt + 2 * (4 * MS).min(rtt / 4) + 3 * step
    }

    fn max(v: &[Duration]) -> Duration {
        v.iter().copied().max().unwrap()
    }

    /// Task 3.3: with saturating pushes to the remote, a demand round trip stays within RTT + 2
    /// bulk frames, and the pushes get at least 90% of the link.
    #[test]
    fn saturating_push_keeps_demand_latency_and_rate() {
        let rtt = 121 * MS;
        let rate = 6e6;
        let path = PathConfig::wan(rate, rtt);
        let warm = Duration::from_secs(3);
        let end = Duration::from_secs(30);
        let mut sim = Sim::new(
            fixed(),
            local(true),
            Remote::new(100 * MS, warm),
            path,
            path,
        )
        .unwrap();
        sim.run_until(end).unwrap();
        let r = &sim.remote.app;
        assert!(r.rtts.len() > 250);
        let worst = max(&r.rtts);
        assert!(
            worst <= bound(rtt, sim.step),
            "worst demand round trip {worst:?}"
        );
        let got = (r.data - r.data_from) as f64 / (end - warm).as_secs_f64();
        assert!(got >= 0.9 * rate, "push rate {got:.0} B/s");
        assert!(got <= rate * 1.01);
    }

    /// The other direction: result data fills the link from the remote.
    #[test]
    fn saturating_upload_keeps_demand_latency_and_rate() {
        let rtt = 121 * MS;
        let rate = 6e6;
        let path = PathConfig::wan(rate, rtt);
        let warm = Duration::from_secs(3);
        let end = Duration::from_secs(20);
        let mut remote = Remote::new(100 * MS, warm);
        remote.upload = true;
        let mut sim = Sim::new(fixed(), local(false), remote, path, path).unwrap();
        sim.run_until(warm).unwrap();
        let before = sim.local.app.wdata;
        sim.run_until(end).unwrap();
        let worst = max(&sim.remote.app.rtts);
        assert!(
            worst <= bound(rtt, sim.step),
            "worst demand round trip {worst:?}"
        );
        let got = (sim.local.app.wdata - before) as f64 / (end - warm).as_secs_f64();
        assert!(got >= 0.9 * rate, "upload rate {got:.0} B/s");
    }

    /// A 1 GbE LAN: the same bounds at 125 MB/s and a 1 ms round trip.
    #[test]
    fn lan_keeps_demand_latency_and_rate() {
        let rtt = MS;
        let rate = 125e6;
        let path = PathConfig::wan(rate, rtt);
        let warm = Duration::from_millis(500);
        let end = Duration::from_millis(2500);
        let mut sim =
            Sim::new(fixed(), local(true), Remote::new(10 * MS, warm), path, path).unwrap();
        sim.step = Duration::from_micros(10);
        sim.run_until(end).unwrap();
        let r = &sim.remote.app;
        let worst = max(&r.rtts);
        assert!(
            worst <= bound(rtt, sim.step),
            "worst demand round trip {worst:?}"
        );
        let got = (r.data - r.data_from) as f64 / (end - warm).as_secs_f64();
        assert!(got >= 0.9 * rate, "push rate {got:.0} B/s");
    }

    /// With 1% of segments lost, every byte still arrives in order and the link keeps going.
    #[test]
    fn loss_delays_but_loses_nothing() {
        let rtt = 121 * MS;
        let path = PathConfig {
            loss: 0.01,
            ..PathConfig::wan(6e6, rtt)
        };
        let mut l = local(true);
        l.raw = false;
        l.content = (0..CHUNK).map(|i| (i * 7 / 13) as u8).collect();
        let mut remote = Remote::new(200 * MS, Duration::from_secs(1));
        remote.checked = l.content.clone();
        let mut sim = Sim::new(codec::Config::default(), l, remote, path, path).unwrap();
        sim.run_until(Duration::from_secs(10)).unwrap();
        let r = &sim.remote.app;
        assert!(r.data > 20 << 20, "{} bytes", r.data);
        assert!(r.rtts.len() >= 40);
    }

    /// Task 3.2: compressible pushes are compressed on a slow link, and go raw once the link
    /// outpaces the codec (but for the periodic probe).
    #[test]
    fn frames_go_raw_once_the_link_outpaces_the_codec() {
        let content: Vec<u8> = b"#include <stdio.h>\nint main(void) { return 0; }\n"
            .iter()
            .copied()
            .cycle()
            .take(CHUNK)
            .collect();
        // Frames compressed and raw, and bytes delivered, between `warm` and `end` seconds.
        let run = |rate: f64, rtt: Duration, step: Duration, warm: f64, end: f64| {
            let mut l = local(true);
            l.raw = false;
            l.content = content.clone();
            let mut remote = Remote::new(Duration::from_secs(1000), Duration::ZERO);
            remote.checked = content.clone();
            let path = PathConfig::wan(rate, rtt);
            let mut sim = Sim::new(fixed(), l, remote, path, path).unwrap();
            sim.step = step;
            sim.run_until(Duration::from_secs_f64(warm)).unwrap();
            let (s0, d0) = (sim.local.out.stats().clone(), sim.remote.app.data);
            sim.run_until(Duration::from_secs_f64(end)).unwrap();
            let s = sim.local.out.stats();
            (
                s.zstd + s.lz4 - s0.zstd - s0.lz4,
                s.raw - s0.raw,
                sim.remote.app.data - d0,
            )
        };
        let (compressed, raw, delivered) =
            run(6e6, 121 * MS, 100 * Duration::from_micros(1), 1.0, 4.0);
        assert!(
            compressed > 10 * raw,
            "slow link: {compressed} compressed, {raw} raw"
        );
        assert!(
            delivered as f64 > 3.0 * 3.0 * 6e6,
            "compression delivers more than the link rate"
        );
        let (compressed, raw, _) = run(
            4e9,
            Duration::from_micros(200),
            Duration::from_micros(10),
            0.01,
            0.05,
        );
        assert!(
            raw > 30 * compressed,
            "fast link: {compressed} compressed, {raw} raw"
        );
    }

    /// separate-flows task 1.2: three sessions start 5 s apart on one 6 MB/s, 121 ms path, each
    /// uploading result data and sending a GETATTR every 100 ms. Prints demand round trips per
    /// variant. Run with `cargo test --release -p acola-link -- --ignored --nocapture shared`.
    #[test]
    #[ignore]
    fn shared_bottleneck_variants() {
        let rtt = 121 * MS;
        let rate = 6e6;
        let warm = Duration::from_secs(15);
        let end = Duration::from_secs(45);
        // (name, separate control lane, delay target, shared base RTT)
        let mut variants: Vec<(String, bool, Option<Duration>, bool)> = vec![
            ("one lane per session (now)".into(), false, None, false),
            ("control apart (F2)".into(), true, None, false),
            ("F2 + base (F4)".into(), true, None, true),
        ];
        for t in [10, 25, 50] {
            variants.push((format!("F2 + F4 + target {t} ms"), true, Some(t * MS), true));
        }
        let mut rng = Rng(0x5eed);
        let noise: Vec<u8> = (0..CHUNK).map(|_| rng.next_u64() as u8).collect();
        for (name, apart, target, base) in variants {
            let mut net: Net<Local, Remote> = Net::new(rate, rtt, 1000 * SEGMENT, 2 << 20);
            let mut demand = vec![];
            let mut bulk = vec![];
            for s in 0..3u32 {
                let start = Duration::from_secs(5) * s;
                let mut r = Remote::new(100 * MS, start);
                r.payload = noise.clone();
                if apart {
                    demand.push(net.add(fixed(), local(false), r, start).unwrap());
                    let mut b = Remote::new(Duration::from_secs(1000), start);
                    b.upload = true;
                    b.payload = noise.clone();
                    bulk.push(net.add(fixed(), local(false), b, start).unwrap());
                } else {
                    r.upload = true;
                    let i = net.add(fixed(), local(false), r, start).unwrap();
                    demand.push(i);
                    bulk.push(i);
                }
            }
            for l in &mut net.lanes {
                let p = l.remote.out.pacer_mut();
                p.set_target(target);
                if base {
                    p.set_base_rtt(Some(rtt));
                }
            }
            net.run_until(warm).unwrap();
            let before: Vec<u64> = bulk.iter().map(|&i| net.lanes[i].local.app.wdata).collect();
            let skip: Vec<usize> = demand
                .iter()
                .map(|&i| net.lanes[i].remote.app.rtts.len())
                .collect();
            net.run_until(end).unwrap();
            let secs = (end - warm).as_secs_f64();
            let mut line = format!("{name:32}");
            let mut total = 0.0;
            for (k, &i) in demand.iter().enumerate() {
                let mut v: Vec<Duration> = net.lanes[i].remote.app.rtts[skip[k]..].to_vec();
                v.sort();
                let p = |q: f64| v[((v.len() - 1) as f64 * q) as usize].as_millis();
                let got = (net.lanes[bulk[k]].local.app.wdata - before[k]) as f64 / secs;
                total += got;
                line += &format!(
                    " | s{k}: p50 {} p95 {} max {} ms, {:.2} MB/s",
                    p(0.5),
                    p(0.95),
                    p(1.0),
                    got / 1e6
                );
            }
            line += &format!(" | total {:.2} MB/s", total / 1e6);
            println!("{line}");
        }
    }
}
