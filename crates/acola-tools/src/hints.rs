//! Push hints (openspec change push-hints, design.md H3, H4): which of the build's waits on the
//! link were chained, and which `push_files` patterns would remove most of that wait.
//!
//! Pure: fed with the agent's wait log, its paths resolved, and the tree's files.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::PushFiles;

/// A wait of the build on the link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    /// Relative to the tree root; none for a node the client cannot name.
    pub path: Option<PathBuf>,
    /// A wait for content; else for a listing.
    pub data: bool,
    pub start_us: u64,
    pub wait_us: u64,
}

/// What the analysis needs besides the waits.
pub struct Input<'a> {
    pub waits: &'a [Wait],
    /// The tree's regular files with their sizes, relative to the root.
    pub files: &'a [(PathBuf, u64)],
    /// `.acola`'s `push_files`: files it names are pushed already.
    pub pushed: Option<&'a PushFiles>,
    /// The link's rate to the agent, bytes per second.
    pub rate: Option<f64>,
    /// The build's time.
    pub wall_us: u64,
    /// Largest file the walk pushes, and the bytes it pushes in a session at most.
    pub file_max: u64,
    pub push_cap: u64,
}

/// Chained waits of one kind: how many and their summed wait.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Chained {
    pub count: u64,
    pub wait_us: u64,
}

/// A suggested pattern.
#[derive(Debug, Clone, PartialEq)]
pub struct Hint {
    pub pattern: String,
    /// Serial wait it would remove.
    pub saved_us: u64,
    /// What it would push: files of the tree and their bytes.
    pub files: u64,
    pub bytes: u64,
    /// Waits it would remove, and the files they were for.
    pub waits: u64,
    pub files_read: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// Each wait's serial share, in the order of [`Input::waits`].
    pub serial_us: Vec<u64>,
    /// Time at least one wait was in flight.
    pub serial_total_us: u64,
    pub data: Chained,
    pub listing: Chained,
    /// Best first.
    pub hints: Vec<Hint>,
}

/// Rate assumed when the link measured none.
const DEFAULT_RATE: f64 = 1e6;
/// Hints at most.
pub const MAX_HINTS: usize = 10;
/// A hint saves at least this much, and at least [`MIN_SHARE`] of the build's time.
const MIN_SAVED_US: f64 = 1e6;
const MIN_SHARE: f64 = 0.01;

/// Analyses the waits.
pub fn analyse(input: &Input<'_>) -> Report {
    let exact = shares(input.waits);
    let serial_us: Vec<u64> = exact.iter().map(|s| s.round() as u64).collect();
    let (mut data, mut listing) = (Chained::default(), Chained::default());
    for (w, &s) in input.waits.iter().zip(&serial_us) {
        if is_chained(w.wait_us, s) {
            let c = if w.data { &mut data } else { &mut listing };
            c.count += 1;
            c.wait_us += w.wait_us;
        }
    }
    Report {
        serial_total_us: exact.iter().sum::<f64>().round() as u64,
        hints: hints(input, &serial_us),
        serial_us,
        data,
        listing,
    }
}

/// A wait mostly alone on the link.
pub fn is_chained(wait_us: u64, serial_us: u64) -> bool {
    wait_us > 0 && serial_us * 2 >= wait_us
}

/// Each wait's share of the time: over a stretch with k waits in flight, each gets 1/k of it.
/// The shares sum to the time at least one wait was in flight.
pub fn serial_shares(waits: &[Wait]) -> Vec<u64> {
    shares(waits).iter().map(|s| s.round() as u64).collect()
}

fn shares(waits: &[Wait]) -> Vec<f64> {
    // (time, +1 start or -1 end, wait); ends before starts at the same time. A wait of no
    // length has no share.
    let mut events: Vec<(u64, i8, usize)> = waits
        .iter()
        .enumerate()
        .filter(|(_, w)| w.wait_us > 0)
        .flat_map(|(i, w)| [(w.start_us, 1, i), (w.start_us + w.wait_us, -1, i)])
        .collect();
    events.sort_unstable();
    // F(t), the integral of 1/k: a wait's share is F(end) - F(start).
    let (mut f, mut k, mut last) = (0.0f64, 0u32, 0u64);
    let mut shares = vec![0.0f64; waits.len()];
    for (t, kind, i) in events {
        if k > 0 {
            f += (t - last) as f64 / f64::from(k);
        }
        last = t;
        if kind > 0 {
            shares[i] = -f;
            k += 1;
        } else {
            shares[i] += f;
            k -= 1;
        }
    }
    shares
}

/// A path's name and directory, as text; none for a name glob syntax would misread.
fn split(path: &Path) -> Option<(&str, Option<&str>)> {
    let text = path.to_str()?;
    if text.contains(['*', '?', '[', ']', '{', '}', '\\']) {
        return None;
    }
    Some(match text.rsplit_once('/') {
        Some((dir, name)) => (name, Some(dir)),
        None => (text, None),
    })
}

/// A name's stem: up to its first `.`; none for a name starting with `.`.
fn stem(name: &str) -> Option<&str> {
    let s = name.split('.').next()?;
    (!s.is_empty()).then_some(s)
}

/// A name's extension: after its last `.`.
fn extension(name: &str) -> Option<&str> {
    let (_, e) = name.rsplit_once('.')?;
    (!e.is_empty()).then_some(e)
}

/// The directories above a file, nearest last.
fn ancestors(dir: Option<&str>) -> impl Iterator<Item = &str> {
    let dir = dir.unwrap_or("");
    dir.match_indices('/')
        .map(move |(i, _)| &dir[..i])
        .chain((!dir.is_empty()).then_some(dir))
}

/// A candidate pattern.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Candidate {
    Stem(String),
    Extension(String),
    Subtree(String),
}

impl Candidate {
    fn pattern(&self) -> String {
        match self {
            Candidate::Stem(s) => format!("**/{s}*"),
            Candidate::Extension(e) => format!("**/*.{e}"),
            Candidate::Subtree(d) => format!("{d}/**"),
        }
    }
}

fn candidates(path: &Path) -> Vec<Candidate> {
    let Some((name, dir)) = split(path) else {
        return Vec::new();
    };
    let mut c: Vec<Candidate> = stem(name)
        .map(|s| Candidate::Stem(s.into()))
        .into_iter()
        .chain(extension(name).map(|e| Candidate::Extension(e.into())))
        .collect();
    c.extend(ancestors(dir).map(|d| Candidate::Subtree(d.into())));
    c
}

/// Whether `push_files` names the path or a directory above it.
fn named(pushed: Option<&PushFiles>, path: &Path) -> bool {
    pushed.is_some_and(|p| {
        path.ancestors()
            .any(|a| !a.as_os_str().is_empty() && p.matches(a))
    })
}

/// What a candidate would push: the files of the tree it matches that the walk would push and
/// `push_files` does not push already.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Cost {
    files: u64,
    bytes: u64,
}

impl Cost {
    fn add(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes += bytes;
    }
}

/// The tree's pushable files, counted for each kind of candidate.
struct Costs {
    /// Names in order, with the running totals before each, for a stem's prefix range.
    names: Vec<(String, Cost)>,
    total: Cost,
    extensions: HashMap<String, Cost>,
    subtrees: HashMap<String, Cost>,
}

impl Costs {
    fn new(input: &Input<'_>) -> Costs {
        let mut names: Vec<(String, u64)> = Vec::new();
        let mut extensions: HashMap<String, Cost> = HashMap::new();
        let mut subtrees: HashMap<String, Cost> = HashMap::new();
        for (path, size) in input.files {
            if *size == 0 || *size > input.file_max || named(input.pushed, path) {
                continue;
            }
            let Some(text) = path.to_str() else { continue };
            let (dir, name) = match text.rsplit_once('/') {
                Some((d, n)) => (Some(d), n),
                None => (None, text),
            };
            names.push((name.into(), *size));
            if let Some(e) = extension(name) {
                extensions.entry(e.into()).or_default().add(*size);
            }
            for d in ancestors(dir) {
                subtrees.entry(d.into()).or_default().add(*size);
            }
        }
        names.sort_unstable();
        let mut total = Cost::default();
        let names = names
            .into_iter()
            .map(|(n, size)| {
                let before = total;
                total.add(size);
                (n, before)
            })
            .collect();
        Costs {
            names,
            total,
            extensions,
            subtrees,
        }
    }

    /// The running total before the first name not below `name` in order.
    fn before(&self, name: &str) -> Cost {
        let i = self.names.partition_point(|(n, _)| n.as_str() < name);
        self.names.get(i).map_or(self.total, |(_, c)| *c)
    }

    fn of(&self, c: &Candidate) -> Cost {
        match c {
            Candidate::Stem(s) => {
                // Names starting with `s`: from `s` up to the first name past the prefix.
                let (a, b) = (self.before(s), self.after_prefix(s));
                Cost {
                    files: b.files - a.files,
                    bytes: b.bytes - a.bytes,
                }
            }
            Candidate::Extension(e) => self.extensions.get(e).copied().unwrap_or_default(),
            Candidate::Subtree(d) => self.subtrees.get(d).copied().unwrap_or_default(),
        }
    }

    /// The running total before the first name past those starting with `prefix`.
    fn after_prefix(&self, prefix: &str) -> Cost {
        let i = self
            .names
            .partition_point(|(n, _)| n.as_str() < prefix || n.starts_with(prefix));
        self.names.get(i).map_or(self.total, |(_, c)| *c)
    }
}

/// A file the build waited on: its serial wait, if a push would carry it, and its waits.
struct Read {
    saved_us: u64,
    waits: u64,
}

/// The greedy ranking (H4).
fn hints(input: &Input<'_>, serial_us: &[u64]) -> Vec<Hint> {
    let sizes: HashMap<&Path, u64> = input.files.iter().map(|(p, s)| (p.as_path(), *s)).collect();
    // The files read, with the candidates naming each.
    let mut reads: BTreeMap<&Path, Read> = BTreeMap::new();
    for (w, &s) in input.waits.iter().zip(serial_us) {
        let Some(path) = w.path.as_deref().filter(|_| w.data) else {
            continue;
        };
        if named(input.pushed, path) {
            continue;
        }
        let pushable = sizes
            .get(path)
            .is_none_or(|&size| size > 0 && size <= input.file_max);
        let r = reads.entry(path).or_insert(Read {
            saved_us: 0,
            waits: 0,
        });
        if pushable {
            r.saved_us += s;
        }
        r.waits += 1;
    }
    let mut by_candidate: BTreeMap<Candidate, Vec<usize>> = BTreeMap::new();
    let reads: Vec<(&Path, Read)> = reads.into_iter().collect();
    for (i, (path, _)) in reads.iter().enumerate() {
        for c in candidates(path) {
            by_candidate.entry(c).or_default().push(i);
        }
    }
    let costs = Costs::new(input);
    let rate = input.rate.filter(|r| *r > 0.0).unwrap_or(DEFAULT_RATE);
    let cost_us = |bytes: u64| bytes as f64 / rate * 1e6;
    let floor = MIN_SAVED_US.max(MIN_SHARE * input.wall_us as f64);
    let priced: Vec<(Candidate, Vec<usize>, Cost)> = by_candidate
        .into_iter()
        .map(|(c, files)| {
            let cost = costs.of(&c);
            (c, files, cost)
        })
        .filter(|(_, _, cost)| cost.bytes <= input.push_cap)
        .collect();
    let mut taken = vec![false; reads.len()];
    let mut out = Vec::new();
    while out.len() < MAX_HINTS {
        let best = priced
            .iter()
            .map(|(c, files, cost)| {
                let saved: u64 = files
                    .iter()
                    .filter(|&&i| !taken[i])
                    .map(|&i| reads[i].1.saved_us)
                    .sum();
                (saved as f64 - cost_us(cost.bytes), saved, c, files, cost)
            })
            .filter(|(net, ..)| *net >= floor)
            // Highest net; on a tie, the first candidate in order.
            .reduce(|a, b| if b.0 > a.0 { b } else { a });
        let Some((_, saved, c, files, cost)) = best else {
            break;
        };
        let fresh: Vec<usize> = files.iter().copied().filter(|&i| !taken[i]).collect();
        out.push(Hint {
            pattern: c.pattern(),
            saved_us: saved,
            files: cost.files,
            bytes: cost.bytes,
            waits: fresh.iter().map(|&i| reads[i].1.waits).sum(),
            files_read: fresh.len() as u64,
        });
        for i in fresh {
            taken[i] = true;
        }
    }
    out
}
