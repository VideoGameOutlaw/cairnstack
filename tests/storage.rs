//! Everything cairn stores must be accepted by system git, and the reverse.

mod common;
use common::*;

fn packs(dir: &std::path::Path, ext: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join(".git/objects/pack"))
        .unwrap()
        .flatten()
        .map(|e| e.path().to_string_lossy().into_owned())
        .filter(|p| p.ends_with(ext))
        .collect();
    v.sort();
    v
}

#[test]
fn repacked_repository_passes_git_verification() {
    let t = Tmp::new("pack");
    let d = t.path("r");
    sample(&d, 7, 60);
    let before = git(&d, &["rev-list", "--objects", "--all"]);
    let count = git(&d, &["cat-file", "--batch-all-objects", "--batch-check"]);
    cairn(&d, &["repack", "-a", "-d", "-b"]);
    let ix = packs(&d, ".idx");
    assert_eq!(ix.len(), 1);
    git(&d, &["verify-pack", &ix[0]]);
    cairn(&d, &["verify-pack", &ix[0]]);
    fsck(&d);
    assert_eq!(git(&d, &["rev-list", "--objects", "--all"]), before);
    assert_eq!(git(&d, &["cat-file", "--batch-all-objects", "--batch-check"]), count);
    // The pack must actually contain deltas, within the chain limit.
    let v = git(&d, &["verify-pack", "-v", &ix[0]]);
    let chains: Vec<usize> = v.lines().filter_map(|l| l.strip_prefix("chain length = ")?.split(':').next()?.parse().ok()).collect();
    assert!(!chains.is_empty() && chains.iter().all(|&c| c <= 50), "{:?}", chains);
    // Git must be able to use the reachability bitmap and agree with its own walk.
    git(&d, &["rev-list", "--test-bitmap", "HEAD"]);
    let a = git(&d, &["rev-list", "--count", "--objects", "--use-bitmap-index", "HEAD"]);
    let b = git(&d, &["rev-list", "--count", "--objects", "HEAD"]);
    assert_eq!(a, b);
    assert_eq!(cairn(&d, &["rev-list", "--count", "--objects", "--use-bitmap-index", "HEAD"]), b);
}

#[test]
fn bitmaps_written_by_git_are_read() {
    let t = Tmp::new("bm");
    let d = t.path("r");
    sample(&d, 31, 130);
    git(&d, &["repack", "-q", "-a", "-d", "-b"]);
    let mut a: Vec<String> = cairn(&d, &["rev-list", "--objects", "--use-bitmap-index", "main"]).lines().map(|l| l[..40].to_string()).collect();
    let mut b: Vec<String> = git(&d, &["rev-list", "--objects", "main"]).lines().map(|l| l[..40].to_string()).collect();
    a.sort();
    b.sort();
    assert_eq!(a, b);
}

#[test]
fn commit_graph_and_midx_verify() {
    let t = Tmp::new("cg");
    let d = t.path("r");
    sample(&d, 11, 70);
    cairn(&d, &["repack", "-d"]);
    write(&d, "extra.txt", "x\n");
    git(&d, &["add", "."]);
    git(&d, &["commit", "-qm", "extra"]);
    cairn(&d, &["repack", "-d"]);
    assert_eq!(packs(&d, ".idx").len(), 2);
    cairn(&d, &["multi-pack-index", "write"]);
    git(&d, &["multi-pack-index", "verify"]);
    cairn(&d, &["multi-pack-index", "verify"]);
    cairn(&d, &["commit-graph", "write", "--changed-paths"]);
    git(&d, &["commit-graph", "verify"]);
    cairn(&d, &["commit-graph", "verify"]);
    for q in [vec!["log", "--format=%H", "--", "src/f1.txt"], vec!["log", "--format=%H", "--graph", "--all"], vec!["log", "--format=%H", "main", "--", "doc"]] {
        assert_eq!(git(&d, &q), cairn(&d, &q), "{:?}", q);
    }
    // Byte-for-byte: the same changed-path filters and generations as git writes.
    let f = d.join(".git/objects/info/commit-graph");
    let mine = std::fs::read(&f).unwrap();
    std::fs::remove_file(&f).unwrap();
    git(&d, &["commit-graph", "write", "--reachable", "--changed-paths"]);
    let theirs = std::fs::read(&f).unwrap();
    assert_eq!(chunk(&mine, b"CDAT"), chunk(&theirs, b"CDAT"));
    assert_eq!(chunk(&mine, b"GDA2"), chunk(&theirs, b"GDA2"));
    assert_eq!(chunk(&mine, b"BIDX"), chunk(&theirs, b"BIDX"));
    assert_eq!(chunk(&mine, b"BDAT"), chunk(&theirs, b"BDAT"));
    // And git's file is readable here.
    cairn(&d, &["commit-graph", "verify"]);
    git(&d, &["repack", "-q", "-a", "-d", "--write-midx"]);
    cairn(&d, &["multi-pack-index", "verify"]);
    fsck(&d);
}

fn chunk(d: &[u8], id: &[u8; 4]) -> Vec<u8> {
    let n = d[6] as usize;
    let off = |p: usize| u64::from_be_bytes(d[p..p + 8].try_into().unwrap()) as usize;
    for i in 0..n {
        let p = 8 + 12 * i;
        if &d[p..p + 4] == id {
            return d[off(p + 4)..off(p + 16)].to_vec();
        }
    }
    panic!("chunk missing");
}

#[test]
fn every_index_version_is_interchangeable() {
    for v in ["2", "3", "4"] {
        let t = Tmp::new("ix");
        let d = t.path("r");
        sample(&d, 5, 12);
        git(&d, &["update-index", "--index-version", v]);
        write(&d, "new file", "n\n");
        git(&d, &["add", "-N", "new file"]);
        let first = git(&d, &["ls-files"]).lines().find(|l| !l.contains(' ')).unwrap().to_string();
        git(&d, &["update-index", "--skip-worktree", &first]);
        let a = git(&d, &["ls-files", "-s", "-t"]);
        assert_eq!(a, cairn(&d, &["ls-files", "-s", "-t"]));
        write(&d, "src/added.txt", "a\n");
        cairn(&d, &["add", "src/added.txt"]);
        git(&d, &["ls-files", "--error-unmatch", "src/added.txt"]);
        assert_eq!(git(&d, &["status", "--porcelain"]), cairn(&d, &["status", "--porcelain"]));
        let head = std::fs::read(d.join(".git/index")).unwrap()[7];
        assert_eq!(head, if v == "4" { 4 } else { 3 });
        assert_eq!(git(&d, &["write-tree"]), cairn(&d, &["write-tree"]));
        fsck(&d);
    }
}

#[test]
fn reftable_is_interchangeable() {
    for algo in ["sha1", "sha256"] {
        let t = Tmp::new("rt");
        let d = t.path("r");
        std::fs::create_dir_all(&d).unwrap();
        cairn(&d, &["init", "-q", "-b", "main", "--ref-format=reftable", &format!("--object-format={}", algo)]);
        write(&d, "a", "1\n");
        cairn(&d, &["add", "a"]);
        cairn(&d, &["commit", "-qm", "one"]);
        assert_eq!(git(&d, &["log", "--format=%s"]), "one\n");
        for i in 0..40 {
            cairn(&d, &["branch", &format!("b{:03}", i)]);
            if i % 2 == 0 {
                git(&d, &["branch", &format!("g{:03}", i)]);
            }
        }
        cairn(&d, &["tag", "-a", "-m", "t", "v1"]);
        assert_eq!(git(&d, &["for-each-ref"]), cairn(&d, &["for-each-ref"]));
        git(&d, &["branch", "-D", "b003"]);
        cairn(&d, &["branch", "-D", "g004"]);
        cairn(&d, &["switch", "-q", "b010"]);
        write(&d, "a", "2\n");
        cairn(&d, &["commit", "-qam", "two"]);
        assert_eq!(git(&d, &["for-each-ref"]), cairn(&d, &["for-each-ref"]));
        assert_eq!(git(&d, &["reflog"]), cairn(&d, &["reflog"]));
        git(&d, &["pack-refs"]);
        assert_eq!(git(&d, &["for-each-ref"]), cairn(&d, &["for-each-ref"]));
        cairn(&d, &["pack-refs"]);
        assert_eq!(git(&d, &["for-each-ref"]), cairn(&d, &["for-each-ref"]));
        assert_eq!(git(&d, &["reflog"]), cairn(&d, &["reflog"]));
        git(&d, &["refs", "verify"]);
        fsck(&d);
    }
}

#[test]
fn refs_pack_and_stay_visible() {
    let t = Tmp::new("refs");
    let d = t.path("r");
    sample(&d, 3, 30);
    let before = git(&d, &["show-ref", "-d"]);
    cairn(&d, &["pack-refs", "--all"]);
    assert_eq!(git(&d, &["show-ref", "-d"]), before);
    assert_eq!(cairn(&d, &["show-ref", "-d"]), before);
    cairn(&d, &["branch", "x/y"]);
    assert!(!run(CAIRN, &d, &["branch", "x"]).status.success(), "x conflicts with x/y");
    cairn(&d, &["branch", "-D", "x/y"]);
    cairn(&d, &["branch", "x"]);
    cairn(&d, &["update-ref", "refs/heads/z", "HEAD", ""]);
    assert!(!run(CAIRN, &d, &["update-ref", "refs/heads/z", "HEAD~1", "HEAD~2"]).status.success());
    git(&d, &["refs", "verify"]);
}

#[test]
fn worktrees_are_shared_with_git() {
    let t = Tmp::new("wt");
    let d = t.path("r");
    sample(&d, 3, 8);
    let w = t.path("w");
    cairn(&d, &["worktree", "add", "-q", "-b", "side", w.to_str().unwrap()]);
    assert_eq!(git(&d, &["worktree", "list", "--porcelain"]).trim(), cairn(&d, &["worktree", "list", "--porcelain"]).trim());
    assert_eq!(git(&w, &["status", "--porcelain", "-b"]), "## side\n");
    write(&w, "n", "n\n");
    cairn(&w, &["add", "n"]);
    cairn(&w, &["commit", "-qm", "in worktree"]);
    assert_eq!(git(&d, &["log", "-1", "--format=%s", "side"]), "in worktree\n");
    assert!(!run(CAIRN, &d, &["switch", "side"]).status.success());
    cairn(&d, &["worktree", "remove", w.to_str().unwrap()]);
    assert!(!w.exists());
    fsck(&d);
}

#[test]
fn sparse_checkout_matches_git() {
    let t = Tmp::new("sp");
    let (g, c) = (t.path("g"), t.path("c"));
    sample(&g, 9, 20);
    git(&t.0, &["clone", "-q", "g", "c"]);
    for set in [vec!["src/deep"], vec!["doc"], vec!["src", "doc"]] {
        let mut a = vec!["sparse-checkout", "set"];
        a.extend(&set);
        git(&g, &a);
        cairn(&c, &a);
        assert_eq!(snapshot(&g), snapshot(&c), "{:?}", set);
        assert_eq!(git(&g, &["ls-files", "-t"]), git(&c, &["ls-files", "-t"]));
        assert_eq!(git(&g, &["sparse-checkout", "list"]), cairn(&c, &["sparse-checkout", "list"]));
        assert_eq!(git(&c, &["status", "--porcelain"]), "");
    }
    git(&g, &["sparse-checkout", "disable"]);
    cairn(&c, &["sparse-checkout", "disable"]);
    assert_eq!(snapshot(&g), snapshot(&c));
}

#[test]
fn bundles_and_archives_are_readable() {
    let t = Tmp::new("bd");
    let d = t.path("r");
    sample(&d, 21, 25);
    let b = t.path("x.bundle");
    let bs = b.to_str().unwrap();
    cairn(&d, &["bundle", "create", bs, "--all"]);
    git(&d, &["bundle", "verify", "-q", bs]);
    git(&t.0, &["clone", "-q", bs, "fromb"]);
    assert_eq!(git(&t.path("fromb"), &["rev-parse", "HEAD"]), git(&d, &["rev-parse", "HEAD"]));
    git(&d, &["bundle", "create", "-q", bs, "main~3..main"]);
    cairn(&d, &["bundle", "verify", bs]);
    let mine = cmd(CAIRN, &d, T0).args(["archive", "--prefix=p/", "HEAD"]).output().unwrap().stdout;
    let theirs = cmd("git", &d, T0).args(["archive", "--prefix=p/", "HEAD"]).output().unwrap().stdout;
    assert!(mine == theirs, "tar output is byte-identical to git's");
    let z = t.path("a.zip");
    cairn(&d, &["archive", "-o", z.to_str().unwrap(), "HEAD"]);
    let o = std::process::Command::new("unzip").args(["-tq", z.to_str().unwrap()]).output();
    if let Ok(o) = o {
        assert!(o.status.success(), "{}", text(&o));
    }
}
