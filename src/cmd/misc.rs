//! init, config, reflog.

use super::{Cx, Opts};
use crate::bail;
use crate::config::{edit, edit_section, parse_int, Edit};
use crate::error::{Error, Result};
use crate::hash::Algo;
use crate::repo::{global_config, init as make, InitOpts};
use crate::say;
use std::path::PathBuf;

pub fn init(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["bare", "object-format=", "ref-format=", "b|initial-branch=", "q|quiet"])?;
    let dir = PathBuf::from(o.args.first().map_or(".", String::as_str));
    let algo = match o.get("object-format") {
        None | Some("sha1") => Algo::Sha1,
        Some("sha256") => Algo::Sha256,
        Some(x) => bail!("unknown hash algorithm '{}'", x),
    };
    let reftable = match o.get("ref-format") {
        None | Some("files") => false,
        Some("reftable") => true,
        Some(x) => bail!("unknown ref storage format '{}'", x),
    };
    let cfg = global_config(&cx.over)?;
    let branch = o.get("b").or(cfg.get("init.defaultbranch")).unwrap_or("master").to_string();
    if !crate::refs::valid_name(&format!("refs/heads/{}", branch)) {
        bail!("invalid initial branch name: '{}'", branch);
    }
    let existed = crate::repo::is_git_dir(&if o.has("bare") { dir.clone() } else { dir.join(".git") });
    let g = make(&dir, &InitOpts { bare: o.has("bare"), algo, reftable, branch })?;
    if !o.has("q") {
        let word = if existed { "Reinitialized existing" } else { "Initialized empty" };
        say!(cx, "{} Git repository in {}/", word, g.canonicalize()?.display());
    }
    Ok(0)
}

pub fn config(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["get", "get-all", "add", "unset", "unset-all", "l|list", "bool", "int", "type=", "global", "local", "f|file=", "remove-section", "rename-section", "default=", "z"],
    )?;
    let _ = cx.load();
    let file = match (o.get("f"), o.has("global")) {
        (Some(f), _) => Some(PathBuf::from(f)),
        (None, true) => Some(match std::env::var_os("GIT_CONFIG_GLOBAL") {
            Some(p) => PathBuf::from(p),
            None => crate::config::home().join(".gitconfig"),
        }),
        _ if o.has("local") => Some(cx.repo()?.config_path()),
        _ => None,
    };
    let cfg = match (&file, cx.repo()) {
        // A single named file is read without following includes.
        (Some(f), _) => crate::config::Config::parse(&crate::fsx::read_opt(f)?.unwrap_or_default(), &f.display().to_string())?,
        (None, Ok(r)) => r.config.clone(),
        (None, Err(_)) => global_config(&cx.over)?,
    };
    let target = || -> Result<PathBuf> {
        match &file {
            Some(f) => Ok(f.clone()),
            None => Ok(cx.repo()?.config_path()),
        }
    };
    if o.has("l") {
        let mut s = String::new();
        for e in &cfg.entries {
            s.push_str(&e.key);
            if let Some(v) = &e.value {
                s.push_str(if o.has("z") { "\n" } else { "=" });
                s.push_str(v);
            }
            s.push(if o.has("z") { '\0' } else { '\n' });
        }
        cx.print(&s)?;
        return Ok(0);
    }
    // `git config get|set|unset` spellings map to the classic ones.
    let mut a = o.args.clone();
    let mut verb = "";
    if a.len() > 1 && matches!(a[0].as_str(), "get" | "set" | "unset" | "list") {
        verb = match a.remove(0).as_str() {
            "get" => "get",
            "set" => "set",
            _ => "unset",
        };
    }
    let Some(key) = a.first().cloned() else { bail!("no key given") };
    if o.has("remove-section") || o.has("rename-section") {
        edit_section(&target()?, &key, a.get(1).map(String::as_str))?;
        return Ok(0);
    }
    if crate::config::normalize(&key).is_none() {
        return Err(Error::with_code(1, format!("invalid key: {}", key)));
    }
    if o.has("unset") || o.has("unset-all") || verb == "unset" {
        if cfg.get(&key).is_none() {
            return Err(Error::exit(5));
        }
        edit(&target()?, &key, Edit::Unset)?;
        return Ok(0);
    }
    if let (Some(v), false) = (a.get(1), o.has("get") || o.has("get-all")) {
        edit(&target()?, &key, if o.has("add") { Edit::Add(v) } else { Edit::Set(v) })?;
        return Ok(0);
    }
    let show = |v: &str| -> Result<String> {
        Ok(match o.get("type").unwrap_or(if o.has("bool") { "bool" } else if o.has("int") { "int" } else { "" }) {
            "bool" => cfg.get_bool(&key).ok_or_else(|| crate::err!("bad boolean config value '{}' for '{}'", v, key))?.to_string(),
            "int" => parse_int(v).ok_or_else(|| crate::err!("bad numeric config value '{}' for '{}'", v, key))?.to_string(),
            _ => v.to_string(),
        })
    };
    if o.has("get-all") {
        let vals: Vec<String> = cfg.get_all(&key).iter().map(|s| s.to_string()).collect();
        if vals.is_empty() {
            return Err(Error::exit(1));
        }
        for v in vals {
            say!(cx, "{}", v);
        }
        return Ok(0);
    }
    match cfg.get(&key).or(o.get("default")) {
        Some(v) => {
            let s = show(v)?;
            say!(cx, "{}", s);
            Ok(0)
        }
        None => Err(Error::exit(1)),
    }
}

pub fn reflog(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["all", "expire=", "expire-unreachable=", "n=", "rewrite", "updateref"])?;
    let repo = cx.repo()?;
    let mut a = o.args.clone();
    let sub = match a.first().map(String::as_str) {
        Some("show" | "expire" | "delete" | "exists") => a.remove(0),
        _ => "show".into(),
    };
    let name_of = |s: &str| -> Result<String> {
        Ok(if s == "HEAD" {
            s.into()
        } else {
            crate::rev::dwim_ref(repo, s)?.map(|x| x.0).ok_or_else(|| crate::err!("no such ref: {}", s))?
        })
    };
    match sub.as_str() {
        "expire" => {
            let cut = match o.get("expire") {
                Some("now" | "all") => i64::MAX,
                Some(d) => crate::date::parse(d).ok_or_else(|| crate::err!("invalid timestamp '{}'", d))?.0,
                None => crate::date::now() - 90 * 86400,
            };
            let names = if o.has("all") { repo.refs.log_names()? } else { a.iter().map(|s| name_of(s)).collect::<Result<_>>()? };
            for n in names {
                let mut es = repo.refs.log(&n)?;
                es.retain(|e| crate::object::Ident::parse(e.who.as_bytes()).time > cut);
                repo.refs.rewrite_log(&n, &es)?;
            }
            Ok(0)
        }
        "delete" => {
            let Some((r, i)) = a.first().and_then(|s| s.split_once("@{")) else { bail!("no reflog specified to delete") };
            let n = name_of(if r.is_empty() { "HEAD" } else { r })?;
            let k: usize = i.trim_end_matches('}').parse().map_err(|_| crate::err!("not a reflog: {}", a[0]))?;
            let mut es = repo.refs.log(&n)?;
            let Some(pos) = es.len().checked_sub(k + 1) else { bail!("no reflog for '{}'", a[0]) };
            es.remove(pos);
            repo.refs.rewrite_log(&n, &es)?;
            Ok(0)
        }
        "exists" => {
            let n = a.first().cloned().unwrap_or("HEAD".into());
            if repo.refs.log(&n)?.is_empty() {
                return Err(Error::exit(1));
            }
            Ok(0)
        }
        _ => {
            let short = a.first().cloned().unwrap_or("HEAD".into());
            let n = name_of(&short)?;
            let mut s = String::new();
            let max = o.get("n").and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
            for (i, e) in repo.refs.log(&n)?.iter().rev().enumerate().take(max) {
                s.push_str(&format!("{} {}@{{{}}}: {}\n", repo.abbrev(&e.new), short, i, e.msg));
            }
            cx.print(&s)?;
            Ok(0)
        }
    }
}
