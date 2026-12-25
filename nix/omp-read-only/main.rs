//! Canicode's isolated OMP launchers. Only the scoped build accepts write grants.
mod reviewer;
mod scope;
use std::env;
use std::fs::{self, File};
use std::io::{self, Error, ErrorKind};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::thread;

fn refuse(reason: &str) -> Error {
    Error::new(ErrorKind::PermissionDenied, reason)
}

fn forward(mut local: TcpStream, socket: &str) -> io::Result<()> {
    let mut upstream = UnixStream::connect(socket)?;
    let mut reader = local.try_clone()?;
    let mut writer = upstream.try_clone()?;
    thread::spawn(move || {
        let _ = io::copy(&mut reader, &mut writer);
        let _ = writer.shutdown(Shutdown::Write);
    });
    let result = io::copy(&mut upstream, &mut local);
    let _ = local.shutdown(Shutdown::Both);
    result.map(|_| ())
}

fn relay(port: u16, socket: &'static str) -> io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || forward(stream, socket));
        }
    });
    Ok(())
}

const MODELS: Option<&str> = option_env!("WORKER_MODELS");
const READ_ONLY_ROOT: Option<&str> = option_env!("WORKER_READ_ONLY_ROOT");
const WORKTREE_ROOT: Option<&str> = option_env!("WORKER_WORKTREE_ROOT");

fn inference_socket(role: &str, effort: &str) -> io::Result<&'static str> {
    let unsupported = || refuse("unsupported worker profile");
    if role == "reviewer" {
        if !matches!(effort, "low" | "medium" | "high" | "xhigh")
            || !env!("WORKER_EFFORTS").split(',').any(|tier| tier == effort)
        {
            return Err(unsupported());
        }
        if MODELS.is_some() {
            return option_env!("WORKER_REVIEWER_SOCKET").ok_or_else(unsupported);
        }
    } else if !matches!(effort, "medium" | "high" | "xhigh") {
        return Err(unsupported());
    }
    Ok(env!("WORKER_SOCKET"))
}

fn inside(effort: &str, role: &str) -> io::Result<()> {
    relay(8317, "/run/inference.sock")?;
    if role == "coordinator" {
        relay(8318, "/run/coordinator.sock")?;
    }
    unsafe extern "C" {
        fn restrict_worker() -> i32;
    }
    // SAFETY: the linked filter takes no arguments and returns a negated errno on failure.
    let result = unsafe { restrict_worker() };
    if result != 0 {
        return Err(Error::from_raw_os_error(-result));
    }
    let mut omp = Command::new(env!("WORKER_OMP"));
    omp.arg("acp");
    if MODELS.is_none() {
        omp.args(["--trusted-extension", env!("WORKER_BRIDGE")]);
    }
    let tools = match role {
        "leaf" => "read,grep,glob,ast_grep,edit,write,bash",
        _ => "read,grep,glob,ast_grep",
    };
    let status = omp
        .args([
            "--tools",
            tools,
            "--no-extensions",
            "--no-skills",
            "--no-rules",
            "--no-context-files",
            "--no-lsp",
            "--no-prewalk",
            "--no-pty",
            "--no-title",
            "--model",
            env!("WORKER_MODEL"),
            "--thinking",
            effort,
        ])
        .status()?;
    std::process::exit(status.code().unwrap_or(1));
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    // Only the namespace launcher is mounted at this path, never a project executable.
    if let [mode, effort, role] = args.as_slice() {
        if mode == "inside" && env::current_exe()? == Path::new("/run/worker") {
            return inside(effort, role);
        }
    }
    let [cwd, identity, effort, extra @ ..] = args.as_slice() else {
        return Err(refuse(
            "expected checkout, directory identity and thinking level",
        ));
    };
    let root = Path::new(cwd);
    let (role, relay, grants, allowed_root) = match (MODELS, extra) {
        (None, []) => ("reviewer", "-", extra, env!("WORKER_ROOT")),
        (Some(_), [role, relay, grants @ ..])
            if matches!(role.as_str(), "coordinator" | "leaf" | "reviewer")
                && (role == "reviewer") == grants.is_empty()
                && (role == "coordinator") == (relay != "-") =>
        {
            match role.as_str() {
                "reviewer" => (
                    "reviewer",
                    "-",
                    grants,
                    READ_ONLY_ROOT.unwrap_or(env!("WORKER_ROOT")),
                ),
                _ if root.parent() == Some(Path::new(env!("WORKER_ROOT")))
                    && root
                        .file_name()
                        .is_some_and(|s| !s.as_encoded_bytes().starts_with(b"."))
                    && root.join(".git").symlink_metadata()?.is_dir() =>
                {
                    (role.as_str(), relay.as_str(), grants, env!("WORKER_ROOT"))
                }
                _ => return Err(refuse("unsupported worker profile")),
            }
        }
        _ => return Err(refuse("unsupported worker profile")),
    };
    let listener = inference_socket(role, effort)?;
    let common = if role == "reviewer" {
        reviewer::checkout(root, Path::new(allowed_root), WORKTREE_ROOT.map(Path::new))?
    } else {
        if fs::canonicalize(root)? != root {
            return Err(refuse("unsupported profile or checkout"));
        }
        None
    };
    let directory = File::open(root)?;
    let meta = directory.metadata()?;
    if !meta.is_dir() || *identity != scope::identity(&meta) {
        return Err(refuse("checkout changed after admission"));
    }
    let socket = Path::new(listener);
    let info = socket.symlink_metadata()?;
    if !info.file_type().is_socket()
        || info.uid() != fs::metadata("/proc/self")?.uid()
        || info.mode() & 0o7777 != 0o600
        || fs::canonicalize(socket)? != socket
    {
        return Err(refuse("invalid inference listener"));
    }
    let mut command = Command::new(env!("WORKER_BWRAP"));
    command.env_clear().args([
        "--unshare-all",
        "--unshare-user",
        "--disable-userns",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/home/worker",
        "--setenv",
        "HOME",
        "/home/worker",
        "--setenv",
        "LANG",
        "C.UTF-8",
        "--setenv",
        "PATH",
        env!("WORKER_PATH"),
        "--setenv",
        "GIT_OPTIONAL_LOCKS",
        "0",
        "--ro-bind",
        listener,
        "/run/inference.sock",
        "--setenv",
        "PI_CONFIG_FILES",
        "/run/worker-profile.json",
        "--ro-bind",
        env!("WORKER_PROFILE"),
        "/run/worker-profile.json",
    ]);
    if let Some(models) = MODELS {
        command.args([
            "--ro-bind",
            models,
            "/home/worker/.omp/agent/models.yml",
            "--symlink",
            env!("WORKER_SHELL"),
            "/bin/sh",
        ]);
        if role == "coordinator" {
            let path = Path::new(relay);
            let info = path.symlink_metadata()?;
            if !path.is_absolute()
                || !info.file_type().is_socket()
                || info.uid() != fs::metadata("/proc/self")?.uid()
                || fs::canonicalize(path)? != path
                || path.file_name() != Some("coordinator.sock".as_ref())
            {
                return Err(refuse("invalid coordinator relay"));
            }
            command.args(["--ro-bind", relay, "/run/coordinator.sock"]);
        }
    } else {
        command.args([
            "--setenv",
            "AGY_BIN",
            env!("WORKER_AGY"),
            "--setenv",
            "CLOUD_CODE_URL",
            "http://127.0.0.1:8317",
            "--setenv",
            "AGY_ACP_FORCE_FILE_STORAGE",
            "1",
            "--setenv",
            "AGY_CLI_DISABLE_AUTO_UPDATE",
            "1",
            "--setenv",
            "AGY_ENGINE",
            "acp",
            "--setenv",
            "AGY_ASK_TOOL",
            "0",
            "--setenv",
            "AGY_WEB_TOOLS",
            "0",
            "--setenv",
            "CANIX_OMP_READ_ONLY",
            "1",
            "--setenv",
            "CANIX_OMP_READ_ONLY_EFFORT",
            effort,
            "--ro-bind",
            env!("WORKER_SETTINGS"),
            "/home/worker/.gemini/antigravity-cli/settings.json",
            "--ro-bind",
            env!("WORKER_BOOTSTRAP"),
            "/home/worker/.gemini/antigravity-cli/antigravity-oauth-token",
        ]);
    }
    for path in include_str!(env!("WORKER_CLOSURE")).lines() {
        command.args(["--ro-bind", path, path]);
    }
    command
        .arg("--ro-bind")
        .arg(env::current_exe()?)
        .arg("/run/worker");
    let mut mounts = scope::checkout(&mut command, root, directory, grants, role == "leaf")?;
    if let Some((path, directory)) = common {
        mounts.push(scope::bind(&mut command, directory, &path, false)?);
    }
    Err(command
        .args([
            "--chdir",
            cwd,
            "--remount-ro",
            "/",
            "/run/worker",
            "inside",
            effort,
            role,
        ])
        .exec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviewer_grants_do_not_extend_writable_profiles() {
        for effort in ["off", "auto", "low", "medium", "high", "xhigh", "max", ""] {
            let reviewer = inference_socket("reviewer", effort).ok();
            let granted = env!("WORKER_EFFORTS").split(',').any(|tier| tier == effort)
                && matches!(effort, "low" | "medium" | "high" | "xhigh");
            let socket = if MODELS.is_some() {
                option_env!("WORKER_REVIEWER_SOCKET")
            } else {
                Some(env!("WORKER_SOCKET"))
            };
            assert_eq!(reviewer, socket.filter(|_| granted), "{effort}");
            for role in ["coordinator", "leaf"] {
                assert_eq!(
                    inference_socket(role, effort).ok(),
                    matches!(effort, "medium" | "high" | "xhigh").then_some(env!("WORKER_SOCKET")),
                    "{role}: {effort}"
                );
            }
        }
    }
}
