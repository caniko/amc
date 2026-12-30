//! Canicode's isolated OMP launchers. Only the scoped build accepts write grants.
mod reviewer;
mod scope;
use serde_json::{Value, json};
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Error, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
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

const SUPPLIED: &str = "supplied_only.v1";
const ASTRA: &str = "openai-codex/gpt-6.3-astra";
const WORK: &str = "/work";

fn supplied_effort(args: &[String]) -> io::Result<Option<&str>> {
    if !args.first().is_some_and(|s| s.starts_with("supplied_only")) {
        return Ok(None);
    }
    if let [version, effort] = args {
        if version == SUPPLIED && MODELS.is_some() && env!("WORKER_MODEL") == ASTRA {
            let listener = inference_socket("reviewer", effort)?;
            if listener != env!("WORKER_SOCKET")
                && Path::new(listener).file_name() == Some("astra-reviewer.sock".as_ref())
            {
                return Ok(Some(effort));
            }
        }
    }
    Err(refuse("unsupported supplied-only worker profile"))
}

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

fn omp_command(effort: &str, role: &str) -> Command {
    let mut omp = Command::new(env!("WORKER_OMP"));
    omp.arg("acp");
    if MODELS.is_none() {
        omp.args(["--trusted-extension", env!("WORKER_BRIDGE")]);
    } else {
        // In OMP this also makes an explicit --tools list exhaustive.
        omp.arg("--no-tools");
    }
    if role == SUPPLIED {
        omp.args([
            "--system-prompt",
            "Use only the supplied text. You have no checkout, tools or prior session.",
        ]);
    } else {
        let tools = match role {
            "leaf" => "read,grep,glob,ast_grep,edit,write,bash",
            _ => "read,grep,glob,ast_grep",
        };
        omp.args(["--tools", tools]);
    }
    omp.args([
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
    ]);
    omp
}

const MAX_BODY: u64 = 32 * 1024 * 1024;

fn empty_tools(value: &Value) -> bool {
    value
        .get("tools")
        .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty))
}

fn admitted_request(body: &Value, effort: &str) -> bool {
    body["model"] == "gpt-6.3-astra"
        && body["reasoning"]["effort"] == effort
        && body.get("previous_response_id").is_none()
        && body.get("conversation").is_none()
        && body
            .get("tool_choice")
            .is_none_or(|choice| choice == "none" || choice == "auto")
        && empty_tools(body)
        // Codex Responses Lite moves declarations into developer input items.
        && body["input"].as_array().is_some_and(|items| {
            items.iter().all(|item| {
                item.is_object()
                    && empty_tools(item)
                    && match item.get("type") {
                        None => true,
                        Some(kind) => kind == "message" || kind == "additional_tools",
                    }
            })
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SuppliedObservation {
    model: String,
    effort: String,
    packet_sha256: String,
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, val) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(val);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

fn is_omp_system_reminder(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("<system-reminder>\nToday: ") else {
        return false;
    };
    let Some((date, tail)) = rest.split_once("; current working directory: '/work'. Do not repeat this information in your reply.\n</system-reminder>") else {
        return false;
    };
    if !tail.is_empty() {
        return false;
    }
    let bytes = date.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9]
            .iter()
            .all(|&i| bytes[i].is_ascii_digit())
}

fn extract_supplied_packet(body: &Value) -> Option<&str> {
    let items = body.get("input")?.as_array()?;
    let mut texts = Vec::new();
    for item in items {
        match item.get("role").and_then(Value::as_str) {
            Some("developer") => continue,
            Some("user") => {}
            _ => return None,
        }
        match item.get("content") {
            Some(Value::String(s)) => texts.push(s.as_str()),
            Some(Value::Array(parts)) => {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) != Some("input_text") {
                        return None;
                    }
                    texts.push(part.get("text").and_then(Value::as_str)?);
                }
            }
            _ => return None,
        }
    }
    match texts.as_slice() {
        [single] => Some(*single),
        [prefix, packet] if is_omp_system_reminder(prefix) => Some(*packet),
        _ => None,
    }
}

fn attach_supplied_observation(result: &mut Value, obs: Option<SuppliedObservation>) {
    let Some(obs) = obs else {
        return;
    };
    if !matches!(
        result.get("stopReason").and_then(Value::as_str),
        Some("end_turn" | "completed")
    ) {
        return;
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "_meta".into(),
            json!({
                "canicode": {
                    "observedTarget": {
                        "version": 1,
                        "providerInstanceId": "ohmypi",
                        "driverKind": "ohmypi",
                        "model": obs.model,
                        "effort": obs.effort,
                    },
                    "executedModel": obs.model,
                    "executedEffort": obs.effort,
                    "capturedPacketSha256": obs.packet_sha256,
                }
            }),
        );
    }
}

// Only relay a single length-delimited request. Rebuild the HTTP envelope so
// no unchecked headers, extra requests or alternate framing reach the socket.
fn supplied_request(
    mut local: TcpStream,
    effort: &str,
    observed: &Mutex<Option<SuppliedObservation>>,
) -> io::Result<()> {
    let invalid = || refuse("invalid supplied-only inference request");
    let mut input = BufReader::new(&local);
    let mut headers = input.by_ref().take(64 * 1024).lines();
    const POST: &str = "POST /backend-api/codex/responses HTTP/1.1";
    if headers.next().transpose()?.as_deref() != Some(POST) {
        // OMP probes the model catalog during session/new. Never forward it.
        return local.write_all(
            b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
    }
    let mut length = None;
    loop {
        let line = headers.next().ok_or_else(invalid)??;
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(':').ok_or_else(invalid)?;
        if key.eq_ignore_ascii_case("content-length") && length.is_none() {
            length = Some(value.trim().parse::<u64>().map_err(|_| invalid())?);
        } else if key.eq_ignore_ascii_case("content-length")
            || key.eq_ignore_ascii_case("transfer-encoding")
            || key.eq_ignore_ascii_case("content-encoding")
        {
            return Err(invalid());
        }
    }
    let length = length.filter(|n| *n <= MAX_BODY).ok_or_else(invalid)?;
    let mut bytes = vec![0; length as usize];
    input.read_exact(&mut bytes)?;
    let body: Value = serde_json::from_slice(&bytes)?;
    if !admitted_request(&body, effort) {
        return Err(invalid());
    }
    let packet_sha256 = extract_supplied_packet(&body).map(|text| sha256_hex(text.as_bytes()));
    let mut upstream = UnixStream::connect("/run/inference.sock")?;
    write!(
        upstream,
        "{POST}\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )?;
    upstream.write_all(&bytes)?;
    let mut upstream_reader = BufReader::new(upstream);
    let mut status_line = Vec::new();
    let status_read = upstream_reader
        .by_ref()
        .take(8 * 1024)
        .read_until(b'\n', &mut status_line)?;
    if status_read == 0 || !status_line.ends_with(b"\n") {
        return Err(invalid());
    }
    let status_ok = (status_line.starts_with(b"HTTP/1.1 ") || status_line.starts_with(b"HTTP/1.0 "))
        && status_line
            .split(|b| matches!(b, b' ' | b'\r' | b'\n'))
            .nth(1)
            == Some(b"200");
    {
        let mut slot = observed.lock().unwrap_or_else(|e| e.into_inner());
        if status_ok {
            if let Some(packet_sha256) = packet_sha256 {
                let obs = SuppliedObservation {
                    model: env!("WORKER_MODEL").to_owned(),
                    effort: effort.to_owned(),
                    packet_sha256,
                };
                match slot.as_ref() {
                    None => *slot = Some(obs),
                    Some(prev) if prev == &obs => {}
                    Some(_) => *slot = None,
                }
            } else {
                *slot = None;
            }
        } else {
            *slot = None;
        }
    }
    local.write_all(&status_line)?;
    if let Err(err) = io::copy(&mut upstream_reader, &mut local) {
        *observed.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return Err(err);
    }
    Ok(())
}

// --no-tools controls OMP's registry, not ACP's client-supplied MCP servers,
// stored sessions, slash commands or per-session model and mode changes.
fn acp_input(message: &Value, next: &mut &'static str, session: Option<&str>) -> io::Result<()> {
    let denied = || refuse("invalid supplied-only ACP request");
    let method = message["method"].as_str().ok_or_else(denied)?;
    let params = &message["params"];
    let only = |keys: &[&str]| {
        params
            .as_object()
            .is_some_and(|map| map.keys().all(|key| keys.contains(&key.as_str())))
    };
    if message["jsonrpc"] != "2.0"
        || !message.as_object().is_some_and(|map| {
            map.keys()
                .all(|k| matches!(k.as_str(), "jsonrpc" | "id" | "method" | "params"))
        })
        || method != *next
    {
        return Err(denied());
    }
    let fresh = || session.is_some_and(|id| params["sessionId"] == id);
    *next = match method {
        "initialize"
            if only(&["protocolVersion", "clientInfo", "clientCapabilities"])
                && params["protocolVersion"] == 1
                && params
                    .get("clientCapabilities")
                    .is_none_or(|caps| caps.as_object().is_some_and(|map| map.is_empty())) =>
        {
            "session/new"
        }
        "session/new"
            if only(&["cwd", "mcpServers"])
                && params["cwd"] == WORK
                && params["mcpServers"].as_array().is_some_and(Vec::is_empty) =>
        {
            "session/prompt"
        }
        "session/prompt"
            if only(&["sessionId", "prompt"])
                && fresh()
                && params["prompt"].as_array().is_some_and(|parts| {
                    matches!(parts.as_slice(), [part] if part["type"] == "text"
                        && part.as_object().is_some_and(|map| map.len() == 2)
                        && part["text"].as_str().is_some_and(|s| !s.trim_start().starts_with('/')))
                }) =>
        {
            "session/cancel"
        }
        "session/cancel" if only(&["sessionId"]) && fresh() => "",
        _ => return Err(denied()),
    };
    Ok(())
}

fn acp_frames(
    mut input: impl BufRead,
    mut accept: impl FnMut(Value) -> io::Result<()>,
) -> io::Result<()> {
    let mut line = Vec::new();
    while input
        .by_ref()
        .take(MAX_BODY + 1)
        .read_until(b'\n', &mut line)?
        != 0
    {
        if line.len() as u64 > MAX_BODY || !line.ends_with(b"\n") {
            return Err(refuse("invalid ACP framing"));
        }
        accept(serde_json::from_slice(&line)?)?;
        line.clear();
    }
    Ok(())
}

fn supplied_acp(
    omp: &mut Command,
    observed: Arc<Mutex<Option<SuppliedObservation>>>,
) -> io::Result<std::process::ExitStatus> {
    let mut child = omp.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let session = Arc::new(OnceLock::<String>::new());
    let current = Arc::clone(&session);
    thread::spawn(move || {
        let mut next = "initialize";
        let result = acp_frames(io::stdin().lock(), |message| {
            acp_input(&message, &mut next, current.get().map(String::as_str))?;
            writeln!(stdin, "{message}")
        });
        if let Err(error) = result {
            eprintln!("supplied-only ACP: {error}");
            std::process::exit(1);
        }
    });
    let mut stdout = io::stdout().lock();
    acp_frames(
        BufReader::new(child.stdout.take().unwrap()),
        |mut message| {
            if let Some(method) = message.get("method") {
                if method != "session/update" || message.get("id").is_some() {
                    return Err(refuse("unexpected ACP client request"));
                }
                match message["params"]["update"]["sessionUpdate"].as_str() {
                    Some("agent_message_chunk" | "agent_thought_chunk" | "usage_update") => (),
                    Some("tool_call" | "tool_call_update") => {
                        return Err(refuse("unexpected ACP tool"));
                    }
                    _ => return Ok(()),
                }
            } else if let Some(result) = message.get_mut("result") {
                if result.get("protocolVersion").is_some() {
                    *result = json!({"protocolVersion":1,"agentCapabilities":{},"authMethods":[]});
                } else if let Some(id) = result.get("sessionId").and_then(Value::as_str) {
                    session
                        .set(id.to_owned())
                        .map_err(|_| refuse("unexpected second ACP session"))?;
                    *result = json!({"sessionId":id});
                } else if result.get("stopReason").is_some() {
                    let obs = observed.lock().unwrap_or_else(|e| e.into_inner()).take();
                    attach_supplied_observation(result, obs);
                }
            }
            writeln!(stdout, "{message}")
        },
    )?;
    child.wait()
}

fn inside(effort: &str, role: &str) -> io::Result<()> {
    let observed = Arc::new(Mutex::new(None));
    if role == SUPPLIED {
        let listener = TcpListener::bind(("127.0.0.1", 8317))?;
        let effort = effort.to_owned();
        let observed = Arc::clone(&observed);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Err(error) = supplied_request(stream, &effort, &observed) {
                    eprintln!("supplied-only inference: {error}");
                    std::process::exit(1);
                }
            }
        });
    } else {
        relay(8317, "/run/inference.sock")?;
    }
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
    let mut omp = omp_command(effort, role);
    let status = if role == SUPPLIED {
        supplied_acp(&mut omp, observed)?
    } else {
        omp.status()?
    };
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
    if let Some(effort) = supplied_effort(&args)? {
        let (mut command, _socket) = sandbox("reviewer", effort, true)?;
        command.args(["--tmpfs", WORK, "--remount-ro", WORK]);
        return launch(command, WORK, effort, SUPPLIED);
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
                "leaf"
                    if WORKTREE_ROOT
                        .is_some_and(|wt| root != Path::new(wt) && root.starts_with(wt)) =>
                {
                    (role.as_str(), relay.as_str(), grants, env!("WORKER_ROOT"))
                }
                _ => return Err(refuse("unsupported worker profile")),
            }
        }
        _ => return Err(refuse("unsupported worker profile")),
    };
    let common = if role == "reviewer" {
        reviewer::checkout(root, Path::new(allowed_root), WORKTREE_ROOT.map(Path::new))?
    } else if role == "leaf"
        && WORKTREE_ROOT.is_some_and(|wt| root != Path::new(wt) && root.starts_with(wt))
    {
        let Some((common, dir)) =
            reviewer::checkout(root, Path::new(allowed_root), WORKTREE_ROOT.map(Path::new))?
        else {
            return Err(refuse("expected a linked worktree"));
        };
        let repo_root = common
            .parent()
            .ok_or_else(|| refuse("unregistered Git worktree"))?;
        if repo_root.parent() != Some(Path::new(env!("WORKER_ROOT")))
            || !repo_root
                .file_name()
                .is_some_and(|s| !s.as_encoded_bytes().starts_with(b"."))
        {
            return Err(refuse("Git admin directory outside scoped root"));
        }
        Some((common, dir))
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
    let (mut command, _socket) = sandbox(role, effort, false)?;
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
    let mut mounts = scope::checkout(&mut command, root, directory, grants, role == "leaf")?;
    if let Some((path, directory)) = common {
        mounts.push(scope::bind(&mut command, directory, &path, false)?);
    }
    launch(command, cwd, effort, role)
}

fn open_listener(socket: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(socket)?;
    let info = file.metadata()?;
    if !info.file_type().is_socket()
        || info.uid() != fs::metadata("/proc/self")?.uid()
        || info.mode() & 0o7777 != 0o600
        || info.nlink() != 1
        || fs::canonicalize(socket)? != socket
    {
        return Err(refuse("invalid inference listener"));
    }
    if MODELS.is_some() {
        // A stale socket passes the metadata checks. Probe the inode we bind,
        // not a replacement that may have appeared at the configured path.
        UnixStream::connect(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    }
    Ok(file)
}

fn sandbox(role: &str, effort: &str, supplied: bool) -> io::Result<(Command, OwnedFd)> {
    let file = open_listener(Path::new(inference_socket(role, effort)?))?;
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
        if supplied {
            "/nonexistent"
        } else {
            env!("WORKER_PATH")
        },
        "--setenv",
        "PI_CONFIG_FILES",
        "/run/worker-profile.json:/run/constraints.json",
        "--ro-bind",
        env!("WORKER_CONSTRAINTS"),
        "/run/constraints.json",
        "--ro-bind",
        if supplied {
            env!("WORKER_SUPPLIED_PROFILE")
        } else {
            env!("WORKER_PROFILE")
        },
        "/run/worker-profile.json",
    ]);
    let pinned = scope::bind(&mut command, file, Path::new("/run/inference.sock"), false)?;
    if !supplied {
        command.args(["--setenv", "GIT_OPTIONAL_LOCKS", "0"]);
    }
    if let Some(models) = MODELS {
        command.args(["--ro-bind", models, "/home/worker/.omp/agent/models.yml"]);
        if !supplied {
            command.args(["--symlink", env!("WORKER_SHELL"), "/bin/sh"]);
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
    if supplied {
        supplied_mounts(&mut command)?;
    } else {
        for path in include_str!(env!("WORKER_CLOSURE")).lines() {
            command.args(["--ro-bind", path, path]);
        }
    }
    command
        .arg("--ro-bind")
        .arg(env::current_exe()?)
        .arg("/run/worker");
    Ok((command, pinned))
}

fn supplied_mounts(command: &mut Command) -> io::Result<()> {
    let store = Some(Path::new("/nix/store"));
    let models = Path::new(MODELS.ok_or_else(|| refuse("missing Astra models"))?);
    if models.parent() != store || !models.symlink_metadata()?.is_file() {
        return Err(refuse("expected a sealed model configuration"));
    }
    let omp = Path::new(env!("WORKER_OMP"));
    let mut found = false;
    for path in include_str!(env!("WORKER_SUPPLIED_CLOSURE")).lines() {
        let root = Path::new(path);
        if root.parent() != store || fs::canonicalize(root)? != root {
            return Err(refuse("invalid supplied-only runtime"));
        }
        // Even OMP's transitive audio libraries pull in shells and coreutils.
        // Mount library directories, never the corresponding package roots.
        let lib = root.join("lib");
        if lib.try_exists()? {
            if !lib.symlink_metadata()?.is_dir() {
                return Err(refuse("invalid runtime library directory"));
            }
            command.arg("--ro-bind").arg(&lib).arg(&lib);
        }
        if root.join("bin/omp") == omp {
            for file in [omp.to_owned(), omp.with_file_name(".omp-wrapped")] {
                if file == omp || file.try_exists()? {
                    if !file.symlink_metadata()?.is_file() {
                        return Err(refuse("invalid OMP executable"));
                    }
                    command.arg("--ro-bind").arg(&file).arg(&file);
                }
            }
            found = true;
        }
    }
    if !found {
        return Err(refuse("OMP absent from supplied-only closure"));
    }
    Ok(())
}

fn launch(mut command: Command, cwd: &str, effort: &str, role: &str) -> io::Result<()> {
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
    fn scoped_listener_must_accept_connections() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        if MODELS.is_none() {
            return;
        }
        let path = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("worker-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let file = open_listener(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (mut probe, _) = listener.accept().unwrap();
        assert_eq!(probe.read(&mut [0]).unwrap(), 0);
        assert_eq!(file.metadata().unwrap().ino(), path.metadata().unwrap().ino());
        drop(listener);
        let error = open_listener(&path).unwrap_err();
        fs::remove_file(path).unwrap();
        assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
    }

    #[test]
    fn supplied_only_is_versioned_scoped_and_has_no_checkout_arguments() {
        let parse = |args: &[&str]| {
            supplied_effort(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .map(|s| s.map(str::to_owned))
        };
        assert_eq!(parse(&["/checkout", "1:2", "high"]).unwrap(), None);
        for args in [
            &["supplied_only.v2", "high"][..],
            &["supplied_only", "high"],
            &[SUPPLIED],
            &[SUPPLIED, "max"],
            &[SUPPLIED, "high", "/work"],
            &[SUPPLIED, "high", "1:2", "reviewer", "-"],
            &[
                SUPPLIED,
                "high",
                "coordinator",
                "coordinator.sock",
                "p",
                "1:2",
            ],
            &[SUPPLIED, "high", "--session", "previous"],
            &[SUPPLIED, "high", "--tools", "read"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        let admitted = MODELS.is_some()
            && env!("WORKER_MODEL") == ASTRA
            && env!("WORKER_EFFORTS").split(',').any(|tier| tier == "high")
            && option_env!("WORKER_REVIEWER_SOCKET")
                .is_some_and(|s| s.ends_with("/astra-reviewer.sock") && s != env!("WORKER_SOCKET"));
        assert_eq!(parse(&[SUPPLIED, "high"]).is_ok(), admitted);
        if admitted {
            let omp = omp_command("high", SUPPLIED);
            let args = omp.get_args().collect::<Vec<_>>();
            assert_eq!(args[0], "acp");
            assert_eq!(args[1], "--no-tools");
            for flag in ["--tools", "--trusted-extension", "--session", "--resume"] {
                assert!(!args.iter().any(|arg| *arg == flag));
            }
        }
        for role in ["reviewer", "coordinator", "leaf"] {
            let omp = omp_command("high", role);
            let mut args = omp.get_args();
            let tools = args
                .find(|s| *s == "--tools")
                .and_then(|_| args.next())
                .unwrap();
            let names = tools.to_str().unwrap().split(',').collect::<Vec<_>>();
            assert!(!names.contains(&"task"));
            assert_eq!(names.contains(&"write"), role == "leaf");
        }
    }

    #[test]
    fn only_a_fresh_text_turn_can_enter_supplied_acp() {
        let mut next = "initialize";
        let mut send = |method: &str, params: Value| {
            acp_input(
                &json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
                &mut next,
                Some("fresh"),
            )
        };
        assert!(
            send(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{"terminal":true}})
            )
            .is_err()
        );
        send("initialize", json!({"protocolVersion":1})).unwrap();
        let new = json!({"cwd":WORK,"mcpServers":[]});
        for method in ["session/load", "session/resume", "session/fork"] {
            assert!(send(method, new.clone()).is_err());
        }
        for params in [
            json!({"cwd":"/checkout","mcpServers":[]}),
            json!({"cwd":WORK,"mcpServers":[{"command":"helper"}]}),
            json!({"cwd":WORK,"mcpServers":[],"sessionId":"old"}),
            json!({"cwd":WORK,"mcpServers":[],"tools":["read"]}),
        ] {
            assert!(send("session/new", params).is_err());
        }
        send("session/new", new.clone()).unwrap();
        assert!(send("session/new", new).is_err());
        let prompt = |text| json!({"sessionId":"fresh","prompt":[{"type":"text","text":text}]});
        assert!(send("session/set_config_option", json!({"value":"low"})).is_err());
        assert!(send("session/prompt", prompt(" /review")).is_err());
        let mut previous = prompt("Review this diff");
        previous["sessionId"] = json!("old");
        assert!(send("session/prompt", previous).is_err());
        send("session/prompt", prompt("Review this diff")).unwrap();
        assert!(send("session/prompt", prompt("Again")).is_err());
    }

    #[test]
    fn supplied_inference_rejects_tools_in_both_codex_encodings() {
        let mut body = json!({"model":"gpt-6.3-astra","reasoning":{"effort":"high"},
            "input":[{"type":"additional_tools","tools":[]},{"role":"user","content":"diff"}]});
        assert!(admitted_request(&body, "high"));
        assert!(!admitted_request(&body, "medium"));
        for (field, value) in [
            ("tools", json!([{"type":"web_search"}])),
            ("tool_choice", json!("required")),
            ("model", json!("gpt-6.2-sol")),
            ("previous_response_id", json!("old")),
        ] {
            let mut invalid = body.clone();
            invalid[field] = value;
            assert!(!admitted_request(&invalid, "high"));
        }
        body["input"][0]["tools"] = json!([{"type":"function","name":"task"}]);
        assert!(!admitted_request(&body, "high"));
    }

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

    #[test]
    fn supplied_observation_hashes_packet_and_gates_meta_on_end_turn() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let reminder = "<system-reminder>\nToday: 2026-12-30; current working directory: '/work'. Do not repeat this information in your reply.\n</system-reminder>";
        let body = json!({
            "model": "gpt-6.3-astra",
            "reasoning": { "effort": "xhigh" },
            "input": [
                { "role": "developer", "content": "sys" },
                { "role": "user", "content": [
                    { "type": "input_text", "text": reminder },
                    { "type": "input_text", "text": "Review diff\n+1" }
                ] }
            ]
        });
        assert_eq!(extract_supplied_packet(&body), Some("Review diff\n+1"));

        let mut no_obs = json!({ "stopReason": "end_turn" });
        attach_supplied_observation(&mut no_obs, None);
        assert!(no_obs.get("_meta").is_none());

        let obs = SuppliedObservation {
            model: ASTRA.to_owned(),
            effort: "xhigh".to_owned(),
            packet_sha256: sha256_hex(b"Review diff\n+1"),
        };
        let mut cancelled = json!({ "stopReason": "cancelled" });
        attach_supplied_observation(&mut cancelled, Some(obs.clone()));
        assert!(cancelled.get("_meta").is_none());

        let mut done = json!({ "stopReason": "end_turn" });
        attach_supplied_observation(&mut done, Some(obs));
        assert_eq!(done["_meta"]["canicode"]["executedModel"], ASTRA);
        assert_eq!(done["_meta"]["canicode"]["executedEffort"], "xhigh");
        assert_eq!(
            done["_meta"]["canicode"]["capturedPacketSha256"],
            sha256_hex(b"Review diff\n+1")
        );
        assert_eq!(
            done["_meta"]["canicode"]["observedTarget"]["providerInstanceId"],
            "ohmypi"
        );
    }
}
