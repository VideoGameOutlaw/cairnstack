//! Clones, fetches and pushes between cairn and git, over pipes and HTTP.

mod common;
use common::*;
use std::io::BufRead;
use std::path::Path;
use std::process::{Child, Stdio};

struct Server {
    child: Child,
    url: String,
}

impl Server {
    fn start(root: &Path) -> Server {
        let mut child = cmd(CAIRN, root, T0).args(["serve", "--port=0", "--enable-push", "."]).stdout(Stdio::piped()).spawn().unwrap();
        let mut l = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut l).unwrap();
        let url = l.trim().trim_start_matches("listening on ").to_string();
        assert!(url.starts_with("http://127.0.0.1:"), "{}", l);
        Server { child, url }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn same(a: &Path, b: &Path) {
    let f = |d: &Path| git(d, &["rev-parse", "HEAD", "HEAD^{tree}"]);
    assert_eq!(f(a), f(b));
    fsck(b);
}

/// Add a commit to a repository with system git.
fn grow(d: &Path, name: &str) {
    write(d, name, format!("content of {}\n", name));
    git(d, &["add", "-A"]);
    git(d, &["commit", "-qm", name]);
}

#[test]
fn all_pairings_over_a_pipe() {
    let t = Tmp::new("pipe");
    let src = t.path("src");
    sample(&src, 77, 40);
    cairn(&t.0, &["clone", "-q", "src", "cc"]);
    same(&src, &t.path("cc"));
    assert_eq!(git(&t.path("cc"), &["status", "--porcelain"]), "");
    assert_eq!(git(&t.path("cc"), &["tag"]), git(&src, &["tag"]));
    let up = format!("{} upload-pack", CAIRN);
    git(&t.0, &["clone", "-q", "--no-local", "-u", &up, "src", "gc"]);
    same(&src, &t.path("gc"));
    cairn(&t.0, &["clone", "-q", "-u", "git upload-pack", "src", "cg"]);
    same(&src, &t.path("cg"));
    // Incremental fetches send only what is new.
    for (d, args) in [("cc", vec!["fetch", "-q"]), ("cg", vec!["fetch", "-q", "--upload-pack=git upload-pack"])] {
        grow(&src, &format!("more-{}.txt", d));
        cairn(&t.path(d), &args);
        assert_eq!(git(&src, &["rev-parse", "main"]), git(&t.path(d), &["rev-parse", "origin/main"]));
        fsck(&t.path(d));
    }
    grow(&src, "for-git.txt");
    git(&t.path("gc"), &["fetch", "-q", "--upload-pack", &up]);
    assert_eq!(git(&src, &["rev-parse", "main"]), git(&t.path("gc"), &["rev-parse", "origin/main"]));
    fsck(&t.path("gc"));
    cairn(&t.path("cc"), &["pull", "-q", "--ff-only"]);
    same(&src, &t.path("cc"));
}

#[test]
fn pushes_both_ways() {
    let t = Tmp::new("push");
    let src = t.path("src");
    sample(&src, 5, 20);
    git(&t.0, &["clone", "-q", "--bare", "src", "hub.git"]);
    let hub = t.path("hub.git");
    cairn(&t.0, &["clone", "-q", "hub.git", "c"]);
    git(&t.0, &["clone", "-q", "hub.git", "g"]);
    let (c, g) = (t.path("c"), t.path("g"));
    grow(&c, "c1");
    cairn(&c, &["push", "-q"]);
    fsck(&hub);
    cairn(&c, &["push", "-q", "--receive-pack=git receive-pack", "origin", "HEAD:refs/heads/viagit"]);
    grow(&c, "c2");
    cairn(&c, &["push", "-q", "--receive-pack=git receive-pack"]);
    assert_eq!(git(&hub, &["rev-parse", "main"]), git(&c, &["rev-parse", "main"]));
    fsck(&hub);
    // A stale clone must be refused, then succeed after a rebase.
    grow(&g, "g1");
    let rp = format!("--receive-pack={} receive-pack", CAIRN);
    assert!(!run("git", &g, &["push", "-q", &rp]).status.success());
    git(&g, &["pull", "-q", "--rebase"]);
    git(&g, &["push", "-q", &rp]);
    assert_eq!(git(&hub, &["rev-parse", "main"]), git(&g, &["rev-parse", "main"]));
    grow(&c, "c3");
    assert!(!run(CAIRN, &c, &["push", "-q"]).status.success(), "non-fast-forward");
    cairn(&c, &["pull", "-q", "--rebase"]);
    cairn(&c, &["push", "-q"]);
    cairn(&c, &["push", "-q", "origin", ":viagit"]);
    assert!(!run("git", &hub, &["rev-parse", "-q", "--verify", "viagit"]).status.success());
    cairn(&c, &["push", "-q", "--tags"]);
    fsck(&hub);
}

#[test]
fn http_serves_git_and_cairn() {
    let t = Tmp::new("http");
    sample(&t.path("src"), 13, 30);
    git(&t.0, &["clone", "-q", "--bare", "src", "hub.git"]);
    let s = Server::start(&t.0);
    let url = format!("{}hub.git", s.url);
    git(&t.0, &["clone", "-q", &url, "g"]);
    cairn(&t.0, &["clone", "-q", &url, "c"]);
    let (g, c, hub) = (t.path("g"), t.path("c"), t.path("hub.git"));
    same(&hub, &g);
    same(&hub, &c);
    grow(&g, "g1");
    git(&g, &["push", "-q"]);
    cairn(&c, &["pull", "-q", "--ff-only"]);
    grow(&c, "c1");
    cairn(&c, &["push", "-q"]);
    git(&g, &["pull", "-q", "--ff-only"]);
    same(&hub, &g);
    same(&hub, &c);
    assert_eq!(git(&t.0, &["ls-remote", &url]), cairn(&t.0, &["ls-remote", &url]));
    assert!(!run(CAIRN, &t.0, &["clone", "-q", &format!("{}../etc", s.url), "x"]).status.success());
    assert!(!run(CAIRN, &t.0, &["clone", "-q", "http://192.0.2.1/x", "x"]).status.success(), "only loopback");
}

#[test]
fn shallow_clones_deepen() {
    let t = Tmp::new("shallow");
    let src = t.path("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q", "-b", "main"]);
    for i in 0..12 {
        grow(&src, &format!("f{}", i));
    }
    cairn(&t.0, &["clone", "-q", "--depth=3", "src", "c"]);
    let c = t.path("c");
    assert_eq!(git(&c, &["rev-list", "--count", "HEAD"]), "3\n");
    assert_eq!(cairn(&c, &["rev-list", "--count", "HEAD"]), "3\n");
    fsck(&c);
    cairn(&c, &["fetch", "-q", "--depth=6"]);
    assert_eq!(git(&c, &["rev-list", "--count", "HEAD"]), "6\n");
    fsck(&c);
    grow(&src, "late");
    cairn(&c, &["fetch", "-q"]);
    assert_eq!(git(&c, &["rev-list", "--count", "origin/main"]), "7\n");
    cairn(&c, &["fetch", "-q", "--unshallow"]);
    assert_eq!(git(&c, &["rev-list", "--count", "origin/main"]), "13\n");
    assert!(!c.join(".git/shallow").exists());
    fsck(&c);
    let up = format!("{} upload-pack", CAIRN);
    git(&t.0, &["clone", "-q", "--no-local", "-u", &up, "--depth=2", "src", "g"]);
    assert_eq!(git(&t.path("g"), &["rev-list", "--count", "HEAD"]), "2\n");
    git(&t.path("g"), &["fetch", "-q", "--upload-pack", &up, "--unshallow"]);
    assert_eq!(git(&t.path("g"), &["rev-list", "--count", "HEAD"]), "13\n");
    fsck(&t.path("g"));
    cairn(&t.0, &["clone", "-q", "-u", "git upload-pack", "--depth=4", "src", "cg"]);
    assert_eq!(git(&t.path("cg"), &["rev-list", "--count", "HEAD"]), "4\n");
    fsck(&t.path("cg"));
}

#[test]
fn partial_clones_fetch_on_demand() {
    let t = Tmp::new("partial");
    let src = t.path("src");
    sample(&src, 99, 30);
    git(&src, &["config", "uploadpack.allowFilter", "true"]);
    git(&src, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    for (name, up) in [("a", format!("{} upload-pack", CAIRN)), ("b", "git upload-pack".to_string())] {
        cairn(&t.0, &["clone", "-q", "-n", "--filter=blob:none", "-u", &up, "src", name]);
        let c = t.path(name);
        let blobs = |d: &Path| {
            let o = run("git", d, &["rev-list", "--objects", "--all", "--missing=print"]);
            text(&o).lines().filter(|l| l.starts_with('?')).count()
        };
        let missing = blobs(&c);
        assert!(missing > 10, "{} blobs should be missing", missing);
        cairn(&c, &["reset", "-q", "--hard"]);
        assert!(blobs(&c) < missing);
        assert_eq!(snapshot(&src), snapshot(&c));
        // History access pulls old blobs as needed.
        assert_eq!(cairn(&c, &["log", "-p", "--format=%H"]), git(&src, &["log", "-p", "--format=%H"]));
        assert!(run(CAIRN, &c, &["fsck"]).status.success());
    }
    let up = format!("{} upload-pack", CAIRN);
    git(&t.0, &["clone", "-q", "--no-local", "--filter=blob:none", "-u", &up, "-c", &format!("remote.origin.uploadpack={}", up), "src", "g"]);
    assert_eq!(snapshot(&src), snapshot(&t.path("g")));
}

#[test]
fn sha256_travels() {
    let t = Tmp::new("sha256");
    let src = t.path("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q", "-b", "main", "--object-format=sha256"]);
    grow(&src, "a");
    grow(&src, "b");
    cairn(&t.0, &["clone", "-q", "src", "c"]);
    same(&src, &t.path("c"));
    let up = format!("{} upload-pack", CAIRN);
    git(&t.0, &["clone", "-q", "--no-local", "-u", &up, "src", "g"]);
    same(&src, &t.path("g"));
}
