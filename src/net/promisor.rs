//! Lazy object fetching for partial clones.

use super::client::Client;
use crate::repo::Repo;

/// Make missing objects come from the promisor remote on demand.
pub fn install(repo: &Repo) {
    let Some(remote) = repo.config.get("extensions.partialclone") else { return };
    let Some(url) = repo.config.get(&format!("remote.{}.url", remote)).map(str::to_string) else { return };
    let base = repo.work_tree.clone().unwrap_or_else(|| repo.git_dir.clone());
    let cmd = repo.config.get(&format!("remote.{}.uploadpack", remote)).map(str::to_string);
    *repo.odb.promisor.borrow_mut() = Some(Box::new(move |ids| {
        let local = Repo::open(&base, &vec![])?;
        let url = super::push::absolute(&local, &url);
        Client::connect(&url, cmd.as_deref())?.fetch(&local, ids, None, Some("blob:none"), true)
    }));
}
