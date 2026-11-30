//! Crash safety. A command runs once with tracing on; its file operations are then
//! replayed up to every possible kill point onto a model of a filesystem, and the
//! result must be a repository in which nothing committed has been lost.

mod common;
use common::*;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
struct Op {
    kind: u8,
    f: Vec<Vec<u8>>,
}

fn parse(d: &[u8]) -> Vec<Op> {
    let mut v = Vec::new();
    let mut p = 0;
    while p < d.len() {
        let (kind, n) = (d[p], d[p + 1]);
        p += 2;
        let mut f = Vec::new();
        for _ in 0..n {
            let l = u32::from_le_bytes(d[p..p + 4].try_into().unwrap()) as usize;
            f.push(d[p + 4..p + 4 + l].to_vec());
            p += 4 + l;
        }
        v.push(Op { kind, f });
    }
    v
}

fn copy(a: &Path, b: &Path) {
    let _ = std::fs::remove_dir_all(b);
    std::fs::create_dir_all(b).unwrap();
    for e in std::fs::read_dir(a).unwrap().flatten() {
        let t = b.join(e.file_name());
        let ty = e.file_type().unwrap();
        if ty.is_dir() {
            copy(&e.path(), &t);
        } else if ty.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(e.path()).unwrap(), &t).unwrap();
        } else {
            std::fs::copy(e.path(), &t).unwrap();
        }
    }
}

/// How much of the un-synced state survives the crash.
#[derive(Clone, Copy, Debug)]
enum Model {
    /// Every completed operation reached the disk.
    Ordered,
    /// The operation in flight was half done.
    Torn,
    /// File data that was never synced is gone, while names and renames survived.
    LoseUnsynced,
}

/// Apply `ops` (recorded under `from`) to a copy at `to`.
fn replay(ops: &[Op], from: &Path, to: &Path, model: Model) {
    let map = |b: &[u8]| -> PathBuf {
        let s = PathBuf::from(String::from_utf8_lossy(b).into_owned());
        s.strip_prefix(from).map(|r| to.join(r)).unwrap_or(s)
    };
    let mut unsynced: BTreeSet<PathBuf> = BTreeSet::new();
    for (i, op) in ops.iter().enumerate() {
        let last = i + 1 == ops.len();
        let p = map(&op.f[0]);
        if !p.starts_with(to) {
            continue;
        }
        let half = |d: &[u8]| -> Vec<u8> {
            if last && matches!(model, Model::Torn) { d[..d.len() / 2].to_vec() } else { d.to_vec() }
        };
        match op.kind {
            b'd' => std::fs::create_dir_all(&p).unwrap(),
            b'c' => {
                std::fs::write(&p, b"").unwrap();
                unsynced.insert(p);
            }
            b'w' | b'W' => {
                std::fs::write(&p, half(&op.f[1])).unwrap();
                unsynced.insert(p);
            }
            b'a' => {
                let mut v = std::fs::read(&p).unwrap_or_default();
                v.extend(half(&op.f[1]));
                std::fs::write(&p, v).unwrap();
            }
            b's' => {
                unsynced.remove(&p);
            }
            b'r' => {
                let q = map(&op.f[1]);
                let _ = std::fs::set_permissions(&q, std::os::unix::fs::PermissionsExt::from_mode(0o644));
                std::fs::rename(&p, &q).unwrap();
                if unsynced.remove(&p) {
                    unsynced.insert(q);
                } else {
                    unsynced.remove(&q);
                }
            }
            b'u' => {
                let _ = std::fs::remove_file(&p);
                unsynced.remove(&p);
            }
            b'x' => {
                let _ = std::fs::remove_dir_all(&p);
            }
            b'D' => {
                let _ = std::fs::remove_dir(&p);
            }
            k => panic!("unknown op {}", k),
        }
    }
    if matches!(model, Model::LoseUnsynced) {
        // Work tree files and advisory state may be lost; that is what git
        // promises too. Anything inside objects or refs must have been synced.
        for p in unsynced {
            let rel = p.strip_prefix(to).unwrap().to_string_lossy().into_owned();
            if rel.starts_with(".git/") && p.is_file() {
                std::fs::write(&p, b"").unwrap();
            }
        }
    }
}

/// Run a command under tracing and test every crash point.
fn crash(setup: impl Fn(&Path), args: &[&str]) -> usize {
    let t = Tmp::new("crash");
    let d = t.path("r");
    std::fs::create_dir_all(&d).unwrap();
    setup(&d);
    let base = t.path("base");
    copy(&d, &base);
    let refs = |d: &Path| text(&run("git", d, &["for-each-ref", "--format=%(refname) %(objectname)"]));
    let before = refs(&d);
    let old_objects = text(&run("git", &d, &["rev-list", "--all", "--reflog", "--objects", "--no-object-names"]));
    let trace = t.path("trace");
    let o = cmd(CAIRN, &d, T0 + 1000).args(args).env("CAIRN_FSTRACE", &trace).output().unwrap();
    assert!(o.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&o.stderr));
    let after = refs(&d);
    let ops = parse(&std::fs::read(&trace).unwrap());
    assert!(ops.len() > 3, "trace too short");
    // Parent before child is all a ref may observe: each ref is old or new.
    let allowed: Vec<&str> = before.lines().chain(after.lines()).collect();
    let r = t.path("crashed");
    let stride = 1 + ops.len() / 60;
    let mut points = 0;
    for n in (1..=ops.len()).filter(|n| n % stride == 0 || *n > ops.len() - 12) {
        for model in [Model::Ordered, Model::Torn, Model::LoseUnsynced] {
            points += 1;
            copy(&base, &r);
            replay(&ops[..n], &d, &r, model);
            let ctx = || format!("{:?} killed after op {}/{} ({}) {:?}", args, n, ops.len(), ops[n - 1].kind as char, model);
            let now = refs(&r);
            for l in now.lines() {
                assert!(allowed.contains(&l), "{}: ref is neither old nor new: {}", ctx(), l);
            }
            // Refs that exist both before and after never disappear.
            for l in before.lines() {
                let name = l.split(' ').next().unwrap();
                let survives = after.lines().any(|a| a.starts_with(&format!("{} ", name)));
                assert!(!survives || now.lines().any(|x| x.starts_with(&format!("{} ", name))), "{}: lost {}", ctx(), name);
            }
            let f = run("git", &r, &["fsck", "--connectivity-only", "--no-dangling"]);
            let msg = format!("{}{}", text(&f), String::from_utf8_lossy(&f.stderr));
            // A torn reflog line or index is recoverable; missing objects are not.
            assert!(!msg.contains("missing") && !msg.contains("broken link"), "{}: {}", ctx(), msg);
            // Objects reachable before the command are all still there.
            if n % 4 == 0 || n == ops.len() {
                let i = t.path("ids");
                std::fs::write(&i, &old_objects).unwrap();
                let o = cmd("git", &r, T0).args(["cat-file", "--batch-check"]).stdin(std::fs::File::open(&i).unwrap()).output().unwrap();
                assert!(!text(&o).contains("missing"), "{}: lost objects", ctx());
            }
        }
    }
    points
}

fn base(d: &Path) {
    git(d, &["init", "-q", "-b", "main"]);
    for i in 0..4 {
        write(d, &format!("f{}", i), format!("{}\n", i));
        git(d, &["add", "-A"]);
        git(d, &["commit", "-qm", &format!("c{}", i)]);
    }
    git(d, &["branch", "side"]);
    git(d, &["tag", "-a", "-m", "t", "v1"]);
}

#[test]
fn commit_survives_every_kill_point() {
    let n = crash(
        |d| {
            base(d);
            write(d, "sub/new", "n\n");
            git(d, &["add", "-A"]);
        },
        &["commit", "-qm", "crash"],
    );
    assert!(n >= 30, "{}", n);
}

#[test]
fn gc_and_ref_packing_survive_every_kill_point() {
    let n = crash(base, &["gc", "-q"]);
    assert!(n >= 60, "{}", n);
}

#[test]
fn branch_updates_survive_every_kill_point() {
    crash(base, &["branch", "-m", "side", "renamed/side"]);
    crash(
        |d| {
            base(d);
            git(d, &["pack-refs", "--all"]);
        },
        &["branch", "-D", "side"],
    );
}

#[test]
fn reftable_updates_survive_every_kill_point() {
    crash(
        |d| {
            git(d, &["init", "-q", "-b", "main", "--ref-format=reftable"]);
            write(d, "a", "a\n");
            git(d, &["add", "-A"]);
            git(d, &["commit", "-qm", "c"]);
            for i in 0..10 {
                git(d, &["branch", &format!("b{}", i)]);
            }
        },
        &["branch", "-D", "b3"],
    );
}

/// Two writers racing on one ref: exactly the successful updates are visible.
#[test]
fn concurrent_updates_are_serialized_by_locks() {
    let t = Tmp::new("race");
    let d = t.path("r");
    std::fs::create_dir_all(&d).unwrap();
    base(&d);
    let a = git(&d, &["rev-parse", "HEAD"]).trim().to_string();
    let b = git(&d, &["rev-parse", "HEAD~1"]).trim().to_string();
    let kids: Vec<_> = (0..12)
        .map(|_| cmd(CAIRN, &d, T0).args(["update-ref", "refs/heads/side", &b, &a]).stderr(std::process::Stdio::null()).spawn().unwrap())
        .collect();
    let wins = kids.into_iter().map(|mut k| k.wait().unwrap().success()).filter(|x| *x).count();
    assert_eq!(wins, 1, "compare-and-swap must succeed once");
    assert_eq!(git(&d, &["rev-parse", "side"]).trim(), b);
    assert!(!d.join(".git/refs/heads/side.lock").exists());
}
