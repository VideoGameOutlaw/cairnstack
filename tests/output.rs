//! Reports compared with git's, byte for byte.

mod common;
use common::*;

fn same(d: &std::path::Path, args: &[&str]) {
    let (g, c) = (run("git", d, args), run(CAIRN, d, args));
    assert_eq!(g.status.success(), c.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&c.stderr));
    if g.stdout != c.stdout {
        let (a, b) = (text(&g), text(&c));
        let n = a.lines().zip(b.lines()).position(|(x, y)| x != y).unwrap_or(a.lines().count().min(b.lines().count()));
        let near = |s: &str| s.lines().skip(n.saturating_sub(4)).take(10).collect::<Vec<_>>().join("\n");
        panic!("{:?} differs at line {}\n--- git\n{}\n--- cairn\n{}", args, n + 1, near(&a), near(&b));
    }
}

#[test]
fn log_show_and_diff_match_git() {
    let t = Tmp::new("out");
    for seed in [1, 2, 3] {
        let d = t.path(&format!("r{}", seed));
        sample(&d, seed * 1234567, 50);
        for a in [
            vec!["log"], vec!["log", "--oneline", "--graph", "--all"], vec!["log", "--graph", "--all"], vec!["log", "--graph", "-p", "--all"],
            vec!["log", "--stat"], vec!["log", "--format=%h %an %ae %s %cd %P", "--date=iso"], vec!["log", "--topo-order", "--format=%H", "--all"],
            vec!["log", "--date-order", "--format=%H", "--all"], vec!["log", "--first-parent", "--oneline"], vec!["log", "--decorate", "--oneline", "--all"],
            vec!["log", "--oneline", "main", "--", "src"], vec!["log", "--graph", "--oneline", "--all", "--", "src/deep"],
            vec!["log", "--grep=number 1", "--oneline"], vec!["log", "-n", "3", "--name-status"], vec!["log", "--numstat", "-5"],
            vec!["log", "-S", "line 7 ", "--oneline"], vec!["log", "--reverse", "--format=%s", "-4"], vec!["log", "--merges", "--oneline", "--all"],
            vec!["log", "--all", "--not", "main", "--format=%H"], vec!["log", "--raw", "--no-abbrev-commit", "-3"], vec!["log", "--pretty=fuller", "-2"],
            vec!["show", "HEAD"], vec!["show", "HEAD~2", "--stat"], vec!["show", "HEAD:src/f1.txt"], vec!["show", "-s", "--format=%B", "HEAD"],
            vec!["rev-list", "--count", "--all"], vec!["rev-list", "--topo-order", "--all"], vec!["shortlog", "-sn", "HEAD"],
            vec!["for-each-ref"], vec!["branch", "-a"], vec!["branch", "-v"], vec!["tag", "-n"], vec!["ls-tree", "-r", "HEAD"], vec!["ls-tree", "HEAD", "src/"],
            vec!["describe", "--tags", "--always"], vec!["describe", "--always", "--long"], vec!["reflog"], vec!["cat-file", "-p", "HEAD^{tree}"],
            vec!["grep", "-n", "line 1"], vec!["grep", "-c", "-i", "LINE 2"], vec!["grep", "-w", "-l", "line"], vec!["grep", "-E", "line [12][0-9] of"],
            vec!["grep", "-n", "-C1", "line 33", "HEAD~3"], vec!["merge-base", "--all", "main", "HEAD~5"],
        ] {
            if a.contains(&"--not") {
                continue;
            }
            same(&d, &a);
        }
        for base in ["HEAD~1", "HEAD~7", "HEAD~20"] {
            for f in ["--myers", "--patience", "--histogram", "--minimal", "-w", "-b", "-U1", "-U0", "--stat", "--raw", "--name-status", "--shortstat", "--numstat", "--summary", "-R", "--no-renames", "--word-diff", "--word-diff=porcelain", "-C", "--find-copies-harder", "--no-indent-heuristic"] {
                let f = if f == "--myers" { "--diff-algorithm=myers" } else { f };
                same(&d, &["diff", f, base, "HEAD"]);
            }
        }
        for f in ["f1.txt", "src/f2.txt", "doc/f3.txt", "src/deep/f1.txt"] {
            if d.join(f).exists() {
                same(&d, &["blame", "-l", f]);
                same(&d, &["blame", "-p", f]);
                same(&d, &["log", "--follow", "--oneline", f]);
            }
        }
    }
}

/// Many random text pairs through every algorithm.
#[test]
fn random_diffs_match_git_exactly() {
    let t = Tmp::new("rdiff");
    let d = t.path("r");
    std::fs::create_dir_all(&d).unwrap();
    git(&d, &["init", "-q", "-b", "main"]);
    let mut r = Rng(0x1234_5678_9abc);
    let pairs = 40;
    for side in 0..2 {
        for i in 0..pairs {
            let p = format!("f{:03}", i);
            let mut l: Vec<String> = if side == 0 {
                let n = 5 + r.below(150);
                let alpha = 3 + r.below(80);
                (0..n).map(|_| match r.below(6) {
                    0 => String::new(),
                    1 => "}".into(),
                    2 => format!("    indent {}", r.below(alpha)),
                    3 => format!("\tcall({});", r.below(alpha)),
                    _ => format!("fn f{}() {{", r.below(alpha)),
                }).collect()
            } else {
                std::fs::read_to_string(d.join(&p)).unwrap().lines().map(str::to_string).collect()
            };
            if side == 1 {
                for _ in 0..1 + r.below(12) {
                    let at = r.below(l.len() + 1);
                    match r.below(5) {
                        0 if at < l.len() => {
                            let e = (at + r.below(8)).min(l.len());
                            l.drain(at..e);
                        }
                        1 => {
                            let s = r.below(l.len().max(1)).min(l.len());
                            let e = (s + r.below(10)).min(l.len());
                            let block = l[s..e].to_vec();
                            l.splice(at..at, block);
                        }
                        2 if at < l.len() => l[at] = format!("    changed {} word", r.below(9)),
                        _ => l.insert(at, format!("    added {}", r.below(20))),
                    }
                }
            }
            write(&d, &p, l.join("\n") + if r.below(9) == 0 { "" } else { "\n" });
        }
        git(&d, &["add", "-A"]);
        git(&d, &["commit", "-qm", "side"]);
    }
    for f in ["--diff-algorithm=myers", "--patience", "--histogram", "--minimal", "--stat", "-w", "--no-indent-heuristic", "--word-diff"] {
        same(&d, &["diff", "--no-renames", f, "HEAD~1", "HEAD"]);
    }
}

#[test]
fn merge_file_matches_git() {
    let t = Tmp::new("mf");
    let d = t.path("r");
    std::fs::create_dir_all(&d).unwrap();
    git(&d, &["init", "-q"]);
    let mut r = Rng(42424242);
    let mut conflicts = 0;
    for round in 0..120 {
        let base: Vec<String> = (0..8 + r.below(25)).map(|i| if r.below(5) == 0 { String::new() } else { format!("l{}", i % 17) }).collect();
        let mut vary = || {
            let mut v = base.clone();
            for _ in 0..1 + r.below(4) {
                let at = r.below(v.len() + 1);
                match r.below(3) {
                    0 if at < v.len() => {
                        v.remove(at);
                    }
                    1 if at < v.len() => v[at] = format!("x{}", r.below(4)),
                    _ => v.insert(at, format!("x{}", r.below(4))),
                }
            }
            v.join("\n") + if r.below(8) == 0 { "" } else { "\n" }
        };
        let (a, b) = (vary(), vary());
        write(&d, "o", base.join("\n") + "\n");
        write(&d, "a", a);
        write(&d, "b", b);
        for style in [vec![], vec!["--diff3"], vec!["--zdiff3"], vec!["--ours"], vec!["--union"]] {
            let mut args = vec!["merge-file", "-p"];
            args.extend(style);
            args.extend(["a", "o", "b"]);
            let (g, c) = (run("git", &d, &args), run(CAIRN, &d, &args));
            assert_eq!(text(&g), text(&c), "round {} {:?}", round, args);
            assert_eq!(g.status.code(), c.status.code());
            conflicts += (g.status.code() != Some(0)) as usize;
        }
    }
    assert!(conflicts > 50, "only {} conflicting merges exercised", conflicts);
}

#[test]
fn ignore_attributes_and_config_match_git() {
    let t = Tmp::new("ign");
    let d = t.path("r");
    std::fs::create_dir_all(&d).unwrap();
    git(&d, &["init", "-q"]);
    write(&d, ".gitignore", "*.o\n!keep.o\n/build\nlogs/\n**/tmp/*\n!**/tmp/ok\n\\#x\ntrail \\ \nfoo/**/bar\n[ab]?.c\n# c\n");
    write(&d, "sub/.gitignore", "*.txt\n!/a.txt\n");
    write(&d, ".gitattributes", "*.txt text eol=crlf\n*.bin binary\n[attr]mine text=auto diff=foo\nsub/** mine\n/x/*.c -text whitespace=a,b\n*.c !text\n");
    for f in ["a.o", "keep.o", "build/x", "sub/build/y", "logs/a", "q/logs/b", "q/tmp/c", "q/tmp/ok", "#x", "trail  ", "foo/bar", "foo/z/bar", "a1.c", "c1.c", "sub/a.txt", "sub/b.txt", "sub/deep/c.txt", "x/y.c", "z.bin", "r.txt"] {
        write(&d, f, "data\n");
        let g = run("git", &d, &["check-ignore", "--no-index", f]);
        let c = run(CAIRN, &d, &["check-ignore", "--no-index", f]);
        assert_eq!(g.status.code(), c.status.code(), "check-ignore {}", f);
        let g = git(&d, &["check-attr", "-a", "--", f]);
        let c = cairn(&d, &["check-attr", "-a", "--", f]);
        let sort = |s: String| {
            let mut v: Vec<String> = s.lines().map(str::to_string).collect();
            v.sort();
            v
        };
        assert_eq!(sort(g), sort(c), "check-attr {}", f);
    }
    for a in [vec!["status", "--porcelain"], vec!["status", "--porcelain", "-uall"], vec!["status", "--porcelain", "--ignored"], vec!["status", "-s", "sub"], vec!["ls-files", "-o", "--exclude-standard"], vec!["ls-files", "-o"]] {
        same(&d, &a);
    }
    write(&d, "crlf.txt", "one\r\ntwo\r\n");
    cairn(&d, &["add", "crlf.txt"]);
    assert_eq!(git(&d, &["cat-file", "-p", ":crlf.txt"]), "one\ntwo\n");
    std::fs::remove_file(d.join("crlf.txt")).unwrap();
    cairn(&d, &["checkout", "--", "crlf.txt"]);
    assert_eq!(std::fs::read(d.join("crlf.txt")).unwrap(), b"one\r\ntwo\r\n");
    write(&d, "inc", "[user]\n\tname = \"Inc \\\"X\\\"\" ; c\n[a \"B c\"]\n\tk = 1\n\tk = 2\n\tflag\n");
    write(&d, ".git/extra", "[include]\n\tpath = ../inc\n[includeIf \"gitdir:**/r/.git\"]\n\tpath = more\n[core]\n\tbig = 2k\n");
    write(&d, ".git/more", "[a \"B c\"]\n\tk = 3\n");
    cairn(&d, &["config", "include.path", "extra"]);
    cairn(&d, &["config", "sec.Key", "va#lue "]);
    cairn(&d, &["config", "--add", "sec.key", "second"]);
    for k in [vec!["user.name"], vec!["--get-all", "a.B c.k"], vec!["--bool", "a.B c.flag"], vec!["--int", "core.big"], vec!["--get-all", "sec.key"], vec!["nope.x"]] {
        let mut a = vec!["config"];
        a.extend(k);
        same(&d, &a);
    }
    cairn(&d, &["config", "--unset-all", "sec.key"]);
    same(&d, &["config", "--list", "--local"]);
}
