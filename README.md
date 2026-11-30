# Cairnstack

Cairnstack is a git-compatible version control system written from scratch in Rust, with no dependencies and no unsafe code, that reads and writes real git repositories.

![Cairnstack architecture](docs/architecture.svg)

> Built by Claude Opus 5.5, published as an experiment.

The binary is called `cairn`. It implements its own SHA-1 (with collision-attack detection), SHA-256, deflate, inflate and CRC-32, and everything above them: objects, packs, the index, refs, diffs, merges and the network protocol. The test suite checks it against system git: what cairn writes must pass `git fsck --strict`, what it prints must match git byte for byte, and random operation sequences run through both programs must leave identical repositories.

![cairn log --graph](docs/log-graph.svg)

## Features

- **Objects and packs.** Loose objects, packfiles v2 with offset and reference deltas (own delta compressor with a sliding window and chain limit), pack index v1 and v2, multi-pack index, commit-graph with generation numbers and changed-path Bloom filters, EWAH reachability bitmaps, alternates, SHA-1 and SHA-256 repositories.
- **Index and refs.** Index versions 2, 3 and 4 with the cached-tree extension, loose refs, packed refs, reftable (read and write, with compaction), reflogs, multi-ref transactions, linked worktrees, annotated tags.
- **Work tree.** Ignore rules, attributes, line-ending conversion, config with `include` and `includeIf`, sparse checkout in cone and pattern mode.
- **Diff.** Myers, minimal, patience and histogram with git's indent heuristic, word diff, rename and copy detection, all the usual output formats.
- **Merge.** A three-way tree merge in the style of git's `ort`, with rename handling, directory renames, recursive virtual bases, and the `merge`, `diff3` and `zdiff3` conflict styles.
- **Transport.** Protocol v2 client and server over pipes and over a small built-in HTTP server, push, thin packs, shallow clones (`--depth`, deepen, unshallow) and partial clones with on-demand fetching.
- **Commands.** init, clone, add, rm, mv, clean, status, commit, log, show, shortlog, diff, blame, grep, describe, branch, switch, checkout, restore, reset, tag, merge, rebase (interactive, autosquash), cherry-pick, revert, stash, bisect, fetch, push, pull, remote, ls-remote, serve, bundle, archive, gc, repack, prune, fsck, worktree, sparse-checkout, config, reflog, and about 25 plumbing commands.

## How it works

**Collision detection.** A SHA-1 collision attack follows one of 32 known disturbance vectors. For each, the code derives the message difference the attack would need. Every block is first filtered by sign conditions that any such attack must satisfy; blocks that pass are recomputed with the difference applied, backwards and forwards from a step where both files share the same internal state. If that reaches the same output, the block is half of a collision. Both published SHAttered files are detected by the unit tests.

**Diff.** Lines are interned to integers. Myers runs as divide and conquer with the same discard rules and cost cutoffs as git's xdiff, because matching git's output requires matching its shortcuts. Histogram splits on the longest run containing the rarest shared line. Afterwards each change group slides to the position with the best indentation score.

**Merge.** Trees are flattened, renames are detected on each side against the base (exact ids first, then unique basenames, then a similarity matrix over 64-byte or line chunks), and each path's three versions are resolved. When two commits have several merge bases, the bases are merged into a virtual base first, recursively. The work tree is untouched until the result is complete.

**Packs.** Objects are sorted by type, name hash and size. Each is compared with the previous ten using a rolling-hash index of 16-byte blocks; a delta must beat a size bound that tightens as chains get longer. Incoming packs are parsed in full: every object is inflated, every delta is resolved, every id recomputed, and thin packs are completed before anything is stored.

**Durability.** All repository writes go through one module. Objects are written to temporary names, synced and renamed. Refs and the index use lock files and the same sequence. Objects are always stored before the refs that need them.

**Bloom filters and graphs.** `log -- path` asks the commit-graph's changed-path filter before comparing trees. Filters use the same seeded Murmur3 as git, and the chunks come out byte-identical to git's.

## Verification

| Suite | What it checks |
|---|---|
| `tests/differential.rs` | Random sequences of edits, commits, merges, rebases, picks, stashes, resets and gc through git and cairn. After each step: exit status, every index entry and stage, all refs, HEAD, the stash log and every work tree byte, including conflict markers. Runs for SHA-1, SHA-256 and reftable repositories. |
| `tests/output.rs` | `log`, `--graph`, `show`, `diff` (all algorithms and options), `blame`, `grep`, `status`, `merge-file`, ignore and attribute rules: byte-for-byte against git. |
| `tests/storage.rs` | Packs pass `git verify-pack`, bitmaps pass `rev-list --test-bitmap`, commit-graph, multi-pack index and reftable verify in git and back, tar output is identical. |
| `tests/transport.rs` | Clone, fetch and push in all git and cairn pairings over pipes and HTTP, shallow and partial clones. |
| `tests/malformed.rs` | Thousands of mangled packs, indexes, bitmaps, graphs, objects and configs: errors, never panics. Malicious tree names are refused. |
| `tests/crash.rs` | Each command's file operations are recorded, then replayed up to a set of kill points on a model that can tear the last write and drop unsynced data. No ref may be lost or half written and no reachable object may go missing. |

## Build, test, use

```sh
cargo build --release
cargo test --release          # needs git 2.48 or newer on the PATH
target/release/cairn --help
```

Tests run in temporary directories with an empty home and no user configuration. Longer fuzzing: `CAIRN_FUZZ_SEED=100 CAIRN_FUZZ_RUNS=50 CAIRN_FUZZ_STEPS=80 cargo test --release --test differential`.

```sh
cairn clone /path/to/repo work && cd work
cairn switch -c topic
cairn commit -am "Change something"
cairn rebase --autosquash -i main
cairn serve --port=8420 ..     # then: git clone http://127.0.0.1:8420/work
```

## Benchmarks

`benches/bench.sh 1500 250`: a generated repository of 1500 files and 250 commits, best of five runs, on an Intel Xeon E5-1680 v2 running macOS under other load, git 2.50.1. Starting any process took about 75 ms in this setup, and every row includes it, so the ratios of the short operations understate the difference in work done.

| Operation | git (ms) | cairn (ms) | ratio |
|---|---:|---:|---:|
| status (clean) | 95 | 124 | 1.3x |
| log --format=%H | 79 | 79 | 1.0x |
| log -p -50 | 128 | 151 | 1.2x |
| log --format=%H -- d01 | 79 | 83 | 1.0x |
| diff HEAD~100 HEAD | 144 | 156 | 1.1x |
| blame file00001.txt | 81 | 84 | 1.0x |
| grep -c alpha | 102 | 132 | 1.3x |
| add 500 new files | 557 | 436 | 0.8x |
| repack -a -d | 425 | 771 | 1.8x |
| clone (local, protocol) | 1073 | 1544 | 1.4x |

Pack size: git 1231371 bytes, cairn 1209679 bytes.

Git uses several threads for packing; cairn uses one.

## Limitations

- Default `blame` abbreviates hashes to one character more than other commands, as git up to 2.50 does. Newer git dropped the extra character.
- Packs are read into memory whole and built in memory; repositories with multi-gigabyte packs need that much RAM. Everything is single-threaded.
- Transport is local paths and loopback HTTP only. There is no SSH, TLS or authentication, and only protocol v2 is spoken for fetches (pushes use the classic protocol, as git does).
- Merge commits are shown without combined (`--cc`) hunks; `diff` during a conflict shows the difference from our side.
- Rename detection considers all changed files. Git's `ort` skips some, so very large merges with ambiguous renames may pair differently. Merging submodules only handles trivial cases.
- The sign-condition filter in front of the SHA-1 check was derived for this project and tested on the one collision that is available; it has not been proven for all 32 vectors.
- Not implemented: submodule commands, notes, replace refs and grafts, commit signing, external diff and merge drivers, clean and smudge filters, split index, fsmonitor, sparse index writing, commit-graph chains, incremental bitmaps, `rebase --rebase-merges`, `add -p`.
- `gc` does not expire reflogs (use `reflog expire`). System-wide configuration is not read. Hooks are limited to `pre-commit` and `post-commit`.
- Crash tests replay a filesystem model; they do not cut power to real disks.

## License

MIT
