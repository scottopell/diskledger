use crate::kstat;
use crate::report::{self, CandidateKind, CandidateSort, CandidatesOpts, EstimateMode};
use crate::scan::{self, ScanOpts, ScanReport};
use crate::store::{self, Config, Snapshot, Store};
use crate::sys::{RealSystem, System};
use crate::util::{fmt_age, fmt_ts, human, json_str, normalize_path_str, now, parse_duration, parse_size, Res};
use std::io;
use std::path::PathBuf;

pub const HELP: &str = "\
diskledger: what grew, what shrank, and what could be freed (macOS / APFS)

USAGE
  diskledger init <dir>...          Create the config with these monitored directories
  diskledger root list|add|remove [dir...]
                                    List, add, or remove monitored directories in the config
  diskledger scan [--dry-run] [--full]
                                    Record sizes and flag large directories for instant
                                    kernel totals. This is what the periodic job runs.
                                    --dry-run lists what would be flagged and flags nothing.
                                    --full re-examines every directory; use it after
                                    changing flag_min_entries in the config.
  diskledger diff [--since X]       Show what changed. X is a checkpoint name, an age
                                    (90m, 2h, 3d) or a snapshot timestamp. Default: the
                                    'checkin' checkpoint, else the previous snapshot.
  diskledger checkin                Mark now as the baseline for the next plain 'diff'
  diskledger checkpoint <name>      Save a named baseline
  diskledger size [-c] [-u] [--reclaimable] <path>...
                                    Size of any path right now, like 'du -s'. Instant for
                                    flagged directories; otherwise the kernel walks it.
                                    -c, --children lists immediate children sorted largest-first
                                    (including dotfiles) and marks monitored roots.
                                    -u, --unmonitored (with -c) skips monitored folders and
                                    subtracts monitored subtrees from partial parents.
                                    --reclaimable walks files to estimate space freed per row.
                                    --sort reclaimable enables estimates and measures every
                                    eligible row before --limit. Unknown estimates sort last.
                                    -k prints 'KiB<TAB>path', the same as 'du -sk'.
  diskledger top [dir]              Largest directories in the latest snapshot
  diskledger candidates [dir]       Build, dependency and cache matches under dir or all roots.
                                    Filter with --kind build|deps|cache, --older-than DUR;
                                    rank with --sort size|age|score.
  diskledger status                 Free space, roots, snapshots, checkpoints
  diskledger doctor                 Verify the private APFS fsctl ABI against apfs.util -S
  diskledger agent install|uninstall|print [--interval SECS]
                                    Run 'scan' periodically via launchd (default 900s)
  diskledger --version

OPTIONS
  --json            Machine-readable output (diff, size, top, candidates, status, root, doctor)
  --min SIZE        Smallest size or change to show, e.g. 100M, 2G
  --limit N         Ranked rows in diff, top, candidates or size -c (0 = unlimited)
  --depth N         Levels to show in 'top' (default 4)
  --no-scan         Use the latest stored snapshot; use absolute paths for scopes
  --max-age DUR     Reuse the latest snapshot if newer than DUR (e.g. 60s, 5m)
  -v, --verbose     Print each directory as it is flagged

Only 'scan' flags directories. Flagging cannot be undone and walks the directory once.
State lives in $DISKLEDGER_HOME (default ~/.diskledger).";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootAction {
    List { json: bool },
    Add { dirs: Vec<String> },
    Remove { dirs: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAction {
    Install { interval: u64 },
    Uninstall,
    Print { interval: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanPolicy {
    /// Always run a fresh read-only scan.
    Fresh,
    /// Never touch the disk; use the latest stored snapshot.
    NoScan,
    /// Reuse the latest stored snapshot if `now - latest.ts <= max_age_secs`, else scan.
    MaxAge(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Init { dirs: Vec<String>, force: bool },
    Scan { dry_run: bool, full: bool, verbose: bool },
    Diff { since: Option<String>, min: u64, policy: ScanPolicy, limit: Option<usize>, json: bool },
    Checkin { policy: ScanPolicy },
    Checkpoint { name: String, policy: ScanPolicy },
    Size {
        paths: Vec<String>,
        estimate: EstimateMode,
        children: bool,
        unmonitored: bool,
        min: u64,
        limit: Option<usize>,
        kb: bool,
        json: bool,
    },
    Top { under: Option<String>, min: u64, depth: usize, policy: ScanPolicy, limit: Option<usize>, json: bool },
    Candidates {
        under: Option<String>,
        limit: Option<usize>,
        min: u64,
        kind: Option<CandidateKind>,
        older_than: Option<u64>,
        sort: CandidateSort,
        policy: ScanPolicy,
        json: bool,
    },
    Status { json: bool },
    Doctor { json: bool },
    Root { action: RootAction },
    Agent { action: AgentAction },
}

/// Tokenize flags and positionals for one subcommand, honoring `--` and `--opt=val`.
struct RawTokens {
    pos: Vec<String>,
    opts: Vec<(String, Option<String>)>,
    help: bool,
}

fn tokenize(raw: &[String], valued: &[&str]) -> Res<RawTokens> {
    let mut out = RawTokens { pos: Vec::new(), opts: Vec::new(), help: false };
    let mut i = 0;
    let mut only_pos = false;
    while i < raw.len() {
        let arg = &raw[i];
        i += 1;
        if only_pos {
            out.pos.push(arg.clone());
            continue;
        }
        if arg == "--" {
            only_pos = true;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            out.help = true;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            if let Some((name, val)) = rest.split_once('=') {
                out.opts.push((format!("--{name}"), Some(val.to_string())));
            } else if valued.contains(&arg.as_str()) {
                let val = raw.get(i).ok_or_else(|| format!("{arg} needs a value"))?;
                i += 1;
                out.opts.push((arg.clone(), Some(val.clone())));
            } else {
                out.opts.push((arg.clone(), None));
            }
        } else if arg.starts_with('-') && arg.len() > 1 {
            out.opts.push((arg.clone(), None));
        } else {
            out.pos.push(arg.clone());
        }
    }
    Ok(out)
}

fn require_no_val(opt: &str, val: Option<String>) -> Res<()> {
    if val.is_some() {
        Err(format!("{opt} does not take a value"))
    } else {
        Ok(())
    }
}

fn require_val(opt: &str, val: Option<String>) -> Res<String> {
    val.ok_or_else(|| format!("{opt} needs a value"))
}

fn reject_extra_pos(cmd: &str, pos: &[String], max: usize) -> Res<()> {
    if pos.len() > max {
        Err(format!("unexpected argument '{}' for '{cmd}'", pos[max]))
    } else {
        Ok(())
    }
}

fn finish_policy(no_scan: bool, max_age: Option<u64>) -> Res<ScanPolicy> {
    match (no_scan, max_age) {
        (true, Some(_)) => Err("--no-scan and --max-age cannot be combined".into()),
        (true, None) => Ok(ScanPolicy::NoScan),
        (false, Some(secs)) => Ok(ScanPolicy::MaxAge(secs)),
        (false, None) => Ok(ScanPolicy::Fresh),
    }
}

fn parse_limit(val: Option<String>) -> Res<Option<usize>> {
    let n = require_val("--limit", val)?.parse::<usize>()
        .map_err(|_| "--limit needs a non-negative integer".to_string())?;
    Ok((n != 0).then_some(n))
}

fn parse_max_age(val: &str) -> Res<u64> {
    parse_duration(val)
        .ok_or_else(|| format!("bad --max-age '{val}' (use e.g. 60s, 5m, 1h)"))
}

pub fn parse_args(raw: &[String]) -> Res<Command> {
    let Some(first) = raw.first() else {
        return Ok(Command::Help);
    };
    if first == "help" || first == "--help" || first == "-h" {
        return Ok(Command::Help);
    }
    if first == "version" || first == "--version" || first == "-V" {
        return Ok(Command::Version);
    }
    let cmd = first.as_str();
    let rest = &raw[1..];

    match cmd {
        "init" => {
            let t = tokenize(rest, &[])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut force = false;
            for (k, v) in t.opts {
                match k.as_str() {
                    "--force" => {
                        require_no_val(&k, v)?;
                        force = true;
                    }
                    _ => return Err(format!("unknown option '{k}' for 'init'")),
                }
            }
            if t.pos.is_empty() {
                return Err("usage: diskledger init [--force] <dir>...".into());
            }
            Ok(Command::Init { dirs: t.pos, force })
        }
        "scan" => {
            let t = tokenize(rest, &[])?;
            if t.help {
                return Ok(Command::Help);
            }
            let (mut dry_run, mut full, mut verbose) = (false, false, false);
            for (k, v) in t.opts {
                match k.as_str() {
                    "--dry-run" => {
                        require_no_val(&k, v)?;
                        dry_run = true;
                    }
                    "--full" => {
                        require_no_val(&k, v)?;
                        full = true;
                    }
                    "-v" | "--verbose" => {
                        require_no_val(&k, v)?;
                        verbose = true;
                    }
                    _ => return Err(format!("unknown option '{k}' for 'scan'")),
                }
            }
            reject_extra_pos("scan", &t.pos, 0)?;
            Ok(Command::Scan { dry_run, full, verbose })
        }
        "diff" => {
            let t = tokenize(rest, &["--limit", "--since", "--min", "--max-age"])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut since = None;
            let mut min = 100u64 << 20;
            let mut limit = None;
            let mut max_age = None;
            let (mut no_scan, mut json) = (false, false);
            for (k, v) in t.opts {
                match k.as_str() {
                    "--since" => since = Some(require_val(&k, v)?),
                    "--limit" => limit = parse_limit(v)?,
                    "--min" => min = parse_size(&require_val(&k, v)?)?,
                    "--max-age" => max_age = Some(parse_max_age(&require_val(&k, v)?)?),
                    "--no-scan" => {
                        require_no_val(&k, v)?;
                        no_scan = true;
                    }
                    "--json" => {
                        require_no_val(&k, v)?;
                        json = true;
                    }
                    _ => return Err(format!("unknown option '{k}' for 'diff'")),
                }
            }
            reject_extra_pos("diff", &t.pos, 0)?;
            let policy = finish_policy(no_scan, max_age)?;
            Ok(Command::Diff { since, min, policy, limit, json })
        }
        "checkin" => {
            let t = tokenize(rest, &["--max-age"])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut no_scan = false;
            let mut max_age = None;
            for (k, v) in t.opts {
                match k.as_str() {
                    "--no-scan" => {
                        require_no_val(&k, v)?;
                        no_scan = true;
                    }
                    "--max-age" => max_age = Some(parse_max_age(&require_val(&k, v)?)?),
                    _ => return Err(format!("unknown option '{k}' for 'checkin'")),
                }
            }
            reject_extra_pos("checkin", &t.pos, 0)?;
            let policy = finish_policy(no_scan, max_age)?;
            Ok(Command::Checkin { policy })
        }
        "checkpoint" => {
            let t = tokenize(rest, &["--max-age"])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut no_scan = false;
            let mut max_age = None;
            for (k, v) in t.opts {
                match k.as_str() {
                    "--no-scan" => {
                        require_no_val(&k, v)?;
                        no_scan = true;
                    }
                    "--max-age" => max_age = Some(parse_max_age(&require_val(&k, v)?)?),
                    _ => return Err(format!("unknown option '{k}' for 'checkpoint'")),
                }
            }
            reject_extra_pos("checkpoint", &t.pos, 1)?;
            let name = t.pos.into_iter().next().ok_or("usage: diskledger checkpoint <name>")?;
            let policy = finish_policy(no_scan, max_age)?;
            Ok(Command::Checkpoint { name, policy })
        }
        "size" => {
            let t = tokenize(rest, &["--min", "--limit", "--sort"])?;
            let mut estimate = EstimateMode::Off;
            if t.help {
                return Ok(Command::Help);
            }
            let (mut kb, mut json, mut children, mut unmonitored) = (false, false, false, false);
            let mut min: Option<u64> = None;
            let mut limit: Option<usize> = None;
            for (k, v) in t.opts {
                match k.as_str() {
                    "--reclaimable" => {
                        require_no_val(&k, v)?;
                        if estimate == EstimateMode::Off { estimate = EstimateMode::Show; }
                    }
                    "--sort" => {
                        if require_val(&k, v)? != "reclaimable" {
                            return Err("size supports --sort reclaimable".into());
                        }
                        estimate = EstimateMode::Rank;
                    }
                    "-k" | "--kb" => {
                        require_no_val(&k, v)?;
                        kb = true;
                    }
                    "--json" => {
                        require_no_val(&k, v)?;
                        json = true;
                    }
                    "-c" | "--children" => {
                        require_no_val(&k, v)?;
                        children = true;
                    }
                    "-u" | "--unmonitored" => {
                        require_no_val(&k, v)?;
                        unmonitored = true;
                    }
                    "--min" => min = Some(parse_size(&require_val(&k, v)?)?),
                    "--limit" => limit = parse_limit(v)?,
                    _ => return Err(format!("unknown option '{k}' for 'size'")),
                }
            }
            if kb && estimate != EstimateMode::Off {
                return Err("-k cannot be combined with reclaimable estimates".into());
            }
            if !children && (unmonitored || min.is_some() || limit.is_some()) {
                return Err("--unmonitored, --min, and --limit require --children (-c)".into());
            }
            if t.pos.is_empty() {
                return Err("usage: diskledger size [-c] [-u] [-k] [--json] <path>...".into());
            }
            if children && t.pos.len() > 1 {
                return Err("usage: diskledger size -c [-u] [--min SIZE] [--limit N] <dir>".into());
            }
            Ok(Command::Size {
                estimate,
                paths: t.pos,
                children,
                unmonitored,
                min: min.unwrap_or(0),
                limit,
                kb,
                json,
            })
        }
        "top" => {
            let t = tokenize(rest, &["--limit", "--min", "--depth", "--max-age"])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut min = 1u64 << 30;
            let mut depth = 4usize;
            let mut limit = None;
            let mut max_age = None;
            let (mut no_scan, mut json) = (false, false);
            for (k, v) in t.opts {
                match k.as_str() {
                    "--limit" => limit = parse_limit(v)?,
                    "--min" => min = parse_size(&require_val(&k, v)?)?,
                    "--depth" => {
                        let s = require_val(&k, v)?;
                        depth = s.parse().map_err(|_| "--depth needs a non-negative integer".to_string())?;
                    }
                    "--max-age" => max_age = Some(parse_max_age(&require_val(&k, v)?)?),
                    "--no-scan" => {
                        require_no_val(&k, v)?;
                        no_scan = true;
                    }
                    "--json" => {
                        require_no_val(&k, v)?;
                        json = true;
                    }
                    _ => return Err(format!("unknown option '{k}' for 'top'")),
                }
            }
            reject_extra_pos("top", &t.pos, 1)?;
            let policy = finish_policy(no_scan, max_age)?;
            Ok(Command::Top { under: t.pos.into_iter().next(), min, depth, policy, limit, json })
        }
        "candidates" => {
            let t = tokenize(rest, &["--limit", "--min", "--max-age", "--kind", "--older-than", "--sort"])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut min = 500u64 << 20;
            let mut limit = None;
            let mut max_age = None;
            let mut kind = None;
            let mut older_than = None;
            let mut sort = CandidateSort::Size;
            let (mut no_scan, mut json) = (false, false);
            for (k, v) in t.opts {
                match k.as_str() {
                    "--limit" => limit = parse_limit(v)?,
                    "--min" => min = parse_size(&require_val(&k, v)?)?,
                    "--max-age" => max_age = Some(parse_max_age(&require_val(&k, v)?)?),
                    "--kind" => kind = Some(CandidateKind::parse(&require_val(&k, v)?)?),
                    "--older-than" => {
                        let s = require_val(&k, v)?;
                        older_than = Some(
                            parse_duration(&s)
                                .ok_or_else(|| format!("bad --older-than '{s}' (use e.g. 24h, 7d)"))?,
                        );
                    }
                    "--sort" => sort = CandidateSort::parse(&require_val(&k, v)?)?,
                    "--no-scan" => {
                        require_no_val(&k, v)?;
                        no_scan = true;
                    }
                    "--json" => {
                        require_no_val(&k, v)?;
                        json = true;
                    }
                    _ => return Err(format!("unknown option '{k}' for 'candidates'")),
                }
            }
            reject_extra_pos("candidates", &t.pos, 1)?;
            let policy = finish_policy(no_scan, max_age)?;
            Ok(Command::Candidates { under: t.pos.into_iter().next(), min, kind, older_than, sort, policy, limit, json })
        }
        "status" => {
            let t = tokenize(rest, &[])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut json = false;
            for (k, v) in t.opts {
                match k.as_str() {
                    "--json" => {
                        require_no_val(&k, v)?;
                        json = true;
                    }
                    _ => return Err(format!("unknown option '{k}' for 'status'")),
                }
            }
            reject_extra_pos("status", &t.pos, 0)?;
            Ok(Command::Status { json })
        }
        "doctor" => {
            let t = tokenize(rest, &[])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut json = false;
            for (k, v) in t.opts {
                match k.as_str() {
                    "--json" => {
                        require_no_val(&k, v)?;
                        json = true;
                    }
                    _ => return Err(format!("unknown option '{k}' for 'doctor'")),
                }
            }
            reject_extra_pos("doctor", &t.pos, 0)?;
            Ok(Command::Doctor { json })
        }
        "root" => {
            let t = tokenize(rest, &[])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut json = false;
            for (k, v) in t.opts {
                match k.as_str() {
                    "--json" => {
                        require_no_val(&k, v)?;
                        json = true;
                    }
                    _ => return Err(format!("unknown option '{k}' for 'root'")),
                }
            }
            let mut pos = t.pos.into_iter();
            let action_str = pos.next().unwrap_or_default();
            let dirs: Vec<String> = pos.collect();
            let action = match action_str.as_str() {
                "list" => {
                    if !dirs.is_empty() {
                        return Err(format!("unexpected argument '{}' for 'root list'", dirs[0]));
                    }
                    RootAction::List { json }
                }
                "add" => {
                    if json {
                        return Err("--json is only valid for 'root list'".into());
                    }
                    if dirs.is_empty() {
                        return Err("usage: diskledger root add <dir>...".into());
                    }
                    RootAction::Add { dirs }
                }
                "remove" => {
                    if json {
                        return Err("--json is only valid for 'root list'".into());
                    }
                    if dirs.is_empty() {
                        return Err("usage: diskledger root remove <dir>...".into());
                    }
                    RootAction::Remove { dirs }
                }
                _ => return Err("usage: diskledger root list|add|remove [dir...]".into()),
            };
            Ok(Command::Root { action })
        }
        "agent" => {
            let t = tokenize(rest, &["--interval"])?;
            if t.help {
                return Ok(Command::Help);
            }
            let mut interval: Option<u64> = None;
            for (k, v) in t.opts {
                match k.as_str() {
                    "--interval" => {
                        let s = require_val(&k, v)?;
                        let secs: u64 = s.parse().map_err(|_| "--interval needs seconds".to_string())?;
                        if secs < 60 {
                            return Err("--interval must be at least 60 seconds".into());
                        }
                        interval = Some(secs);
                    }
                    _ => return Err(format!("unknown option '{k}' for 'agent'")),
                }
            }
            reject_extra_pos("agent", &t.pos, 1)?;
            let action_str = t.pos.first().map(|s| s.as_str()).unwrap_or("");
            let action = match action_str {
                "install" => AgentAction::Install { interval: interval.unwrap_or(900) },
                "print" => AgentAction::Print { interval: interval.unwrap_or(900) },
                "uninstall" => {
                    if interval.is_some() {
                        return Err("--interval is not valid for 'agent uninstall'".into());
                    }
                    AgentAction::Uninstall
                }
                _ => return Err("usage: diskledger agent install|uninstall|print [--interval SECS]".into()),
            };
            Ok(Command::Agent { action })
        }
        other => Err(format!("unknown command '{other}'. Try: diskledger help")),
    }
}

pub fn main() {
    // Restore default SIGPIPE handling so piping output (e.g. `diskledger status | head -n 1`)
    // exits cleanly instead of panicking with "Broken pipe".
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&raw) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("diskledger: {e}");
            1
        }
    };
    std::process::exit(code);
}

pub fn run(raw: &[String]) -> Res<()> {
    let cmd = parse_args(raw)?;
    match cmd {
        Command::Help => {
            println!("{HELP}");
            return Ok(());
        }
        Command::Version => {
            println!("diskledger {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Command::Size { paths, children, unmonitored, min, limit, estimate, kb, json } => {
            if children {
                // An absent config means no exclusions. A broken config must not
                // silently turn a request for unmonitored space into a full walk.
                let cfg = if unmonitored {
                    let store = Store::open()?;
                    match store.config_path().symlink_metadata() {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Config::default(),
                        _ => store.config()?,
                    }
                } else {
                    Store::open().and_then(|s| s.config()).unwrap_or_default()
                };
                let roots: Vec<_> = cfg.roots.iter().map(|r| r.to_string_lossy().into_owned()).collect();
                let path = std::path::Path::new(&paths[0]);
                if estimate != EstimateMode::Off && path.components().as_path().is_symlink() {
                    return Err("size -c cannot estimate through a symlink; specify its target directly".into());
                }
                let dir = store::canonical(path)?;
                let opts = report::SizeChildrenOpts {
                    estimate,
                    min_bytes: min,
                    limit,
                    unmonitored_only: unmonitored,
                };
                let rep = report::compute_size_children(&RealSystem, &dir, &roots, &opts)?;
                let mut out = io::stdout().lock();
                let _ = if json {
                    rep.render_json(&mut out)
                } else if kb {
                    rep.render_kb(&mut out)
                } else {
                    rep.render_human(&mut out)
                };
                for e in &rep.errors {
                    eprintln!("diskledger: {e}");
                }
                return Ok(());
            }
            return cmd_size(&paths, estimate, kb, json);
        }
        _ => {}
    }

    let store = Store::open()?;
    let sys = RealSystem;
    match cmd {
        Command::Init { dirs, force } => cmd_init(&store, &dirs, force),
        Command::Scan { dry_run, full, verbose } => cmd_scan(&sys, &store, dry_run, full, verbose),
        Command::Diff { since, min, policy, limit, json } => {
            let cur = current_with(&sys, &store, policy, json)?;
            let base = resolve_since_at(&store, since.as_deref(), cur.ts, sys.now())?;
            report::diff(&base, &cur, min, json, limit);
            Ok(())
        }
        Command::Checkin { policy } => cmd_checkpoint(&sys, &store, policy, "checkin"),
        Command::Checkpoint { name, policy } => cmd_checkpoint(&sys, &store, policy, &name),
        Command::Top { under, min, depth, policy, limit, json } => {
            let cur = current_with(&sys, &store, policy, json)?;
            let under = report_scope(under, policy, &cur, false)?;
            report::top(&cur, min, depth, under.as_deref(), sys.now(), json, limit);
            Ok(())
        }
        Command::Candidates { under, limit, min, kind, older_than, sort, policy, json } => {
            let cur = current_with(&sys, &store, policy, json)?;
            let under = report_scope(under, policy, &cur, true)?;
            let ignore = store.config().map(|cfg| cfg.ignore_candidates.into_iter()
                .map(|p| p.to_string_lossy().into_owned()).collect()).unwrap_or_default();
            let opts = CandidatesOpts { min_bytes: min, kind, older_than_secs: older_than, sort, ignore };
            report::candidates(&store, &cur, &opts, json, under.as_deref(), limit);
            Ok(())
        }
        Command::Status { json } => cmd_status(&store, json),
        Command::Doctor { json } => cmd_doctor(&store, json),
        Command::Root { action } => cmd_root(&sys, &store, action),
        Command::Agent { action } => cmd_agent(&store, action),
        Command::Help | Command::Version | Command::Size { .. } => unreachable!(),
    }
}

fn cmd_init(store: &Store, dirs: &[String], force: bool) -> Res<()> {
    if store.config_path().exists() && !force {
        return Err(format!(
            "{} already exists. Edit it, or pass --force to replace it.",
            store.config_path().display()
        ));
    }
    let mut cfg = Config::default();
    for p in dirs {
        let c = store::canonical(&PathBuf::from(p))?;
        if !c.is_dir() {
            return Err(format!("{}: not a directory", c.display()));
        }
        // Fail early on volumes that do not support the call.
        kstat::query(&c).map_err(|e| {
            format!("{}: kernel dir-stats unavailable ({e}). Is this an APFS volume?", c.display())
        })?;
        cfg.roots.push(c);
    }
    cfg.validate()?;
    store.write_config(&cfg)?;
    println!("Wrote {}", store.config_path().display());
    println!("Nothing has been flagged yet. Preview with: diskledger scan --dry-run");
    Ok(())
}

/// Scan using `sys`, store the snapshot, prune old snapshots, and return the report.
/// A failed save is reported and ignored so read commands still work on a full disk.
pub fn fresh_scan_with(
    sys: &dyn System,
    store: &Store,
    cfg: &Config,
    flag: bool,
    verbose: bool,
    full: bool,
) -> Res<ScanReport> {
    // Flagging scans are exclusive; read-only scans may overlap.
    let _lock = if flag { Some(store.lock()?) } else { None };
    let prev = store.latest();
    // A full scan ignores the previous snapshot, so every directory is re-examined.
    let reuse_from = if full { None } else { prev.as_ref() };
    let mut rep = scan::run(sys, cfg, reuse_from, &ScanOpts { flag, verbose });
    // Keep timestamps strictly increasing so every snapshot has its own file.
    if let Some(p) = &prev {
        if rep.snapshot.ts <= p.ts {
            rep.snapshot.ts = p.ts + 1;
        }
    }
    if let Err(e) = store.save(&rep.snapshot) {
        eprintln!("diskledger: warning: {e} (results below are still valid)");
    }
    store.prune_at(cfg.keep_snapshots, rep.snapshot.ts);
    Ok(rep)
}

fn cmd_scan(sys: &dyn System, store: &Store, dry: bool, full: bool, verbose: bool) -> Res<()> {
    let cfg = store.config()?;
    let rep = fresh_scan_with(sys, store, &cfg, !dry, verbose, full)?;
    println!("{}", rep.summary());
    if dry {
        println!("Would flag {} directories:", rep.would_flag.len());
        for p in &rep.would_flag {
            let r = rep.snapshot.rows.get(p);
            println!(
                "  {:>9} {:>9} entries  {}",
                r.map_or("?".into(), |r| human(r.bytes)),
                r.map_or(0, |r| r.entries),
                p
            );
        }
    } else {
        for p in &rep.flagged_new {
            println!("  flagged {p}");
        }
    }
    for e in rep.errors.iter().take(20) {
        eprintln!("  error: {e}");
    }
    if rep.errors.len() > 20 {
        eprintln!("  ... and {} more errors", rep.errors.len() - 20);
    }
    if !dry {
        store.write_last_scan(&format!("{} {}\n", fmt_ts(rep.snapshot.ts), rep.summary()));
    }
    Ok(())
}

/// The snapshot to report on according to `policy`: `--no-scan` always uses the latest
/// stored snapshot, `--max-age` reuses it when fresh enough, else runs a fresh read-only scan.
pub fn current_with(
    sys: &dyn System,
    store: &Store,
    policy: ScanPolicy,
    json: bool,
) -> Res<Snapshot> {
    match policy {
        ScanPolicy::NoScan => {
            return store.latest().ok_or_else(|| "no snapshots yet. Run: diskledger scan".to_string());
        }
        ScanPolicy::MaxAge(max_age) => {
            if let Some(latest) = store.latest() {
                let age = sys.now().saturating_sub(latest.ts);
                if age <= max_age {
                    if !json {
                        eprintln!("reusing snapshot from {} ago (within --max-age)", fmt_age(age));
                    }
                    return Ok(latest);
                }
            }
        }
        ScanPolicy::Fresh => {}
    }
    let cfg = store.config()?;
    let rep = fresh_scan_with(sys, store, &cfg, false, false, false)?;
    if !json {
        eprintln!("scan: {}", rep.summary());
    }
    Ok(rep.snapshot)
}

pub fn resolve_since_at(store: &Store, since: Option<&str>, cur_ts: u64, now_ts: u64) -> Res<Snapshot> {
    let all = store.list();
    let before: Vec<u64> = all.iter().copied().filter(|t| *t < cur_ts).collect();
    let ts = match since {
        None => match store.checkpoint("checkin") {
            Some(ts) => ts,
            None => *before.last().ok_or(
                "no earlier snapshot to compare with. Run 'diskledger checkin' now and 'diskledger diff' later.",
            )?,
        },
        Some(s) => {
            if let Some(ts) = store.checkpoint(s) {
                ts
            } else if let Some(d) = parse_duration(s) {
                let want = now_ts.saturating_sub(d);
                // Newest snapshot at least that old, else the oldest we have.
                *before
                    .iter()
                    .rev()
                    .find(|t| **t <= want)
                    .or(before.first())
                    .ok_or("no earlier snapshot to compare with")?
            } else if let Ok(ts) = s.parse::<u64>() {
                ts
            } else {
                return Err(format!("'{s}' is not a checkpoint name, an age like 2h, or a snapshot timestamp"));
            }
        }
    };
    store.load(ts)
}

fn cmd_checkpoint(sys: &dyn System, store: &Store, policy: ScanPolicy, name: &str) -> Res<()> {
    let cur = current_with(sys, store, policy, false)?;
    if !store.list().contains(&cur.ts) {
        return Err("could not store the snapshot, so no checkpoint was saved".into());
    }
    store.set_checkpoint(name, cur.ts)?;
    println!("Checkpoint '{name}' set at {} (free space {})", fmt_ts(cur.ts), human(cur.free));
    Ok(())
}

fn report_scope(
    under: Option<String>, policy: ScanPolicy, cur: &Snapshot, allow_ancestor: bool,
) -> Res<Option<String>> {
    let Some(path) = under else { return Ok(None) };
    let scope = if policy == ScanPolicy::NoScan {
        if !std::path::Path::new(&path).is_absolute() {
            return Err("--no-scan requires an absolute snapshot path".into());
        }
        normalize_path_str(&path)
    } else {
        store::canonical(&PathBuf::from(path))?.to_string_lossy().into_owned()
    };
    if !cur.rows.contains_key(&scope) && !(allow_ancestor && cur.subtree(&scope).next().is_some()) {
        return Err(format!("{scope} is not in the snapshot. Use an absolute recorded path or try: diskledger size {scope}"));
    }
    Ok(Some(scope))
}

fn cmd_status(store: &Store, json: bool) -> Res<()> {
    let cfg = store.config()?;
    let measured_at = now();
    let vi = kstat::volume_info(&cfg.roots[0]).map_err(|e| e.to_string())?;
    let snaps = store.list();
    let latest = store.latest();
    let flagged = latest.as_ref().map_or(0, |s| s.rows.values().filter(|r| r.flagged).count());
    let cps = store.checkpoints();
    let other_vols = vi.other_volumes_used();
    if json {
        let roots: Vec<String> = cfg
            .roots
            .iter()
            .map(|r| {
                let k = r.to_string_lossy();
                let row = latest.as_ref().and_then(|s| s.rows.get(k.as_ref()));
                format!(
                    "{{\"path\":{},\"bytes\":{},\"flagged\":{},\"recorded\":{}}}",
                    json_str(&k),
                    row.map_or(0, |r| r.bytes),
                    row.is_some_and(|r| r.flagged),
                    row.is_some()
                )
            })
            .collect();
        let cpj: Vec<String> = cps.iter().map(|(n, ts)| format!("{{\"name\":{},\"ts\":{}}}", json_str(n), ts)).collect();
        let apfs_snaps: Vec<String> = vi.snapshots.iter().map(|s| json_str(s)).collect();
        let opt_u64 = |v: Option<u64>| v.map_or_else(|| "null".to_string(), |x| x.to_string());
        println!(
            "{{\"free_source\":\"live\",\"measured_at\":{measured_at},\"roots_source\":\"snapshot\",\"free\":{},\"total\":{},\"purgeable\":{},\"volume_used\":{},\"other_volumes_used\":{},\"apfs_snapshots\":[{}],\"snapshots\":{},\"latest_ts\":{},\"flagged_dirs\":{},\"roots\":[{}],\"checkpoints\":[{}]}}",
            vi.free,
            vi.total,
            opt_u64(vi.purgeable),
            opt_u64(vi.volume_used),
            opt_u64(other_vols),
            apfs_snaps.join(","),
            snaps.len(),
            latest.as_ref().map_or(0, |s| s.ts),
            flagged,
            roots.join(","),
            cpj.join(",")
        );
        return Ok(());
    }
    let mut extra = Vec::new();
    if let Some(p) = vi.purgeable {
        if p > 0 {
            extra.push(format!("+{} purgeable", human(p)));
        }
    }
    if let Some(ov) = other_vols {
        if ov > 0 {
            extra.push(format!("{} in other container volumes", human(ov)));
        }
    }
    let extra_str = if extra.is_empty() {
        String::new()
    } else {
        format!("; {}", extra.join(", "))
    };
    println!(
        "Live free space ({}; first root's volume): {} of {} ({:.0}% used{})",
        fmt_ts(measured_at),
        human(vi.free),
        human(vi.total),
        100.0 * (1.0 - vi.free as f64 / vi.total.max(1) as f64),
        extra_str
    );
    if !vi.snapshots.is_empty() {
        println!(
            "Local APFS snapshots: {} ({})",
            vi.snapshots.len(),
            vi.snapshots.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        );
    }
    println!("State: {}", store.home.display());
    match &latest {
        Some(s) => println!(
            "Snapshots: {} (latest {}, {} ago); {} directories recorded, {} with an instant kernel record",
            snaps.len(),
            fmt_ts(s.ts),
            fmt_age(now().saturating_sub(s.ts)),
            s.rows.len(),
            flagged
        ),
        None => println!("Snapshots: none yet. Run: diskledger scan"),
    }
    if let Some(l) = store.last_scan() {
        println!("Last flagging scan: {}", l.trim());
    }
    println!("Monitored directories (sizes from latest snapshot):");
    for r in &cfg.roots {
        let k = r.to_string_lossy();
        match latest.as_ref().and_then(|s| s.rows.get(k.as_ref())) {
            Some(row) => println!(
                "  {:>9}  {}{}",
                human(row.bytes),
                k,
                if row.flagged { " *" } else { "  (not flagged)" }
            ),
            None => println!("  {:>9}  {}  (not scanned yet)", "?", k),
        }
    }
    if !cps.is_empty() {
        println!("Checkpoints:");
        for (n, ts) in cps {
            println!("  {n}  {} ({} ago)", fmt_ts(ts), fmt_age(now().saturating_sub(ts)));
        }
    }
    Ok(())
}

/// Add validated APFS directories to the configured roots (never flags).
pub fn add_roots_with(sys: &dyn System, store: &Store, paths: &[PathBuf]) -> Res<Vec<String>> {
    if paths.is_empty() {
        return Err("usage: diskledger root add <dir>...".into());
    }
    let mut cfg = store.config()?;
    let mut added = Vec::with_capacity(paths.len());
    for p in paths {
        let key = normalize_path_str(&p.to_string_lossy());
        match sys.dir_dev(p) {
            Ok(Some(_)) => {}
            Ok(None) => return Err(format!("{key}: not a directory")),
            Err(e) => return Err(format!("{key}: {e}")),
        }
        sys.query(p).map_err(|e| {
            format!("{key}: kernel dir-stats unavailable ({e}). Is this an APFS volume?")
        })?;
        cfg.roots.push(PathBuf::from(&key));
        added.push(key);
    }
    cfg.validate()?;
    store.write_config(&cfg)?;
    Ok(added)
}

/// Remove roots from the config (allows removing paths that no longer exist on disk).
pub fn remove_roots_with(store: &Store, paths: &[String]) -> Res<Vec<String>> {
    if paths.is_empty() {
        return Err("usage: diskledger root remove <dir>...".into());
    }
    let mut cfg = store.config()?;
    let mut removed = Vec::with_capacity(paths.len());
    for raw in paths {
        let norm = normalize_path_str(raw);
        let canon = std::fs::canonicalize(raw)
            .ok()
            .map(|p| normalize_path_str(&p.to_string_lossy()));
        let idx = cfg.roots.iter().position(|r| {
            let rk = normalize_path_str(&r.to_string_lossy());
            rk == norm || canon.as_deref() == Some(rk.as_str())
        });
        let Some(i) = idx else {
            return Err(format!("'{norm}' is not a monitored root"));
        };
        let gone = normalize_path_str(&cfg.roots.remove(i).to_string_lossy());
        removed.push(gone);
    }
    if cfg.roots.is_empty() {
        return Err("cannot remove the last monitored root".into());
    }
    cfg.validate()?;
    store.write_config(&cfg)?;
    Ok(removed)
}

fn cmd_root(sys: &dyn System, store: &Store, action: RootAction) -> Res<()> {
    match action {
        RootAction::List { json } => {
            let cfg = store.config()?;
            let latest = store.latest();
            if json {
                let items: Vec<String> = cfg
                    .roots
                    .iter()
                    .map(|r| {
                        let k = r.to_string_lossy();
                        let row = latest.as_ref().and_then(|s| s.rows.get(k.as_ref()));
                        format!(
                            "{{\"path\":{},\"bytes\":{},\"flagged\":{}}}",
                            json_str(&k),
                            row.map_or(0, |r| r.bytes),
                            row.map_or(false, |r| r.flagged)
                        )
                    })
                    .collect();
                println!("[{}]", items.join(","));
                return Ok(());
            }
            for r in &cfg.roots {
                let k = r.to_string_lossy();
                match latest.as_ref().and_then(|s| s.rows.get(k.as_ref())) {
                    Some(row) => println!(
                        "{:>9}  {}{}",
                        human(row.bytes),
                        k,
                        if row.flagged { " *" } else { "  (not flagged)" }
                    ),
                    None => println!("{:>9}  {}  (not scanned yet)", "?", k),
                }
            }
            Ok(())
        }
        RootAction::Add { dirs } => {
            let mut canon = Vec::with_capacity(dirs.len());
            for d in &dirs {
                canon.push(store::canonical(&PathBuf::from(d))?);
            }
            let added = add_roots_with(sys, store, &canon)?;
            for p in &added {
                println!("Added root {p}");
            }
            println!("Nothing has been flagged yet. Preview with: diskledger scan --dry-run");
            Ok(())
        }
        RootAction::Remove { dirs } => {
            let removed = remove_roots_with(store, &dirs)?;
            for p in &removed {
                println!("Removed root {p}");
            }
            println!("Existing snapshots keep their history; future diffs will list removed roots as no longer monitored.");
            Ok(())
        }
    }
}

fn cmd_doctor(store: &Store, json: bool) -> Res<()> {
    let roots = store.config().map(|c| c.roots).unwrap_or_default();
    let rep = kstat::run_doctor(&roots);
    let mut out = io::stdout().lock();
    let _ = if json { rep.render_json(&mut out) } else { rep.render_human(&mut out) };
    if rep.ok {
        Ok(())
    } else {
        Err("APFS kernel verification failed".into())
    }
}

/// Size of arbitrary paths, straight from the kernel. Needs no config and no snapshot.
fn cmd_size(paths: &[String], estimate: EstimateMode, kb: bool, json: bool) -> Res<()> {
    let mut items = Vec::new();
    let mut failed = false;
    let measured_at = now();
    if !json && !kb {
        println!("Live sizes as of {}", fmt_ts(measured_at));
        println!("{:>9}{} {:>9}  PATH   (* = instant size record)", "SIZE", estimate.heading(), "ENTRIES");
    }
    let mut rows = Vec::new();
    for p in paths {
        let path = std::path::Path::new(p);
        let path = if estimate == EstimateMode::Off { path } else { path.components().as_path() };
        let start = std::time::Instant::now();
        let res: Result<(u64, u64, bool), String> = match std::fs::symlink_metadata(path) {
            Err(e) => Err(e.to_string()),
            Ok(m) if m.is_dir() => kstat::query(path).map(|s| (s.bytes, s.entries, s.has_record)).map_err(|e| e.to_string()),
            Ok(m) => {
                use std::os::unix::fs::MetadataExt;
                Ok((m.blocks() * 512, 0, false))
            }
        };
        let reclaimable = if estimate != EstimateMode::Off && res.is_ok() {
            RealSystem.estimate(path, &[]).map_err(|e| {
                eprintln!("diskledger: {p}: reclaimable estimate unavailable: {e}");
            }).ok()
        } else { None };
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        rows.push((p, res, reclaimable, ms));
    }
    if estimate == EstimateMode::Rank {
        rows.sort_by_key(|(p, _, bytes, _)| (std::cmp::Reverse(*bytes), *p));
    }
    for (p, res, reclaimable, ms) in rows {
        match res {
            Ok((bytes, entries, instant)) => {
                if json {
                    items.push(format!(
                        "{{\"source\":\"live\",\"measured_at\":{measured_at},\"path\":{},\"bytes\":{},\"entries\":{},\"instant\":{},\"ms\":{:.1}{}}}",
                        json_str(p), bytes, entries, instant, ms, estimate.json_fields(reclaimable)
                    ));
                } else if kb {
                    println!("{}\t{}", bytes.div_ceil(1024), p);
                } else {
                    println!("{:>9}{} {:>9}  {}{}", human(bytes), estimate.column(reclaimable), entries, p, if instant { " *" } else { "" });
                }
            }
            Err(e) => {
                failed = true;
                if json {
                    items.push(format!("{{\"path\":{},\"error\":{}{}}}", json_str(p), json_str(&e), estimate.json_fields(None)));
                } else {
                    eprintln!("diskledger: {p}: {e}");
                }
            }
        }
    }
    if json {
        println!("[{}]", items.join(","));
    } else if estimate != EstimateMode::Off {
        println!("{}", report::ESTIMATE_NOTE);
    }
    if failed {
        Err("some paths could not be measured".into())
    } else {
        Ok(())
    }
}

const AGENT_LABEL: &str = "com.diskledger.scan";

fn cmd_agent(store: &Store, action: AgentAction) -> Res<()> {
    let home = std::env::var("HOME").map_err(|_| "HOME not set")?;
    let plist_path = PathBuf::from(&home).join("Library/LaunchAgents").join(format!("{AGENT_LABEL}.plist"));
    let uid = unsafe { libc::getuid() };
    let target = format!("gui/{uid}");
    match action {
        AgentAction::Print { interval } | AgentAction::Install { interval } => {
            let is_print = matches!(action, AgentAction::Print { .. });
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let env = match std::env::var("DISKLEDGER_HOME") {
                Ok(h) => format!(
                    "  <key>EnvironmentVariables</key>\n  <dict><key>DISKLEDGER_HOME</key><string>{}</string></dict>\n",
                    xml(&h)
                ),
                Err(_) => String::new(),
            };
            let plist = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
  <key>Label</key><string>{AGENT_LABEL}</string>\n\
  <key>ProgramArguments</key>\n  <array><string>{}</string><string>scan</string></array>\n\
  <key>StartInterval</key><integer>{interval}</integer>\n\
  <key>RunAtLoad</key><true/>\n\
  <key>ProcessType</key><string>Background</string>\n\
  <key>LowPriorityIO</key><true/>\n\
  <key>Nice</key><integer>10</integer>\n\
{env}\
  <key>StandardOutPath</key><string>/dev/null</string>\n\
  <key>StandardErrorPath</key><string>/dev/null</string>\n\
</dict>\n</plist>\n",
                xml(&exe.to_string_lossy())
            );
            if is_print {
                print!("{plist}");
                return Ok(());
            }
            store.config()?; // Refuse to install a job that cannot run.
            std::fs::write(&plist_path, plist).map_err(|e| format!("write {}: {e}", plist_path.display()))?;
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &format!("{target}/{AGENT_LABEL}")])
                .output();
            let out = std::process::Command::new("launchctl")
                .args(["bootstrap", &target])
                .arg(&plist_path)
                .output()
                .map_err(|e| format!("launchctl: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "launchctl bootstrap failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            println!(
                "Installed {}. 'diskledger scan' now runs every {interval}s and at login.",
                plist_path.display()
            );
            println!("It runs {} — reinstall if you move the binary.", exe.display());
            Ok(())
        }
        AgentAction::Uninstall => {
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &format!("{target}/{AGENT_LABEL}")])
                .output();
            match std::fs::remove_file(&plist_path) {
                Ok(()) => println!("Removed {}", plist_path.display()),
                Err(_) => println!("No agent installed at {}", plist_path.display()),
            }
            Ok(())
        }
    }
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
