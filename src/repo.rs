//! Repository discovery, layout and configuration.

use crate::bail;
use crate::config::{Config, IncludeCtx};
use crate::error::Result;
use crate::fsx;
use crate::hash::Algo;
use crate::object::Ident;
use crate::odb::Odb;
use crate::refs::{RefBackend, Refs};
use std::path::{Path, PathBuf};

pub struct Repo {
    /// Per-worktree directory.
    pub git_dir: PathBuf,
    /// Directory shared by all worktrees.
    pub common: PathBuf,
    pub work_tree: Option<PathBuf>,
    /// Path of the current directory below the work tree, with trailing '/', or empty.
    pub prefix: Vec<u8>,
    pub config: Config,
    pub algo: Algo,
    pub odb: Odb,
    pub refs: Refs,
}

/// Configuration from `-c key=value` arguments.
pub type Overrides = Vec<(String, String)>;

/// Global config only, for commands that run outside a repository.
pub fn global_config(over: &Overrides) -> Result<Config> {
    let mut c = Config::default();
    load_global(&mut c, &IncludeCtx::default())?;
    apply(&mut c, over);
    Ok(c)
}

fn load_global(c: &mut Config, ctx: &IncludeCtx) -> Result<()> {
    if let Some(p) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        return c.load(Path::new(&p), ctx, 0);
    }
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|x| !x.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::home().join(".config"));
    c.load(&xdg.join("git/config"), ctx, 0)?;
    c.load(&crate::config::home().join(".gitconfig"), ctx, 0)
}

fn apply(c: &mut Config, over: &Overrides) {
    for (k, v) in over {
        if let Some(key) = crate::config::normalize(k) {
            c.entries.push(crate::config::Entry { key, value: Some(v.clone()) });
        }
    }
}

/// Whether a directory looks like a git directory.
pub fn is_git_dir(p: &Path) -> bool {
    let head = std::fs::symlink_metadata(p.join("HEAD")).is_ok();
    head && (p.join("commondir").is_file() || (p.join("objects").is_dir() && p.join("refs").is_dir()))
}

fn read_gitfile(p: &Path) -> Result<PathBuf> {
    let t = fsx::read(p)?;
    let t = String::from_utf8_lossy(&t);
    let Some(d) = t.trim_end().strip_prefix("gitdir: ") else {
        bail!("invalid gitfile format: {}", p.display())
    };
    Ok(p.parent().unwrap_or(Path::new(".")).join(d))
}

impl Repo {
    /// Find the repository for the current environment and directory.
    pub fn discover(over: &Overrides) -> Result<Repo> {
        let cwd = std::env::current_dir()?;
        if let Some(g) = std::env::var_os("GIT_DIR") {
            let g = cwd.join(g);
            let wt = match std::env::var_os("GIT_WORK_TREE") {
                Some(w) => Some(cwd.join(w)),
                None => Some(cwd.clone()),
            };
            return Repo::open_at(&g, wt, &cwd, over);
        }
        let mut d = cwd.clone();
        loop {
            let g = d.join(".git");
            if g.is_dir() && is_git_dir(&g) {
                return Repo::open_at(&g, Some(d.clone()), &cwd, over);
            }
            if g.is_file() {
                let real = read_gitfile(&g)?;
                return Repo::open_at(&real, Some(d.clone()), &cwd, over);
            }
            if is_git_dir(&d) {
                return Repo::open_at(&d, None, &cwd, over);
            }
            if !d.pop() {
                return Err(crate::error::Error::new(
                    "not a git repository (or any of the parent directories): .git",
                ));
            }
        }
    }

    /// Open the repository stored at `path` (a work tree, `.git` file, or bare).
    pub fn open(path: &Path, over: &Overrides) -> Result<Repo> {
        let p = path.canonicalize().map_err(|_| crate::err!("'{}' does not appear to be a git repository", path.display()))?;
        let g = p.join(".git");
        if g.is_dir() && is_git_dir(&g) {
            return Repo::open_at(&g, Some(p.clone()), &p, over);
        }
        if g.is_file() {
            return Repo::open_at(&read_gitfile(&g)?, Some(p.clone()), &p, over);
        }
        if is_git_dir(&p) {
            return Repo::open_at(&p, None, &p, over);
        }
        bail!("'{}' does not appear to be a git repository", path.display())
    }

    fn open_at(git_dir: &Path, wt: Option<PathBuf>, cwd: &Path, over: &Overrides) -> Result<Repo> {
        let git_dir = git_dir.canonicalize().map_err(|e| crate::err!("cannot open '{}': {}", git_dir.display(), e))?;
        let common = match fsx::read_opt(&git_dir.join("commondir"))? {
            Some(c) => git_dir.join(String::from_utf8_lossy(&c).trim_end()).canonicalize()?,
            None => git_dir.clone(),
        };
        let mut local = Config::default();
        local.load(&common.join("config"), &IncludeCtx::default(), 0)?;
        let mut algo = Algo::Sha1;
        let mut backend = RefBackend::Files;
        let version = local.get_int("core.repositoryformatversion").unwrap_or(0);
        if version > 1 {
            bail!("Expected git repo version <= 1, found {}", version);
        }
        if version == 1 {
            for e in &local.entries {
                let Some(x) = e.key.strip_prefix("extensions.") else { continue };
                let v = e.value.as_deref().unwrap_or("true");
                match (x, v) {
                    ("objectformat", "sha1") => {}
                    ("objectformat", "sha256") => algo = Algo::Sha256,
                    ("refstorage", "files") => {}
                    ("refstorage", "reftable") => backend = RefBackend::Reftable,
                    ("noop" | "preciousobjects" | "partialclone" | "worktreeconfig", _) => {}
                    _ => bail!("unknown repository extension found:\n\t{}", x),
                }
            }
        }
        let branch = fsx::read_opt(&git_dir.join("HEAD"))?
            .and_then(|h| String::from_utf8_lossy(&h).trim_end().strip_prefix("ref: refs/heads/").map(str::to_string));
        let ctx = IncludeCtx { git_dir: Some(git_dir.clone()), branch };
        let mut config = Config::default();
        load_global(&mut config, &ctx)?;
        config.load(&common.join("config"), &ctx, 0)?;
        if config.get_bool("extensions.worktreeConfig") == Some(true) {
            config.load(&git_dir.join("config.worktree"), &ctx, 0)?;
        }
        apply(&mut config, over);
        let mut work_tree = wt;
        if config.get_bool("core.bare") == Some(true) && git_dir == common {
            work_tree = None;
        }
        if let Some(w) = config.get("core.worktree") {
            work_tree = Some(git_dir.join(w));
        }
        if let Some(w) = work_tree.as_mut() {
            *w = w.canonicalize()?;
        }
        let mut prefix = Vec::new();
        if let (Some(w), Ok(c)) = (&work_tree, cwd.canonicalize()) {
            if let Ok(rel) = c.strip_prefix(w) {
                prefix = path_bytes(rel).to_vec();
                if !prefix.is_empty() {
                    prefix.push(b'/');
                }
            }
        }
        let mut odb = Odb::open(&common.join("objects"), algo);
        if let Some(d) = std::env::var_os("GIT_OBJECT_DIRECTORY") {
            let extra = odb.dirs.clone();
            odb = Odb::open(Path::new(&d), algo);
            odb.dirs.extend(extra);
        }
        if let Some(a) = std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
            odb.dirs.extend(std::env::split_paths(&a).filter(|p| !p.as_os_str().is_empty()));
        }
        if let Some(l) = config.get_int("core.compression").or(config.get_int("core.loosecompression")) {
            odb.level.set(l.clamp(0, 9) as u32);
        }
        fsx::set_sync(config.get("core.fsync") != Some("none"));
        let refs = Refs::new(backend, git_dir.clone(), common.clone(), algo);
        Ok(Repo { git_dir, common, work_tree, prefix, config, algo, odb, refs })
    }

    pub fn is_bare(&self) -> bool {
        self.work_tree.is_none()
    }

    pub fn wt(&self) -> Result<&Path> {
        match &self.work_tree {
            Some(w) => Ok(w),
            None => bail!("this operation must be run in a work tree"),
        }
    }

    /// Absolute path of a work tree file.
    pub fn wt_path(&self, path: &[u8]) -> Result<PathBuf> {
        Ok(self.wt()?.join(bytes_path(path)))
    }

    pub fn index_path(&self) -> PathBuf {
        match std::env::var_os("GIT_INDEX_FILE") {
            Some(p) => PathBuf::from(p),
            None => self.git_dir.join("index"),
        }
    }

    fn ident(&self, who: &str) -> Result<Ident> {
        let env = |s: &str| std::env::var(format!("GIT_{}_{}", who, s)).ok().filter(|v| !v.is_empty());
        let key = who.to_lowercase();
        let cfg = |f: &str| {
            self.config.get(&format!("{}.{}", key, f)).or(self.config.get(&format!("user.{}", f))).map(str::to_string)
        };
        let name = env("NAME").or_else(|| cfg("name"));
        let mail = env("EMAIL").or_else(|| cfg("email")).or_else(|| std::env::var("EMAIL").ok());
        let (Some(name), Some(mail)) = (name, mail) else {
            bail!("unable to determine identity: set user.name and user.email")
        };
        let clean = |s: &str| -> String {
            let t: String = s.chars().filter(|c| !matches!(c, '<' | '>' | '\n')).collect();
            t.trim_matches(|c: char| c <= ' ' || matches!(c, '.' | ',' | ':' | ';' | '"' | '\\' | '\'')).to_string()
        };
        let (time, tz) = match env("DATE") {
            Some(d) => crate::date::parse(&d).ok_or_else(|| crate::err!("invalid date format: {}", d))?,
            None => (crate::date::now(), 0),
        };
        Ok(Ident { name: clean(&name), mail: clean(&mail), time, tz })
    }
    pub fn author(&self) -> Result<Ident> {
        self.ident("AUTHOR")
    }
    pub fn committer(&self) -> Result<Ident> {
        self.ident("COMMITTER")
    }

    /// Abbreviation length for display.
    pub fn abbrev_len(&self) -> usize {
        match self.config.get("core.abbrev") {
            Some(v) if v != "auto" => v.parse().unwrap_or(7),
            _ => self.odb.auto_abbrev(),
        }
    }
    pub fn abbrev(&self, o: &crate::hash::Oid) -> String {
        self.odb.abbrev(o, self.abbrev_len())
    }

    pub fn config_path(&self) -> PathBuf {
        self.common.join("config")
    }

    /// Reload configuration after an edit.
    pub fn reopen(&self, over: &Overrides) -> Result<Repo> {
        Repo::open_at(&self.git_dir, self.work_tree.clone(), &std::env::current_dir()?, over)
    }
}

pub fn path_bytes(p: &Path) -> &[u8] {
    use std::os::unix::ffi::OsStrExt;
    p.as_os_str().as_bytes()
}

pub fn bytes_path(b: &[u8]) -> &Path {
    use std::os::unix::ffi::OsStrExt;
    Path::new(std::ffi::OsStr::from_bytes(b))
}

/// Options for creating a repository.
pub struct InitOpts {
    pub bare: bool,
    pub algo: Algo,
    pub reftable: bool,
    pub branch: String,
}

/// Create (or reinitialize) a repository at `dir`; returns the git directory.
pub fn init(dir: &Path, o: &InitOpts) -> Result<PathBuf> {
    fsx::mkdir_all(dir)?;
    let g = if o.bare { dir.to_path_buf() } else { dir.join(".git") };
    let existed = is_git_dir(&g);
    for d in ["objects/info", "objects/pack", "refs", "info"] {
        fsx::mkdir_all(&g.join(d))?;
    }
    if existed {
        return Ok(g);
    }
    let mut c = String::from("[core]\n");
    let v1 = o.algo == Algo::Sha256 || o.reftable;
    c.push_str(&format!("\trepositoryformatversion = {}\n\tfilemode = true\n\tbare = {}\n", v1 as u8, o.bare));
    if !o.bare {
        c.push_str("\tlogallrefupdates = true\n");
    }
    if cfg!(target_os = "macos") {
        c.push_str("\tignorecase = true\n\tprecomposeunicode = true\n");
    }
    if v1 {
        c.push_str("[extensions]\n");
        if o.algo == Algo::Sha256 {
            c.push_str("\tobjectformat = sha256\n");
        }
        if o.reftable {
            c.push_str("\trefstorage = reftable\n");
        }
    }
    fsx::write_file(&g.join("config"), c.as_bytes())?;
    fsx::write_file(&g.join("description"), b"Unnamed repository; edit this file 'description' to name the repository.\n")?;
    fsx::write_file(&g.join("info/exclude"), b"# Lines that start with '#' are comments.\n")?;
    let head = format!("refs/heads/{}", o.branch);
    if o.reftable {
        fsx::write_file(&g.join("HEAD"), b"ref: refs/heads/.invalid\n")?;
        fsx::mkdir_all(&g.join("reftable"))?;
        fsx::write_file(&g.join("refs/heads"), b"this repository uses the reftable format\n")?;
        fsx::write_file(&g.join("reftable/tables.list"), b"")?;
        let r = Refs::new(RefBackend::Reftable, g.clone(), g.clone(), o.algo);
        r.set_symref("HEAD", &head, None)?;
    } else {
        for d in ["refs/heads", "refs/tags"] {
            fsx::mkdir_all(&g.join(d))?;
        }
        fsx::write_file(&g.join("HEAD"), format!("ref: {}\n", head).as_bytes())?;
    }
    Ok(g)
}
