//! References: the files backend, transactions and reflogs. The reftable backend
//! lives in `reftable` and is dispatched from here.

use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::{Algo, Oid};
use crate::reftable;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefVal {
    Id(Oid),
    Sym(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RefBackend {
    Files,
    Reftable,
}

/// One reflog line.
#[derive(Clone, Debug, PartialEq)]
pub struct LogEntry {
    pub old: Oid,
    pub new: Oid,
    /// `Name <mail> secs tz`
    pub who: String,
    pub msg: String,
}

/// A requested change to one ref.
#[derive(Clone, Debug)]
pub struct Update {
    pub name: String,
    /// None deletes.
    pub new: Option<RefVal>,
    /// Expected current id; `Some(None)` means it must not exist.
    pub expect: Option<Option<Oid>>,
    /// Reflog identity and message; None writes no log.
    pub log: Option<(String, String)>,
}

impl Update {
    pub fn set(name: &str, new: Oid, expect: Option<Option<Oid>>, log: Option<(String, String)>) -> Update {
        Update { name: name.into(), new: Some(RefVal::Id(new)), expect, log }
    }
    pub fn delete(name: &str, expect: Option<Oid>) -> Update {
        Update { name: name.into(), new: None, expect: expect.map(Some), log: None }
    }
}

pub struct Refs {
    pub backend: RefBackend,
    git_dir: PathBuf,
    common: PathBuf,
    algo: Algo,
}

/// Packed refs: name to (id, peeled id).
type Packed = BTreeMap<String, (Oid, Option<Oid>)>;

/// Whether `name` is an acceptable full ref name.
pub fn valid_name(name: &str) -> bool {
    if name.is_empty() || name == "@" || name.starts_with('/') || name.ends_with('/') || name.ends_with('.') {
        return false;
    }
    if name.contains("..") || name.contains("@{") || name.contains("//") {
        return false;
    }
    if name.bytes().any(|c| c < 32 || c == 127 || b" ~^:?*[\\".contains(&c)) {
        return false;
    }
    name.split('/').all(|c| !c.starts_with('.') && !c.ends_with(".lock"))
}

/// Refs that belong to one worktree only.
fn per_worktree(name: &str) -> bool {
    !name.starts_with("refs/")
        || name.starts_with("refs/bisect/")
        || name.starts_with("refs/worktree/")
        || name.starts_with("refs/rewritten/")
}

/// Whether updates to this ref are logged by default in a non-bare repository.
fn autolog(name: &str) -> bool {
    name == "HEAD"
        || name.starts_with("refs/heads/")
        || name.starts_with("refs/remotes/")
        || name.starts_with("refs/notes/")
}

impl Refs {
    pub fn new(backend: RefBackend, git_dir: PathBuf, common: PathBuf, algo: Algo) -> Refs {
        Refs { backend, git_dir, common, algo }
    }

    fn base(&self, name: &str) -> &Path {
        if per_worktree(name) {
            &self.git_dir
        } else {
            &self.common
        }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.base(name).join(name)
    }
    fn log_path(&self, name: &str) -> PathBuf {
        self.base(name).join("logs").join(name)
    }
    fn stack(&self, name: &str) -> reftable::Stack {
        reftable::Stack::new(self.base(name).join("reftable"), self.algo)
    }

    fn packed(&self) -> Result<Packed> {
        let mut m = Packed::new();
        let Some(d) = fsx::read_opt(&self.common.join("packed-refs"))? else { return Ok(m) };
        let mut last: Option<String> = None;
        for l in d.split(|&c| c == b'\n') {
            if l.is_empty() || l[0] == b'#' {
                continue;
            }
            if l[0] == b'^' {
                if let Some(e) = last.as_ref().and_then(|n| m.get_mut(n)) {
                    e.1 = Oid::parse(&l[1..]);
                }
                continue;
            }
            let hl = self.algo.hex_len();
            if l.len() < hl + 2 || l[hl] != b' ' {
                bail!("unexpected line in packed-refs: {}", String::from_utf8_lossy(l));
            }
            let name = String::from_utf8_lossy(&l[hl + 1..]).into_owned();
            m.insert(name.clone(), (Oid::parse_or_err(&l[..hl])?, None));
            last = Some(name);
        }
        Ok(m)
    }

    fn read_loose(&self, name: &str) -> Result<Option<RefVal>> {
        let p = self.path(name);
        // A symlink ref (old style HEAD) reads as a symref.
        if let Ok(t) = std::fs::read_link(&p) {
            let t = t.to_string_lossy().into_owned();
            if t.starts_with("refs/") {
                return Ok(Some(RefVal::Sym(t)));
            }
        }
        let Some(d) = fsx::read_opt(&p)? else { return Ok(None) };
        let s = String::from_utf8_lossy(&d);
        if let Some(t) = s.strip_prefix("ref:") {
            return Ok(Some(RefVal::Sym(t.trim().to_string())));
        }
        let hl = self.algo.hex_len();
        match d.get(..hl).and_then(Oid::parse) {
            Some(o) if d.len() == hl || d[hl].is_ascii_whitespace() => Ok(Some(RefVal::Id(o))),
            _ => bail!("bad ref '{}': broken contents", name),
        }
    }

    /// Read without following symbolic refs.
    pub fn read(&self, name: &str) -> Result<Option<RefVal>> {
        if self.backend == RefBackend::Reftable && !matches!(name, "FETCH_HEAD" | "MERGE_HEAD") {
            return self.stack(name).read(name);
        }
        if let Some(v) = self.read_loose(name)? {
            return Ok(Some(v));
        }
        if name.starts_with("refs/") {
            return Ok(self.packed()?.get(name).map(|e| RefVal::Id(e.0)));
        }
        Ok(None)
    }

    /// Follow symbolic refs. Returns the final name and its id (None if unborn).
    pub fn resolve(&self, name: &str) -> Result<(String, Option<Oid>)> {
        let mut n = name.to_string();
        for _ in 0..6 {
            match self.read(&n)? {
                Some(RefVal::Id(o)) => return Ok((n, Some(o))),
                Some(RefVal::Sym(t)) => n = t,
                None => return Ok((n, None)),
            }
        }
        bail!("too many levels of symbolic refs: {}", name)
    }

    pub fn id(&self, name: &str) -> Result<Option<Oid>> {
        Ok(self.resolve(name)?.1)
    }

    /// The branch HEAD points to (full ref name), or None when detached.
    pub fn head_branch(&self) -> Result<Option<String>> {
        Ok(match self.read("HEAD")? {
            Some(RefVal::Sym(t)) => Some(t),
            _ => None,
        })
    }
    pub fn head_id(&self) -> Result<Option<Oid>> {
        self.id("HEAD")
    }

    /// All refs under a prefix, sorted by name, unresolved.
    pub fn list_raw(&self, prefix: &str) -> Result<Vec<(String, RefVal)>> {
        let mut m: BTreeMap<String, RefVal> = BTreeMap::new();
        if self.backend == RefBackend::Reftable {
            for base in [&self.common, &self.git_dir] {
                let st = reftable::Stack::new(base.join("reftable"), self.algo);
                for (n, v) in st.all()? {
                    if n.starts_with("refs/") && (*base == self.git_dir || !per_worktree(&n)) {
                        m.insert(n, v);
                    }
                }
            }
        } else {
            for (n, (o, _)) in self.packed()? {
                m.insert(n, RefVal::Id(o));
            }
            for base in [&self.common, &self.git_dir] {
                let mut stack = vec!["refs".to_string()];
                while let Some(d) = stack.pop() {
                    let Ok(rd) = std::fs::read_dir(base.join(&d)) else { continue };
                    for e in rd.flatten() {
                        let n = format!("{}/{}", d, e.file_name().to_string_lossy());
                        if e.path().is_dir() {
                            stack.push(n);
                        } else if !n.ends_with(".lock")
                            && valid_name(&n)
                            && (*base == self.git_dir || !per_worktree(&n))
                        {
                            if let Some(v) = self.read_loose(&n)? {
                                m.insert(n, v);
                            }
                        }
                    }
                }
            }
        }
        Ok(m.into_iter().filter(|(n, _)| n.starts_with(prefix)).collect())
    }

    /// All refs under a prefix resolved to ids; dangling symrefs are skipped.
    pub fn list(&self, prefix: &str) -> Result<Vec<(String, Oid)>> {
        let mut v = Vec::new();
        for (n, r) in self.list_raw(prefix)? {
            match r {
                RefVal::Id(o) => v.push((n, o)),
                RefVal::Sym(_) => {
                    if let Some(o) = self.id(&n)? {
                        v.push((n, o));
                    }
                }
            }
        }
        Ok(v)
    }

    /// Point a symbolic ref at a target.
    pub fn set_symref(&self, name: &str, target: &str, log: Option<(String, String, Oid, Oid)>) -> Result<()> {
        if self.backend == RefBackend::Reftable {
            let l = log.map(|(who, msg, old, new)| (name.to_string(), LogEntry { old, new, who, msg }));
            return self.stack(name).apply(&[(name.to_string(), Some(RefVal::Sym(target.into())))], &Vec::from_iter(l));
        }
        fsx::Lock::acquire(&self.path(name))?.commit(format!("ref: {}\n", target).as_bytes())?;
        if let Some((who, msg, old, new)) = log {
            self.append_log(name, &old, &new, &who, &msg)?;
        }
        Ok(())
    }

    /// Update one ref, following symbolic refs; HEAD's log is written too when
    /// HEAD points at the ref.
    pub fn update(&self, u: Update) -> Result<()> {
        let (target, _) = self.resolve(&u.name)?;
        self.transaction(vec![Update { name: target, ..u }])
    }

    /// Apply updates atomically per backend rules, without following symrefs.
    pub fn transaction(&self, ups: Vec<Update>) -> Result<()> {
        for u in &ups {
            if u.new.is_some() && u.name.starts_with("refs/") && !valid_name(&u.name) {
                bail!("'{}' is not a valid ref name", u.name);
            }
        }
        let head = self.head_branch()?;
        if self.backend == RefBackend::Reftable {
            return self.transaction_reftable(ups, head);
        }
        let mut names: Vec<&str> = ups.iter().map(|u| u.name.as_str()).collect();
        names.sort_unstable();
        if names.windows(2).any(|w| w[0] == w[1]) {
            bail!("multiple updates for one ref not allowed");
        }
        // Phase 1: take every lock and verify expectations.
        let mut locks = Vec::new();
        let mut olds = Vec::new();
        for u in &ups {
            self.clear_empty_dirs(&u.name);
            locks.push(fsx::Lock::acquire(&self.path(&u.name)).map_err(|e| crate::err!("cannot lock ref '{}': {}", u.name, e))?);
            let cur = match self.read(&u.name)? {
                Some(RefVal::Id(o)) => Some(o),
                Some(RefVal::Sym(_)) => self.id(&u.name)?,
                None => None,
            };
            if let Some(want) = &u.expect {
                if *want != cur {
                    let show = |o: &Option<Oid>| o.map_or("none".into(), |x| x.hex());
                    bail!("cannot lock ref '{}': is at {} but expected {}", u.name, show(&cur), show(want));
                }
            }
            olds.push(cur);
        }
        self.check_conflicts(&ups)?;
        // Phase 2: write new values by rename; deletions drop packed entries first.
        let dels: Vec<&str> = ups.iter().filter(|u| u.new.is_none()).map(|u| u.name.as_str()).collect();
        if !dels.is_empty() {
            let mut packed = self.packed()?;
            let before = packed.len();
            packed.retain(|n, _| !dels.contains(&n.as_str()));
            if packed.len() != before {
                self.write_packed(&packed)?;
            }
        }
        let zero = self.algo.zero();
        for ((u, lock), old) in ups.iter().zip(locks).zip(olds) {
            match &u.new {
                Some(v) => {
                    let new = match v {
                        RefVal::Id(o) => *o,
                        RefVal::Sym(t) => self.id(t)?.unwrap_or(zero),
                    };
                    let old = old.unwrap_or(zero);
                    if let Some((who, msg)) = &u.log {
                        if autolog(&u.name) || self.log_path(&u.name).is_file() {
                            self.append_log(&u.name, &old, &new, who, msg)?;
                        }
                        if head.as_deref() == Some(&u.name) {
                            self.append_log("HEAD", &old, &new, who, msg)?;
                        }
                    }
                    let text = match v {
                        RefVal::Id(o) => format!("{}\n", o),
                        RefVal::Sym(t) => format!("ref: {}\n", t),
                    };
                    let path = self.path(&u.name);
                    if path.is_dir() {
                        let _ = std::fs::remove_dir(&path);
                    }
                    lock.commit(text.as_bytes())?;
                }
                None => {
                    if let (Some((who, msg)), Some(old), true) = (&u.log, old, head.as_deref() == Some(&u.name)) {
                        self.append_log("HEAD", &old, &zero, who, msg)?;
                    }
                    fsx::remove_if(&self.path(&u.name))?;
                    fsx::remove_if(&self.log_path(&u.name))?;
                    drop(lock);
                    self.prune_dirs(&u.name);
                }
            }
        }
        Ok(())
    }

    /// Reject `a` next to `a/b`.
    fn check_conflicts(&self, ups: &[Update]) -> Result<()> {
        let mut all: Option<Vec<String>> = None;
        for u in ups.iter().filter(|u| u.new.is_some() && u.name.starts_with("refs/")) {
            if self.read(&u.name)?.is_some() {
                continue;
            }
            if all.is_none() {
                let mut v: Vec<String> = self.list_raw("refs/")?.into_iter().map(|x| x.0).collect();
                v.retain(|n| !ups.iter().any(|d| d.new.is_none() && d.name == *n));
                all = Some(v);
            }
            for n in all.iter().flatten() {
                if n.starts_with(&format!("{}/", u.name)) || u.name.starts_with(&format!("{}/", n)) {
                    bail!("cannot lock ref '{}': '{}' exists; cannot create '{}'", u.name, n, u.name);
                }
            }
        }
        Ok(())
    }

    fn transaction_reftable(&self, ups: Vec<Update>, head: Option<String>) -> Result<()> {
        self.check_conflicts(&ups)?;
        let zero = self.algo.zero();
        let mut recs = Vec::new();
        let mut logs = Vec::new();
        let Some(first) = ups.first() else { return Ok(()) };
        let stack = self.stack(&first.name);
        let lock = stack.lock()?;
        for u in &ups {
            let cur = self.id(&u.name)?;
            if let Some(want) = &u.expect {
                if *want != cur {
                    bail!("cannot lock ref '{}': unexpected current value", u.name);
                }
            }
            recs.push((u.name.clone(), u.new.clone()));
            let new = match &u.new {
                Some(RefVal::Id(o)) => *o,
                _ => zero,
            };
            if let Some((who, msg)) = &u.log {
                let e = LogEntry { old: cur.unwrap_or(zero), new, who: who.clone(), msg: msg.clone() };
                if autolog(&u.name) && u.new.is_some() {
                    logs.push((u.name.clone(), e.clone()));
                }
                if head.as_deref() == Some(&u.name) {
                    logs.push(("HEAD".into(), e));
                }
            }
        }
        stack.apply_locked(lock, &recs, &logs, &ups.iter().filter(|u| u.new.is_none()).map(|u| u.name.clone()).collect::<Vec<_>>())
    }

    fn clear_empty_dirs(&self, name: &str) {
        fn rm(p: &Path) {
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    if e.path().is_dir() {
                        rm(&e.path());
                    }
                }
                fsx::rmdir(p);
            }
        }
        let p = self.path(name);
        if p.is_dir() {
            rm(&p);
        }
    }

    fn prune_dirs(&self, name: &str) {
        for base in [self.base(name).to_path_buf(), self.base(name).join("logs")] {
            let mut p = Path::new(name).parent();
            while let Some(d) = p {
                if d.components().count() <= 2 || !fsx::rmdir(&base.join(d)) {
                    break;
                }
                p = d.parent();
            }
        }
    }

    fn write_packed(&self, m: &Packed) -> Result<()> {
        let lock = fsx::Lock::acquire(&self.common.join("packed-refs"))?;
        let mut s = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        for (n, (o, p)) in m {
            s.push_str(&format!("{} {}\n", o, n));
            if let Some(p) = p {
                s.push_str(&format!("^{}\n", p));
            }
        }
        lock.commit(s.as_bytes())
    }

    /// Move loose refs into packed-refs. `peel` maps a tag object to its target.
    pub fn pack(&self, peel: &dyn Fn(&Oid) -> Option<Oid>) -> Result<()> {
        if self.backend == RefBackend::Reftable {
            return self.stack("refs/heads/x").compact();
        }
        let mut m = self.packed()?;
        let mut loose = Vec::new();
        for (n, v) in self.list_raw("refs/")? {
            if per_worktree(&n) {
                continue;
            }
            if let RefVal::Id(o) = v {
                if self.read_loose(&n)?.is_some() {
                    loose.push((n.clone(), o));
                }
                m.insert(n, (o, peel(&o)));
            }
        }
        self.write_packed(&m)?;
        for (n, o) in loose {
            // Prune under the ref's lock, only if it still has the packed value.
            let lock = fsx::Lock::acquire(&self.path(&n))?;
            if self.read_loose(&n)? == Some(RefVal::Id(o)) {
                fsx::remove_if(&self.path(&n))?;
            }
            drop(lock);
            self.prune_dirs(&n);
        }
        Ok(())
    }

    fn append_log(&self, name: &str, old: &Oid, new: &Oid, who: &str, msg: &str) -> Result<()> {
        let mut msg = msg.split_whitespace().collect::<Vec<_>>().join(" ");
        if !msg.is_empty() {
            msg.insert(0, '\t');
        }
        let p = self.log_path(name);
        if p.is_dir() {
            let _ = std::fs::remove_dir(&p);
        }
        fsx::append(&p, format!("{} {} {}{}\n", old, new, who, msg).as_bytes())
    }

    /// Append a log entry without moving the ref (checkout on HEAD).
    pub fn log_only(&self, name: &str, e: &LogEntry) -> Result<()> {
        if self.backend == RefBackend::Reftable {
            return self.stack(name).apply(&[], &[(name.to_string(), e.clone())]);
        }
        self.append_log(name, &e.old, &e.new, &e.who, &e.msg)
    }

    /// Reflog entries, oldest first.
    pub fn log(&self, name: &str) -> Result<Vec<LogEntry>> {
        if self.backend == RefBackend::Reftable {
            return self.stack(name).log(name);
        }
        let Some(d) = fsx::read_opt(&self.log_path(name))? else { return Ok(vec![]) };
        Ok(d.split(|&c| c == b'\n').filter_map(|l| parse_log_line(l, self.algo)).collect())
    }

    /// Replace a reflog (stash drop, rename, expire). Empty removes the file.
    pub fn rewrite_log(&self, name: &str, es: &[LogEntry]) -> Result<()> {
        if self.backend == RefBackend::Reftable {
            return self.stack(name).rewrite_log(name, es);
        }
        let p = self.log_path(name);
        if es.is_empty() {
            return fsx::remove_if(&p);
        }
        let mut s = String::new();
        for e in es {
            let tab = if e.msg.is_empty() { "" } else { "\t" };
            s.push_str(&format!("{} {} {}{}{}\n", e.old, e.new, e.who, tab, e.msg));
        }
        fsx::Lock::acquire(&p)?.commit(s.as_bytes())
    }

    /// Names that have a reflog.
    pub fn log_names(&self) -> Result<Vec<String>> {
        let mut v: Vec<String> = Vec::new();
        for n in std::iter::once("HEAD".to_string()).chain(self.list_raw("refs/")?.into_iter().map(|x| x.0)) {
            let has = match self.backend {
                RefBackend::Files => self.log_path(&n).is_file(),
                RefBackend::Reftable => true,
            };
            if has {
                v.push(n);
            }
        }
        Ok(v)
    }
}

fn parse_log_line(l: &[u8], algo: Algo) -> Option<LogEntry> {
    let hl = algo.hex_len();
    if l.len() < 2 * hl + 2 {
        return None;
    }
    let old = Oid::parse(&l[..hl])?;
    let new = Oid::parse(&l[hl + 1..2 * hl + 1])?;
    let rest = String::from_utf8_lossy(&l[2 * hl + 2..]).into_owned();
    let (who, msg) = match rest.split_once('\t') {
        Some((a, b)) => (a.to_string(), b.to_string()),
        None => (rest, String::new()),
    };
    Some(LogEntry { old, new, who, msg })
}
