//! Push hints (openspec change push-hints, design.md H3–H5): which of the build's waits on the
//! link were chained, and which `push_files` patterns would remove most of that wait.
//!
//! Pure: fed with the agent's wait log, its paths resolved, and the tree's files.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Sub;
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

/// The waits of one kind: all, their serial share, and the chained ones.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Waits {
    pub count: u64,
    pub wait_us: u64,
    pub serial_us: u64,
    pub chained: u64,
    pub chained_us: u64,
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
    pub wall_us: u64,
    pub data: Waits,
    pub listing: Waits,
    /// Listing waits weigh more than data waits: the walk, not `push_files`, removes them.
    pub listings_dominate: bool,
    /// Best first.
    pub hints: Vec<Hint>,
}

/// What `--stats` adds to a report.
pub struct Context {
    /// Waits the agent did not log.
    pub dropped: u64,
    /// The agent's directory requests.
    pub dir_requests: u64,
    /// The breadth walk ran: the tree's files are all known, and listings were pushed.
    pub walk: bool,
}

/// The `--stats` line when the agent sent no waits.
pub const NO_WAITS: &str = "chained reads: - (no waits from the agent)";

/// Rate assumed when the link measured none.
const DEFAULT_RATE: f64 = 1e6;
/// Hints at most, and those `--stats` shows.
const MAX_HINTS: usize = 10;
const STATS_HINTS: usize = 3;
/// A hint saves at least this much, and at least [`MIN_SHARE`] of the build's time.
const MIN_SAVED_US: f64 = 1e6;
const MIN_SHARE: f64 = 0.01;

/// Whether the walk pushes a file of `size`.
pub fn pushable(size: u64, file_max: u64) -> bool {
    size > 0 && size <= file_max
}

/// Analyses the waits.
pub fn analyse(input: &Input<'_>) -> Report {
    let exact = shares(input.waits);
    let serial_us: Vec<u64> = exact.iter().map(|s| s.round() as u64).collect();
    let (mut data, mut listing) = (Waits::default(), Waits::default());
    for (w, &s) in input.waits.iter().zip(&serial_us) {
        let k = if w.data { &mut data } else { &mut listing };
        k.count += 1;
        k.wait_us += w.wait_us;
        k.serial_us += s;
        // Mostly alone on the link.
        if w.wait_us > 0 && s * 2 >= w.wait_us {
            k.chained += 1;
            k.chained_us += w.wait_us;
        }
    }
    let floor = MIN_SAVED_US.max(MIN_SHARE * input.wall_us as f64);
    Report {
        serial_total_us: exact.iter().sum::<f64>().round() as u64,
        wall_us: input.wall_us,
        listings_dominate: listing.serial_us >= data.serial_us && listing.serial_us as f64 >= floor,
        hints: hints(input, &serial_us, floor),
        serial_us,
        data,
        listing,
    }
}

/// Each wait's share of the time: over a stretch with k waits in flight, each gets 1/k of it.
/// The shares sum to the time at least one wait was in flight.
fn shares(waits: &[Wait]) -> Vec<f64> {
    // (time, +1 start or -1 end, wait); ends before starts at the same time. A wait of no
    // length has no share.
    let mut events: Vec<(u64, i8, usize)> = waits
        .iter()
        .enumerate()
        .filter(|(_, w)| w.wait_us > 0)
        .flat_map(|(i, w)| {
            [
                (w.start_us, 1, i),
                (w.start_us.saturating_add(w.wait_us), -1, i),
            ]
        })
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

/// A relative path's directory and name.
fn dir_name(path: &str) -> (Option<&str>, &str) {
    match path.rsplit_once('/') {
        Some((d, n)) => (Some(d), n),
        None => (None, path),
    }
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

/// A candidate pattern, borrowing from a path read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Candidate<'a> {
    Stem(&'a str),
    Extension(&'a str),
    Subtree(&'a str),
}

impl Candidate<'_> {
    fn pattern(&self) -> String {
        match self {
            Candidate::Stem(s) => format!("**/{s}*"),
            Candidate::Extension(e) => format!("**/*.{e}"),
            Candidate::Subtree(d) => format!("{d}/**"),
        }
    }
}

/// The candidates naming a path read; none for a path with glob syntax in it.
fn candidates(path: &str) -> Vec<Candidate<'_>> {
    // Glob characters, and what would break the quoted pattern in `--stats` or `.acola`.
    if path.contains(['*', '?', '[', ']', '{', '}', '\\', '"']) || path.contains(char::is_control) {
        return Vec::new();
    }
    let (dir, name) = dir_name(path);
    stem(name)
        .map(Candidate::Stem)
        .into_iter()
        .chain(extension(name).map(Candidate::Extension))
        .chain(ancestors(dir).map(Candidate::Subtree))
        .collect()
}

/// Whether `push_files` names a path or a directory above it, remembering each directory's
/// answer.
struct Named<'a> {
    pushed: Option<&'a PushFiles>,
    dirs: HashMap<&'a str, bool>,
}

impl<'a> Named<'a> {
    fn new(pushed: Option<&'a PushFiles>) -> Named<'a> {
        Named {
            pushed,
            dirs: HashMap::new(),
        }
    }

    fn path(&mut self, path: &'a str) -> bool {
        let Some(p) = self.pushed else {
            return false;
        };
        p.matches(Path::new(path)) || dir_name(path).0.is_some_and(|d| self.dir(d))
    }

    fn dir(&mut self, dir: &'a str) -> bool {
        if let Some(&n) = self.dirs.get(dir) {
            return n;
        }
        let n = self.path(dir);
        self.dirs.insert(dir, n);
        n
    }
}

/// What a candidate would push.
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

impl Sub for Cost {
    type Output = Cost;
    fn sub(self, o: Cost) -> Cost {
        Cost {
            files: self.files - o.files,
            bytes: self.bytes - o.bytes,
        }
    }
}

/// The tree's files the walk would push and `push_files` does not already, counted for each
/// kind of candidate. Kept equal to the glob semantics by the tests.
struct Costs<'a> {
    /// Names in order, and the running totals before each and after the last, for a stem's
    /// prefix range.
    names: Vec<&'a str>,
    sums: Vec<Cost>,
    extensions: HashMap<&'a str, Cost>,
    subtrees: HashMap<&'a str, Cost>,
    /// The bytes `push_files` pushes already.
    named_bytes: u64,
    /// The files counted, in byte order, and their components and components' extensions, so
    /// that [`exact`] scans only the files a pattern can name.
    files: Vec<(&'a str, u64)>,
    components: Vec<(&'a str, u32)>,
    by_extension: HashMap<&'a str, Vec<u32>>,
}

impl<'a> Costs<'a> {
    fn new(files: &[(&'a str, u64)], file_max: u64, named: &mut Named<'a>) -> Costs<'a> {
        let mut names = Vec::new();
        let mut extensions: HashMap<&str, Cost> = HashMap::new();
        let mut subtrees: HashMap<&str, Cost> = HashMap::new();
        let mut named_bytes = 0;
        let mut counted = Vec::new();
        for &(path, size) in files {
            if !pushable(size, file_max) {
                continue;
            }
            if named.path(path) {
                named_bytes += size;
                continue;
            }
            counted.push((path, size));
            let (dir, name) = dir_name(path);
            names.push((name, size));
            if let Some(e) = extension(name) {
                extensions.entry(e).or_default().add(size);
            }
            for d in ancestors(dir) {
                subtrees.entry(d).or_default().add(size);
            }
        }
        names.sort_unstable();
        counted.sort_unstable();
        let mut components = Vec::new();
        let mut by_extension: HashMap<&str, Vec<u32>> = HashMap::new();
        for (i, &(path, _)) in counted.iter().enumerate() {
            let i = i as u32;
            for n in path.split('/') {
                components.push((n, i));
                if let Some(e) = extension(n) {
                    let ids = by_extension.entry(e).or_default();
                    if ids.last() != Some(&i) {
                        ids.push(i);
                    }
                }
            }
        }
        components.sort_unstable();
        let mut sums = vec![Cost::default()];
        let mut total = Cost::default();
        for &(_, size) in &names {
            total.add(size);
            sums.push(total);
        }
        Costs {
            names: names.into_iter().map(|(n, _)| n).collect(),
            sums,
            extensions,
            subtrees,
            named_bytes,
            files: counted,
            components,
            by_extension,
        }
    }

    /// The counted files a candidate's pattern can name, directory rule included: a file whose
    /// component starts with the stem or has the extension, or that lies below the subtree.
    fn scan(&self, c: Candidate<'_>) -> Vec<u32> {
        match c {
            Candidate::Stem(s) => {
                let lo = self.components.partition_point(|(n, _)| *n < s);
                let hi = self
                    .components
                    .partition_point(|(n, _)| *n < s || n.starts_with(s));
                let mut ids: Vec<u32> = self.components[lo..hi].iter().map(|&(_, i)| i).collect();
                ids.sort_unstable();
                ids.dedup();
                ids
            }
            Candidate::Extension(e) => self.by_extension.get(e).cloned().unwrap_or_default(),
            Candidate::Subtree(d) => {
                let d = format!("{d}/");
                let lo = self.files.partition_point(|&(p, _)| p < d.as_str());
                let n = self.files[lo..].partition_point(|&(p, _)| p.starts_with(&d));
                (lo as u32..(lo + n) as u32).collect()
            }
        }
    }

    /// What a candidate pushes by its name alone: an estimate, which [`exact`] checks.
    fn of(&self, c: Candidate<'_>) -> Cost {
        match c {
            Candidate::Stem(s) => {
                let lo = self.names.partition_point(|n| *n < s);
                let hi = self.names.partition_point(|n| *n < s || n.starts_with(s));
                self.sums[hi] - self.sums[lo]
            }
            Candidate::Extension(e) => self.extensions.get(e).copied().unwrap_or_default(),
            Candidate::Subtree(d) => self.subtrees.get(d).copied().unwrap_or_default(),
        }
    }
}

/// What a candidate would push with the walk's rules (a matching directory names every file
/// below it), leaving out files pushed already, and the files; none for a pattern globset
/// refuses. Stops once over `room`: the cost then still is no more than the whole.
fn exact<'a>(
    c: Candidate<'_>,
    costs: &Costs<'a>,
    chosen: &HashSet<&'a str>,
    room: u64,
) -> Option<(Cost, Vec<&'a str>)> {
    let p = PushFiles::of(&c.pattern()).ok()?;
    let mut by = Named::new(Some(&p));
    let mut cost = Cost::default();
    let mut pushes = Vec::new();
    for i in costs.scan(c) {
        let (path, size) = costs.files[i as usize];
        if by.path(path) && !chosen.contains(path) {
            cost.add(size);
            pushes.push(path);
            if cost.bytes > room {
                break;
            }
        }
    }
    Some((cost, pushes))
}

/// A file the build waited on: the serial wait a push would remove, and its waits.
#[derive(Default)]
struct Read {
    saved_us: u64,
    waits: u64,
    /// A push would carry it: not over the size limit.
    pushable: bool,
}

/// The greedy ranking (H4).
fn hints(input: &Input<'_>, serial_us: &[u64], floor: f64) -> Vec<Hint> {
    let tree_files: Vec<(&str, u64)> = input
        .files
        .iter()
        .filter_map(|(p, s)| Some((p.to_str()?, *s)))
        .collect();
    let sizes: HashMap<&str, u64> = tree_files.iter().copied().collect();
    let mut named = Named::new(input.pushed);
    let mut reads: BTreeMap<&str, Read> = BTreeMap::new();
    for (w, &s) in input.waits.iter().zip(serial_us) {
        let Some(path) = w.path.as_deref().and_then(Path::to_str).filter(|_| w.data) else {
            continue;
        };
        if named.path(path) {
            continue;
        }
        let r = reads.entry(path).or_default();
        // A file of unknown size counts as pushable.
        r.pushable = sizes
            .get(path)
            .is_none_or(|&size| pushable(size, input.file_max));
        if r.pushable {
            r.saved_us += s;
            r.waits += 1;
        }
    }
    let reads: Vec<(&str, Read)> = reads.into_iter().collect();
    let mut by_candidate: BTreeMap<Candidate<'_>, Vec<usize>> = BTreeMap::new();
    for (i, (path, _)) in reads.iter().enumerate() {
        for c in candidates(path) {
            by_candidate.entry(c).or_default().push(i);
        }
    }
    // A stem or an extension names every read whose name, or a directory's above it, starts
    // with the stem or has the extension (a matching directory names every file below it): the
    // covers before counting are those the pattern really has.
    let mut names: Vec<(&str, usize)> = reads
        .iter()
        .enumerate()
        .flat_map(|(i, (p, _))| p.split('/').map(move |n| (n, i)))
        .collect();
    names.sort_unstable();
    let mut by_extension: HashMap<&str, Vec<usize>> = HashMap::new();
    for &(n, i) in &names {
        if let Some(e) = extension(n) {
            by_extension.entry(e).or_default().push(i);
        }
    }
    for (c, covers) in &mut by_candidate {
        *covers = match *c {
            Candidate::Stem(st) => {
                let lo = names.partition_point(|(n, _)| *n < st);
                let hi = names.partition_point(|(n, _)| *n < st || n.starts_with(st));
                names[lo..hi].iter().map(|&(_, i)| i).collect()
            }
            Candidate::Extension(e) => by_extension[e].clone(),
            Candidate::Subtree(_) => continue,
        };
        covers.sort_unstable();
        covers.dedup();
    }
    let costs = Costs::new(&tree_files, input.file_max, &mut named);
    let rate = input.rate.filter(|r| *r > 0.0).unwrap_or(DEFAULT_RATE);
    let cost_us = |bytes: u64| bytes as f64 / rate * 1e6;
    let saved_of = |files: &[usize], taken: &[bool]| -> u64 {
        files
            .iter()
            .filter(|&&i| !taken[i])
            .map(|&i| reads[i].1.saved_us)
            .sum()
    };
    let mut taken = vec![false; reads.len()];
    // Room left under the walk's cap, and the files and bytes the hints ranked so far push.
    let mut room = input.push_cap.saturating_sub(costs.named_bytes);
    let mut chosen: HashSet<&str> = HashSet::new();
    let mut chosen_bytes = 0u64;
    struct Priced<'a> {
        c: Candidate<'a>,
        /// The reads its pattern names (directory rule); exact once counted.
        covers: Vec<usize>,
        /// What its covers not taken yet save.
        saved: u64,
        cost: Cost,
        /// `chosen_bytes` when `cost` was taken: since then up to the difference may have gone.
        at: u64,
        /// Counted since the last hint was ranked: the files it pushes.
        counted: Option<Vec<&'a str>>,
    }
    // A cost never rises as hints are ranked, so one over the room now never fits.
    let mut priced: Vec<Priced<'_>> = by_candidate
        .into_iter()
        .map(|(c, covers)| Priced {
            c,
            saved: saved_of(&covers, &taken),
            covers,
            cost: costs.of(c),
            at: 0,
            counted: None,
        })
        .filter(|p| p.cost.bytes <= room)
        .collect();
    let mut out = Vec::new();
    while out.len() < MAX_HINTS {
        // Highest net, with a cost not counted since the last hint taken at its lowest; on a
        // tie, the first candidate in order.
        let best = priced
            .iter()
            .map(|p| {
                let bytes = p.cost.bytes.saturating_sub(chosen_bytes - p.at);
                (p.saved as f64 - cost_us(bytes), bytes)
            })
            .enumerate()
            .filter(|&(_, (net, bytes))| net >= floor && bytes <= room)
            .reduce(|a, b| if b.1.0 > a.1.0 { b } else { a });
        let Some((best, _)) = best else {
            break;
        };
        let p = &mut priced[best];
        let Some(pushes) = p.counted.take() else {
            // Count it as the walk would, then rank again.
            match exact(p.c, &costs, &chosen, room) {
                Some((cost, pushes)) => (p.cost, p.counted) = (cost, Some(pushes)),
                None => p.cost.bytes = u64::MAX,
            }
            p.at = chosen_bytes;
            continue;
        };
        let fresh: Vec<usize> = p.covers.iter().copied().filter(|&i| !taken[i]).collect();
        let carried = || fresh.iter().filter(|&&i| reads[i].1.pushable);
        out.push(Hint {
            pattern: p.c.pattern(),
            saved_us: fresh.iter().map(|&i| reads[i].1.saved_us).sum(),
            files: p.cost.files,
            bytes: p.cost.bytes,
            waits: carried().map(|&i| reads[i].1.waits).sum(),
            files_read: carried().count() as u64,
        });
        room -= p.cost.bytes;
        chosen_bytes += p.cost.bytes;
        chosen.extend(pushes);
        for &i in &fresh {
            taken[i] = true;
        }
        // The others' counts may overlap what this one pushes: count them again.
        for q in &mut priced {
            q.counted = None;
            q.saved = saved_of(&q.covers, &taken);
        }
    }
    out
}

/// A path as a trace line's last field: may hold spaces, not line breaks; `.` for the root.
fn last_field(p: &Path) -> String {
    match p.to_string_lossy() {
        t if t.is_empty() => ".".into(),
        t => t.replace('\n', "\\n"),
    }
}

fn secs(us: u64) -> f64 {
    us as f64 / 1e6
}

impl Report {
    /// The two `--stats` lines (H5).
    pub fn stats_lines(&self, cx: &Context) -> [String; 2] {
        let wall = secs(self.wall_us.max(1));
        let (d, l) = (&self.data, &self.listing);
        let mut chained = format!(
            "chained reads: data {} of {} waits ({:.1} s, {:.1} s serial), listings {} of {} ({:.1} s, {:.1} s serial; {} directory requests); serial wait {:.1} s, {:.0}% of {wall:.1} s",
            d.chained,
            d.count,
            secs(d.wait_us),
            secs(d.serial_us),
            l.chained,
            l.count,
            secs(l.wait_us),
            secs(l.serial_us),
            cx.dir_requests,
            secs(self.serial_total_us),
            100.0 * secs(self.serial_total_us) / wall,
        );
        if cx.dropped > 0 {
            chained += &format!("; {} waits not logged", cx.dropped);
        }
        let hints = if self.listings_dominate {
            let walk = if cx.walk {
                "keep breadth on: the walk reached those directories after the build"
            } else {
                "turn breadth on"
            };
            format!(
                "listing waits dominate ({:.1} s serial): {walk}",
                secs(l.serial_us)
            )
        } else if self.hints.is_empty() {
            "none".into()
        } else {
            let mut h: Vec<String> = self
                .hints
                .iter()
                .take(STATS_HINTS)
                .map(|h| {
                    format!(
                        "\"{}\" saves ~{:.0} s for {:.1} MB",
                        h.pattern,
                        secs(h.saved_us),
                        h.bytes as f64 / 1e6
                    )
                })
                .collect();
            if !cx.walk {
                h.push("(push_files needs breadth on; unlisted files not counted)".into());
            }
            h.join("; ")
        };
        [chained, format!("push_files hints: {hints}")]
    }

    /// The `--trace-out` lines (H5): a header, one line per wait, then one per hint.
    pub fn trace_lines<'a>(&'a self, waits: &'a [Wait]) -> impl Iterator<Item = String> + 'a {
        let waits = waits.iter().zip(&self.serial_us).map(|(w, s)| {
            format!(
                "{:.6} W {} {:.3} {:.3} {}",
                secs(w.start_us),
                if w.data { "data" } else { "listing" },
                w.wait_us as f64 / 1e3,
                *s as f64 / 1e3,
                w.path.as_deref().map_or("?".into(), last_field)
            )
        });
        let hints = self.hints.iter().map(|h| {
            format!(
                "0 H {:.3} {} {} {} {} {}",
                secs(h.saved_us),
                h.bytes,
                h.files,
                h.waits,
                h.files_read,
                last_field(Path::new(&h.pattern))
            )
        });
        // A block of its own: W times are the build host's, H lines have none.
        std::iter::once("# push hints: W on the build host's clock, H per hint".to_string())
            .chain(waits)
            .chain(hints)
    }
}
