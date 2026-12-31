# diskledger

Tracks directory sizes over time on macOS/APFS so you can ask what grew,
what shrank, and what could be freed, without re-running `du`.

It reads sizes from the kernel's APFS directory statistics. A directory that
has been flagged ("maintain-dir-stats") answers instantly; any other
directory still gets a correct answer, because the kernel walks it. The
periodic `scan` flags large directories so that answers get faster over time.

## Quick start

Install a release build (Apple silicon):

```bash
gh release download --repo scottopell/diskledger --pattern '*aarch64-apple-darwin.tar.gz' --output - | tar -xz --strip-components 1 -C ~/.local/bin '*/diskledger'
```

Or build from source with `cargo install --path .`. Then:

```bash
diskledger init ~/dev ~/.codex-workspaces
diskledger scan --dry-run      # see what would be flagged; changes nothing
diskledger scan                # record sizes and flag
diskledger checkin             # mark a baseline
# ...later...
diskledger diff                # what changed since the last checkin
```

## Commands

| Command | What it does | Changes the disk? |
|---|---|---|
| `init <dir>...` | Write the config with these monitored directories | Config only |
| `root list\|add\|remove` | List, add, or remove monitored directories in the config | Config only |
| `scan` | Record sizes; flag large directories | Flags directories |
| `scan --dry-run` | Same, but only list what would be flagged | No |
| `scan --full` | Re-examine every directory, ignoring the previous snapshot | Flags directories |
| `diff [--since X]` | Changes since a checkpoint, an age (`2h`, `3d`) or a timestamp | Snapshot only |
| `checkin` | Baseline for the next plain `diff` | Snapshot only |
| `checkpoint <name>` | Named baseline | Snapshot only |
| `size [--reclaimable] <path>...` | Live size with optional estimated savings; `-c` sorts immediate children, `-u` focuses on unmonitored space, `-k` matches `du -sk` | No |
| `top [dir]` | Largest directories | Snapshot only |
| `candidates [dir]` | Build/dep/cache matches under a directory or across all roots, with category, git origin and estimated age (`--kind`, `--older-than`, `--sort`) | Snapshot only |
| `status` | Free space (including APFS purgeable, sibling container volumes, local snapshots), roots, snapshots, checkpoints | No |
| `doctor` | Verify the private APFS `fsctl` ABI against `apfs.util -S` | Temp dir only |
| `agent install` | Run `scan` every 15 minutes through launchd | Installs a LaunchAgent |

Add `--json` to `diff`, `size`, `top`, `candidates`, `status`, `root list` and `doctor` for agents.

`size` needs no config and works on any path, monitored or not. On a flagged
directory it answers from the kernel record; elsewhere the kernel walks the
subtree, which is still several times faster than `du`. Use `size -c <dir>` to
list immediate children (including dotfiles) sorted largest-first in parallel, or
`size -c -u ~` to skip already-monitored folders and subtract monitored subtrees
from partial parents like `~/Library`.

## When space is low

```bash
diskledger status
diskledger diff --since 2h --limit 10 --no-scan
diskledger candidates ~/dev --limit 5 --no-scan
diskledger top ~/dev --limit 5 --no-scan
```

`status` reads free space **now** on the first root's volume. Its directory
sizes come from the latest snapshot. `diff`, `top` and `candidates` show
snapshot times. Use `--no-scan` with recorded absolute paths to avoid looking
at monitored directories, `--max-age 5m` to reuse recent data, or neither
to take a fresh snapshot. `size` always measures live.

`--limit N` ranks matches **after** filtering: largest absolute changes for
`diff`, largest folders for `top`, selected sort for `candidates`. Limited
reports show full paths. Totals and repository warnings aren't truncated.
Zero or no limit restores the full report. Don't add a parent's size or change
to its children's: it already includes them.

`diff` compares free space with growth under roots measured in both snapshots.
Roots missing a measurement are listed separately (`unmeasured_roots`), not as deletions.
In JSON, `outside_delta` is the change in used space minus monitored growth.
`unexplained_delta` subtracts the estimated change on sibling APFS volumes
(`other_volumes_delta`) from that gap when available; otherwise it shows the
whole gap. `unmonitored_volume_delta` retains its old meaning, the remainder
when the split is available. These are differences, not proof that files
outside the roots grew. Sharing and the timing of measurements also matter.
When roots span volumes, no measured root is shared or a capacity reading
is missing, `free_delta` and the volume breakdown are `null`. Snapshots don't
store volume IDs, so a common root is assumed to stay on the same volume.
Purgeable space and local snapshots are context, not additional savings.

## Compare estimated savings

```bash
diskledger size --reclaimable project-a project-b
diskledger size -c --reclaimable --limit 5 ~/dev      # estimate the five largest
diskledger size -c --sort reclaimable --limit 5 ~/dev # find the five highest estimates
```

`--reclaimable` adds an **estimated reclaimable** column. Each row answers a
separate question: how much storage might removing just this path release?
A smaller folder can rank first if the larger one mostly shares its storage.

The estimate walks file metadata, even in a flagged directory. With `-c`,
`--min` filters by ordinary size and `-u` excludes monitored subtrees.
By default only displayed rows get estimates. `--sort reclaimable` enables
estimates and measures **every eligible row before `--limit`**. Neither option
works with `-k`. Normal size queries and background scans do no extra walks.

DiskLedger asks APFS for file data not shared with clones or snapshots. It
counts a hard-linked file once if all its names are in the row, otherwise
not at all. It skips symlinks and doesn't cross volumes. Sharing within a
folder can make the estimate too low. Open files or concurrent writes can
make the immediate increase in free space smaller. Don't add rows together.

An incomplete estimate appears as `unknown` and sorts behind a measured zero.
With `--json`, `estimated_reclaimable_bytes` is a number or `null`, and
`reclaimable_status` is `estimated` or `unknown`.

## How flagging works

- Only `scan` flags. `diff`, `checkin`, `top` and `candidates` never do.
- A monitored root is always flagged. Below it, a directory is flagged when
  the part of it not already covered by a flagged child holds at least
  `flag_min_entries` entries (default 5,000). After changing that setting,
  run `diskledger scan --full` once so unchanged directories are re-examined.
- Flagging runs bottom-up, so each file is walked once.
- An unchanged flagged directory is skipped entirely on later scans, using
  the kernel's change counter.

## Things to know

- **Flags cannot be removed.** There is no supported way to unflag a directory.
- **Moving a large unflagged directory into or out of a flagged area is slow
  the first time**, because the kernel counts it during the move.
- **Sizes are "space used", like `du`.** Cloned files count in full and a
  hardlinked file counts in only one place.
- **Very recent writes can lag** until they reach the disk.
- **The kernel interface is private to Apple** and could change in a macOS
  update. The struct layout in `src/kstat.rs` was read from `apfs.util` on
  macOS 26.5. Run `diskledger doctor` after a macOS update to verify `fsctl`
  still matches `apfs.util -S`.
- `candidates` matches build outputs (`target`, `.build`, `DerivedData`, `dist`,
  ...), dependency trees (`node_modules`, `.venv`, `Pods`, ...), toolchain caches
  (`.cargo/registry`, `go/pkg/mod`), and direct children of cache containers
  (`Caches`, `.cache`). Add `ignore_candidate <path>` lines to `~/.diskledger/config`
  to silence paths permanently. It does not check whether a process is using the
  directory or who owns it. A matched directory that holds git repositories is
  listed under `mixed`, not as a candidate; its repository-free direct children
  are offered instead. Repositories are found among recorded directories and the
  matched directory's direct children, so a small repository nested deeper can be
  missed.

## State

Everything is under `~/.diskledger` (override with `DISKLEDGER_HOME`):
`config`, `snapshots/*.tsv`, `checkpoints/*`. The newest `keep_snapshots`
(default 100, about a day at 15-minute scans) are kept in full; older ones
thin to one per day for 30 days. A snapshot that a checkpoint points at is
always kept. If a snapshot cannot be written, for example on a full disk, the
command still prints its result.

## Releases

Releases are cut by running the `release` workflow by hand. It picks the next
version from the existing tags (patch by default), builds the binary, and
publishes it. Tick "prerelease" for a release candidate (`vX.Y.Z-rc.N`).
The workflow writes the chosen version into `Cargo.toml` and commits it before
tagging, so `diskledger --version` always matches the tag.

To install a specific release from source:

```bash
cargo install --git https://github.com/scottopell/diskledger --tag v0.1.0 --locked
```

## License

MIT. See [LICENSE](LICENSE).
