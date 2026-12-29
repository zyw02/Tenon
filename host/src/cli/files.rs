//! Local staging and hashing. A failed operation removes only its own files.
use plugin_host::Result;
use ring::digest::{self, SHA256};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub(super) struct Stage(pub PathBuf);

impl Stage {
    pub fn new(parent: &Path) -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent)?;
        loop {
            let path = parent.join(format!(
                ".stage-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Stage next to a *new* destination, including a bare relative name.
    pub fn for_new_dir(dest: &Path) -> Result<Self> {
        if dest.file_name().is_none() {
            return Err("expected a new directory name".into());
        }
        let parent = dest.parent().filter(|p| !p.as_os_str().is_empty());
        Self::new(parent.unwrap_or(Path::new(".")))
    }

    /// Publish a complete directory without replacing even an empty directory
    /// or a dangling symlink created by a concurrent, non-cooperating caller.
    pub fn publish_new(self, dest: &Path) -> Result<()> {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let src = CString::new(self.0.as_os_str().as_bytes())?;
        let dst = CString::new(dest.as_os_str().as_bytes())?;
        // SAFETY: both NUL-terminated buffers live until renameat2 returns.
        if unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                src.as_ptr(),
                libc::AT_FDCWD,
                dst.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } != 0
        {
            return Err(format!(
                "cannot create {}: {}",
                dest.display(),
                std::io::Error::last_os_error()
            )
            .into());
        }
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Only cooperate with other local installers. The trusted destination must
/// still be writable solely by the operator.
pub(super) fn lock(directory: &Path) -> Result<File> {
    let handle = File::open(directory)?;
    handle
        .try_lock()
        .map_err(|e| format!("{} is busy: {e}", directory.display()))?;
    Ok(handle)
}

pub(super) fn lock_shared(directory: &Path) -> Result<File> {
    let handle = File::open(directory)?;
    handle
        .try_lock_shared()
        .map_err(|e| format!("{} is busy: {e}", directory.display()))?;
    Ok(handle)
}

// Another prepare may have exchanged the directory between open and lock.
pub(super) fn check_directory(handle: &File, directory: &Path) -> Result<()> {
    let held = handle.metadata()?;
    let current = fs::metadata(directory)?;
    if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
        return Err("runtime directory changed, retry the command".into());
    }
    Ok(())
}

#[test]
fn a_lock_on_a_replaced_runtime_does_not_protect_its_successor() {
    let root = Stage::new(&std::env::temp_dir()).unwrap();
    let home = root.0.join("kit");
    fs::create_dir(&home).unwrap();
    let held = File::open(&home).unwrap();
    fs::rename(&home, root.0.join("previous")).unwrap();
    fs::create_dir(&home).unwrap();
    held.try_lock_shared().unwrap();
    assert!(check_directory(&held, &home).is_err());
    check_directory(&lock_shared(&home).unwrap(), &home).unwrap();
}

pub(super) fn regular(path: &Path) -> Result<File> {
    let open = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    if let Ok(file) = open
        && file.metadata()?.is_file()
    {
        return Ok(file);
    }
    Err(format!("expected a regular file: {}", path.display()).into())
}

pub(super) fn write_json(path: &Path, contents: &Value) -> Result<()> {
    let mut file = File::create(path)?;
    serde_json::to_writer_pretty(&mut file, contents)?;
    file.write_all(b"\n")?;
    Ok(())
}

pub(crate) fn hash(data: &[u8]) -> String {
    hex(&digest::digest(&SHA256, data))
}

fn hex(value: &digest::Digest) -> String {
    value.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn sha(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut ctx = digest::Context::new(&SHA256);
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(&ctx.finish()));
        }
        ctx.update(&buf[..n]);
    }
}

// Protocol v1 uses compact, key-sorted JSON with ASCII escapes, including DEL.
// serde_json's default map orders string keys. A non-BMP scalar is a pair of
// UTF-16 escapes. Keep this wire format independent of JSON pretty-printing.
pub(super) fn canonical(value: &Value) -> Result<Vec<u8>> {
    use std::fmt::Write;
    let mut buf = String::new();
    for c in serde_json::to_string(value)?.encode_utf16() {
        if c >= 0x7f {
            write!(buf, "\\u{c:04x}")?;
        } else {
            buf.push(c as u8 as char);
        }
    }
    Ok(buf.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_canonical_json() {
        let data = serde_json::json!({"z":"中😀\u{7f}", "a": ["a\nb",true,0,null]});
        assert_eq!(
            canonical(&data).unwrap(),
            br#"{"a":["a\nb",true,0,null],"z":"\u4e2d\ud83d\ude00\u007f"}"#
        );
    }
}
