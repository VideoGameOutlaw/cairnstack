//! Refspecs: `[+]src[:dst]` with one optional wildcard.

use crate::bail;
use crate::error::Result;

#[derive(Clone, Debug, PartialEq)]
pub struct Refspec {
    pub force: bool,
    pub src: String,
    pub dst: Option<String>,
}

impl Refspec {
    pub fn parse(s: &str) -> Result<Refspec> {
        let (force, s) = match s.strip_prefix('+') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (src, dst) = match s.split_once(':') {
            Some((a, b)) => (a.to_string(), Some(b.to_string())),
            None => (s.to_string(), None),
        };
        let stars = |t: &str| t.matches('*').count();
        if stars(&src) > 1 || dst.as_ref().is_some_and(|d| stars(d) != stars(&src) && !d.is_empty()) {
            bail!("invalid refspec '{}'", s);
        }
        Ok(Refspec { force, src, dst })
    }

    /// Destination for a remote ref, when the source side matches.
    pub fn map(&self, name: &str) -> Option<String> {
        let dst = self.dst.as_deref()?;
        match self.src.split_once('*') {
            Some((a, b)) => {
                let mid = name.strip_prefix(a)?.strip_suffix(b)?;
                Some(dst.replacen('*', mid, 1))
            }
            None => (self.src == name).then(|| dst.to_string()),
        }
    }

    pub fn matches(&self, name: &str) -> bool {
        match self.src.split_once('*') {
            Some((a, b)) => name.len() >= a.len() + b.len() && name.starts_with(a) && name.ends_with(b),
            None => self.src == name,
        }
    }
}
