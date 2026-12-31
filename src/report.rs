//! Pure report computation plus human and JSON rendering for diff, top, and candidates.

use crate::store::{GitKind, Snapshot, Store};
use crate::sys::System;
use crate::util::{
    base_name, fmt_age, fmt_ts, human, human_delta, is_same_or_under, is_under, json_str,
    normalize_path_str, parent_of, Res,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Build output directory names.
pub const BUILD_DIRS: &[&str] = &[
    "target", "incremental", "DerivedData", ".build", "build", "dist", ".next", "zig-out",
    "zig-cache",
];

/// Installed dependency directory names.
pub const DEPS_DIRS: &[&str] = &["node_modules", ".venv", "venv", "Pods"];

/// Direct tool cache directory names.
pub const CACHE_DIRS: &[&str] = &[
    "__pycache__", ".gradle", ".turbo", ".parcel-cache", ".pytest_cache", ".mypy_cache",
    ".ruff_cache", ".tox",
];

/// Cache container directories whose repository-free direct children are offered as candidates
/// rather than proposing the whole container.
pub const CACHE_CONTAINERS: &[&str] = &["Caches", ".cache"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateKind {
    Build,
    Deps,
    Cache,
}

impl CandidateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CandidateKind::Build => "build",
            CandidateKind::Deps => "deps",
            CandidateKind::Cache => "cache",
        }
    }

    pub fn parse(s: &str) -> Res<Self> {
        match s {
            "build" => Ok(CandidateKind::Build),
            "deps" => Ok(CandidateKind::Deps),
            "cache" => Ok(CandidateKind::Cache),
            other => Err(format!("unknown --kind '{other}' (expected: build, deps, cache)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateOrigin {
    Worktree,
    Repo,
    Standalone,
}

impl CandidateOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            CandidateOrigin::Worktree => "worktree",
            CandidateOrigin::Repo => "repo",
            CandidateOrigin::Standalone => "standalone",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CandidateSort {
    #[default]
    Size,
    Age,
    Score,
}

impl CandidateSort {
    pub fn as_str(self) -> &'static str {
        match self {
            CandidateSort::Size => "size",
            CandidateSort::Age => "age",
            CandidateSort::Score => "score",
        }
    }

    pub fn parse(s: &str) -> Res<Self> {
        match s {
            "size" => Ok(CandidateSort::Size),
            "age" => Ok(CandidateSort::Age),
            "score" => Ok(CandidateSort::Score),
            other => Err(format!("unknown --sort '{other}' (expected: size, age, score)")),
        }
    }
}

pub fn is_cache_container(path: &str) -> bool {
    CACHE_CONTAINERS.contains(&base_name(path))
}

/// Classify a path by name or well-known toolchain cache subpath.
pub fn classify_candidate(path: &str) -> Option<CandidateKind> {
    let base = base_name(path);
    if BUILD_DIRS.contains(&base) {
        return Some(CandidateKind::Build);
    }
    if DEPS_DIRS.contains(&base) {
        return Some(CandidateKind::Deps);
    }
    if CACHE_DIRS.contains(&base) {
        return Some(CandidateKind::Cache);
    }
    if path.ends_with("/.cargo/registry")
        || path.ends_with("/.cargo/git")
        || path.ends_with("/go/pkg/mod")
    {
        return Some(CandidateKind::Cache);
    }
    None
}

/// True when `scan` should check direct children of `path` for small `.git` repos even if
/// those children are below `record_min_bytes`.
pub fn needs_direct_child_git_check(path: &str) -> bool {
    classify_candidate(path).is_some() || is_cache_container(path)
}

fn bytes_of(s: &Snapshot, p: &str) -> u64 {
    s.rows.get(p).map(|r| r.bytes).unwrap_or(0)
}

/// A positive limit switches tree reports to ranked rows, even when all fit.
fn ranked<T>(rows: &[T], limit: Option<usize>) -> Option<&[T]> {
    let n = limit.filter(|&n| n > 0)?;
    Some(&rows[..n.min(rows.len())])
}

fn print_omissions(w: &mut impl Write, shown: usize, total: usize) -> io::Result<()> {
    if shown < total {
        writeln!(w, "  Showing {shown} of {total} matches ({} omitted).", total - shown)?;
    }
    Ok(())
}

/// Map each path to its children, and list the paths with no recorded parent.
fn tree<'a>(paths: &BTreeSet<&'a str>) -> (BTreeMap<&'a str, Vec<&'a str>>, Vec<&'a str>) {
    let mut kids: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut tops = Vec::new();
    for &p in paths {
        match parent_of(p).filter(|par| paths.contains(par)) {
            Some(par) => kids.entry(par).or_default().push(p),
            None => tops.push(p),
        }
    }
    (kids, tops)
}

/// Configured roots of a snapshot, falling back to top-level paths for legacy v0.1.2 snapshots.
fn snapshot_roots(s: &Snapshot) -> BTreeSet<String> {
    if !s.roots.is_empty() {
        return s.roots.iter().cloned().collect();
    }
    let paths: BTreeSet<&str> = s.rows.keys().map(|k| k.as_str()).collect();
    let (_, tops) = tree(&paths);
    tops.into_iter().map(str::to_string).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatus {
    Changed,
    New,
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRow {
    pub path: String,
    pub before: u64,
    pub after: u64,
    pub delta: i64,
    pub status: DiffStatus,
}

impl DiffRow {
    fn print(&self, w: &mut impl Write, indent: usize) -> io::Result<()> {
        let p = self.path.as_str();
        let tag = match self.status {
            DiffStatus::New => "  [new]",
            DiffStatus::Gone => "  [gone]",
            DiffStatus::Changed => "",
        };
        let name = if indent == 0 { p } else { base_name(p) };
        writeln!(
            w,
            "{:>9} {:>9}  {}{}{}",
            human_delta(self.delta),
            human(self.after),
            "  ".repeat(indent),
            name,
            tag
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffReport {
    pub since: u64,
    pub now: u64,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    pub free_delta: Option<i64>,
    pub monitored_delta: i64,
    /// Gap between used-space change and monitored growth, before accounting for siblings.
    /// None when volume readings aren't comparable.
    pub outside_delta: Option<i64>,
    /// Estimated change in sibling APFS container volumes (e.g. VM swapfile, System, Preboot).
    pub other_volumes_delta: Option<i64>,
    /// Legacy name for the residual after subtracting the sibling estimate, not a location.
    pub unmonitored_volume_delta: Option<i64>,
    pub purgeable_before: Option<u64>,
    pub purgeable_after: Option<u64>,
    pub purgeable_delta: Option<i64>,
    pub apfs_snapshots_before: Option<u64>,
    pub apfs_snapshots_after: Option<u64>,
    pub min_bytes: u64,
    pub not_in_baseline: Vec<(String, u64)>,
    pub no_longer_monitored: Vec<(String, u64)>,
    pub unmeasured_roots: Vec<String>,
    /// All covered rows (used to build the display tree).
    pub rows: BTreeMap<String, DiffRow>,
    /// Covered rows with `|delta| >= min_bytes`, sorted by `|delta|` descending.
    pub changes: Vec<DiffRow>,
    /// Covered top-level roots present in `rows`.
    pub tops: Vec<String>,
    /// Render only the first N ranked changes; None and zero preserve the tree.
    pub limit: Option<usize>,
}

pub fn compute_diff(base: &Snapshot, cur: &Snapshot, min: u64) -> DiffReport {
    let base_roots = snapshot_roots(base);
    let cur_roots = snapshot_roots(cur);

    let not_in_baseline: Vec<(String, u64)> = cur_roots
        .iter()
        .filter(|r| !base_roots.contains(*r))
        .map(|r| (r.clone(), bytes_of(cur, r)))
        .collect();
    let no_longer_monitored: Vec<(String, u64)> = base_roots
        .iter()
        .filter(|r| !cur_roots.contains(*r))
        .map(|r| (r.clone(), bytes_of(base, r)))
        .collect();
    // A root query can fail without removing the root from the configuration.
    // Its absence from the rows is not evidence that its contents disappeared.
    let (covered_roots, unmeasured): (Vec<_>, Vec<_>) = base_roots
        .intersection(&cur_roots)
        .map(String::as_str)
        .partition(|&r| base.rows.contains_key(r) && cur.rows.contains_key(r));

    let is_covered = |p: &str| covered_roots.iter().any(|r| is_same_or_under(p, r));

    let all_paths: BTreeSet<&str> = base
        .rows
        .keys()
        .chain(cur.rows.keys())
        .map(|s| s.as_str())
        .filter(|p| is_covered(p))
        .collect();

    let mut rows = BTreeMap::new();
    for &p in &all_paths {
        let before = bytes_of(base, p);
        let after = bytes_of(cur, p);
        let delta = after as i64 - before as i64;
        let status = if !base.rows.contains_key(p) {
            DiffStatus::New
        } else if !cur.rows.contains_key(p) {
            DiffStatus::Gone
        } else {
            DiffStatus::Changed
        };
        rows.insert(p.to_string(), DiffRow { path: p.to_string(), before, after, delta, status });
    }

    let (_, raw_tops) = tree(&all_paths);
    let tops: Vec<String> = raw_tops.into_iter().map(str::to_string).collect();

    let monitored_delta: i64 = covered_roots
        .iter()
        .map(|r| bytes_of(cur, r) as i64 - bytes_of(base, r) as i64)
        .sum();
    // Snapshots don't store volume IDs. Require a measured root in common and
    // valid capacity readings; a failed volume lookup stores a zero total.
    let free = |s: &Snapshot| (s.total > 0 && s.free <= s.total).then_some(s.free);
    let free_before = free(base);
    let free_after = free(cur);
    let free_delta = free_before.zip(free_after)
        .filter(|_| base.single_volume && cur.single_volume && !covered_roots.is_empty())
        .map(|(b, c)| c as i64 - b as i64);
    let single_vol = free_delta.is_some();
    let outside_delta = free_delta.map(|delta| -delta - monitored_delta);
    let other_volumes_delta = if single_vol {
        match (base.other_volumes_used(), cur.other_volumes_used()) {
            (Some(b), Some(c)) => Some(c as i64 - b as i64),
            _ => None,
        }
    } else {
        None
    };
    let unmonitored_volume_delta = match (outside_delta, other_volumes_delta) {
        (Some(out), Some(other)) => Some(out - other),
        _ => None,
    };
    let purgeable_before = if single_vol { base.purgeable } else { None };
    let purgeable_after = if single_vol { cur.purgeable } else { None };
    let purgeable_delta = match (purgeable_before, purgeable_after) {
        (Some(b), Some(c)) => Some(c as i64 - b as i64),
        _ => None,
    };
    let apfs_snapshots_before = if single_vol { base.apfs_snapshots } else { None };
    let apfs_snapshots_after = if single_vol { cur.apfs_snapshots } else { None };

    let mut changes: Vec<DiffRow> = rows
        .values()
        .filter(|r| r.delta.unsigned_abs() >= min)
        .cloned()
        .collect();
    changes.sort_by(|a, b| {
        b.delta
            .unsigned_abs()
            .cmp(&a.delta.unsigned_abs())
            .then_with(|| a.path.cmp(&b.path))
    });

    DiffReport {
        since: base.ts,
        now: cur.ts,
        free_before,
        free_after,
        free_delta,
        monitored_delta,
        outside_delta,
        other_volumes_delta,
        unmonitored_volume_delta,
        purgeable_before,
        purgeable_after,
        purgeable_delta,
        apfs_snapshots_before,
        apfs_snapshots_after,
        min_bytes: min,
        not_in_baseline,
        no_longer_monitored,
        unmeasured_roots: unmeasured.into_iter().map(str::to_owned).collect(),
        rows,
        changes,
        tops,
        limit: None,
    }
}

impl DiffReport {
    fn unexplained_delta(&self) -> Option<i64> {
        self.unmonitored_volume_delta.or(self.outside_delta)
    }

    pub fn render_json(&self, w: &mut impl Write) -> io::Result<()> {
        let skipped: Vec<String> = self.not_in_baseline.iter().map(|(u, _)| json_str(u)).collect();
        let removed: Vec<String> = self.no_longer_monitored.iter().map(|(u, _)| json_str(u)).collect();
        let unmeasured: Vec<_> = self.unmeasured_roots.iter().map(|p| json_str(p)).collect();
        let changes = ranked(&self.changes, self.limit).unwrap_or(&self.changes);
        let items: Vec<String> = changes
            .iter()
            .map(|r| {
                format!(
                    "{{\"path\":{},\"before\":{},\"after\":{},\"delta\":{}}}",
                    json_str(&r.path),
                    r.before,
                    r.after,
                    r.delta
                )
            })
            .collect();
        let opt_i64 = |v: Option<i64>| v.map_or_else(|| "null".to_string(), |x| x.to_string());
        let opt_u64 = |v: Option<u64>| v.map_or_else(|| "null".to_string(), |x| x.to_string());
        writeln!(
            w,
            concat!(
                "{{\"source\":\"snapshot\",\"since\":{},\"now\":{},\"single_volume\":{},",
                "\"free_before\":{},\"free_after\":{},\"free_delta\":{},\"monitored_delta\":{},",
                "\"outside_delta\":{},\"unmonitored_volume_delta\":{},\"other_volumes_delta\":{},",
                "\"unexplained_delta\":{},\"purgeable_before\":{},\"purgeable_after\":{},",
                "\"purgeable_delta\":{},\"apfs_snapshots_before\":{},\"apfs_snapshots_after\":{},",
                "\"min_bytes\":{},\"not_in_baseline\":[{}],\"no_longer_monitored\":[{}],",
                "\"unmeasured_roots\":[{}],\"total_count\":{},\"omitted_count\":{},\"changes\":[{}]}}"
            ),
            self.since,
            self.now,
            self.outside_delta.is_some(),
            opt_u64(self.free_before),
            opt_u64(self.free_after),
            opt_i64(self.free_delta),
            self.monitored_delta,
            opt_i64(self.outside_delta),
            opt_i64(self.unmonitored_volume_delta),
            opt_i64(self.other_volumes_delta),
            opt_i64(self.unexplained_delta()),
            opt_u64(self.purgeable_before),
            opt_u64(self.purgeable_after),
            opt_i64(self.purgeable_delta),
            opt_u64(self.apfs_snapshots_before),
            opt_u64(self.apfs_snapshots_after),
            self.min_bytes,
            skipped.join(","),
            removed.join(","),
            unmeasured.join(","),
            self.changes.len(),
            self.changes.len() - changes.len(),
            items.join(",")
        )
    }

    pub fn render_human(&self, w: &mut impl Write) -> io::Result<()> {
        writeln!(w, "Snapshots: {} -> {}", fmt_ts(self.since), fmt_ts(self.now))?;
        let reading = |bytes: Option<u64>| bytes.map_or_else(|| "unknown".to_string(), human);
        writeln!(w, "Free space: {} -> {} ({})", reading(self.free_before), reading(self.free_after),
            self.free_delta.map_or_else(|| "not comparable".into(), human_delta))?;
        writeln!(w, "Monitored folders: {}", human_delta(self.monitored_delta))?;
        if let Some(unexplained) = self.unexplained_delta() {
            if let Some(other) = self.other_volumes_delta {
                writeln!(w, "Other APFS volumes (estimated): {}", human_delta(other))?;
            }
            writeln!(w, "Unexplained change in space used: {}", human_delta(unexplained))?;
        } else {
            writeln!(w, "No volume breakdown: multiple volumes, missing readings or no shared measured root.")?;
        }
        if let (Some(before), Some(after), Some(delta)) =
            (self.purgeable_before, self.purgeable_after, self.purgeable_delta)
        {
            writeln!(
                w,
                "APFS purgeable space: {} -> {} ({})",
                human(before),
                human(after),
                human_delta(delta)
            )?;
        }
        if let (Some(before), Some(after)) = (self.apfs_snapshots_before, self.apfs_snapshots_after) {
            writeln!(w, "Local APFS snapshots: {before} -> {after}")?;
        }
        writeln!(
            w,
            "{:>9} {:>9}  PATH   (changes of at least {})",
            "CHANGE",
            "NOW",
            human(self.min_bytes)
        )?;

        if self.rows.is_empty() {
            writeln!(w, "  (no roots measured in both snapshots)")?;
        } else if self.changes.is_empty() {
            writeln!(w, "  (nothing changed by {} or more)", human(self.min_bytes))?;
        } else if let Some(changes) = ranked(&self.changes, self.limit) {
            for change in changes {
                change.print(w, 0)?;
            }
            print_omissions(w, changes.len(), self.changes.len())?;
        } else {
            self.print_tree(w)?;
        }
        for root in &self.unmeasured_roots {
            writeln!(w, "Missing a measurement; excluded from changes: {root}")?;
        }
        for (u, bytes) in &self.not_in_baseline {
            writeln!(w, "Not in the baseline, so no change shown: {} ({} now)", u, human(*bytes))?;
        }
        for (u, bytes) in &self.no_longer_monitored {
            writeln!(w, "No longer monitored, so no change shown: {} ({} in baseline)", u, human(*bytes))?;
        }
        Ok(())
    }

    fn print_tree(&self, w: &mut impl Write) -> io::Result<()> {
        let paths: BTreeSet<&str> = self.rows.keys().map(|s| s.as_str()).collect();
        let (kids, _) = tree(&paths);

        // Precompute which subtrees contain at least one significant change so
        // cancelling siblings (e.g. +20G and -20G under one root) are still shown.
        let mut has_sig: BTreeMap<&str, bool> = BTreeMap::new();
        for &p in paths.iter().rev() {
            let own = self.rows[p].delta.unsigned_abs() >= self.min_bytes;
            let child_sig = kids
                .get(p)
                .map_or(false, |cs| cs.iter().any(|c| *has_sig.get(c).unwrap_or(&false)));
            has_sig.insert(p, own || child_sig);
        }

        for top in &self.tops {
            self.print_diff_node(w, top.as_str(), 0, &kids, &has_sig)?;
        }
        Ok(())
    }

    fn print_diff_node(
        &self,
        w: &mut impl Write,
        p: &str,
        indent: usize,
        kids: &BTreeMap<&str, Vec<&str>>,
        has_sig: &BTreeMap<&str, bool>,
    ) -> io::Result<()> {
        if !*has_sig.get(p).unwrap_or(&false) {
            return Ok(());
        }
        let r = &self.rows[p];
        r.print(w, indent)?;
        if let Some(cs) = kids.get(p) {
            let mut cs = cs.clone();
            cs.sort_by(|a, b| {
                self.rows[*b]
                    .delta
                    .unsigned_abs()
                    .cmp(&self.rows[*a].delta.unsigned_abs())
                    .then_with(|| a.cmp(b))
            });
            for c in cs {
                self.print_diff_node(w, c, indent + 1, kids, has_sig)?;
            }
        }
        Ok(())
    }
}

pub fn diff(base: &Snapshot, cur: &Snapshot, min: u64, json: bool, limit: Option<usize>) {
    let mut rep = compute_diff(base, cur, min);
    rep.limit = limit;
    let mut out = io::stdout().lock();
    let _ = if json { rep.render_json(&mut out) } else { rep.render_human(&mut out) };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopNode {
    pub path: String,
    pub bytes: u64,
    pub entries: u64,
    pub flagged: bool,
    pub depth: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopReport {
    pub ts: u64,
    pub free: u64,
    pub min_bytes: u64,
    pub max_depth: usize,
    /// Nodes in pre-order display sequence (respecting `max_depth`).
    pub tree_order: Vec<TopNode>,
    /// Nodes within `max_depth` with `bytes >= min_bytes`, sorted by `bytes` descending.
    pub dirs: Vec<TopNode>,
    /// Render only the first N ranked directories; None and zero preserve the tree.
    pub limit: Option<usize>,
}

pub fn compute_top(s: &Snapshot, min: u64, max_depth: usize, under: Option<&str>) -> TopReport {
    let paths: BTreeSet<&str> = s
        .rows
        .keys()
        .map(|k| k.as_str())
        .filter(|k| under.map_or(true, |u| is_same_or_under(k, u)))
        .collect();
    let (kids, tops) = tree(&paths);

    let mut tree_order = Vec::new();
    for t in tops {
        collect_top(t, 0, &kids, s, min, max_depth, &mut tree_order);
    }

    let mut dirs: Vec<TopNode> = tree_order
        .iter()
        .filter(|n| n.bytes >= min)
        .cloned()
        .collect();
    dirs.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));

    TopReport { ts: s.ts, free: s.free, min_bytes: min, max_depth, tree_order, dirs, limit: None }
}

fn collect_top(
    p: &str,
    indent: usize,
    kids: &BTreeMap<&str, Vec<&str>>,
    s: &Snapshot,
    min: u64,
    max_depth: usize,
    out: &mut Vec<TopNode>,
) {
    let r = &s.rows[p];
    if r.bytes < min && indent > 0 {
        return;
    }
    out.push(TopNode {
        path: p.to_string(),
        bytes: r.bytes,
        entries: r.entries,
        flagged: r.flagged,
        depth: indent,
    });
    if indent >= max_depth {
        return;
    }
    if let Some(cs) = kids.get(p) {
        let mut cs = cs.clone();
        cs.sort_by(|a, b| bytes_of(s, b).cmp(&bytes_of(s, a)).then_with(|| a.cmp(b)));
        for c in cs {
            collect_top(c, indent + 1, kids, s, min, max_depth, out);
        }
    }
}

impl TopReport {
    pub fn render_json(&self, w: &mut impl Write) -> io::Result<()> {
        let dirs = ranked(&self.dirs, self.limit).unwrap_or(&self.dirs);
        let items: Vec<String> = dirs
            .iter()
            .map(|r| {
                format!(
                    "{{\"path\":{},\"bytes\":{},\"entries\":{},\"flagged\":{}}}",
                    json_str(&r.path),
                    r.bytes,
                    r.entries,
                    r.flagged
                )
            })
            .collect();
        writeln!(
            w,
            concat!(
                "{{\"source\":\"snapshot\",\"ts\":{},\"free\":{},",
                "\"total_count\":{},\"omitted_count\":{},\"dirs\":[{}]}}"
            ),
            self.ts,
            self.free,
            self.dirs.len(),
            self.dirs.len() - dirs.len(),
            items.join(",")
        )
    }

    pub fn render_human(&self, w: &mut impl Write, now_ts: u64) -> io::Result<()> {
        writeln!(
            w,
            "Snapshot {} ({} ago). Free space: {}",
            fmt_ts(self.ts),
            fmt_age(now_ts.saturating_sub(self.ts)),
            human(self.free)
        )?;
        writeln!(
            w,
            "{:>9} {:>9}  PATH   (at least {}; * = instant kernel record)",
            "SIZE",
            "ENTRIES",
            human(self.min_bytes)
        )?;
        let ranked_dirs = ranked(&self.dirs, self.limit);
        for n in ranked_dirs.unwrap_or(&self.tree_order) {
            let indent = if ranked_dirs.is_some() { 0 } else { n.depth };
            let name = if indent == 0 { n.path.as_str() } else { base_name(&n.path) };
            writeln!(
                w,
                "{:>9} {:>9}  {}{}{}",
                human(n.bytes),
                n.entries,
                "  ".repeat(indent),
                name,
                if n.flagged { " *" } else { "" }
            )?;
        }
        if let Some(dirs) = ranked_dirs {
            print_omissions(w, dirs.len(), self.dirs.len())?;
        }
        Ok(())
    }
}

pub fn top(
    s: &Snapshot,
    min: u64,
    max_depth: usize,
    under: Option<&str>,
    now_ts: u64,
    json: bool,
    limit: Option<usize>,
) {
    let mut rep = compute_top(s, min, max_depth, under);
    rep.limit = limit;
    let mut out = io::stdout().lock();
    let _ = if json { rep.render_json(&mut out) } else { rep.render_human(&mut out, now_ts) };
}

/// Git repositories at or below `p`, determined purely from snapshot data (no disk I/O).
fn nested_repos(cur: &Snapshot, p: &str) -> Vec<String> {
    let mut found: BTreeSet<String> = cur
        .subtree(p)
        .filter(|(_, r)| r.git_kind.is_git())
        .map(|(k, _)| k.clone())
        .collect();
    for g in &cur.extra_git_repos {
        if is_same_or_under(g, p) {
            found.insert(g.clone());
        }
    }
    found.into_iter().collect()
}

/// Nearest ancestor in `cur.rows` holding `.git` (worktree or main repo), pure from snapshot.
fn enclosing_origin(cur: &Snapshot, p: &str) -> (CandidateOrigin, Option<String>) {
    let mut anc = parent_of(p);
    while let Some(a) = anc {
        if let Some(row) = cur.rows.get(a) {
            match row.git_kind {
                GitKind::Worktree => return (CandidateOrigin::Worktree, Some(a.to_string())),
                GitKind::Repo => return (CandidateOrigin::Repo, Some(a.to_string())),
                GitKind::None => {}
            }
        }
        anc = parent_of(a);
    }
    (CandidateOrigin::Standalone, None)
}

/// Maximum recorded directory `mtime` at or beneath `p`, or `None` when absent.
fn subtree_last_modified(cur: &Snapshot, p: &str) -> Option<u64> {
    let m = cur
        .subtree(p)
        .map(|(_, r)| r.mtime)
        .filter(|&mt| mt > 0)
        .max()?;
    Some(m.min(cur.ts))
}

/// Monotonic reclaimability score: `MiB * (floor(log2(idle_hours + 1)) + 1)`.
pub fn reclaim_score(bytes: u64, idle_secs: u64) -> u64 {
    let mib = bytes >> 20;
    let hours = idle_secs / 3600;
    let age_weight = (64 - hours.saturating_add(1).leading_zeros()) as u64;
    mib.saturating_mul(age_weight.max(1))
}

#[derive(Debug, Clone, Default)]
pub struct CandidatesOpts {
    pub min_bytes: u64,
    pub kind: Option<CandidateKind>,
    pub older_than_secs: Option<u64>,
    pub sort: CandidateSort,
    pub ignore: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateItem {
    pub path: String,
    pub bytes: u64,
    pub kind: CandidateKind,
    pub origin: CandidateOrigin,
    pub enclosing_repo: Option<String>,
    pub unchanged_since: u64,
    pub unchanged_secs: u64,
    /// Max recorded directory mtime across the candidate's recorded subtree, if available.
    pub last_modified: Option<u64>,
    /// Best estimate of idle time blending snapshot history and recorded directory mtime.
    pub idle_secs: u64,
    pub score: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MixedItem {
    pub path: String,
    pub bytes: u64,
    pub nested_repos: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidatesReport {
    pub ts: u64,
    pub min_bytes: u64,
    pub history_starts: u64,
    pub total_bytes: u64,
    pub has_git_metadata: bool,
    pub has_mtime_metadata: bool,
    pub sort: CandidateSort,
    pub candidates: Vec<CandidateItem>,
    pub mixed: Vec<MixedItem>,
    /// Limit candidate rows only, never totals or mixed-repository notices.
    pub limit: Option<usize>,
}

/// Regenerable-looking directories with category, git origin, and blended staleness.
///
/// Cache containers (`Caches`, `.cache`) open automatically so their repo-free direct children
/// are offered individually. Any matched directory that holds git repositories is reported under
/// `mixed` instead of as a candidate; its repository-free direct children take its place.
/// Pure with respect to the monitored filesystem: reads only `cur` and stored snapshots.
pub fn compute_candidates(store: &Store, cur: &Snapshot, opts: &CandidatesOpts) -> CandidatesReport {
    compute_candidates_under(store, cur, opts, None)
}

/// Scope candidate selection without losing enclosing repositories or opened containers.
pub fn compute_candidates_under(
    store: &Store,
    cur: &Snapshot,
    opts: &CandidatesOpts,
    under: Option<&str>,
) -> CandidatesReport {
    let norm_ignore: Vec<String> = opts.ignore.iter().map(|s| normalize_path_str(s)).collect();
    let is_ignored = |p: &str| norm_ignore.iter().any(|ig| is_same_or_under(p, ig));

    let mut picks: Vec<(&str, CandidateKind)> = Vec::new();
    let mut mixed: Vec<(&str, Vec<String>)> = Vec::new();
    // Opened parent -> kind inherited by its promoted direct children.
    let mut opened: BTreeMap<&str, CandidateKind> = BTreeMap::new();

    // Rows iterate parents before children, so `picks` already holds any picked ancestor.
    for (p, r) in &cur.rows {
        let p = p.as_str();
        // An ancestor may promote its direct children, but must not itself be
        // selected (which would suppress all matches in the requested subtree).
        let in_scope = match under {
            None => true,
            Some(u) if is_same_or_under(p, u) => true,
            Some(u) if is_under(u, p) => false,
            Some(_) => continue,
        };
        if r.bytes < opts.min_bytes || is_ignored(p) {
            continue;
        }
        if picks.iter().any(|(a, _)| is_under(p, a)) {
            continue;
        }
        if is_cache_container(p) {
            opened.insert(p, CandidateKind::Cache);
            continue;
        }
        let direct_kind = classify_candidate(p);
        let promoted_kind = parent_of(p).and_then(|a| opened.get(a).copied());
        let Some(kind) = direct_kind.or(promoted_kind) else {
            continue;
        };
        let repos = nested_repos(cur, p);
        if repos.is_empty() {
            if in_scope {
                picks.push((p, kind));
            }
        } else {
            opened.insert(p, kind);
            if in_scope {
                mixed.push((p, repos));
            }
        }
    }

    // Walk full stored history backwards to find how long each pick has been unchanged.
    let mut unchanged_since: BTreeMap<&str, u64> = picks.iter().map(|(p, _)| (*p, cur.ts)).collect();
    let mut live: BTreeSet<&str> = picks.iter().map(|(p, _)| *p).collect();
    let history = store.list();
    let oldest = history.first().copied().unwrap_or(cur.ts);
    for ts in history.iter().rev().filter(|t| **t < cur.ts) {
        if live.is_empty() {
            break;
        }
        let Ok(old) = store.load(*ts) else { continue };
        live.retain(|p| {
            let same = old.rows.get(*p).map_or(false, |o| {
                let c = &cur.rows[*p];
                o.bytes == c.bytes
                    && o.entries == c.entries
                    && (!o.flagged || !c.flagged || o.gen == c.gen)
            });
            if same {
                unchanged_since.insert(p, *ts);
            }
            same
        });
    }

    let mut candidates: Vec<CandidateItem> = picks
        .into_iter()
        .filter_map(|(p, kind)| {
            if let Some(want) = opts.kind {
                if kind != want {
                    return None;
                }
            }
            let bytes = bytes_of(cur, p);
            let since = unchanged_since[p];
            let unchanged_secs = cur.ts.saturating_sub(since);
            let last_modified = if cur.has_mtime_metadata {
                subtree_last_modified(cur, p)
            } else {
                None
            };
            // Blend verified snapshot history with recorded directory mtime:
            // - If a change was observed within stored history (since > oldest), active at least
            //   as recently as `max(since, last_modified)` (never falsely claims stale).
            // - If unchanged across all stored history (since <= oldest), use `last_modified` when
            //   available so 30-day-old directories aren't capped at 2h of snapshot history.
            let idle_secs = match last_modified {
                Some(mt) if since > oldest => cur.ts.saturating_sub(since.max(mt)),
                Some(mt) => cur.ts.saturating_sub(mt),
                None => unchanged_secs,
            };
            if let Some(min_idle) = opts.older_than_secs {
                if idle_secs < min_idle {
                    return None;
                }
            }
            let (origin, enclosing_repo) = enclosing_origin(cur, p);
            let score = reclaim_score(bytes, idle_secs);
            Some(CandidateItem {
                path: p.to_string(),
                bytes,
                kind,
                origin,
                enclosing_repo,
                unchanged_since: since,
                unchanged_secs,
                last_modified,
                idle_secs,
                score,
            })
        })
        .collect();

    let rank = |c: &CandidateItem| match opts.sort {
        CandidateSort::Size => c.bytes,
        CandidateSort::Age => c.idle_secs,
        CandidateSort::Score => c.score,
    };
    candidates.sort_by(|a, b| rank(b).cmp(&rank(a)).then_with(|| a.path.cmp(&b.path)));

    let total_bytes: u64 = candidates.iter().map(|c| c.bytes).sum();
    let mixed = mixed
        .into_iter()
        .map(|(p, repos)| MixedItem {
            path: p.to_string(),
            bytes: bytes_of(cur, p),
            nested_repos: repos,
        })
        .collect();

    CandidatesReport {
        ts: cur.ts,
        min_bytes: opts.min_bytes,
        history_starts: oldest,
        total_bytes,
        has_git_metadata: cur.has_git_metadata,
        has_mtime_metadata: cur.has_mtime_metadata,
        sort: opts.sort,
        candidates,
        mixed,
        limit: None,
    }
}

impl CandidatesReport {
    pub fn render_json(&self, w: &mut impl Write) -> io::Result<()> {
        let opt_u64 = |v: Option<u64>| v.map_or_else(|| "null".to_string(), |x| x.to_string());
        let opt_str = |v: &Option<String>| {
            v.as_deref()
                .map(json_str)
                .unwrap_or_else(|| "null".to_string())
        };
        let candidates = ranked(&self.candidates, self.limit).unwrap_or(&self.candidates);
        let items: Vec<String> = candidates
            .iter()
            .map(|c| {
                format!(
                    "{{\"path\":{},\"bytes\":{},\"kind\":{},\"origin\":{},\"enclosing_repo\":{},\"unchanged_since\":{},\"unchanged_secs\":{},\"last_modified\":{},\"idle_secs\":{},\"score\":{}}}",
                    json_str(&c.path),
                    c.bytes,
                    json_str(c.kind.as_str()),
                    json_str(c.origin.as_str()),
                    opt_str(&c.enclosing_repo),
                    c.unchanged_since,
                    c.unchanged_secs,
                    opt_u64(c.last_modified),
                    c.idle_secs,
                    c.score
                )
            })
            .collect();
        let mixed_items: Vec<String> = self
            .mixed
            .iter()
            .map(|m| {
                let sample: Vec<String> = m.nested_repos.iter().take(5).map(|r| json_str(r)).collect();
                format!(
                    "{{\"path\":{},\"bytes\":{},\"nested_repo_count\":{},\"nested_repos\":[{}]}}",
                    json_str(&m.path),
                    m.bytes,
                    m.nested_repos.len(),
                    sample.join(",")
                )
            })
            .collect();
        writeln!(
            w,
            concat!(
                "{{\"source\":\"snapshot\",\"ts\":{},\"history_starts\":{},\"total_bytes\":{},\"sort\":{},",
                "\"has_git_metadata\":{},\"has_mtime_metadata\":{},\"total_count\":{},\"omitted_count\":{},",
                "\"candidates\":[{}],\"mixed\":[{}]}}"
            ),
            self.ts,
            self.history_starts,
            self.total_bytes,
            json_str(self.sort.as_str()),
            self.has_git_metadata,
            self.has_mtime_metadata,
            self.candidates.len(),
            self.candidates.len() - candidates.len(),
            items.join(","),
            mixed_items.join(",")
        )
    }

    pub fn render_human(&self, w: &mut impl Write) -> io::Result<()> {
        writeln!(
            w,
            "Snapshot {}. History goes back {}.",
            fmt_ts(self.ts),
            fmt_age(self.ts.saturating_sub(self.history_starts))
        )?;
        writeln!(
            w,
            "Candidates: {} of at least {}, {} in total (sorted by {}).",
            self.candidates.len(),
            human(self.min_bytes),
            human(self.total_bytes),
            self.sort.as_str()
        )?;
        writeln!(
            w,
            "{:>9} {:<5} {:>8} {:<8}  PATH",
            "SIZE", "KIND", "EST. AGE", "ORIGIN"
        )?;
        let candidates = ranked(&self.candidates, self.limit).unwrap_or(&self.candidates);
        for c in candidates {
            let orig = match c.origin {
                CandidateOrigin::Worktree => "worktree",
                CandidateOrigin::Repo => "repo",
                CandidateOrigin::Standalone => "-",
            };
            writeln!(
                w,
                "{:>9} {:<5} {:>8} {:<8}  {}",
                human(c.bytes),
                c.kind.as_str(),
                fmt_age(c.idle_secs),
                orig,
                c.path
            )?;
        }
        print_omissions(w, candidates.len(), self.candidates.len())?;
        if !self.mixed.is_empty() {
            writeln!(w, "Not candidates: these directories contain Git repositories.")?;
            for m in &self.mixed {
                writeln!(
                    w,
                    "{:>9} {:>10}  {}",
                    human(m.bytes),
                    format!("{} repos", m.nested_repos.len()),
                    m.path
                )?;
            }
        }
        if !self.has_git_metadata {
            writeln!(
                w,
                "Note: snapshot predates git-repo metadata; run without --no-scan to check for nested git repos."
            )?;
        }
        if !self.has_mtime_metadata {
            writeln!(
                w,
                "Note: snapshot predates mtime metadata; idle times are bounded by snapshot history until next scan."
            )?;
        }
        writeln!(w, "Size is not savings. Age reflects changes, not use. Activity and ownership are not checked.")
    }
}

pub fn candidates(
    store: &Store,
    cur: &Snapshot,
    opts: &CandidatesOpts,
    json: bool,
    under: Option<&str>,
    limit: Option<usize>,
) {
    let mut rep = compute_candidates_under(store, cur, opts, under);
    rep.limit = limit;
    let mut out = io::stdout().lock();
    let _ = if json { rep.render_json(&mut out) } else { rep.render_human(&mut out) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitoredState {
    Unmonitored,
    Partial,
    Covered,
}

impl MonitoredState {
    pub fn as_str(&self) -> &'static str {
        match self {
            MonitoredState::Unmonitored => "none",
            MonitoredState::Partial => "partial",
            MonitoredState::Covered => "covered",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EstimateMode {
    #[default]
    Off,
    Show,
    Rank,
}

pub const ESTIMATE_NOTE: &str = "Estimates may undercount shared storage. Actual space freed can vary.";

impl EstimateMode {
    pub fn json_fields(self, bytes: Option<u64>) -> String {
        if self == Self::Off { return String::new(); }
        let status = if bytes.is_some() { "estimated" } else { "unknown" };
        let value = bytes.map_or_else(|| "null".to_string(), |b| b.to_string());
        format!(",\"estimated_reclaimable_bytes\":{value},\"reclaimable_status\":\"{status}\"")
    }

    pub fn column(self, bytes: Option<u64>) -> String {
        if self == Self::Off { return String::new(); }
        format!(" {:>17}", bytes.map_or_else(|| "unknown".into(), human))
    }

    pub fn heading(self) -> &'static str {
        if self == Self::Off { "" } else { "  EST. RECLAIMABLE" }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SizeChildrenOpts {
    pub estimate: EstimateMode,
    pub min_bytes: u64,
    pub limit: Option<usize>,
    pub unmonitored_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSizeRow {
    pub estimated_reclaimable_bytes: Option<u64>,
    pub path: String,
    pub bytes: u64,
    pub unmonitored_bytes: u64,
    pub entries: u64,
    pub instant: bool,
    pub is_dir: bool,
    pub monitored: MonitoredState,
}

impl ChildSizeRow {
    pub fn shown_bytes(&self, unmonitored_only: bool) -> u64 {
        if unmonitored_only { self.unmonitored_bytes } else { self.bytes }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeChildrenReport {
    pub estimate: EstimateMode,
    pub measured_at: u64,
    pub dir: String,
    pub unmonitored_only: bool,
    pub min_bytes: u64,
    pub total_bytes: u64,
    pub omitted_count: usize,
    pub omitted_bytes: u64,
    pub entries: Vec<ChildSizeRow>,
    pub errors: Vec<String>,
}

pub fn compute_size_children(
    sys: &dyn System,
    dir: &Path,
    roots: &[String],
    opts: &SizeChildrenOpts,
) -> Res<SizeChildrenReport> {
    let measured_at = sys.now();
    let dir_key = normalize_path_str(&dir.to_string_lossy());
    let parent_dev = match sys.dir_dev(dir) {
        Ok(Some(d)) => d,
        Ok(None) => return Err(format!("{dir_key}: not a directory")),
        Err(e) => return Err(format!("{dir_key}: {e}")),
    };
    let raw_entries = sys.list_entries(dir).map_err(|e| format!("{dir_key}: {e}"))?;

    struct WorkItem {
        path: std::path::PathBuf,
        key: String,
        is_dir: bool,
        file_bytes: u64,
        monitored: MonitoredState,
        nested_roots: Vec<String>,
    }

    let mut work: Vec<WorkItem> = Vec::with_capacity(raw_entries.len());
    for ent in raw_entries {
        if ent.dev != parent_dev {
            continue;
        }
        let key = normalize_path_str(&ent.path.to_string_lossy());
        let covered = roots.iter().any(|r| is_same_or_under(&key, r));
        if covered && opts.unmonitored_only {
            continue;
        }
        let (monitored, nested_roots) = if covered {
            (MonitoredState::Covered, Vec::new())
        } else if ent.is_dir {
            let nested: Vec<String> = roots
                .iter()
                .filter(|r| is_under(r, &key))
                .cloned()
                .collect();
            if nested.is_empty() {
                (MonitoredState::Unmonitored, Vec::new())
            } else {
                (MonitoredState::Partial, nested)
            }
        } else {
            (MonitoredState::Unmonitored, Vec::new())
        };
        work.push(WorkItem {
            path: ent.path,
            key,
            is_dir: ent.is_dir,
            file_bytes: ent.file_bytes,
            monitored,
            nested_roots,
        });
    }

    let results: Mutex<Vec<ChildSizeRow>> = Mutex::new(Vec::with_capacity(work.len()));
    let errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 6))
        .unwrap_or(4)
        .min(work.len().max(1));

    let run_worker = || {
        loop {
            let idx = next.fetch_add(1, Ordering::Relaxed);
            if idx >= work.len() {
                break;
            }
            let item = &work[idx];
            if item.is_dir {
                match sys.query(&item.path) {
                    Ok(st) => {
                        let unmon = match item.monitored {
                            MonitoredState::Covered => 0,
                            MonitoredState::Unmonitored => st.bytes,
                            MonitoredState::Partial => {
                                let mut mon_sum = 0u64;
                                for r in &item.nested_roots {
                                    if let Ok(rs) = sys.query(Path::new(r)) {
                                        mon_sum = mon_sum.saturating_add(rs.bytes);
                                    }
                                }
                                st.bytes.saturating_sub(mon_sum)
                            }
                        };
                        results.lock().unwrap().push(ChildSizeRow {
                            estimated_reclaimable_bytes: None,
                            path: item.key.clone(),
                            bytes: st.bytes,
                            unmonitored_bytes: unmon,
                            entries: st.entries,
                            instant: st.has_record,
                            is_dir: true,
                            monitored: item.monitored,
                        });
                    }
                    Err(e) => {
                        errors.lock().unwrap().push(format!("{}: {e}", item.key));
                    }
                }
            } else {
                let unmon = if item.monitored == MonitoredState::Covered { 0 } else { item.file_bytes };
                results.lock().unwrap().push(ChildSizeRow {
                    estimated_reclaimable_bytes: None,
                    path: item.key.clone(),
                    bytes: item.file_bytes,
                    unmonitored_bytes: unmon,
                    entries: 0,
                    instant: false,
                    is_dir: false,
                    monitored: item.monitored,
                });
            }
        }
    };

    if threads <= 1 {
        run_worker();
    } else {
        std::thread::scope(|s| {
            for _ in 0..(threads - 1) {
                s.spawn(run_worker);
            }
            run_worker();
        });
    }

    let mut rows = results.into_inner().unwrap();
    let mut errs = errors.into_inner().unwrap();
    errs.sort();

    rows.sort_by(|a, b| {
        b.shown_bytes(opts.unmonitored_only)
            .cmp(&a.shown_bytes(opts.unmonitored_only))
            .then_with(|| a.path.cmp(&b.path))
    });

    let total_bytes: u64 = rows
        .iter()
        .map(|r| r.shown_bytes(opts.unmonitored_only))
        .sum();

    let count = rows.len();
    rows.retain(|r| r.shown_bytes(opts.unmonitored_only) >= opts.min_bytes);
    let limit = opts.limit.filter(|&n| n > 0).unwrap_or(rows.len());
    // Only ranking by the estimate needs a deep walk of rows beyond the limit.
    if opts.estimate != EstimateMode::Rank {
        rows.truncate(limit);
    }
    if opts.estimate != EstimateMode::Off {
        for row in &mut rows {
            let excluded: Vec<_> = roots.iter()
                .filter(|root| opts.unmonitored_only && is_under(root, &row.path))
                .map(std::path::PathBuf::from).collect();
            match sys.estimate(Path::new(&row.path), &excluded) {
                Ok(n) => row.estimated_reclaimable_bytes = Some(n),
                Err(e) => errs.push(format!("{}: reclaimable estimate unavailable: {e}", row.path)),
            }
        }
        if opts.estimate == EstimateMode::Rank {
            rows.sort_by(|a, b| b.estimated_reclaimable_bytes.cmp(&a.estimated_reclaimable_bytes)
                .then_with(|| a.path.cmp(&b.path)));
            rows.truncate(limit);
        }
    }
    let omitted_count = count - rows.len();
    let omitted_bytes = total_bytes - rows.iter().map(|r| r.shown_bytes(opts.unmonitored_only)).sum::<u64>();

    Ok(SizeChildrenReport {
        estimate: opts.estimate,
        measured_at,
        dir: dir_key,
        unmonitored_only: opts.unmonitored_only,
        min_bytes: opts.min_bytes,
        total_bytes,
        omitted_count,
        omitted_bytes,
        entries: rows,
        errors: errs,
    })
}

impl SizeChildrenReport {
    pub fn render_json(&self, w: &mut impl Write) -> io::Result<()> {
        let items: Vec<String> = self
            .entries
            .iter()
            .map(|r| {
                format!(
                    "{{\"path\":{},\"bytes\":{},\"unmonitored_bytes\":{},\"entries\":{},\"instant\":{},\"is_dir\":{},\"monitored\":{}{}}}",
                    json_str(&r.path),
                    r.bytes,
                    r.unmonitored_bytes,
                    r.entries,
                    r.instant,
                    r.is_dir,
                    json_str(r.monitored.as_str()),
                    self.estimate.json_fields(r.estimated_reclaimable_bytes)
                )
            })
            .collect();
        let errs: Vec<String> = self.errors.iter().map(|e| json_str(e)).collect();
        writeln!(
            w,
            "{{\"source\":\"live\",\"measured_at\":{},\"path\":{},\"unmonitored_only\":{},\"min_bytes\":{},\"total_bytes\":{},\"omitted_count\":{},\"omitted_bytes\":{},\"entries\":[{}],\"errors\":[{}]}}",
            self.measured_at,
            json_str(&self.dir),
            self.unmonitored_only,
            self.min_bytes,
            self.total_bytes,
            self.omitted_count,
            self.omitted_bytes,
            items.join(","),
            errs.join(",")
        )
    }

    pub fn render_kb(&self, w: &mut impl Write) -> io::Result<()> {
        for r in &self.entries {
            let b = r.shown_bytes(self.unmonitored_only);
            writeln!(w, "{}\t{}", b.div_ceil(1024), r.path)?;
        }
        Ok(())
    }

    pub fn render_human(&self, w: &mut impl Write) -> io::Result<()> {
        writeln!(w, "Live sizes as of {}", fmt_ts(self.measured_at))?;
        let hdr = if self.unmonitored_only { "UNMON" } else { "SIZE" };
        writeln!(
            w,
            "{:>9}{} {:>9}  PATH   (* = instant size record)",
            hdr, self.estimate.heading(), "ENTRIES"
        )?;
        for r in &self.entries {
            let shown = r.shown_bytes(self.unmonitored_only);
            let star = if r.instant { " *" } else { "" };
            let tag = match (self.unmonitored_only, r.monitored) {
                (false, MonitoredState::Covered) => "  [monitored]".to_string(),
                (false, MonitoredState::Partial) => {
                    format!("  [partial: {} unmonitored]", human(r.unmonitored_bytes))
                }
                (true, MonitoredState::Partial) => {
                    format!("  [partial: of {} total]", human(r.bytes))
                }
                _ => String::new(),
            };
            writeln!(
                w,
                "{:>9}{} {:>9}  {}{}{}",
                human(shown),
                self.estimate.column(r.estimated_reclaimable_bytes),
                r.entries,
                r.path,
                star,
                tag
            )?;
        }
        if self.omitted_count > 0 {
            writeln!(
                w,
                "  ... and {} omitted entries ({} total)",
                self.omitted_count,
                human(self.omitted_bytes)
            )?;
        }
        writeln!(
            w,
            "Sum of entries{}: {} across {} (hard links may repeat)",
            if self.unmonitored_only { " (unmonitored)" } else { "" },
            human(self.total_bytes),
            self.dir
        )?;
        if self.estimate != EstimateMode::Off {
            writeln!(w, "{ESTIMATE_NOTE}")?;
        }
        Ok(())
    }
}
