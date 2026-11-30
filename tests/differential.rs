//! Random operation sequences through system git and cairn, compared after every
//! step: exit status, HEAD, index, refs, status and every work tree byte.

mod common;
use common::*;
use std::path::Path;

struct Pair {
    tmp: Tmp,
    time: i64,
    log: Vec<String>,

}

impl Pair {
    fn both(&mut self, args: &[&str]) -> bool {
        self.time += 10;
        let g = cmd("git", &self.tmp.path("g"), self.time).args(args).output().unwrap();
        let c = cmd(CAIRN, &self.tmp.path("c"), self.time).args(args).output().unwrap();
        self.log.push(args.join(" "));
        let same = g.status.success() == c.status.success();
        assert!(
            same,
            "exit status differs for {:?}: git {:?} cairn {:?}\n--- git\n{}{}\n--- cairn\n{}{}\nhistory:\n{}",
            args, g.status.code(), c.status.code(),
            text(&g), String::from_utf8_lossy(&g.stderr), text(&c), String::from_utf8_lossy(&c.stderr),
            self.log.join("\n")
        );
        g.status.success()
    }

    /// A change to both work trees.
    fn edit(&mut self, what: String, f: impl Fn(&Path)) {
        self.log.push(what);
        f(&self.tmp.path("g"));
        f(&self.tmp.path("c"));
    }

    fn compare(&self) {
        let (g, c) = (self.tmp.path("g"), self.tmp.path("c"));
        let hist = || self.log.join("\n");
        let (a, b) = (snapshot(&g), snapshot(&c));
        if a != b {
            let diff: Vec<String> = a.keys().chain(b.keys()).filter(|k| a.get(*k) != b.get(*k))
                .map(|k| format!("{}:\n[git] {}\n[cairn] {}", k, show(a.get(k)), show(b.get(k)))).collect();
            panic!("work trees differ\n{}\nhistory:\n{}", diff.join("\n"), hist());
        }
        // What each program wrote, parsed from disk in-process: index entries with
        // stages, every ref, HEAD and the stash log.
        let state = |d: &Path| {
            let r = cairn::repo::Repo::open(d, &vec![]).unwrap();
            let ix = cairn::index::Index::load(&r.index_path(), r.algo).unwrap();
            let es: Vec<String> = ix.entries.iter().map(|e| format!("{:o} {} {} {}", e.mode, e.oid, e.stage, show(Some(&e.path)))).collect();
            let refs: Vec<_> = r.refs.list_raw("refs/").unwrap();
            let stash: Vec<String> = r.refs.log("refs/stash").unwrap().into_iter().map(|e| e.msg).collect();
            let head: Vec<String> = r.refs.log("HEAD").unwrap().into_iter().map(|e| e.new.hex()).collect();
            (es.join("\n"), format!("{:#?}", refs), r.refs.read("HEAD").unwrap(), stash, head.last().cloned())
        };
        let (x, y) = (state(&g), state(&c));
        assert_eq!(x.0, y.0, "index differs (left git)\nhistory:\n{}", hist());
        assert_eq!(x, y, "refs differ (left git)\nhistory:\n{}", hist());
        // Reading: cairn and git must describe cairn's repository the same way.
        for (i, q) in [vec!["status", "--porcelain=v2", "--branch"], vec!["diff"], vec!["diff", "--cached", "--stat"], vec!["diff", "HEAD"]].iter().enumerate() {
            if i > 0 && !(self.log.len() + i).is_multiple_of(3) {
                continue;
            }
            let (x, y) = (run("git", &c, q), run(CAIRN, &c, q));
            if text(&x).contains("diff --cc") || text(&x).contains("* Unmerged") {
                continue; // combined diffs are not implemented
            }
            assert_eq!(text(&x), text(&y), "reading {:?} differs (left git)\nhistory:\n{}", q, hist());
        }
    }
}

fn show(v: Option<&Vec<u8>>) -> String {
    v.map_or("(absent)".into(), |v| String::from_utf8_lossy(v).into_owned())
}

const FILES: &[&str] = &["a.txt", "b.txt", "lib/c.txt", "lib/d.txt", "lib/sub/e.txt", "doc/f.txt", "g"];

fn mutate(r: &mut Rng, old: &str) -> String {
    let mut l: Vec<String> = old.lines().map(str::to_string).collect();
    if l.is_empty() {
        l = (0..6 + r.below(10)).map(|i| format!("row {}", i)).collect();
    }
    for _ in 0..1 + r.below(3) {
        let i = r.below(l.len().max(1));
        match r.below(4) {
            0 if l.len() > 3 => {
                l.remove(i);
            }
            1 => l.insert(i, format!("new {}", r.below(50))),
            2 => l.insert(i, String::new()),
            _ if i < l.len() => l[i] = format!("edit {}", r.below(50)),
            _ => {}
        }
    }
    let mut s = l.join("\n");
    if r.below(12) != 0 {
        s.push('\n');
    }
    s
}

fn step(p: &mut Pair, r: &mut Rng, branches: &mut Vec<String>, n: usize) {
    let dir = p.tmp.path("g");
    let in_merge = dir.join(".git/MERGE_HEAD").exists() || dir.join(".git/CHERRY_PICK_HEAD").exists() || dir.join(".git/REVERT_HEAD").exists();
    let unmerged = !text(&run("git", &dir, &["ls-files", "-u"])).is_empty();
    if in_merge || unmerged {
        // Conclude or abandon before anything else.
        match r.below(3) {
            0 if dir.join(".git/MERGE_HEAD").exists() => {
                p.both(&["merge", "--abort"]);
            }
            1 => {
                p.both(&["reset", "--hard", "-q"]);
            }
            _ => {
                p.both(&["add", "-A"]);
                p.both(&["commit", "-q", "--allow-empty", "-m", &format!("resolved {}", n)]);
            }
        }
        return;
    }
    let f = r.pick(FILES).to_string();
    match r.below(26) {
        0..=6 => {
            let old = std::fs::read_to_string(dir.join(&f)).unwrap_or_default();
            let blocked = dir.join(&f).is_dir();
            let new = mutate(r, &old);
            if !blocked {
                p.edit(format!("write {}", f), |d| {
                    let t = d.join(&f);
                    if std::fs::create_dir_all(t.parent().unwrap()).is_ok() {
                        let _ = std::fs::write(&t, &new);
                    }
                });
            }
            if r.below(2) == 0 {
                p.both(&["add", "-A"]);
                p.both(&["commit", "-q", "-m", &format!("work {}", n)]);
            }
        }
        7 | 8 => {
            p.both(&["add", "-A"]);
            p.both(&["commit", "-q", "-m", &format!("commit {}", n)]);
        }
        9 => {
            p.both(&["commit", "-q", "-am", &format!("all {}", n)]);
        }
        10 => {
            p.edit(format!("rm {}", f), |d| {
                let _ = std::fs::remove_file(d.join(&f));
            });
        }
        11 => {
            p.both(&["rm", "-q", "-f", "--ignore-unmatch", &f]);
        }
        12 => {
            let to = format!("moved{}.txt", r.below(4));
            p.both(&["mv", &f, &to]);
        }
        13 => {
            let b = format!("br{}", n);
            if p.both(&["switch", "-q", "-c", &b]) {
                branches.push(b);
            }
        }
        14 | 15 => {
            let b = r.pick(branches).clone();
            p.both(&["switch", "-q", &b]);
        }
        16..=18 => {
            let b = r.pick(branches).clone();
            let style = *r.pick(&["merge", "diff3", "zdiff3"]);
            p.both(&["-c", &format!("merge.conflictStyle={}", style), "merge", "-q", "-m", &format!("merge {}", n), &b]);
        }
        19 => {
            let b = r.pick(branches).clone();
            p.both(&["cherry-pick", &b]);
        }
        20 => {
            p.both(&["revert", "--no-edit", "HEAD"]);
        }
        21 => {
            let m = *r.pick(&["--soft", "--mixed", "--hard"]);
            let t = *r.pick(&["HEAD", "HEAD~1", "ORIG_HEAD"]);
            p.both(&["reset", "-q", m, t]);
        }
        22 => {
            if p.both(&["stash"]) && r.below(3) > 0 {
                p.both(&["stash", "pop", "-q"]);
            }
        }
        23 => {
            p.both(&["restore", "--staged", "."]);
            p.both(&["restore", &f]);
        }
        24 => {
            let b = r.pick(branches).clone();
            if !p.both(&["rebase", "-q", &b]) {
                p.both(&["rebase", "--abort"]);
            }
        }
        _ => {
            p.both(&["tag", "-f", "-a", "-m", "tagged", &format!("t{}", r.below(3))]);
            if r.below(3) == 0 {
                p.both(&["gc", "-q"]);
            }
        }
    }
}

fn fuzz(seed: u64, steps: usize, init: &[&str]) -> usize {
    let mut p = Pair { tmp: Tmp::new("diff"), time: T0, log: vec![format!("seed {}", seed)] };
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut args = vec!["init", "-q", "-b", "main"];
    args.extend(init);
    for d in ["g", "c"] {
        std::fs::create_dir_all(p.tmp.path(d)).unwrap();
    }
    p.both(&args);
    p.both(&["config", "core.fsync", "none"]);
    // Test dates lie in the past; git's gc would expire every reflog entry.
    p.both(&["config", "gc.reflogExpire", "never"]);
    p.both(&["config", "gc.reflogExpireUnreachable", "never"]);
    for f in FILES.iter().take(4) {
        let body: String = (0..12).map(|i| format!("{} line {}\n", f, i)).collect();
        p.edit(format!("write {}", f), |d| write(d, f, &body));
    }
    p.both(&["add", "."]);
    p.both(&["commit", "-q", "-m", "base"]);
    let mut branches = vec!["main".to_string()];
    for n in 0..steps {
        step(&mut p, &mut r, &mut branches, n);
        p.compare();
    }
    fsck(&p.tmp.path("c"));
    p.log.len()
}

fn seeds() -> (u64, u64) {
    let n = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
    (n("CAIRN_FUZZ_SEED", 1), n("CAIRN_FUZZ_RUNS", 3))
}

#[test]
fn random_sequences_match_git() {
    let (s, n) = seeds();
    let steps = std::env::var("CAIRN_FUZZ_STEPS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
    for i in s..s + n {
        fuzz(i, steps, &[]);
    }
}

#[test]
fn random_sequences_match_git_sha256_and_reftable() {
    let (s, n) = seeds();
    for i in s..s + (n / 3).max(1) {
        fuzz(1000 + i, 25, &["--object-format=sha256"]);
        fuzz(2000 + i, 25, &["--ref-format=reftable"]);
    }
}
