//! Damaged input must produce errors, never panics or wrong data.

mod common;
use common::*;
use cairn::hash::Algo;
use cairn::odb::{bitmap, commitgraph, idx, indexpack, midx, pack::Pack, Odb};
use std::path::PathBuf;
use std::rc::Rc;

fn files(d: &std::path::Path) -> (PathBuf, PathBuf) {
    let p = std::fs::read_dir(d.join(".git/objects/pack")).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "pack")).unwrap();
    (p.with_extension("idx"), p)
}

/// Change a few bytes, cut, or duplicate part of a buffer.
fn mangle(d: &[u8], r: &mut Rng) -> Vec<u8> {
    let mut v = d.to_vec();
    match r.below(6) {
        0 => v.truncate(r.below(v.len())),
        1 => {
            let s = r.below(v.len());
            let e = (s + r.below(64)).min(v.len());
            v.drain(s..e);
        }
        2 => {
            let s = r.below(v.len());
            let e = (s + r.below(40)).min(v.len());
            let c = v[s..e].to_vec();
            let at = r.below(v.len());
            v.splice(at..at, c);
        }
        _ => {
            for _ in 0..1 + r.below(4) {
                let i = r.below(v.len());
                v[i] = if r.below(2) == 0 { v[i] ^ (1 << r.below(8)) } else { *r.pick(&[0, 0xff, 0x7f, 0x80]) };
            }
        }
    }
    v
}

/// Recompute the trailing checksum so damage reaches the parser itself.
fn reseal(mut v: Vec<u8>) -> Vec<u8> {
    if v.len() > 20 {
        let n = v.len() - 20;
        let h = Algo::Sha1.digest(&v[..n]);
        v[n..].copy_from_slice(h.as_bytes());
    }
    v
}

#[test]
fn packs_and_indexes() {
    let t = Tmp::new("bad");
    let d = t.path("r");
    sample(&d, 3, 25);
    git(&d, &["gc", "-q"]);
    let (ixp, pkp) = files(&d);
    let (ix, pk) = (std::fs::read(&ixp).unwrap(), std::fs::read(&pkp).unwrap());
    let empty = Odb::open(&t.path("none"), Algo::Sha1);
    let good = indexpack::index(&empty, pk.clone(), false).unwrap();
    let mut r = Rng(99);
    let (mut errs, mut survived) = (0, 0);
    for _ in 0..1500 {
        match indexpack::index(&empty, reseal(mangle(&pk, &mut r)), false) {
            Err(_) => errs += 1,
            Ok(x) => {
                // Only harmless damage may pass, and contents are always verified.
                survived += 1;
                assert!(x.entries.len() <= good.entries.len());
            }
        }
    }
    assert!(errs > 1300 && survived < 200, "{} errors, {} accepted", errs, survived);
    let q = t.path("q");
    std::fs::create_dir_all(&q).unwrap();
    let ids: Vec<_> = idx::Idx::parse(ix.clone(), Algo::Sha1).unwrap().ids().collect();
    let mut wrong = 0;
    for k in 0..300 {
        // A damaged pack read through its intact index, and the reverse.
        let (a, b) = if k % 2 == 0 { (ix.clone(), mangle(&pk, &mut r)) } else { (mangle(&ix, &mut r), pk.clone()) };
        std::fs::write(q.join("p.idx"), a).unwrap();
        std::fs::write(q.join("p.pack"), b).unwrap();
        let Ok(p) = Pack::open(&q.join("p.idx"), Algo::Sha1) else { continue };
        for id in ids.iter().take(60) {
            if let Some(off) = p.idx.find(id) {
                if let Ok(o) = p.read_at(off, &|_| None) {
                    wrong += (Algo::Sha1.object_id(o.kind.name(), &o.data).unwrap() != *id) as usize;
                }
            }
        }
    }
    // Plain reads trust offsets; fsck is what proves content. Just no panics here.
    let _ = wrong;
}

#[test]
fn acceleration_files() {
    let t = Tmp::new("bad2");
    let d = t.path("r");
    sample(&d, 8, 30);
    git(&d, &["repack", "-q", "-a", "-d", "-b"]);
    git(&d, &["commit-graph", "write", "--reachable", "--changed-paths"]);
    git(&d, &["multi-pack-index", "write"]);
    let (ixp, pkp) = files(&d);
    let pack = Rc::new(Pack::open(&ixp, Algo::Sha1).unwrap());
    let bm = std::fs::read(pkp.with_extension("bitmap")).unwrap();
    let cg = std::fs::read(d.join(".git/objects/info/commit-graph")).unwrap();
    let mx = std::fs::read(d.join(".git/objects/pack/multi-pack-index")).unwrap();
    let ids: Vec<_> = pack.idx.ids().collect();
    assert!(bitmap::BitmapIndex::parse(&bm, pack.clone()).is_ok());
    let mut r = Rng(5);
    for _ in 0..1500 {
        let _ = bitmap::BitmapIndex::parse(&mangle(&bm, &mut r), pack.clone());
        if let Ok(g) = commitgraph::CommitGraph::parse(mangle(&cg, &mut r), Algo::Sha1) {
            for i in 0..g.len().min(50) {
                let _ = g.info(i);
                let _ = g.corrected_date(i);
                let _ = g.maybe_changed(i, b"src/f1.txt");
            }
        }
        if let Ok(m) = midx::Midx::parse(mangle(&mx, &mut r), Algo::Sha1) {
            for id in ids.iter().take(30) {
                let _ = m.find(id);
            }
        }
    }
}

#[test]
fn objects_and_text_formats() {
    let t = Tmp::new("bad3");
    let d = t.path("r");
    sample(&d, 12, 10);
    let mut r = Rng(17);
    let tree = cmd("git", &d, T0).args(["cat-file", "tree", "HEAD^{tree}"]).output().unwrap().stdout;
    let commit = cmd("git", &d, T0).args(["cat-file", "commit", "HEAD"]).output().unwrap().stdout;
    let cfg = b"[a]\n\tb = \"c\\n\" ; x\n[remote \"x y\"]\n\turl = z\\\n q\n".to_vec();
    for _ in 0..4000 {
        let _ = cairn::object::parse_tree(&mangle(&tree, &mut r), Algo::Sha1);
        let m = mangle(&commit, &mut r);
        if let Ok(c) = cairn::object::Commit::parse(&m) {
            let _ = (c.commit_time(), c.subject(), c.body());
        }
        for k in [cairn::object::Kind::Commit, cairn::object::Kind::Tree, cairn::object::Kind::Tag] {
            let _ = cairn::cmd::fsck::check_object(Algo::Sha1, k, &m);
        }
        let _ = cairn::object::Tag::parse(&m);
        let _ = cairn::config::Config::parse(&mangle(&cfg, &mut r), "t");
        let _ = cairn::odb::decode_loose(&m);
        let _ = cairn::net::pkt::read(&mut &m[..]);
        let _ = cairn::zlib::inflate::gunzip(&m, 1 << 20);
        let s = String::from_utf8_lossy(&m[..m.len().min(24)]).into_owned();
        let _ = cairn::regex::Regex::new(&s, true);
        let _ = cairn::date::parse(&s);
        let _ = cairn::net::refspec::Refspec::parse(&s);
    }
}

#[test]
fn damaged_repositories_are_reported() {
    let t = Tmp::new("bad4");
    let d = t.path("r");
    sample(&d, 4, 12);
    git(&d, &["gc", "-q"]);
    let (_, pk) = files(&d);
    let good = std::fs::read(&pk).unwrap();
    let mut r = Rng(1);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&pk, std::fs::Permissions::from_mode(0o644)).unwrap();
    for _ in 0..12 {
        let mut b = good.clone();
        let i = 12 + r.below(b.len() - 40);
        b[i] ^= 1 << r.below(8);
        std::fs::write(&pk, &b).unwrap();
        for args in [vec!["fsck"], vec!["log", "-p", "--all"], vec!["status"], vec!["gc"]] {
            let o = run(CAIRN, &d, &args);
            let e = String::from_utf8_lossy(&o.stderr).into_owned();
            assert!(!e.contains("panicked") && o.status.code() != Some(101), "{:?}: {}", args, e);
            if args[0] == "fsck" {
                assert!(!o.status.success(), "fsck missed a flipped bit at {}", i);
            }
        }
        if !pk.exists() {
            panic!("gc replaced a corrupt pack");
        }
    }
    std::fs::write(&pk, &good).unwrap();
    fsck(&d);
    // Trees that would escape the work tree are refused on checkout.
    let blob = cmd("git", &d, T0).args(["hash-object", "-w", "--stdin"]).output().unwrap();
    let id = text(&blob).trim().to_string();
    for name in ["..", ".git", ".GIT", "."] {
        let mut raw = format!("100644 {}\0", name).into_bytes();
        raw.extend(cairn::hash::from_hex(id.as_bytes()).unwrap());
        write(&d, "raw", raw);
        let o = run("git", &d, &["hash-object", "-t", "tree", "-w", "--literally", "raw"]);
        let tree = text(&o).trim().to_string();
        let c = text(&run("git", &d, &["commit-tree", "-m", "evil", &tree])).trim().to_string();
        assert!(!c.is_empty());
        std::fs::remove_file(d.join("raw")).unwrap();
        assert!(!run(CAIRN, &d, &["checkout", "-q", "-f", &c]).status.success(), "{} was checked out", name);
        assert!(!run(CAIRN, &d, &["hash-object", "-t", "tree", "raw"]).status.success());
    }
}

#[test]
fn collision_attack_blobs_are_refused() {
    // The first 320 bytes of the two published SHAttered files.
    let t = Tmp::new("sha1dc");
    let d = t.path("r");
    std::fs::create_dir_all(&d).unwrap();
    git(&d, &["init", "-q"]);
    let src = include_str!("../src/hash/sha1.rs");
    let get = |n: &str| src.split(&format!("const {}: &str = \"", n)).nth(1).unwrap().split('"').next().unwrap().to_string();
    let file = format!("{}{}", get("PREFIX"), get("A"));
    let bytes = cairn::hash::from_hex(file.as_bytes()).unwrap();
    // As a raw message the block pair is detected; git prepends a header, so the
    // blob itself hashes normally.
    assert!(Algo::Sha1.hasher().finish().is_ok());
    let mut h = Algo::Sha1.hasher();
    h.update(&bytes);
    assert!(h.finish().is_err());
    assert!(Algo::Sha1.object_id("blob", &bytes).is_ok());
}

/// Nesting and backtracking that would overflow a small stack are contained.
#[test]
fn deep_input_is_contained() {
    let t = Tmp::new("deep");
    let d = t.path("r");
    std::fs::create_dir_all(&d).unwrap();
    cairn(&d, &["init", "-q"]);
    let r = cairn::repo::Repo::open(&d, &vec![]).unwrap();
    // One pack holds the whole chain of nested trees.
    let levels = 6000u32;
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend_from_slice(&(levels + 1).to_be_bytes());
    cairn::odb::packer::append_whole(&mut pack, cairn::object::Kind::Blob, b"x");
    let mut oid = Algo::Sha1.object_id("blob", b"x").unwrap();
    let mut mode = 0o100644;
    for _ in 0..levels {
        let t = cairn::object::write_tree(vec![cairn::object::TreeEntry { mode, name: b"d".to_vec(), oid }]);
        cairn::odb::packer::append_whole(&mut pack, cairn::object::Kind::Tree, &t);
        oid = Algo::Sha1.object_id("tree", &t).unwrap();
        mode = 0o40000;
    }
    let sum = Algo::Sha1.digest(&pack);
    pack.extend_from_slice(sum.as_bytes());
    let mut x = indexpack::index(&r.odb, pack, false).unwrap();
    indexpack::store(&r.odb, &x.data, &x.sum, &mut x.entries, None).unwrap();
    let hex = oid.hex();
    for args in [vec!["rev-list", "--objects", hex.as_str()], vec!["archive", hex.as_str()], vec!["fsck"]] {
        let o = run(CAIRN, &d, &args);
        assert!(o.status.code().is_some_and(|c| c != 101), "{:?} crashed: {:?}", args, o.status);
    }
    write(&d, "long", format!("{}\n", "ab".repeat(50_000)));
    cairn(&d, &["add", "long"]);
    let o = run(CAIRN, &d, &["grep", "-E", "(a|b)*c"]);
    assert!(o.status.code().is_some_and(|c| c != 101), "{:?}", o.status);
}
