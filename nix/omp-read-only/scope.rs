use super::refuse;
use std::fs::{self, File, Metadata};
use std::io::{self, Error};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn identity(meta: &Metadata) -> String {
    format!("{}:{}", meta.dev(), meta.ino())
}

// A writable bind must not also write a second name outside the grant. Symlinks
// are resolved in the private mount namespace, never followed by this walk.
fn inspect(path: &Path, device: u64, protected: &mut Vec<PathBuf>) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.dev() != device {
        return Err(refuse("nested filesystem in write scope"));
    }
    if meta.is_symlink() {
        return Ok(());
    }
    if path.file_name().is_some_and(|name| name == ".git") {
        protected.push(path.to_owned());
    } else if meta.is_dir() {
        for entry in path.read_dir()? {
            inspect(&entry?.path(), device, protected)?;
        }
    } else if !meta.is_file() || meta.nlink() != 1 {
        return Err(refuse("shared inode or special file in write scope"));
    }
    Ok(())
}

// Retain the inheritable descriptors until exec. Bubblewrap consumes each fd.
pub(super) fn bind(
    command: &mut Command,
    file: File,
    path: &Path,
    writable: bool,
) -> io::Result<OwnedFd> {
    unsafe extern "C" {
        fn dup(fd: i32) -> i32;
    }
    // SAFETY: file owns the source; a successful dup returns a new descriptor.
    let fd = unsafe { dup(file.as_raw_fd()) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    command
        .arg(if writable {
            "--bind-fd"
        } else {
            "--ro-bind-fd"
        })
        .arg(fd.to_string())
        .arg(path);
    Ok(owned)
}

pub fn checkout(
    command: &mut Command,
    root: &Path,
    directory: File,
    grants: &[String],
    writable: bool,
) -> io::Result<Vec<OwnedFd>> {
    let device = directory.metadata()?.dev();
    let mut descriptors = vec![bind(command, directory, root, false)?];
    if grants.len() > 256 || grants.len() % 2 != 0 {
        return Err(refuse("invalid mount count"));
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut protected = Vec::new();
    for pair in grants.chunks_exact(2) {
        let relative = &pair[0];
        if relative
            .split('/')
            .any(|part| matches!(part, "" | "." | ".." | ".git") || part.trim() != part)
            || relative.contains(['\\', ':', '*', '?', '['])
        {
            return Err(refuse("invalid write path"));
        }
        let path = root.join(relative);
        if fs::canonicalize(&path)? != path
            || roots
                .iter()
                .any(|other| other.starts_with(&path) || path.starts_with(other))
        {
            return Err(refuse("aliased or overlapping write path"));
        }
        let file = File::open(&path)?;
        let meta = file.metadata()?;
        if identity(&meta) != pair[1] || meta.dev() != device || !(meta.is_dir() || meta.is_file())
        {
            return Err(refuse("write path changed after admission"));
        }
        inspect(&path, device, &mut protected)?;
        if identity(&path.symlink_metadata()?) != pair[1] || fs::canonicalize(&path)? != path {
            return Err(refuse("write path changed during inspection"));
        }
        // Coordinators hold grants for delegation, not for their own writes.
        if writable {
            descriptors.push(bind(command, file, &path, true)?);
        }
        roots.push(path);
    }
    if writable {
        for path in protected {
            descriptors.push(bind(command, File::open(&path)?, &path, false)?);
        }
    }
    Ok(descriptors)
}
