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

/// A connection's send buffers (ssh's channel window and TCP's) for one direction, holding the
/// bytes of the lanes it carries in the order they were written.
#[derive(Default)]
struct Buffer {
    queue: VecDeque<(usize, Vec<u8>)>,
    head: usize,
    queued: usize,
}

impl Buffer {
    /// The next segment: up to `SEGMENT` bytes of one lane.
    fn take(&mut self) -> (usize, Vec<u8>) {
        let lane = self.queue[0].0;
        let mut seg = Vec::with_capacity(SEGMENT);
        while seg.len() < SEGMENT {
            let Some((_, front)) = self.queue.front().filter(|f| f.0 == lane) else {
                break;
            };
            let k = (SEGMENT - seg.len()).min(front.len() - self.head);
            seg.extend_from_slice(&front[self.head..self.head + k]);
            self.head += k;
            if self.head == front.len() {
                self.queue.pop_front();
                self.head = 0;
            }
        }
        self.queued -= seg.len();
        (lane, seg)
    }
}

/// A Reno flow that is not acola's, always with data to send: its window and bytes in flight.
struct Cross {
    window: f64,
    slow_start: bool,
    in_flight: usize,
    /// No second halving before this time.
    cut_until: Duration,
}

/// One direction of a TCP connection with CUBIC: losses halt nothing but arrive a round trip late,
/// and hold back what was sent after them.
struct Tcp {
    window: f64,
    threshold: f64,
    in_flight: usize,
    acks: VecDeque<(Duration, usize)>,
    cut_until: Duration,
    /// CUBIC's epoch: the window before the last cut, and when that was.
    w_max: f64,
    epoch: Duration,
    out: VecDeque<(Duration, usize, Vec<u8>)>,
}

impl Tcp {
    fn new() -> Tcp {
        Tcp {
            window: 10.0 * SEGMENT as f64,
            threshold: f64::MAX,
            in_flight: 0,
            acks: VecDeque::new(),
            cut_until: Duration::ZERO,
            w_max: 0.0,
            epoch: Duration::ZERO,
            out: VecDeque::new(),
        }
    }

    fn acked(&mut self, now: Duration, rtt: f64) {
        let seg = SEGMENT as f64;
        while self.acks.front().is_some_and(|a| a.0 <= now) {
            let n = self.acks.pop_front().unwrap().1;
            let limited = 2 * self.in_flight >= self.window as usize;
            self.in_flight -= n;
            if !limited {
                continue;
            }
            if self.window < self.threshold {
                self.window += n as f64;
                continue;
            }
            let t = now.saturating_sub(self.epoch).as_secs_f64();
            let k = (self.w_max / seg * 0.3 / 0.4).cbrt();
            let cubic = (0.4 * (t + rtt - k).powi(3)) * seg + self.w_max;
            let reno = 0.7 * self.w_max + 0.53 * t / rtt * seg;
            let target = cubic.max(reno).min(1.5 * self.window);
            if target > self.window {
                self.window += (target - self.window) * n as f64 / self.window;
            }
        }
    }

    fn cut(&mut self, now: Duration, rtt: Duration) {
        if now >= self.cut_until {
            self.w_max = self.window;
            self.window = (0.7 * self.window).max(2.0 * SEGMENT as f64);
            self.threshold = self.window;
            self.epoch = now;
            self.cut_until = now + rtt;
        }
    }
}

/// TCP for every connection of a [`Bottleneck`]: its queue holds (connection, lane, segment,
/// lost, dropped).
struct TcpNet {
    conns: Vec<Tcp>,
    loss: f64,
    rng: Rng,
    queue: VecDeque<(usize, usize, Vec<u8>, bool, bool)>,
}

/// The lane number of a [`Cross`] flow's segments.
const CROSS: usize = usize::MAX;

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
    cross: Option<Cross>,
    /// Acknowledgements on their way back to the [`Cross`] flow.
    cross_acks: VecDeque<Duration>,
    tcp: Option<TcpNet>,
}

impl Bottleneck {
    fn feed_cross(&mut self, now: Duration) {
        let Some(c) = &mut self.cross else { return };
        while self.cross_acks.front().is_some_and(|&t| t <= now) {
            self.cross_acks.pop_front();
            c.in_flight -= SEGMENT;
            let seg = SEGMENT as f64;
            c.window += if c.slow_start {
                seg
            } else {
                seg * seg / c.window
            };
        }
        while c.in_flight + SEGMENT <= c.window as usize {
            if self.queued + SEGMENT > self.limit {
                if now >= c.cut_until {
                    c.slow_start = false;
                    c.window = (c.window / 2.0).max(2.0 * SEGMENT as f64);
                    let queue = Duration::from_secs_f64(self.queued as f64 / self.rate);
                    c.cut_until = now + 2 * self.delay + queue;
                }
                break;
            }
            c.in_flight += SEGMENT;
            self.queued += SEGMENT;
            self.queue.push_back((CROSS, vec![0; SEGMENT]));
        }
    }

    fn feed_tcp(&mut self, now: Duration, bufs: &mut [Buffer], next: &mut usize) {
        let t = self.tcp.as_mut().unwrap();
        let n = bufs.len();
        t.conns.resize_with(n, Tcp::new);
        let rtt = 2 * self.delay + Duration::from_secs_f64(self.queued as f64 / self.rate);
        t.conns
            .iter_mut()
            .for_each(|c| c.acked(now, rtt.as_secs_f64()));
        let mut idle = 0;
        while idle < n {
            let i = *next % n;
            *next = (*next + 1) % n;
            let (b, c) = (&mut bufs[i], &mut t.conns[i]);
            let len = SEGMENT.min(b.queued);
            if len == 0 || c.in_flight + len > c.window as usize {
                idle += 1;
                continue;
            }
            idle = 0;
            let (lane, seg) = b.take();
            c.in_flight += seg.len();
            let dropped = self.queued + seg.len() > self.limit;
            let random = (t.rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
            let lost = dropped || random < t.loss;
            if lost {
                c.cut(now, rtt);
            }
            if !dropped {
                self.queued += seg.len();
            }
            t.queue.push_back((i, lane, seg, lost, dropped));
        }
    }

    fn transmit_tcp(&mut self, now: Duration, dt: Duration) {
        let t = self.tcp.as_mut().unwrap();
        self.budget = (self.budget + self.rate * dt.as_secs_f64())
            .min(self.rate * dt.as_secs_f64() + SEGMENT as f64);
        while let Some((_, _, seg, _, dropped)) = t.queue.front() {
            if !dropped && self.budget < seg.len() as f64 {
                break;
            }
            let (i, lane, seg, lost, dropped) = t.queue.pop_front().unwrap();
            if !dropped {
                self.budget -= seg.len() as f64;
                self.queued -= seg.len();
            }
            let c = &mut t.conns[i];
            c.acks.push_back((now + 2 * self.delay, seg.len()));
            let mut at = now + self.delay;
            if lost {
                at += 2 * self.delay + Duration::from_secs_f64(self.queued as f64 / self.rate);
            }
            if let Some(last) = c.out.back() {
                at = at.max(last.0);
            }
            c.out.push_back((at, lane, seg));
        }
        if t.queue.is_empty() {
            self.budget = self.budget.min(SEGMENT as f64);
        }
        for c in &mut t.conns {
            while c.out.front().is_some_and(|o| o.0 <= now) {
                self.flight.push_back(c.out.pop_front().unwrap());
            }
        }
    }

    fn feed(&mut self, now: Duration, bufs: &mut [Buffer], next: &mut usize) {
        if self.tcp.is_some() {
            return self.feed_tcp(now, bufs, next);
        }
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
            let (lane, seg) = b.take();
            self.queued += seg.len();
            self.queue.push_back((lane, seg));
        }
    }

    fn transmit(&mut self, now: Duration, dt: Duration) {
        if self.tcp.is_some() {
            return self.transmit_tcp(now, dt);
        }
        self.budget = (self.budget + self.rate * dt.as_secs_f64())
            .min(self.rate * dt.as_secs_f64() + SEGMENT as f64);
        while let Some((_, seg)) = self.queue.front() {
            if self.budget < seg.len() as f64 {
                break;
            }
            let (i, seg) = self.queue.pop_front().unwrap();
            self.budget -= seg.len() as f64;
            self.queued -= seg.len();
            if i == CROSS {
                self.cross_acks.push_back(now + 2 * self.delay);
            } else {
                self.flight.push_back((now + self.delay, i, seg));
            }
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
    /// The connection it uses: an index into the send buffers.
    conn: usize,
}

/// Several lanes, each a connection of its own with its own send buffers unless added with
/// [`Net::add_shared`], sharing one bottleneck per direction (separate-flows tasks 1.2, 1.4).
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
            cross: None,
            cross_acks: VecDeque::new(),
            tcp: None,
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

    /// Adds a Reno flow that is not acola's, local → remote.
    pub fn add_cross(&mut self) {
        self.up.cross = Some(Cross {
            window: 10.0 * SEGMENT as f64,
            slow_start: true,
            in_flight: 0,
            cut_until: Duration::ZERO,
        });
    }

    /// Every connection is a TCP connection from now on, `loss` of its segments lost.
    pub fn use_tcp(&mut self, loss: f64) {
        for (b, seed) in [(&mut self.up, 0x51), (&mut self.down, 0x52)] {
            b.tcp = Some(TcpNet {
                conns: Vec::new(),
                loss,
                rng: Rng(seed),
                queue: VecDeque::new(),
            });
        }
    }

    /// The path's round trip from now on.
    pub fn set_rtt(&mut self, rtt: Duration) {
        self.up.delay = rtt / 2;
        self.down.delay = rtt / 2;
    }

    pub fn add(
        &mut self,
        codec: crate::codec::Config,
        local: L,
        remote: R,
        start: Duration,
    ) -> Result<usize> {
        self.up_bufs.push(Buffer::default());
        self.down_bufs.push(Buffer::default());
        self.add_shared(codec, local, remote, start, self.up_bufs.len() - 1)
    }

    /// Adds a lane on the connection `conn`: a channel of a shared ssh master.
    pub fn add_shared(
        &mut self,
        codec: crate::codec::Config,
        local: L,
        remote: R,
        start: Duration,
        conn: usize,
    ) -> Result<usize> {
        self.lanes.push(NetLane {
            local: Side::new(Config::new(true, codec), local)?,
            remote: Side::new(Config::new(false, codec), remote)?,
            start,
            conn,
        });
        Ok(self.lanes.len() - 1)
    }

    fn write<A: App>(
        now: Duration,
        (i, side): (usize, &mut Side<A>),
        b: &mut Buffer,
        cap: usize,
        buf: &mut Vec<u8>,
    ) -> Result<()> {
        side.app.tick(now, &mut side.out);
        // ssh gives each channel its own window.
        let mine: usize = b.queue.iter().filter(|q| q.0 == i).map(|q| q.1.len()).sum();
        if mine < cap {
            buf.clear();
            side.out.poll(&mut side.enc, now, buf)?;
            if !buf.is_empty() {
                b.queued += buf.len();
                b.queue.push_back((i, buf.clone()));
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
                    (i, &mut l.local),
                    &mut self.up_bufs[l.conn],
                    self.buffer,
                    &mut self.buf,
                )?;
                Self::write(
                    now,
                    (i, &mut l.remote),
                    &mut self.down_bufs[l.conn],
                    self.buffer,
                    &mut self.buf,
                )?;
            }
            self.up.feed_cross(now);
            self.up.feed(now, &mut self.up_bufs, &mut self.next.0);
            self.down.feed(now, &mut self.down_bufs, &mut self.next.1);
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
        let variants: Vec<(&str, bool)> = vec![
            ("one lane per session (now)", false),
            ("control apart (F2)", true),
        ];
        let mut rng = Rng(0x5eed);
        let noise: Vec<u8> = (0..CHUNK).map(|_| rng.next_u64() as u8).collect();
        for (name, apart) in variants {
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

    /// What a session of the 1.4 load shares between its two lanes: the reader's state on the
    /// remote side, and replies the local side sends on the bulk lane.
    #[derive(Default)]
    struct Reading {
        /// The session reads a large file with read-ahead, small files one after another.
        large: bool,
        small: bool,
        /// Large replies are bulk: cut, and sent by the lane that has `bulk` (F5).
        apart: bool,
        /// The session has a bulk lane for them (F2).
        lanes: bool,
        /// Which large replies are bulk (task 1.5).
        rule: Rule,
        /// The bulk lane's outstanding bytes and rate estimate, for the rule.
        bulk_outstanding: [u64; 4],
        bulk_rate: [Option<f64>; 4],
        /// Small reads only in the first 3 s of every 10.
        spells: bool,
        /// Bytes of a small read.
        size: u64,
        req: u64,
        small_req: Option<(u64, Duration)>,
        small_got: u64,
        next_small: Duration,
        waits: Vec<Duration>,
        /// Bytes of the large file received; chunks asked for; the read-ahead window.
        got: u64,
        asked: u64,
        window: u64,
        replies: Vec<Job>,
    }

    type Shared = std::rc::Rc<std::cell::RefCell<Reading>>;

    /// One lane's end of a session of the 1.4 load.
    struct End {
        s: Shared,
        bulk: bool,
        /// Which bulk lane.
        index: usize,
        content: Vec<u8>,
    }

    const FILE_CHUNK: u64 = 256 << 10;
    /// Replies up to this are never bulk (F5).
    const LIMIT: u64 = crate::pace::REPLY_WHOLE;

    /// Which replies above [`LIMIT`] are bulk (task 1.5).
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    enum Rule {
        /// All of them.
        #[default]
        Size,
        /// Those with which the outstanding data replies would take longer than this at the
        /// path's estimated rate; with no estimate yet, `guess` bytes/s (0: bulk).
        Budget(Duration, f64),
        /// The rule chosen: [`crate::pace::reply_is_bulk`].
        Chosen,
    }

    impl Rule {
        fn bulk(self, n: u64, outstanding: u64, rate: Option<f64>, rtt: Option<Duration>) -> bool {
            if n <= LIMIT {
                return false;
            }
            match self {
                Rule::Size => true,
                Rule::Budget(t, guess) => {
                    let rate = rate.unwrap_or(guess);
                    (outstanding + n) as f64 > rate * t.as_secs_f64()
                }
                Rule::Chosen => crate::pace::reply_is_bulk(n, outstanding, rate, rtt),
            }
        }
    }

    impl App for End {
        fn frame(&mut self, now: Duration, ty: u8, body: &[u8], out: &mut Outbound) -> Result<()> {
            let mut s = self.s.borrow_mut();
            if ty == RemoteMsg::Read(read(0, 0, 0)).ty() {
                let RemoteMsg::Read(r) = RemoteMsg::decode(ty, body)? else {
                    unreachable!()
                };
                let p = out.pacer();
                let queued: usize = s.replies.iter().map(Job::remaining).sum();
                let outstanding = p.in_flight()
                    + (out.queued(Class::C2) + out.queued(Class::C4) + queued) as u64
                    + s.bulk_outstanding.iter().sum::<u64>();
                let rate = s
                    .bulk_rate
                    .into_iter()
                    .fold(p.rate(), crate::pace::larger_rate);
                // Size decides per chunk, Budget per READ.
                let bulk_read = s.rule.bulk(r.length, outstanding, rate, p.rtt());
                let mut at = r.offset;
                while at < r.offset + r.length {
                    let n = (r.offset + r.length - at).min(FILE_CHUNK) as usize;
                    let d = |bytes| acola_proto::Data {
                        req: Some(r.req),
                        node: r.node,
                        version: 1,
                        offset: at,
                        eof: false,
                        raw: true,
                        bytes,
                    };
                    let bulk = match s.rule {
                        Rule::Size => n as u64 > LIMIT,
                        _ => bulk_read,
                    };
                    if s.apart && bulk {
                        s.replies.push(
                            Job::data(DataOut {
                                req: Some(r.req),
                                node: r.node,
                                version: 1,
                                offset: at,
                                eof: false,
                                raw: true,
                                bytes: self.content[..n].to_vec(),
                            })
                            .with_class(Class::C4),
                        );
                    } else {
                        out.send(Job::ordered(&LocalMsg::Data(d(&self.content[..n])), r.req));
                    }
                    at += n as u64;
                }
                return Ok(());
            }
            let LocalMsg::Data(d) = LocalMsg::decode(ty, body)? else {
                panic!("frame {ty}");
            };
            match s.small_req {
                Some((req, at)) if d.req == Some(req) => {
                    s.small_got += d.bytes.len() as u64;
                    if s.small_got == s.size {
                        s.waits.push(now - at);
                        s.small_req = None;
                        s.small_got = 0;
                        s.next_small = now + 5 * MS;
                    }
                }
                None if !s.large => {}
                _ => {
                    let before = s.got / FILE_CHUNK;
                    s.got += d.bytes.len() as u64;
                    for _ in before..s.got / FILE_CHUNK {
                        s.window = (s.window * 2).min(32);
                    }
                }
            }
            Ok(())
        }

        fn tick(&mut self, now: Duration, out: &mut Outbound) {
            let mut s = self.s.borrow_mut();
            if !self.content.is_empty() {
                if self.bulk || !s.lanes {
                    while !s.replies.is_empty() && (!self.bulk || out.queued(Class::C4) < 64 << 10)
                    {
                        out.send(s.replies.remove(0));
                    }
                }
                if self.bulk {
                    let i = self.index;
                    s.bulk_outstanding[i] = out.pacer().in_flight() + out.queued(Class::C4) as u64;
                    s.bulk_rate[i] = out.pacer().rate();
                }
                return;
            }
            if self.bulk {
                return;
            }
            let quiet = s.spells && now.as_secs() % 10 >= 3;
            if s.small && !quiet && s.small_req.is_none() && now >= s.next_small {
                s.req += 1;
                s.small_req = Some((s.req, now));
                out.send(Job::message(&RemoteMsg::Read(read(s.req, 0, s.size))));
            }
            let want = s.got / FILE_CHUNK + 1 + s.window;
            if s.large && want > s.asked {
                s.req += 1;
                let (at, n) = (s.asked * FILE_CHUNK, (want - s.asked) * FILE_CHUNK);
                out.send(Job::message(&RemoteMsg::Read(read(s.req, at, n))));
                s.asked = want;
            }
        }
    }

    fn read(req: u64, offset: u64, length: u64) -> acola_proto::Read {
        acola_proto::Read {
            req,
            node: NodeRef(1 + req % 2),
            version: 1,
            offset,
            length,
            whole: false,
        }
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Variant {
        /// One master for all sessions, one lane each, large replies as C2.
        Now,
        /// F5 alone: large replies cut and paced, on today's shared master and one lane.
        Paced,
        /// F1, F2 and F5: own connections, large replies cut and on a bulk lane, today's pacer.
        Lanes,
        /// Lanes, with this number of bulk lanes, a connection each.
        Bulk(usize),
    }

    /// A load of the 1.4 simulation: sessions as (large, small), the first session's read
    /// size in KiB if not 4, and an event ("tcp", "longer", "varies").
    type Load = (&'static str, &'static [(bool, bool)], u64, &'static str);
    const LARGE: (bool, bool) = (true, false);
    const SMALL: (bool, bool) = (false, true);
    /// The bottleneck's queue and the send buffers give the waits measured in task 1.1.
    const PATHS: [(f64, Duration, usize, usize); 2] = [
        (0.37e6, Duration::from_millis(135), 64 << 10, 64 << 10),
        (6e6, Duration::from_millis(121), 256 << 10, 512 << 10),
    ];

    /// Runs `load` on a path of [`PATHS`] for 60 s after 15 s; one line of results.
    fn run_load(path: (f64, Duration, usize, usize), load: Load, v: Variant, rule: Rule) -> String {
        run_window(
            path,
            load,
            v,
            rule,
            Duration::from_secs(15),
            Duration::from_secs(75),
        )
        .0
    }

    /// Runs `load` from 0 to `to`, counting from `from`: a line of results, and the small reads'
    /// waits.
    fn run_window(
        (rate, rtt, limit, buffer): (f64, Duration, usize, usize),
        (name, sessions, kib, event): Load,
        v: Variant,
        rule: Rule,
        from: Duration,
        to: Duration,
    ) -> (String, Vec<Duration>) {
        run_tcp(
            (rate, rtt, limit, buffer),
            (name, sessions, kib, event),
            v,
            rule,
            (from, to),
            None,
        )
    }

    /// [`run_window`], over TCP connections with this loss if any.
    fn run_tcp(
        (rate, rtt, limit, buffer): (f64, Duration, usize, usize),
        (name, sessions, kib, event): Load,
        v: Variant,
        rule: Rule,
        (from, to): (Duration, Duration),
        loss: Option<f64>,
    ) -> (String, Vec<Duration>) {
        let mut rng = Rng(0x5eed);
        let noise: Vec<u8> = (0..FILE_CHUNK).map(|_| rng.next_u64() as u8).collect();
        let sec = Duration::from_secs;
        let mut net: Net<End, End> = Net::new(rate, rtt, limit, buffer);
        if let Some(loss) = loss {
            net.use_tcp(loss);
        }
        let lanes = match v {
            Variant::Bulk(n) => n,
            _ => 1,
        };
        if event == "tcp" {
            net.add_cross();
        }
        let mut all = vec![];
        for (k, &(large, small)) in sessions.iter().enumerate() {
            let start = sec(2) * k as u32;
            let s: Shared = Default::default();
            *s.borrow_mut() = Reading {
                large,
                small,
                apart: v != Variant::Now,
                lanes: !matches!(v, Variant::Now | Variant::Paced),
                rule,
                size: if k == 0 { kib << 10 } else { 4 << 10 },
                window: 1,
                spells: event == "spells",
                ..Default::default()
            };
            let end = |bulk, index, content: &[u8]| End {
                s: s.clone(),
                bulk,
                index,
                content: content.to_vec(),
            };
            let (l, r) = (end(false, 0, &noise), end(false, 0, &[]));
            let shared = matches!(v, Variant::Now | Variant::Paced);
            if shared && k > 0 {
                net.add_shared(fixed(), l, r, start, 0).unwrap();
            } else {
                net.add(fixed(), l, r, start).unwrap();
                for i in 0..if shared { 0 } else { lanes } {
                    let (l, r) = (end(true, i, &noise), end(true, i, &[]));
                    net.add(fixed(), l, r, start).unwrap();
                }
            }
            all.push(s);
        }
        net.run_until(from).unwrap();
        let before: Vec<_> = all
            .iter()
            .map(|s| (s.borrow().got, s.borrow().waits.len()))
            .collect();
        if event == "longer" {
            net.set_rtt(rtt * 3 / 2);
        }
        while event == "varies" && net.now < to {
            let fast = (net.now.as_millis() / 500).is_multiple_of(2);
            net.up.rate = rate * if fast { 1.5 } else { 0.5 };
            net.run_until(net.now + 500 * MS).unwrap();
        }
        net.run_until(to).unwrap();
        let mut line = format!("{name:24} {:14}", format!("{v:?}"));
        let mut waits = vec![];
        for (s, (got, n)) in all.iter().zip(before) {
            let s = s.borrow();
            if s.large {
                let r = (s.got - got) as f64 / (to - from).as_secs_f64() / 1e6;
                line += &format!(" | large {r:.3} MB/s");
            }
            if s.small {
                let mut w = s.waits[n..].to_vec();
                w.sort();
                waits.extend(&w);
                if w.is_empty() {
                    line += " | no small read ended";
                    continue;
                }
                let p = |q: f64| w[((w.len() - 1) as f64 * q) as usize].as_millis();
                let mean = w.iter().sum::<Duration>() / w.len() as u32;
                line += &format!(
                    " | small mean {} p50 {} p95 {} max {} ms, {} reads",
                    mean.as_millis(),
                    p(0.5),
                    p(0.95),
                    p(1.0),
                    w.len()
                );
            }
        }
        (line, waits)
    }

    /// Task 2.1: with 1 and 2 large reads beside small ones, 95% of the small reads stay within
    /// the RTT + 25 ms + 2 bulk frames, on both paths and with or without a bulk lane.
    #[test]
    fn large_reads_keep_small_reads_within_the_bound() {
        let loads: [Load; 2] = [
            ("large + small", &[LARGE, SMALL], 4, ""),
            ("2 large + small", &[LARGE, LARGE, SMALL], 4, ""),
        ];
        let (from, to) = (Duration::from_secs(15), Duration::from_secs(45));
        for path @ (rate, rtt, ..) in PATHS {
            // A bulk frame: D5's cut, at least 8 KiB, at the path's rate.
            let frame = crate::pace::cut_time(rtt)
                .max(Duration::from_secs_f64(crate::pace::MIN_CUT as f64 / rate));
            let bound = rtt + 25 * MS + 2 * frame;
            for load in loads {
                for v in [Variant::Paced, Variant::Lanes] {
                    let (line, mut w) = run_window(path, load, v, Rule::Chosen, from, to);
                    w.sort();
                    let p95 = w[(w.len() - 1) * 95 / 100];
                    assert!(p95 <= bound, "{line}: p95 {p95:?} over {bound:?}");
                }
            }
        }
    }

    /// separate-flows task 1.4: small serial reads beside large reads with read-ahead. Run with
    /// `cargo test --release -p acola-link -- --ignored --nocapture large_reads`.
    #[test]
    #[ignore]
    fn large_reads_variants() {
        let loads: [Load; 12] = [
            ("small alone", &[SMALL], 4, ""),
            ("large alone", &[LARGE], 4, ""),
            ("large + small", &[LARGE, SMALL], 4, ""),
            ("2 large + small", &[LARGE, LARGE, SMALL], 4, ""),
            (
                "4 large + small",
                &[LARGE, LARGE, LARGE, LARGE, SMALL],
                4,
                "",
            ),
            ("64 KiB reads + small", &[SMALL, SMALL], 64, ""),
            ("256 KiB reads + small", &[SMALL, SMALL], 256, ""),
            ("256 KiB reads", &[SMALL], 256, ""),
            ("one session both", &[(true, true)], 4, ""),
            ("large + small, TCP", &[LARGE, SMALL], 4, "tcp"),
            ("large + small, RTT x1.5", &[LARGE, SMALL], 4, "longer"),
            ("large + small, rate varies", &[LARGE, SMALL], 4, "varies"),
        ];
        for path in PATHS {
            println!("path {:.2} MB/s, {} ms", path.0 / 1e6, path.1.as_millis());
            for load in loads {
                for v in [Variant::Now, Variant::Paced, Variant::Lanes] {
                    println!("{}", run_load(path, load, v, Rule::Chosen));
                }
            }
        }
    }

    /// separate-flows task 1.5: serial reads of 64 KiB to 1 MiB, and 1.4's loads with a large
    /// read, under each candidate rule. Run with
    /// `cargo test --release -p acola-link -- --ignored --nocapture serial_reads`.
    #[test]
    #[ignore]
    fn serial_reads_rules() {
        let serial: [Load; 5] = [
            ("64 KiB reads", &[SMALL], 64, ""),
            ("128 KiB reads", &[SMALL], 128, ""),
            ("256 KiB reads", &[SMALL], 256, ""),
            ("512 KiB reads", &[SMALL], 512, ""),
            ("1 MiB reads", &[SMALL], 1024, ""),
        ];
        let bounded: [Load; 3] = [
            ("large + small", &[LARGE, SMALL], 4, ""),
            ("2 large + small", &[LARGE, LARGE, SMALL], 4, ""),
            ("256 KiB reads + small", &[SMALL, SMALL], 256, ""),
        ];
        let ms = Duration::from_millis;
        let rules = [Rule::Size, Rule::Budget(ms(25), 6e6), Rule::Chosen];
        for path in PATHS {
            println!("path {:.2} MB/s, {} ms", path.0 / 1e6, path.1.as_millis());
            for load in serial.iter().chain(&bounded) {
                println!("{}", run_load(path, *load, Variant::Now, Rule::Size));
                for rule in rules {
                    for v in [Variant::Paced, Variant::Lanes] {
                        println!("  {rule:?} {}", run_load(path, *load, v, rule));
                    }
                }
            }
        }
    }

    /// How many bulk lanes, over TCP connections with losses and queues of
    /// several depths. Run with
    /// `cargo test --release -p acola-link -- --ignored --nocapture bulk_lanes_and_loss`.
    #[test]
    #[ignore]
    fn bulk_lanes_and_loss() {
        let loads: [Load; 9] = [
            ("small alone", &[SMALL], 4, ""),
            ("large alone", &[LARGE], 4, ""),
            ("large + small", &[LARGE, SMALL], 4, ""),
            ("2 large + small", &[LARGE, LARGE, SMALL], 4, ""),
            ("one session both", &[(true, true)], 4, ""),
            ("large + small spells", &[LARGE, SMALL], 4, "spells"),
            ("256 KiB reads", &[SMALL], 256, ""),
            ("1 MiB reads", &[SMALL], 1024, ""),
            ("256 KiB reads + small", &[SMALL, SMALL], 256, ""),
        ];
        let [slow, fast] = PATHS;
        let deep = |p: (f64, Duration, usize, usize)| (p.0, p.1, 4 * p.2, p.3);
        let paths = [
            ("slow", slow, 0.0),
            ("slow, deep queue", deep(slow), 0.0),
            ("slow, 1% loss", slow, 0.01),
            ("fast", fast, 0.0),
            ("fast, deep queue", deep(fast), 0.0),
            ("fast, 0.1% loss", fast, 0.001),
            ("fast, 1% loss", fast, 0.01),
        ];
        let variants = [
            Variant::Now,
            Variant::Paced,
            Variant::Bulk(1),
            Variant::Bulk(2),
            Variant::Bulk(3),
        ];
        let sec = Duration::from_secs;
        let jobs: Vec<_> = (0..paths.len() * loads.len() * variants.len()).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let out = std::sync::Mutex::new(vec![String::new(); jobs.len()]);
        std::thread::scope(|t| {
            for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get().min(16)) {
                t.spawn(|| {
                    loop {
                        let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if k >= jobs.len() {
                            break;
                        }
                        let v = variants[k % variants.len()];
                        let load = loads[k / variants.len() % loads.len()];
                        let (_, path, loss) = paths[k / variants.len() / loads.len()];
                        let window = (sec(15), sec(75));
                        let line = run_tcp(path, load, v, Rule::Chosen, window, Some(loss)).0;
                        out.lock().unwrap()[k] = line;
                    }
                });
            }
        });
        for (k, line) in out.into_inner().unwrap().iter().enumerate() {
            if k % (variants.len() * loads.len()) == 0 {
                println!("path {}", paths[k / variants.len() / loads.len()].0);
            }
            println!("{line}");
        }
    }
}
