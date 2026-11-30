//! Shared helpers: isolated environments and side-by-side git/cairn runs.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

pub const CAIRN: &str = env!("CARGO_BIN_EXE_cairn");

/// A scratch directory removed on drop.
pub struct Tmp(pub PathBuf);

impl Tmp {
    pub fn new(tag: &str) -> Tmp {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().canonicalize().unwrap();
        let p = base.join(format!("cairnstack-{}-{}-{}", tag, std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    pub fn path(&self, s: &str) -> PathBuf {
        self.0.join(s)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        if std::env::var_os("CAIRN_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// The real git binary, skipping launcher shims that cost time per call.
fn git_binary() -> &'static PathBuf {
    static G: OnceLock<PathBuf> = OnceLock::new();
    G.get_or_init(|| {
        let o = Command::new("git").arg("--exec-path").output().expect("git is required for tests");
        let p = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()).join("git");
        if p.is_file() { p } else { "git".into() }
    })
}

/// A command with no access to the user's configuration.
pub fn cmd(prog: &str, dir: &Path, time: i64) -> Command {
    let mut c = if prog == "git" { Command::new(git_binary()) } else { Command::new(prog) };
    let home = std::env::temp_dir().join("cairnstack-empty-home");
    let _ = std::fs::create_dir_all(&home);
    c.current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir().canonicalize().unwrap())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_PAGER", "cat")
        .env("TERM", "dumb")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Ann Author")
        .env("GIT_AUTHOR_EMAIL", "ann@example.com")
        .env("GIT_COMMITTER_NAME", "Cy Committer")
        .env("GIT_COMMITTER_EMAIL", "cy@example.com")
        .env("GIT_AUTHOR_DATE", format!("{} +0000", time))
        .env("GIT_COMMITTER_DATE", format!("{} +0000", time))
        .stdin(Stdio::null());
    c
}

pub const T0: i64 = 1_700_000_000;

pub fn run(prog: &str, dir: &Path, args: &[&str]) -> Output {
    cmd(prog, dir, T0).args(args).output().unwrap()
}

pub fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Run and require success.
pub fn ok(prog: &str, dir: &Path, args: &[&str]) -> String {
    let o = run(prog, dir, args);
    assert!(
        o.status.success(),
        "{} {:?} in {} failed: {}\n{}{}",
        prog, args, dir.display(), o.status, text(&o), String::from_utf8_lossy(&o.stderr)
    );
    text(&o)
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    ok("git", dir, args)
}
pub fn cairn(dir: &Path, args: &[&str]) -> String {
    ok(CAIRN, dir, args)
}

/// `git fsck --strict` must find nothing wrong.
pub fn fsck(dir: &Path) {
    let o = run("git", dir, &["fsck", "--strict", "--no-dangling"]);
    let e = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success() && !text(&o).contains("missing") && !e.contains("error"), "git fsck: {}{}", text(&o), e);
    let o = run(CAIRN, dir, &["fsck", "--strict", "--no-dangling"]);
    assert!(o.status.success(), "cairn fsck: {}{}", text(&o), String::from_utf8_lossy(&o.stderr));
}

pub fn write(dir: &Path, p: &str, d: impl AsRef<[u8]>) {
    let f = dir.join(p);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(f, d).unwrap();
}

/// xorshift generator.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n.max(1)
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        let i = self.below(v.len());
        &v[i]
    }
}

/// Work tree contents (path to bytes), ignoring `.git`.
pub fn snapshot(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn go(d: &Path, pre: &str, m: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n == ".git" {
                continue;
            }
            let p = format!("{}{}", pre, n);
            let t = e.file_type().unwrap();
            if t.is_dir() {
                go(&e.path(), &format!("{}/", p), m);
            } else if t.is_symlink() {
                m.insert(p, format!("-> {}", std::fs::read_link(e.path()).unwrap().display()).into_bytes());
            } else {
                use std::os::unix::fs::PermissionsExt;
                let x = e.metadata().unwrap().permissions().mode() & 0o100 != 0;
                let mut v = std::fs::read(e.path()).unwrap();
                v.push(x as u8);
                m.insert(p, v);
            }
        }
    }
    let mut m = Default::default();
    go(dir, "", &mut m);
    m
}

/// A repository with branches, merges, renames and several files.
pub fn sample(dir: &Path, seed: u64, commits: usize) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    let mut r = Rng(seed | 1);
    let mut branches = vec!["main".to_string()];
    for i in 0..commits {
        let t = T0 + i as i64 * 60;
        let g = |a: &[&str]| cmd("git", dir, t).args(a).output().unwrap();
        match r.below(8) {
            0 if i > 2 && branches.len() < 5 => {
                let b = format!("b{}", i);
                g(&["checkout", "-q", "-b", &b]);
                branches.push(b);
            }
            1 if branches.len() > 1 => {
                let b = r.pick(&branches).clone();
                g(&["checkout", "-q", &b]);
            }
            2 if branches.len() > 1 => {
                let b = r.pick(&branches).clone();
                if !g(&["merge", "-q", "--no-ff", "-m", "merge", &b]).status.success() {
                    g(&["merge", "--abort"]);
                }
            }
            _ => {}
        }
        for _ in 0..1 + r.below(3) {
            let p = format!("{}f{}.txt", r.pick(&["", "src/", "src/deep/", "doc/"]), r.below(8));
            let old = std::fs::read_to_string(dir.join(&p)).unwrap_or_default();
            let mut l: Vec<String> = old.lines().map(str::to_string).collect();
            for _ in 0..1 + r.below(5) {
                let at = r.below(l.len() + 1);
                if r.below(3) == 0 && at < l.len() {
                    l.remove(at);
                } else {
                    l.insert(at, format!("line {} of {}", r.below(60), p));
                }
            }
            write(dir, &p, l.join("\n") + "\n");
        }
        g(&["add", "-A"]);
        g(&["commit", "-q", "-m", &format!("commit number {}\n\nBody text {}.", i, r.below(100))]);
        if r.below(9) == 0 {
            g(&["tag", "-a", "-m", "a tag", &format!("v{}", i)]);
        }
    }
    git(dir, &["checkout", "-q", "main"]);
}
