//! Priority scheduler (D5, D7): strict order between classes; the control classes first in, first
//! out, the others shortest remaining first with aging and round-robin by file; data cut into
//! frames of the link's bulk size.

use std::collections::HashMap;

use acola_proto::{Class, Data, LocalMsg, Message, NodeRef, RemoteMsg, WData};

/// How much faster than its size a waiting job's score drops: a job ages by twice the bytes its
/// class sent for other files while it waited, so files being sent alternate with waiting ones.
const AGE_WEIGHT: i64 = 2;

/// One frame cut from a job: its type and uncompressed body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub class: Class,
    pub ty: u8,
    pub body: Vec<u8>,
    /// The body does not compress (D6): send it as it is.
    pub raw: bool,
}

/// Content of a DATA message the scheduler cuts into frames.
#[derive(Debug, Clone)]
pub struct DataOut {
    pub req: Option<u64>,
    pub node: NodeRef,
    pub version: u64,
    pub offset: u64,
    pub eof: bool,
    pub raw: bool,
    pub bytes: Vec<u8>,
}

/// Content of a WDATA message the scheduler cuts into frames.
#[derive(Debug, Clone)]
pub struct WDataOut {
    pub content: u64,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
enum Kind {
    Whole { ty: u8, body: Vec<u8> },
    Data(DataOut),
    WData(WDataOut),
}

/// Something to send: a whole message, or data cut into frames.
#[derive(Debug)]
pub struct Job {
    class: Class,
    /// Round-robin key: the file the data belongs to; `None` for messages of no file.
    file: Option<u64>,
    kind: Kind,
    /// Leaves after the earlier ordered jobs of its key, e.g. build output (D21).
    ordered: bool,
    /// Data bytes already cut.
    pos: usize,
    /// A frame was cut (data of zero bytes still sends one).
    started: bool,
}

impl Job {
    /// A whole message, in its own class.
    pub fn message<'a, M: Message<'a>>(m: &M) -> Job {
        let p = piece(m.priority(), m, false);
        Job::whole(p.class, p.ty, p.body)
    }

    /// An encoded body of type `ty`.
    pub fn whole(class: Class, ty: u8, body: Vec<u8>) -> Job {
        Job::new(class, None, Kind::Whole { ty, body })
    }

    /// A whole message that keeps its order among the jobs of `key`, e.g. build output (D21).
    pub fn ordered<'a, M: Message<'a>>(m: &M, key: u64) -> Job {
        Job::message(m).in_order(key)
    }

    fn new(class: Class, file: Option<u64>, kind: Kind) -> Job {
        Job {
            class,
            file,
            kind,
            ordered: false,
            pos: 0,
            started: false,
        }
    }

    /// DATA: C2 when it answers a READ, C4 when pushed.
    pub fn data(d: DataOut) -> Job {
        let msg = LocalMsg::Data(Data {
            req: d.req,
            node: d.node,
            version: 0,
            offset: 0,
            eof: false,
            raw: false,
            bytes: &[],
        });
        Job::new(msg.priority(), Some(d.node.0), Kind::Data(d))
    }

    /// WDATA, in class U4.
    pub fn wdata(w: WDataOut) -> Job {
        Job::new(Class::U4, Some(w.content), Kind::WData(w))
    }

    /// The same job, leaving after the earlier ordered jobs of `key` in its class, e.g. the
    /// pieces of one READ's reply (D7).
    pub fn in_order(mut self, key: u64) -> Job {
        self.file = Some(key);
        self.ordered = true;
        self
    }

    /// The same job in another class, e.g. a push demoted to C5.
    pub fn with_class(mut self, class: Class) -> Job {
        self.class = class;
        self
    }

    pub fn class(&self) -> Class {
        self.class
    }

    /// Body bytes still to send (data bytes for cut jobs).
    pub fn remaining(&self) -> usize {
        match &self.kind {
            Kind::Whole { body, .. } => body.len(),
            Kind::Data(d) => d.bytes.len() - self.pos,
            Kind::WData(w) => w.bytes.len() - self.pos,
        }
    }

    fn done(&self) -> bool {
        self.started && self.remaining() == 0
    }

    /// Cuts the next frame, with at most `max` data bytes; whole messages are never cut.
    fn cut(&mut self, max: usize) -> Piece {
        self.started = true;
        match &mut self.kind {
            Kind::Whole { ty, body } => {
                let body = std::mem::take(body);
                Piece {
                    class: self.class,
                    ty: *ty,
                    body,
                    raw: false,
                }
            }
            Kind::Data(d) => {
                let (start, end) = advance(&mut self.pos, d.bytes.len(), max);
                let m = LocalMsg::Data(Data {
                    req: d.req,
                    node: d.node,
                    version: d.version,
                    offset: d.offset + start as u64,
                    eof: d.eof && end == d.bytes.len(),
                    raw: d.raw,
                    bytes: &d.bytes[start..end],
                });
                piece(self.class, &m, d.raw)
            }
            Kind::WData(w) => {
                let (start, end) = advance(&mut self.pos, w.bytes.len(), max);
                let m = RemoteMsg::WData(WData {
                    content: w.content,
                    offset: w.offset + start as u64,
                    bytes: &w.bytes[start..end],
                });
                piece(self.class, &m, false)
            }
        }
    }
}

fn advance(pos: &mut usize, len: usize, max: usize) -> (usize, usize) {
    let start = *pos;
    *pos = len.min(start + max.max(1));
    (start, *pos)
}

fn piece<'a, M: Message<'a>>(class: Class, m: &M, raw: bool) -> Piece {
    let mut body = Vec::with_capacity(m.body_len());
    m.encode_body(&mut body);
    Piece {
        class,
        ty: m.ty(),
        body,
        raw,
    }
}

#[derive(Debug)]
struct Entry {
    job: Job,
    /// The class's byte clock when this job's file was last served, or when it was queued.
    mark: u64,
    seq: u64,
}

/// Queues of jobs by class.
#[derive(Debug, Default)]
pub struct Scheduler {
    queues: [Vec<Entry>; Class::ALL.len()],
    /// Bytes cut per class: the clock jobs age by.
    clock: [u64; Class::ALL.len()],
    seq: u64,
}

impl Scheduler {
    pub fn new() -> Scheduler {
        Scheduler::default()
    }

    pub fn push(&mut self, job: Job) {
        let i = job.class as usize;
        self.seq += 1;
        self.queues[i].push(Entry {
            job,
            mark: self.clock[i],
            seq: self.seq,
        });
    }

    /// The first class with a job queued.
    pub fn first_class(&self) -> Option<Class> {
        Class::ALL
            .iter()
            .copied()
            .find(|c| !self.queues[*c as usize].is_empty())
    }

    pub fn is_empty(&self) -> bool {
        self.first_class().is_none()
    }

    /// Bytes still to send in `class`.
    pub fn queued(&self, class: Class) -> usize {
        self.queues[class as usize]
            .iter()
            .map(|e| e.job.remaining())
            .sum()
    }

    /// Drops the jobs queued in `class` that no frame has been cut from yet; one already begun
    /// finishes, so the receiver never gets a file without its end.
    pub fn discard(&mut self, class: Class) {
        self.queues[class as usize].retain(|e| e.job.started);
    }

    /// Cuts the next frame from the first class with a job, if `allow` lets that class send now;
    /// data is cut to at most `cut` bytes. A blocked class blocks the classes after it.
    pub fn pop(&mut self, allow: impl Fn(Class) -> bool, cut: usize) -> Option<Piece> {
        let class = self.first_class()?;
        if !allow(class) {
            return None;
        }
        let i = class as usize;
        let clock = self.clock[i];
        let queue = &mut self.queues[i];
        // Control messages depend on the earlier ones: with equal scores the oldest goes.
        let control = matches!(class, Class::C0 | Class::U0);
        let score = |e: &Entry| match control {
            true => 0,
            false => e.job.remaining() as i64 - AGE_WEIGHT * (clock - e.mark) as i64,
        };
        // An ordered job waits for the earlier ordered jobs of its key.
        let mut first: HashMap<Option<u64>, u64> = HashMap::new();
        for e in queue.iter().filter(|e| e.job.ordered) {
            let seq = first.entry(e.job.file).or_insert(e.seq);
            *seq = (*seq).min(e.seq);
        }
        let eligible = |e: &Entry| !e.job.ordered || first[&e.job.file] == e.seq;
        let best = (0..queue.len())
            .filter(|&k| eligible(&queue[k]))
            .min_by_key(|&k| (score(&queue[k]), queue[k].seq))
            .expect("a non-empty class");
        let piece = queue[best].job.cut(cut);
        let file = queue[best].job.file;
        if queue[best].job.done() {
            queue.swap_remove(best);
        }
        self.clock[i] += piece.body.len() as u64;
        if file.is_some() {
            let now = self.clock[i];
            for e in queue.iter_mut().filter(|e| e.job.file == file) {
                e.mark = now;
            }
        }
        Some(piece)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acola_proto::GetAttr;
    use acola_proto::fuzz::Rng;

    fn data(node: u64, req: Option<u64>, n: usize) -> Job {
        Job::data(DataOut {
            req,
            node: NodeRef(node),
            version: 1,
            offset: 0,
            eof: true,
            raw: false,
            bytes: vec![7; n],
        })
    }

    fn decode(p: &Piece) -> (u64, u64, usize, bool) {
        match LocalMsg::decode(p.ty, &p.body).unwrap() {
            LocalMsg::Data(d) => (d.node.0, d.offset, d.bytes.len(), d.eof),
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn cuts_data_with_offsets_and_eof_on_the_last() {
        let mut s = Scheduler::new();
        s.push(data(5, None, 10_000));
        let mut got = vec![];
        while let Some(p) = s.pop(|_| true, 4096) {
            assert_eq!(p.class, Class::C4);
            got.push(decode(&p));
        }
        assert_eq!(
            got,
            vec![
                (5, 0, 4096, false),
                (5, 4096, 4096, false),
                (5, 8192, 1808, true)
            ]
        );
        s.push(data(6, Some(1), 0));
        let p = s.pop(|_| true, 4096).unwrap();
        assert_eq!((p.class, decode(&p)), (Class::C2, (6, 0, 0, true)));
        assert!(s.is_empty());
    }

    #[test]
    fn jobs_of_one_file_keep_their_order() {
        use acola_proto::{Io, Stream};
        let mut s = Scheduler::new();
        let io = |n: usize| {
            Job::ordered(
                &RemoteMsg::Io(Io {
                    stream: Stream::Stdout,
                    bytes: &vec![b'x'; n],
                }),
                9,
            )
        };
        for n in [5000, 10, 300] {
            s.push(io(n));
        }
        s.push(Job::message(&RemoteMsg::GetAttr(GetAttr {
            req: 1,
            node: NodeRef(1),
        })));
        let mut got = vec![];
        while let Some(p) = s.pop(|_| true, 4096) {
            got.push(match RemoteMsg::decode(p.ty, &p.body).unwrap() {
                RemoteMsg::Io(io) => io.bytes.len(),
                _ => 0,
            });
        }
        // The short request still overtakes the output.
        assert_eq!(got, [0, 5000, 10, 300]);
    }

    #[test]
    fn discard_keeps_a_job_already_begun() {
        let mut s = Scheduler::new();
        s.push(data(5, None, 10_000));
        s.push(data(6, None, 10_000));
        assert_eq!(decode(&s.pop(|_| true, 4096).unwrap()).0, 5);
        s.discard(Class::C4);
        let mut got = vec![];
        while let Some(p) = s.pop(|_| true, 4096) {
            got.push(decode(&p));
        }
        assert_eq!(got, vec![(5, 4096, 4096, false), (5, 8192, 1808, true)]);
    }

    #[test]
    fn classes_are_strictly_ordered_and_blocking_holds_later_ones() {
        let mut s = Scheduler::new();
        s.push(data(1, None, 100).with_class(Class::C5));
        s.push(data(2, None, 100));
        s.push(data(3, Some(9), 100));
        s.push(Job::message(&LocalMsg::Bye(acola_proto::Bye {})));
        let order: Vec<Class> =
            std::iter::from_fn(|| s.pop(|_| true, 64 << 10).map(|p| p.class)).collect();
        assert_eq!(order, [Class::C0, Class::C2, Class::C4, Class::C5]);
        s.push(data(2, None, 100));
        assert!(s.pop(|c| !c.is_bulk(), 1 << 10).is_none());
    }

    #[test]
    fn shortest_first_then_oldest() {
        let mut s = Scheduler::new();
        s.push(data(1, None, 3000));
        s.push(data(2, None, 1000));
        s.push(data(3, None, 1000));
        let nodes: Vec<u64> =
            std::iter::from_fn(|| s.pop(|_| true, 64 << 10).map(|p| decode(&p).0)).collect();
        assert_eq!(nodes, [2, 3, 1]);
    }

    #[test]
    fn control_messages_keep_their_order() {
        use acola_proto::{Applied, AppliedOutput, Bye, Exit};
        // APPLIED: the longer one says a file was placed, the shorter one passes it.
        let applied = |outputs: usize| {
            let output = AppliedOutput {
                content: 1,
                node: NodeRef(5),
                version: 1,
            };
            Job::message(&LocalMsg::Applied(Applied {
                seq: 9,
                errors: vec![],
                outputs: vec![output; outputs],
                hashed: vec![],
            }))
        };
        let mut s = Scheduler::new();
        for outputs in [3, 0, 1] {
            s.push(applied(outputs));
        }
        s.push(Job::message(&LocalMsg::Bye(Bye {})));
        let mut got = vec![];
        while let Some(p) = s.pop(|_| true, 4096) {
            got.push(match LocalMsg::decode(p.ty, &p.body).unwrap() {
                LocalMsg::Applied(a) => Some(a.outputs.len()),
                _ => None,
            });
        }
        assert_eq!(got, [Some(3), Some(0), Some(1), None]);
        s.push(Job::message(&RemoteMsg::Exit(Exit {
            code: Some(0),
            signal: None,
            stats: vec![],
            cache: None,
            waits: None,
        })));
        s.push(Job::message(&RemoteMsg::Bye(Bye {})));
        let names: Vec<_> = std::iter::from_fn(|| s.pop(|_| true, 4096))
            .map(|p| RemoteMsg::decode(p.ty, &p.body).unwrap().name())
            .collect();
        assert_eq!(names, ["EXIT", "BYE"]);
    }

    #[test]
    fn large_files_take_turns() {
        let mut s = Scheduler::new();
        s.push(data(1, None, 4 << 20));
        s.push(data(2, None, 5 << 20));
        let nodes: Vec<u64> = (0..256)
            .map(|_| decode(&s.pop(|_| true, 16 << 10).unwrap()).0)
            .collect();
        // The shorter file goes first, but the longer one keeps getting frames before the
        // shorter one ends: once its wait, doubled, outweighs the difference in size.
        assert_eq!(nodes[0], 1);
        let joined = nodes.iter().position(|&n| n == 2).unwrap();
        assert_eq!(joined, 64);
        assert!(nodes.iter().filter(|&&n| n == 2).count() >= 2, "{nodes:?}");
    }

    #[test]
    fn a_small_file_does_not_wait_for_a_large_one() {
        let mut s = Scheduler::new();
        s.push(data(1, None, 8 << 20));
        for _ in 0..10 {
            s.pop(|_| true, 16 << 10);
        }
        s.push(data(2, None, 2000));
        assert_eq!(decode(&s.pop(|_| true, 16 << 10).unwrap()).0, 2);
    }

    /// separate-flows 2.1: a small READ's reply queued while a large one goes as bulk is the
    /// next frame cut; the large one's pieces keep their order.
    #[test]
    fn a_small_reply_overtakes_a_bulk_reply() {
        let mut s = Scheduler::new();
        for k in 0..2 {
            s.push(
                Job::data(DataOut {
                    req: Some(1),
                    node: NodeRef(5),
                    version: 1,
                    offset: k * 64,
                    eof: k == 1,
                    raw: false,
                    bytes: vec![7; 64],
                })
                .in_order(1)
                .with_class(Class::C2L),
            );
        }
        let p = s.pop(|_| true, 16).unwrap();
        assert_eq!((p.class, decode(&p).1), (Class::C2L, 0));
        s.push(data(6, Some(2), 100));
        let p = s.pop(|_| true, 16).unwrap();
        assert_eq!((p.class, decode(&p).0), (Class::C2, 6));
        let rest: Vec<(Class, u64)> =
            std::iter::from_fn(|| s.pop(|_| true, 16).map(|p| (p.class, decode(&p).1))).collect();
        let large: Vec<u64> = rest
            .iter()
            .skip_while(|r| r.0 == Class::C2)
            .map(|&(c, at)| {
                assert_eq!(c, Class::C2L);
                at
            })
            .collect();
        assert_eq!(large, [16, 32, 48, 64, 80, 96, 112]);
    }

    /// Task 3.1: whatever bulk is queued, a demand frame queued at any moment is the next frame
    /// cut, so it waits behind at most the one bulk frame being written.
    #[test]
    fn demand_never_waits_behind_more_than_one_bulk_frame() {
        let mut rng = Rng(42);
        let mut s = Scheduler::new();
        let mut waiting: Option<u64> = None;
        for step in 0..20_000u64 {
            match rng.below(10) {
                0..=2 => s.push(
                    data(rng.below(50) as u64, None, rng.below(300_000))
                        .with_class([Class::C3, Class::C4, Class::C5][rng.below(3)]),
                ),
                3 if waiting.is_none() => {
                    s.push(Job::message(&LocalMsg::Attr(acola_proto::AttrReply {
                        req: step,
                        node: NodeRef(1),
                        attr: acola_proto::Attr {
                            kind: acola_proto::Kind::File,
                            mode: 0o644,
                            size: 0,
                            mtime: 0,
                            ctime: 0,
                            nlink: 1,
                            birth: None,
                            target: &[],
                        },
                    })));
                    waiting = Some(step);
                }
                _ => {
                    let cut = 8192 + rng.below(256 << 10);
                    let Some(p) = s.pop(|_| true, cut) else {
                        continue;
                    };
                    assert!(!p.class.is_bulk() || waiting.is_none(), "step {step}");
                    if !p.class.is_bulk() {
                        waiting = None;
                    }
                }
            }
        }
        // The remote direction: a GETATTR goes before journal and result data.
        let mut s = Scheduler::new();
        s.push(Job::wdata(WDataOut {
            content: 1,
            offset: 0,
            bytes: vec![0; 1 << 20],
        }));
        s.pop(|_| true, 16 << 10);
        s.push(Job::message(&RemoteMsg::GetAttr(GetAttr {
            req: 1,
            node: NodeRef(1),
        })));
        assert_eq!(s.pop(|_| true, 16 << 10).unwrap().class, Class::U1);
    }
}
