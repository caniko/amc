use super::refuse;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

unsafe extern "C" {
    safe fn getuid() -> u32;
    safe fn geteuid() -> u32;
}

fn private_root(root: &Path, uid: u32) -> io::Result<()> {
    let meta = root.symlink_metadata()?;
    if root == Path::new("/tmp")
        || !meta.is_dir()
        || meta.uid() != uid
        || meta.uid() != geteuid()
        || meta.mode() & 0o777 != 0o700
        || fs::canonicalize(root)? != root
    {
        return Err(refuse("invalid reviewer worktree root"));
    }
    Ok(())
}

// Git resolves each pointer relative to the directory containing its file.
fn pointer(base: &Path, name: &str, prefix: &str) -> io::Result<PathBuf> {
    let path = base.join(name);
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() > 8192 {
        return Err(refuse("invalid Git pointer file"));
    }
    let text = fs::read_to_string(path)?;
    let target = text
        .strip_suffix('\n')
        .unwrap_or(&text)
        .trim_end_matches('\r')
        .strip_prefix(prefix)
        .filter(|s| !s.is_empty() && !s.contains(['\n', '\r']))
        .ok_or_else(|| refuse("malformed Git pointer"))?;
    let target = base.join(target);
    let resolved = fs::canonicalize(&target)?;
    // Allow relative Git links (notably commondir's ../..), but not aliases
    // through a symlink outside the two directories mounted in the sandbox.
    if resolved != target {
        let mut lexical = PathBuf::new();
        for component in target.components() {
            if component == std::path::Component::ParentDir {
                lexical.pop();
            } else {
                lexical.push(component);
            }
        }
        if lexical != resolved {
            return Err(refuse("symlinked Git pointer target"));
        }
    }
    Ok(resolved)
}

// The caller pins the canonical checkout separately. Never mount the pool or the
// main working tree: Git needs only the common dir, including its worktrees/ entry.
pub(super) fn checkout(
    cwd: &Path,
    read_only: &Path,
    worktrees: Option<&Path>,
) -> io::Result<Option<(PathBuf, File)>> {
    if let Some(root) = worktrees {
        private_root(root, getuid())?;
    }
    let in_project = cwd.starts_with(read_only);
    if read_only == Path::new("/")
        || read_only == Path::new("/tmp")
        || (!in_project && !worktrees.is_some_and(|root| cwd != root && cwd.starts_with(root)))
        || fs::canonicalize(cwd)? != cwd
    {
        return Err(refuse("unsupported profile or checkout"));
    }
    let git = cwd.join(".git");
    match git.symlink_metadata() {
        Ok(meta) if in_project && meta.is_dir() => return Ok(None),
        Err(e) if in_project && e.kind() == ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() => (),
        _ => return Err(refuse("expected a linked worktree")),
    }
    let admin = pointer(cwd, ".git", "gitdir: ")?;
    if !admin.starts_with(read_only) || !admin.is_dir() {
        return Err(refuse("Git admin directory outside reviewer root"));
    }
    let common = pointer(&admin, "commondir", "")?;
    if common == read_only
        || !common.starts_with(read_only)
        || common.file_name() != Some(".git".as_ref())
        || admin.parent() != Some(common.join("worktrees").as_path())
        || pointer(&admin, "gitdir", "")? != git
    {
        return Err(refuse("unregistered Git worktree"));
    }
    let directory = File::open(&common)?;
    if fs::canonicalize(format!("/proc/self/fd/{}", directory.as_raw_fd()))? != common {
        return Err(refuse("Git common directory changed during admission"));
    }
    Ok(Some((common, directory)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("worker-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn reviewer_roots() -> io::Result<()> {
        let temp = Temp::new("roots");
        let root = temp.0.join("project");
        fs::create_dir_all(root.join(".git"))?;
        assert!(checkout(&root, &root, None)?.is_none());
        assert!(checkout(&temp.0, &root, None).is_err());
        assert!(checkout(&root, &root, Some(Path::new("/tmp"))).is_err());
        let pool = temp.0.join("pool");
        fs::create_dir(&pool)?;
        for mode in [0o755, 0o777] {
            fs::set_permissions(&pool, fs::Permissions::from_mode(mode))?;
            assert!(checkout(&root, &root, Some(&pool)).is_err());
        }
        fs::set_permissions(&pool, fs::Permissions::from_mode(0o700))?;
        assert!(private_root(&pool, getuid() ^ 1).is_err());
        let alias = temp.0.join("alias");
        symlink(&pool, &alias)?;
        assert!(checkout(&root, &root, Some(&alias)).is_err());
        assert!(checkout(&root, &root, Some(&pool))?.is_none());
        Ok(())
    }

    #[test]
    fn only_a_registered_link_can_mount_its_owning_git_directory() -> io::Result<()> {
        let temp = Temp::new("linked");
        let root = temp.0.join("project");
        let common = root.join(".git");
        let admin = common.join("worktrees/feature");
        let pool = temp.0.join("pool");
        let cwd = pool.join("feature");
        fs::create_dir_all(&admin)?;
        fs::create_dir_all(&cwd)?;
        fs::set_permissions(&pool, fs::Permissions::from_mode(0o700))?;
        let review = || checkout(&cwd, &root, Some(&pool));
        let git = cwd.join(".git");
        assert!(review().is_err());
        fs::write(&git, format!("gitdir: {}\n", admin.display()))?;
        fs::write(admin.join("commondir"), "../..\n")?;
        fs::write(admin.join("gitdir"), "../other/.git\n")?;
        assert!(review().is_err());
        fs::write(admin.join("gitdir"), format!("{}\n", git.display()))?;
        let (path, dir) = review()?.unwrap();
        assert_eq!(path, common);
        assert_eq!(dir.metadata()?.ino(), common.metadata()?.ino());
        assert!(checkout(&cwd, &root, None).is_err());
        fs::write(&git, "gitdir: ../../project/.git/worktrees/feature\n")?;
        assert_eq!(review()?.unwrap().0, common);
        let outside = temp.0.join("outside/.git");
        fs::create_dir_all(&outside)?;
        fs::write(
            admin.join("commondir"),
            outside.as_os_str().as_encoded_bytes(),
        )?;
        assert!(review().is_err());
        fs::write(admin.join("commondir"), "../..\n")?;
        symlink(&outside, root.join("escape"))?;
        symlink(&common, temp.0.join("alias"))?;
        for invalid in [
            "gitdir: ",
            "not a pointer",
            "gitdir: ../../project/.git/worktrees/feature\nextra",
            "gitdir: ../../outside/.git",
            "gitdir: ../../project/escape",
            "gitdir: ../../alias/worktrees/feature",
        ] {
            fs::write(&git, invalid)?;
            assert!(review().is_err(), "{invalid}");
        }
        Ok(())
    }
}
