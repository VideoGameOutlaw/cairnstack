//! The command line: option parsing, pathspecs and dispatch.

pub mod add;
pub mod archive;
pub mod bisect;
pub mod blame;
pub mod branch;
pub mod bundle;
pub mod commit;
pub mod difft;
pub mod fsck;
pub mod graph;
pub mod grep;
pub mod log;
pub mod maint;
pub mod merge;
pub mod misc;
pub mod plumbing;
pub mod rebase;
pub mod remote;
pub mod reset;
pub mod sequencer;
pub mod shortlog;
pub mod stash;
pub mod status;
pub mod tag;
pub mod worktree;

use crate::bail;
use crate::error::{Error, Result};
use crate::repo::{Overrides, Repo};
use crate::wt::wildmatch::{has_glob, wildmatch, CASEFOLD, PATHNAME};
use std::collections::HashMap;
use std::io::Write;

/// Execution context of one command.
pub struct Cx {
    pub over: Overrides,
    repo: Option<Repo>,
    pub out: std::io::BufWriter<std::io::Stdout>,
}

impl Cx {
    /// The repository, discovered on first use.
    pub fn load(&mut self) -> Result<()> {
        if self.repo.is_none() {
            let r = Repo::discover(&self.over)?;
            crate::net::promisor::install(&r);
            self.repo = Some(r);
        }
        Ok(())
    }
    pub fn repo(&self) -> Result<&Repo> {
        self.repo.as_ref().ok_or_else(|| Error::new("not a git repository (or any of the parent directories): .git"))
    }
    pub fn print(&mut self, s: &str) -> Result<()> {
        self.write(s.as_bytes())
    }
    /// Write to stdout; a closed pipe ends the process quietly.
    pub fn write(&mut self, b: &[u8]) -> Result<()> {
        match self.out.write_all(b) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(Error::exit(141)),
            r => Ok(r?),
        }
    }
    pub fn flush(&mut self) {
        let _ = self.out.flush();
    }
}

/// Print a line to the command's output.
#[macro_export]
macro_rules! say {
    ($cx:expr, $($t:tt)*) => { $cx.print(&format!("{}\n", format_args!($($t)*)))? };
}

/// Parsed options. Names are the first alias in the spec.
#[derive(Debug, Default)]
pub struct Opts {
    map: HashMap<String, Vec<String>>,
    /// Arguments before `--`.
    pub args: Vec<String>,
    /// Arguments after `--`, when present.
    pub rest: Option<Vec<String>>,
}

impl Opts {
    /// Parse against specs such as "m|message=", "a|all", "color?" (optional value
    /// attached with '='), "U=".
    pub fn parse(argv: &[String], specs: &[&str]) -> Result<Opts> {
        let mut table: HashMap<&str, (&str, char)> = HashMap::new();
        for s in specs {
            let (names, kind) = match s.chars().last() {
                Some(c @ ('=' | '?')) => (&s[..s.len() - 1], c),
                _ => (*s, ' '),
            };
            let first = names.split('|').next().unwrap_or(names);
            for n in names.split('|') {
                table.insert(n, (first, kind));
            }
        }
        let mut o = Opts::default();
        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            i += 1;
            if a == "--" {
                o.rest = Some(argv[i..].to_vec());
                break;
            }
            if let Some(l) = a.strip_prefix("--") {
                let (name, val) = match l.split_once('=') {
                    Some((n, v)) => (n, Some(v.to_string())),
                    None => (l, None),
                };
                let Some(&(key, kind)) = table.get(name) else {
                    return Err(Error::with_code(129, format!("unknown option `{}'", name)));
                };
                let v = match (kind, val) {
                    ('=', Some(v)) => v,
                    ('=', None) => {
                        i += 1;
                        argv.get(i - 1)
                            .cloned()
                            .ok_or_else(|| Error::with_code(129, format!("option `{}' requires a value", name)))?
                    }
                    (_, v) => v.unwrap_or_default(),
                };
                o.map.entry(key.to_string()).or_default().push(v);
                continue;
            }
            // `-5` is a count where the command takes one, otherwise an argument.
            let digit = a.len() > 1 && a.as_bytes()[1].is_ascii_digit();
            if a.len() > 1 && a.starts_with('-') && (!digit || table.contains_key("<n>")) {
                if digit {
                    o.map.entry("<n>".into()).or_default().push(a[1..].to_string());
                    continue;
                }
                let cs: Vec<char> = a[1..].chars().collect();
                let mut k = 0;
                while k < cs.len() {
                    let n = cs[k].to_string();
                    k += 1;
                    let Some(&(key, kind)) = table.get(n.as_str()) else {
                        return Err(Error::with_code(129, format!("unknown switch `{}'", n)));
                    };
                    let tail: String = cs[k..].iter().collect();
                    let v = match kind {
                        '=' if !tail.is_empty() => tail,
                        '=' => {
                            i += 1;
                            argv.get(i - 1)
                                .cloned()
                                .ok_or_else(|| Error::with_code(129, format!("switch `{}' requires a value", n)))?
                        }
                        '?' => tail,
                        _ => {
                            o.map.entry(key.to_string()).or_default().push(String::new());
                            continue;
                        }
                    };
                    o.map.entry(key.to_string()).or_default().push(v);
                    break;
                }
                continue;
            }
            o.args.push(a.clone());
        }
        Ok(o)
    }
    pub fn has(&self, k: &str) -> bool {
        self.map.contains_key(k)
    }
    pub fn get(&self, k: &str) -> Option<&str> {
        self.map.get(k).and_then(|v| v.last()).map(String::as_str)
    }
    pub fn all(&self, k: &str) -> &[String] {
        self.map.get(k).map_or(&[], |v| v)
    }
    /// All positional arguments, including those after `--`.
    pub fn paths(&self) -> Vec<String> {
        let mut v = self.args.clone();
        v.extend(self.rest.iter().flatten().cloned());
        v
    }
}

/// Turn a path argument into a repository path.
pub fn path_arg(repo: &Repo, a: &str) -> Vec<u8> {
    let mut b = a.as_bytes().to_vec();
    if let (true, Some(w)) = (a.starts_with('/'), &repo.work_tree) {
        let p = std::path::Path::new(a);
        let real = p.parent().and_then(|d| d.canonicalize().ok()).map(|d| d.join(p.file_name().unwrap_or_default()));
        let full = real.unwrap_or_else(|| p.to_path_buf());
        if let Ok(r) = full.strip_prefix(w) {
            return crate::repo::path_bytes(r).to_vec();
        }
        if full == *w {
            return vec![];
        }
    }
    let mut full = repo.prefix.clone();
    full.append(&mut b);
    let mut out: Vec<&[u8]> = Vec::new();
    for c in full.split(|&c| c == b'/') {
        match c {
            b"" | b"." => {}
            b".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out.join(&b'/')
}

#[derive(Clone, Debug)]
struct Spec {
    pat: Vec<u8>,
    exclude: bool,
    icase: bool,
    glob: bool,
    literal: bool,
    /// The argument ended in '/': only directories match.
    dir: bool,
}

/// A set of pathspecs.
#[derive(Clone, Debug, Default)]
pub struct Pathspec {
    specs: Vec<Spec>,
}

impl Pathspec {
    pub fn parse(repo: &Repo, args: &[String]) -> Result<Pathspec> {
        let mut specs = Vec::new();
        for a in args {
            let mut s = Spec { pat: vec![], exclude: false, icase: false, glob: false, literal: false, dir: false };
            let mut top = false;
            let mut rest = a.as_str();
            if let Some(m) = rest.strip_prefix(":(") {
                let Some((magic, r)) = m.split_once(')') else { bail!("Missing ')' at the end of pathspec magic in '{}'", a) };
                for w in magic.split(',') {
                    match w {
                        "top" => top = true,
                        "exclude" => s.exclude = true,
                        "icase" => s.icase = true,
                        "glob" => s.glob = true,
                        "literal" => s.literal = true,
                        "" => {}
                        _ => bail!("Invalid pathspec magic '{}' in '{}'", w, a),
                    }
                }
                rest = r;
            } else if a.starts_with(":/") || a.starts_with(":!") || a.starts_with(":^") {
                rest = &rest[1..];
                while let Some(c) = rest.chars().next() {
                    match c {
                        '/' => top = true,
                        '!' | '^' => s.exclude = true,
                        _ => break,
                    }
                    rest = &rest[1..];
                }
            }
            s.dir = rest.ends_with('/');
            s.pat = if top { rest.trim_matches('/').as_bytes().to_vec() } else { path_arg(repo, rest) };
            specs.push(s);
        }
        Ok(Pathspec { specs })
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    fn one(s: &Spec, p: &[u8], is_dir: bool) -> bool {
        let (path, pat) = if s.icase {
            (p.to_ascii_lowercase(), s.pat.to_ascii_lowercase())
        } else {
            (p.to_vec(), s.pat.clone())
        };
        if pat.is_empty() {
            return true;
        }
        if path.starts_with(&pat) && (path.len() == pat.len() && (!s.dir || is_dir) || path.get(pat.len()) == Some(&b'/')) {
            return true;
        }
        if s.literal || !has_glob(&pat) {
            return false;
        }
        wildmatch(&pat, &path, if s.glob { PATHNAME } else { 0 } | if s.icase { CASEFOLD } else { 0 })
    }

    /// Whether a file path is selected.
    pub fn matches(&self, p: &[u8]) -> bool {
        let pos: Vec<&Spec> = self.specs.iter().filter(|s| !s.exclude).collect();
        (pos.is_empty() || pos.iter().any(|s| Pathspec::one(s, p, false)))
            && !self.specs.iter().any(|s| s.exclude && Pathspec::one(s, p, false))
    }

    /// Whether anything below directory `d` (ending in '/') could be selected.
    pub fn may_contain(&self, d: &[u8]) -> bool {
        let bare = &d[..d.len().saturating_sub(1)];
        let mut pos = self.specs.iter().filter(|s| !s.exclude).peekable();
        if pos.peek().is_none() {
            return true;
        }
        pos.any(|s| {
            s.icase
                || Pathspec::one(s, bare, true)
                || s.pat.starts_with(d)
                || (!s.literal && {
                    let g = s.pat.iter().position(|c| matches!(c, b'*' | b'?' | b'[' | b'\\')).unwrap_or(s.pat.len());
                    g < s.pat.len() && (d.starts_with(&s.pat[..g]) || s.pat[..g].starts_with(d))
                })
        })
    }

    pub fn filter(&self) -> impl Fn(&[u8], bool) -> bool + '_ {
        move |p, dir| if dir { self.may_contain(p) } else { self.matches(p) }
    }

    /// Specs that select none of the given paths.
    pub fn unmatched<'b>(&self, args: &'b [String], paths: &[Vec<u8>]) -> Option<&'b String> {
        self.specs.iter().zip(args).find(|(s, _)| !s.exclude && !paths.iter().any(|p| Pathspec::one(s, p, false))).map(|x| x.1)
    }

    /// The single literal path, when there is exactly one spec without wildcards.
    pub fn single(&self) -> Option<&[u8]> {
        match &self.specs[..] {
            [s] if !s.exclude && !s.icase && (s.literal || !has_glob(&s.pat)) && !s.pat.is_empty() => Some(&s.pat),
            _ => None,
        }
    }
}

/// Split positional arguments into revisions and paths, as git does.
pub fn revs_and_paths(repo: &Repo, o: &Opts) -> Result<(Vec<String>, Vec<String>)> {
    if let Some(r) = &o.rest {
        return Ok((o.args.clone(), r.clone()));
    }
    let mut revs = Vec::new();
    for (i, a) in o.args.iter().enumerate() {
        let is_rev = if a.contains("..") || a.starts_with('^') {
            crate::walk::RevArgs::default().add(repo, a)?
        } else {
            crate::rev::try_parse(repo, a)?.is_some()
        };
        if is_rev {
            revs.push(a.clone());
            continue;
        }
        let rest = o.args[i..].to_vec();
        for p in &rest {
            let path = path_arg(repo, p);
            let exists = repo.work_tree.is_some() && std::fs::symlink_metadata(repo.wt_path(&path)?).is_ok();
            if !exists && !has_glob(p.as_bytes()) && !p.starts_with(':') {
                bail!("ambiguous argument '{}': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'", p);
            }
        }
        return Ok((revs, rest));
    }
    Ok((revs, vec![]))
}

/// Quote a path for display the way git does with core.quotePath.
pub fn quote_path(p: &[u8]) -> String {
    let needs = p.iter().any(|&c| !(32..127).contains(&c) || c == b'"' || c == b'\\');
    if !needs {
        return String::from_utf8_lossy(p).into_owned();
    }
    let mut s = String::from("\"");
    for &c in p {
        match c {
            b'\n' => s.push_str("\\n"),
            b'\t' => s.push_str("\\t"),
            b'\r' => s.push_str("\\r"),
            7 => s.push_str("\\a"),
            8 => s.push_str("\\b"),
            11 => s.push_str("\\v"),
            12 => s.push_str("\\f"),
            b'"' => s.push_str("\\\""),
            b'\\' => s.push_str("\\\\"),
            c if !(32..127).contains(&c) => s.push_str(&format!("\\{:03o}", c)),
            c => s.push(c as char),
        }
    }
    s.push('"');
    s
}

/// Path relative to the current directory for display.
pub fn rel_path(repo: &Repo, p: &[u8]) -> String {
    let pre = &repo.prefix;
    if pre.is_empty() {
        return quote_path(p);
    }
    let a: Vec<&[u8]> = pre[..pre.len() - 1].split(|&c| c == b'/').collect();
    let b: Vec<&[u8]> = p.split(|&c| c == b'/').collect();
    let n = a.iter().zip(&b).take_while(|(x, y)| x == y).count().min(b.len() - 1);
    let mut v: Vec<&[u8]> = vec![b".."; a.len() - n];
    v.extend(&b[n..]);
    let j = v.join(&b'/');
    quote_path(if j.is_empty() { b"./" } else { &j })
}

/// Run an editor on a file.
pub fn edit_file(repo: &Repo, path: &std::path::Path) -> Result<()> {
    let ed = std::env::var("GIT_EDITOR")
        .ok()
        .or_else(|| repo.config.get("core.editor").map(str::to_string))
        .or_else(|| std::env::var("VISUAL").ok())
        .or_else(|| std::env::var("EDITOR").ok())
        .unwrap_or_else(|| "vi".into());
    if ed == ":" {
        return Ok(());
    }
    let st = std::process::Command::new("sh").arg("-c").arg(format!("{} \"$@\"", ed)).arg(&ed).arg(path).status()?;
    if !st.success() {
        bail!("There was a problem with the editor '{}'.", ed);
    }
    Ok(())
}

/// Run a hook; false when it exists and fails.
pub fn run_hook(repo: &Repo, name: &str, args: &[&str]) -> Result<bool> {
    let p = match repo.config.get("core.hookspath") {
        Some(d) => std::path::PathBuf::from(d).join(name),
        None => repo.common.join("hooks").join(name),
    };
    use std::os::unix::fs::PermissionsExt;
    if !std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
        return Ok(true);
    }
    let mut c = std::process::Command::new(&p);
    c.args(args).env("GIT_DIR", &repo.git_dir);
    if let Some(w) = &repo.work_tree {
        c.current_dir(w);
    }
    Ok(c.status()?.success())
}

const USAGE: &str = "usage: cairn [-C <path>] [-c <name>=<value>] <command> [<args>]\n\n\
Commands:\n\
  init clone add rm mv status commit reset restore\n\
  log show diff blame grep shortlog describe\n\
  branch switch checkout tag merge rebase cherry-pick revert stash bisect\n\
  fetch push pull remote ls-remote serve bundle archive\n\
  gc repack fsck pack-refs commit-graph multi-pack-index reflog\n\
  worktree sparse-checkout config\n\
  cat-file hash-object ls-files ls-tree rev-parse rev-list merge-base merge-tree\n\
  write-tree read-tree update-ref symbolic-ref for-each-ref check-ignore check-attr\n\
  pack-objects index-pack verify-pack upload-pack receive-pack\n";

/// Run a command line; returns the exit status.
pub fn main(argv: Vec<String>) -> i32 {
    let mut over = Overrides::new();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "-C" => {
                let Some(d) = argv.get(i + 1) else { break };
                if let Err(e) = std::env::set_current_dir(d) {
                    eprintln!("fatal: cannot change to '{}': {}", d, e);
                    return 128;
                }
                i += 2;
            }
            "-c" => {
                let Some(kv) = argv.get(i + 1) else { break };
                let (k, v) = kv.split_once('=').unwrap_or((kv, "true"));
                over.push((k.into(), v.into()));
                i += 2;
            }
            "--no-pager" => i += 1,
            "--version" | "version" => {
                println!("cairn version {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            _ => break,
        }
    }
    let Some(cmd) = argv.get(i) else {
        print!("{}", USAGE);
        return 1;
    };
    if matches!(cmd.as_str(), "help" | "--help" | "-h") {
        print!("{}", USAGE);
        return 0;
    }
    let mut cx = Cx { over, repo: None, out: std::io::BufWriter::new(std::io::stdout()) };
    let r = dispatch(&mut cx, cmd, &argv[i + 1..]);
    cx.flush();
    match r {
        Ok(c) => c,
        Err(e) => {
            if !e.msg.is_empty() {
                let tag = if e.code == 1 { "error" } else { "fatal" };
                eprintln!("{}: {}", tag, e.msg);
            }
            e.code
        }
    }
}

type Handler = fn(&mut Cx, &[String]) -> Result<i32>;

fn dispatch(cx: &mut Cx, cmd: &str, a: &[String]) -> Result<i32> {
    // Commands that may run outside a repository.
    let free: Option<Handler> = match cmd {
        "init" => Some(misc::init),
        "clone" => Some(remote::clone),
        "ls-remote" => Some(remote::ls_remote),
        "upload-pack" => Some(remote::upload_pack),
        "receive-pack" => Some(remote::receive_pack),
        "serve" => Some(remote::serve),
        "config" => Some(misc::config),
        "hash-object" => Some(plumbing::hash_object),
        _ => None,
    };
    if let Some(f) = free {
        return f(cx, a);
    }
    let f: Handler = match cmd {
        "add" => add::add,
        "rm" => add::rm,
        "mv" => add::mv,
        "status" => status::status,
        "commit" => commit::commit,
        "reset" => reset::reset,
        "restore" => reset::restore,
        "log" => log::log,
        "show" => log::show,
        "shortlog" => shortlog::shortlog,
        "diff" => difft::diff,
        "diff-tree" => difft::diff_tree,
        "blame" | "annotate" => blame::blame,
        "grep" => grep::grep,
        "describe" => tag::describe,
        "branch" => branch::branch,
        "switch" => branch::switch,
        "checkout" => branch::checkout,
        "tag" => tag::tag,
        "merge" => merge::merge,
        "merge-tree" => merge::merge_tree,
        "merge-file" => merge::merge_file,
        "rebase" => rebase::rebase,
        "cherry-pick" => sequencer::cherry_pick,
        "revert" => sequencer::revert,
        "stash" => stash::stash,
        "bisect" => bisect::bisect,
        "fetch" => remote::fetch,
        "push" => remote::push,
        "pull" => remote::pull,
        "remote" => remote::remote,
        "bundle" => bundle::bundle,
        "archive" => archive::archive,
        "gc" => maint::gc,
        "repack" => maint::repack,
        "fsck" => fsck::fsck,
        "pack-refs" => maint::pack_refs,
        "prune" => maint::prune,
        "commit-graph" => maint::commit_graph,
        "multi-pack-index" => maint::multi_pack_index,
        "reflog" => misc::reflog,
        "worktree" => worktree::worktree,
        "sparse-checkout" => worktree::sparse,
        "cat-file" => plumbing::cat_file,
        "ls-files" => plumbing::ls_files,
        "ls-tree" => plumbing::ls_tree,
        "rev-parse" => plumbing::rev_parse,
        "rev-list" => plumbing::rev_list,
        "merge-base" => plumbing::merge_base,
        "write-tree" => plumbing::write_tree,
        "read-tree" => plumbing::read_tree,
        "update-ref" => plumbing::update_ref,
        "symbolic-ref" => plumbing::symbolic_ref,
        "for-each-ref" | "show-ref" => plumbing::for_each_ref,
        "check-ignore" => plumbing::check_ignore,
        "check-attr" => plumbing::check_attr,
        "pack-objects" => maint::pack_objects,
        "index-pack" => maint::index_pack,
        "verify-pack" => maint::verify_pack,
        "clean" => add::clean,
        other => {
            return Err(Error::with_code(1, format!("'{}' is not a cairn command. See 'cairn help'.", other)));
        }
    };
    cx.load()?;
    f(cx, a)
}
