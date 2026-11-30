//! Sparse checkout patterns.

use super::ignore::{decide, parse_file, Pattern};
use crate::error::Result;
use crate::fsx;
use crate::repo::Repo;

pub struct Sparse {
    pats: Vec<Pattern>,
}

impl Sparse {
    /// Active patterns, or None when sparse checkout is off.
    pub fn load(repo: &Repo) -> Result<Option<Sparse>> {
        if repo.config.get_bool("core.sparsecheckout") != Some(true) {
            return Ok(None);
        }
        let d = fsx::read_opt(&repo.git_dir.join("info/sparse-checkout"))?.unwrap_or_default();
        Ok(Some(Sparse { pats: parse_file(&d, b"") }))
    }

    /// Whether a file belongs in the work tree.
    pub fn included(&self, path: &[u8]) -> bool {
        if let Some(r) = decide(&self.pats, path, false, false) {
            return r;
        }
        // Otherwise the nearest decided parent directory settles it.
        let mut p = path;
        while let Some(i) = p.iter().rposition(|&c| c == b'/') {
            p = &p[..i];
            if let Some(r) = decide(&self.pats, p, true, false) {
                return r;
            }
        }
        false
    }
}

/// Cone-mode patterns for a set of directories.
pub fn cone_patterns(dirs: &[String]) -> String {
    let mut s = String::from("/*\n!/*/\n");
    let mut dirs: Vec<String> = dirs.iter().map(|d| d.trim_matches('/').to_string()).filter(|d| !d.is_empty()).collect();
    dirs.sort();
    dirs.dedup();
    // A directory inside another listed directory is already covered.
    let all = dirs.clone();
    dirs.retain(|d| !all.iter().any(|o| o != d && d.starts_with(&format!("{}/", o))));
    let mut parents = std::collections::BTreeSet::new();
    for d in &dirs {
        for (i, c) in d.char_indices() {
            if c == '/' {
                parents.insert(d[..i].to_string());
            }
        }
    }
    let mut lines: Vec<(String, bool)> = parents.into_iter().map(|p| (p, false)).collect();
    lines.extend(dirs.into_iter().map(|d| (d, true)));
    lines.sort();
    for (d, full) in lines {
        s.push_str(&format!("/{}/\n", d));
        if !full {
            s.push_str(&format!("!/{}/*/\n", d));
        }
    }
    s
}
