//! Every repository mutation goes through these functions.
//!
//! When `CAIRN_FSTRACE` names a file, each operation is appended to it as a
//! record. The crash-safety tests replay prefixes of such a trace against a model
//! filesystem that may lose data which was never synced.

use crate::bail;
use crate::error::Result;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

fn trace_path() -> &'static Option<PathBuf> {
    static T: OnceLock<Option<PathBuf>> = OnceLock::new();
    T.get_or_init(|| std::env::var_os("CAIRN_FSTRACE").map(PathBuf::from))
}

/// Append one trace record: op byte, then length-prefixed fields.
fn trace(op: u8, fields: &[&[u8]]) {
    if let Some(p) = trace_path() {
        let mut rec = vec![op, fields.len() as u8];
        for f in fields {
            rec.extend_from_slice(&(f.len() as u32).to_le_bytes());
            rec.extend_from_slice(f);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = f.write_all(&rec);
        }
    }
}

fn pb(p: &Path) -> &[u8] {
    use std::os::unix::ffi::OsStrExt;
    p.as_os_str().as_bytes()
}

fn ctx<T>(r: std::io::Result<T>, what: &str, p: &Path) -> Result<T> {
    r.map_err(|e| crate::err!("{} '{}': {}", what, p.display(), e))
}

/// Create directories as needed.
pub fn mkdir_all(p: &Path) -> Result<()> {
    if !p.is_dir() {
        ctx(fs::create_dir_all(p), "cannot create directory", p)?;
        trace(b'd', &[pb(p)]);
    }
    Ok(())
}

/// Write a new file (fails if it exists) and sync it.
pub fn write_new(p: &Path, data: &[u8]) -> Result<()> {
    if let Some(d) = p.parent() {
        mkdir_all(d)?;
    }
    let mut f = ctx(OpenOptions::new().write(true).create_new(true).open(p), "cannot create", p)?;
    trace(b'c', &[pb(p)]);
    ctx(f.write_all(data), "cannot write", p)?;
    trace(b'w', &[pb(p), data]);
    ctx(sync_file(&f), "cannot sync", p)?;
    trace(b's', &[pb(p)]);
    Ok(())
}

static SYNC: AtomicBool = AtomicBool::new(true);

/// Turn durable syncs on or off (`core.fsync=none`).
pub fn set_sync(on: bool) {
    SYNC.store(on, Ordering::Relaxed);
}

/// Flush file data to the device.
fn sync_file(f: &File) -> std::io::Result<()> {
    if SYNC.load(Ordering::Relaxed) {
        f.sync_data()?;
    }
    Ok(())
}

/// Truncate-and-write a file in place (working tree files and advisory state).
pub fn write_file(p: &Path, data: &[u8]) -> Result<()> {
    if let Some(d) = p.parent() {
        mkdir_all(d)?;
    }
    ctx(fs::write(p, data), "cannot write", p)?;
    trace(b'W', &[pb(p), data]);
    Ok(())
}

/// Append to a file (reflogs).
pub fn append(p: &Path, data: &[u8]) -> Result<()> {
    if let Some(d) = p.parent() {
        mkdir_all(d)?;
    }
    let mut f = ctx(OpenOptions::new().create(true).append(true).open(p), "cannot append", p)?;
    ctx(f.write_all(data), "cannot append", p)?;
    trace(b'a', &[pb(p), data]);
    Ok(())
}

pub fn rename(a: &Path, b: &Path) -> Result<()> {
    ctx(fs::rename(a, b), "cannot rename to", b)?;
    trace(b'r', &[pb(a), pb(b)]);
    Ok(())
}

pub fn remove(p: &Path) -> Result<()> {
    ctx(fs::remove_file(p), "cannot remove", p)?;
    trace(b'u', &[pb(p)]);
    Ok(())
}

/// Remove a file if present.
pub fn remove_if(p: &Path) -> Result<()> {
    if fs::symlink_metadata(p).is_ok() {
        remove(p)?;
    }
    Ok(())
}

pub fn remove_tree(p: &Path) -> Result<()> {
    if fs::symlink_metadata(p).is_ok() {
        ctx(fs::remove_dir_all(p), "cannot remove", p)?;
        trace(b'x', &[pb(p)]);
    }
    Ok(())
}

/// Remove a directory if empty; errors are ignored.
pub fn rmdir(p: &Path) -> bool {
    let ok = fs::remove_dir(p).is_ok();
    if ok {
        trace(b'D', &[pb(p)]);
    }
    ok
}

pub fn set_mode(p: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    ctx(fs::set_permissions(p, fs::Permissions::from_mode(mode)), "cannot chmod", p)
}

pub fn symlink(target: &[u8], p: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    if let Some(d) = p.parent() {
        mkdir_all(d)?;
    }
    ctx(std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), p), "cannot symlink", p)
}

/// Read a file, mapping absence to None.
pub fn read_opt(p: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(p) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.raw_os_error() == Some(20) || e.raw_os_error() == Some(21) => Ok(None),
        Err(e) => bail!("cannot read '{}': {}", p.display(), e),
    }
}

pub fn read(p: &Path) -> Result<Vec<u8>> {
    ctx(fs::read(p), "cannot read", p)
}

/// A `<path>.lock` file holding the exclusive right to replace `<path>`.
pub struct Lock {
    target: PathBuf,
    lock: PathBuf,
    live: bool,
}

impl Lock {
    pub fn acquire(target: &Path) -> Result<Lock> {
        let mut os = target.as_os_str().to_owned();
        os.push(".lock");
        let lock = PathBuf::from(os);
        if let Some(d) = lock.parent() {
            mkdir_all(d)?;
        }
        match OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(_) => {
                trace(b'c', &[pb(&lock)]);
                Ok(Lock { target: target.to_path_buf(), lock, live: true })
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => bail!(
                "Unable to create '{}': File exists.\n\nAnother process seems to be running in this repository.",
                lock.display()
            ),
            Err(e) => bail!("Unable to create '{}': {}", lock.display(), e),
        }
    }
    /// Write the new contents, sync, and rename over the target.
    pub fn commit(mut self, data: &[u8]) -> Result<()> {
        let mut f = ctx(OpenOptions::new().write(true).truncate(true).open(&self.lock), "cannot open", &self.lock)?;
        ctx(f.write_all(data), "cannot write", &self.lock)?;
        trace(b'w', &[pb(&self.lock), data]);
        ctx(sync_file(&f), "cannot sync", &self.lock)?;
        trace(b's', &[pb(&self.lock)]);
        drop(f);
        rename(&self.lock, &self.target)?;
        self.live = false;
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if self.live {
            let _ = remove(&self.lock);
        }
    }
}

/// Process-unique suffix for temporary names.
pub fn unique() -> String {
    use std::sync::atomic::AtomicU64;
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:x}{:x}{:x}", std::process::id(), t & 0xffff_ffff, N.fetch_add(1, Ordering::Relaxed))
}
