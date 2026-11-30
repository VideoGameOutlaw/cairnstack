//! shortlog.

use super::{Cx, Opts};
use crate::error::Result;
use crate::object::Ident;
use crate::walk::{RevArgs, RevWalk};
use std::collections::BTreeMap;

pub fn shortlog(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["s|summary", "n|numbered", "e|email"])?;
    let repo = cx.repo()?;
    let (revs, _) = super::revs_and_paths(repo, &o)?;
    let mut ra = RevArgs::default();
    for r in &revs {
        ra.add(repo, r)?;
    }
    if ra.tips.is_empty() {
        ra.tips.extend(repo.refs.head_id()?);
    }
    let mut w = RevWalk::new(repo);
    ra.tips.iter().for_each(|t| w.push(*t));
    ra.hidden.iter().for_each(|t| w.hide(*t));
    let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in w.run()? {
        let c = repo.odb.commit(&c)?;
        let a = Ident::parse(&c.author);
        let k = if o.has("e") { format!("{} <{}>", a.name, a.mail) } else { a.name };
        m.entry(k).or_default().push(c.subject());
    }
    let mut v: Vec<_> = m.into_iter().collect();
    if o.has("n") {
        v.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    }
    let mut s = String::new();
    for (k, subs) in v {
        if o.has("s") {
            s.push_str(&format!("{:6}\t{}\n", subs.len(), k));
        } else {
            s.push_str(&format!("{} ({}):\n", k, subs.len()));
            subs.iter().rev().for_each(|x| s.push_str(&format!("      {}\n", x)));
            s.push('\n');
        }
    }
    cx.print(&s)?;
    Ok(0)
}
