//! Bounded native product calls. Output is never copied into public errors:
//! Computer may print authentication material during diagnostics.
use crate::{Error, Result, config::Config, process, version};
use k_carrier::{
    error::invalid,
    state::Evidence,
    storage::{ensure_dir, sync_dir, write_json},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ffi::OsString, fs, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::{Instant, sleep, timeout, timeout_at},
};

const OUTPUT_LIMIT: usize = 1024 * 1024;
const DIAGNOSTIC_STDERR_LIMIT: usize = 2048;

pub struct CommandResult {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<i32>,
    /// How the process ended, in std's words without the colon: `exit status
    /// 1`, `exit code 0xc0000005` (Windows), `signal 9 (SIGKILL)`. The
    /// Computer's trace redaction reads `signal: 9` as a signature's value.
    pub ended: String,
    pub pid: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LifecycleFailure {
    pub kind: String,
    pub argv: Vec<String>,
    pub exit_code: Option<i32>,
    pub stderr_tail: String,
    pub stderr_truncated: bool,
}

#[derive(Clone, Debug)]
pub struct LifecycleResult {
    pub success: bool,
    pub failure: Option<LifecycleFailure>,
}

fn credential_marker(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    [
        "authorization",
        "bearer",
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "api key",
        "api-key",
        "apikey",
        "access_key",
        "access key",
        "access-key",
        "client_secret",
        "client secret",
        "client-secret",
        "cookie",
        "database_url",
        "database-url",
    ]
    .iter()
    .any(|marker| value.contains(marker))
}

fn contains_url_userinfo(value: &str) -> bool {
    let mut remainder = value;
    while let Some(index) = remainder.find("://") {
        let after_scheme = &remainder[index + 3..];
        let authority = after_scheme
            .split(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#'))
            .next()
            .unwrap_or_default();
        // A URL authority may carry either `user:password@host` or a token as
        // the username (`token@host`). Git commonly echoes both forms when a
        // remote operation fails, so neither is safe diagnostic text.
        if authority.rfind('@').is_some_and(|at| at > 0) {
            return true;
        }
        remainder = after_scheme;
    }
    false
}

fn redact_opaque_word(word: &str) -> String {
    let opaque = word.len() >= 24
        && !word.contains('/')
        && !word.contains('\\')
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c));
    if opaque {
        "<redacted>".into()
    } else {
        word.into()
    }
}

pub(crate) fn diagnostic_stderr(bytes: &[u8]) -> (String, bool) {
    let original_truncated = bytes.len() > DIAGNOSTIC_STDERR_LIMIT;
    let mut redacted = Vec::new();
    let mut redact_next_nonempty_line = false;
    for line in String::from_utf8_lossy(bytes).lines() {
        let normalized = line
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>();
        let trimmed = normalized.trim();
        let redact_from_previous_line = redact_next_nonempty_line && !trimmed.is_empty();
        if redact_from_previous_line {
            redact_next_nonempty_line = false;
        }
        let credential_line = credential_marker(&normalized);
        if credential_line && matches!(trimmed.chars().last(), Some(':' | '=')) {
            // Pretty-printed configuration and JSON may put the value on the
            // next line. Carry the redaction across blank lines to the next
            // non-empty line, but no farther.
            redact_next_nonempty_line = true;
        }
        // A diagnostic does not need partial fidelity on a credential-bearing
        // line. Redacting the entire line avoids delimiter, quoting, multi-word
        // header, cookie-list, and URL-userinfo variants leaking short values.
        if redact_from_previous_line || credential_line || contains_url_userinfo(&normalized) {
            redacted.push("<redacted>".into());
            continue;
        }
        for word in normalized.split_whitespace() {
            redacted.push(redact_opaque_word(word));
        }
    }
    let redacted = redacted.join(" ");
    if redacted.len() <= DIAGNOSTIC_STDERR_LIMIT {
        return (redacted, original_truncated);
    }
    let mut start = redacted.len() - DIAGNOSTIC_STDERR_LIMIT;
    while !redacted.is_char_boundary(start) {
        start += 1;
    }
    (redacted[start..].into(), true)
}

async fn bounded_read(mut stream: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(bytes);
        }
        if bytes.len().saturating_add(n) > OUTPUT_LIMIT {
            return Err(std::io::Error::other(
                "product command output exceeded limit",
            ));
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
}

/// The error text of a product command that did not finish within its
/// budget, at the start of every such error (see `timed_out`).
pub const COMMAND_TIMED_OUT: &str = "product command timed out";

/// How long a killed command may take to be observed exiting.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// A `--version` check of a binary that has run on this machine before.
pub const SELF_REPORT_BUDGET: Duration = Duration::from_secs(20);

/// A `--version` check of a file this run has just written: the first
/// execution of a new ~150 MB executable goes through the operating system's
/// malware and signature assessment (macOS Gatekeeper/XProtect, Windows
/// Defender), which on a busy machine took longer than 20 s. Callers must
/// leave room for it in any enclosing deadline (runner.rs, supervisor.rs).
pub const FIRST_RUN_BUDGET: Duration = Duration::from_secs(120);

/// How a product command is bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// A routine command (status, start, stop, `--version` of a binary that
    /// has run here before): the budget starts once the process has started,
    /// as it always has, and a command that outlives its kill may still act
    /// on the installation, so that result is uncertain.
    Routine,
    /// The first run of a file this run has just written, in a temporary
    /// home. Starting it counts against the budget: a first exec can wait in
    /// the kernel for the operating system's scan, and a start that blocked
    /// this task would also block every deadline above it, so a start still
    /// pending at the deadline is abandoned. Every way it runs out of time
    /// is a timeout (`timed_out`), never an uncertain result: it has no
    /// installation of its own to change.
    FirstRun,
}

pub fn timed_out(error: &Error) -> bool {
    matches!(error, Error::Invalid(message) if message.starts_with(COMMAND_TIMED_OUT))
}

pub async fn run(
    binary: &Path,
    args: &[&str],
    environment: &BTreeMap<OsString, OsString>,
    budget: Duration,
) -> Result<CommandResult> {
    run_bounded(binary, args, environment, budget, Policy::Routine).await
}

pub async fn run_bounded(
    binary: &Path,
    args: &[&str],
    environment: &BTreeMap<OsString, OsString>,
    budget: Duration,
    policy: Policy,
) -> Result<CommandResult> {
    run_with(
        command(binary, args, environment),
        Bounds {
            budget,
            policy,
            kill_wait: KILL_WAIT,
            kill: true,
        },
        |mut command| command.spawn(),
    )
    .await
}

fn command(binary: &Path, args: &[&str], environment: &BTreeMap<OsString, OsString>) -> Command {
    let mut command = Command::new(binary);
    command
        .args(args)
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // After `environment`, so nothing passed in can add one back.
    for name in Config::OPERATION_ENV {
        command.env_remove(name);
    }
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW; setup uses the retained console instead.
    command
}

const COULD_NOT_START: &str = "product command could not start";

/// The operating system refused to start the program. Its error number tells
/// an antivirus block (Windows 225) from a policy block (1260) or missing
/// permission (5). Only the number: the system's own text is localized.
fn could_not_start(error: &std::io::Error) -> Error {
    invalid(match error.raw_os_error() {
        Some(code) => format!("{COULD_NOT_START} (os error {code})"),
        None => format!("{COULD_NOT_START} ({:?})", error.kind()),
    })
}

struct Bounds {
    budget: Duration,
    policy: Policy,
    kill_wait: Duration,
    /// Always true outside tests, which use false to reach the branch of a
    /// process that does not exit after its kill.
    kill: bool,
}

async fn run_with(
    command: Command,
    bounds: Bounds,
    spawn: impl FnOnce(Command) -> std::io::Result<tokio::process::Child> + Send + 'static,
) -> Result<CommandResult> {
    let budget = bounds.budget.as_secs();
    let timeout_error =
        |detail: &str| invalid(format!("{COMMAND_TIMED_OUT} after {budget} s{detail}"));
    let (mut child, deadline) = match bounds.policy {
        Policy::Routine => {
            let child = spawn(command).map_err(|error| could_not_start(&error))?;
            (child, Instant::now() + bounds.budget)
        }
        Policy::FirstRun => {
            let deadline = Instant::now() + bounds.budget;
            // Abandoned at the deadline: if the start completes later, its
            // child is dropped with the task's output and killed
            // (`kill_on_drop`) before it can run for long.
            let spawned = tokio::task::spawn_blocking(move || spawn(command));
            match timeout_at(deadline, spawned).await {
                Ok(Ok(Ok(child))) => (child, deadline),
                Ok(Ok(Err(error))) => return Err(could_not_start(&error)),
                Ok(Err(_)) => return Err(invalid(COULD_NOT_START)),
                Err(_) => return Err(timeout_error("; its start had not returned")),
            }
        }
    };
    let pid = child
        .id()
        .ok_or_else(|| invalid("product command has no process identity"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| invalid("product stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| invalid("product stderr unavailable"))?;
    let result = timeout_at(deadline, async {
        tokio::try_join!(child.wait(), bounded_read(stdout), bounded_read(stderr))
    })
    .await;
    let failure = match result {
        Ok(Ok((status, stdout, stderr))) => {
            return Ok(CommandResult {
                success: status.success(),
                stdout,
                stderr,
                exit_code: status.code(),
                ended: status.to_string().replace(": ", " "),
                pid,
            });
        }
        Ok(Err(_)) => "product command output could not be read",
        Err(_) => COMMAND_TIMED_OUT,
    };
    // Wait, bounded, for the killed process before returning. The K host
    // fence also accounts for controllers after a worker crash.
    if bounds.kill {
        let _ = child.start_kill();
    }
    let exited = matches!(timeout(bounds.kill_wait, child.wait()).await, Ok(Ok(_)));
    let timed_out = failure == COMMAND_TIMED_OUT;
    match (exited, bounds.policy) {
        (true, _) if timed_out => Err(timeout_error("")),
        (true, _) => Err(invalid(failure)),
        (false, Policy::Routine) => Err(Error::Uncertain(
            "product command could not be reaped".into(),
        )),
        // A first run never turns uncertain. Its process is left to its kill
        // (on Windows its temporary home cannot be removed while it runs;
        // the directory is left behind, best effort).
        (false, Policy::FirstRun) => {
            let lingering = format!(
                "; it had not exited {} s after it was killed",
                bounds.kill_wait.as_secs()
            );
            Err(if timed_out {
                timeout_error(&lingering)
            } else {
                invalid(format!("{failure}{lingering}"))
            })
        }
    }
}

/// `--version` of a binary that has run here before, in a temporary home.
pub async fn self_report(binary: &Path, cfg: &Config) -> Result<Evidence> {
    report_version(binary, cfg, SELF_REPORT_BUDGET, Policy::Routine).await
}

/// `--version` of a file this run has just written: a downloaded candidate
/// before anything is stopped, or the program a fresh install or repair has
/// just published (FIRST_RUN_BUDGET, Policy::FirstRun). In its temporary
/// home it has nothing to change, so a run that outlives its budget and then
/// its kill is a timeout, not an uncertain effect; what the caller had
/// already changed before the check is the caller's to report.
pub async fn first_run_report(binary: &Path, cfg: &Config) -> Result<Evidence> {
    report_version(binary, cfg, FIRST_RUN_BUDGET, Policy::FirstRun).await
}

async fn report_version(
    binary: &Path,
    cfg: &Config,
    budget: Duration,
    policy: Policy,
) -> Result<Evidence> {
    let home = tempfile::Builder::new()
        .prefix("raft-installer-probe-")
        .tempdir()?;
    let mut environment = cfg.environment();
    environment.insert("RAFT_HOME".into(), home.path().as_os_str().to_owned());
    environment.insert("SLOCK_HOME".into(), home.path().as_os_str().to_owned());
    let result = run_bounded(binary, &["--version"], &environment, budget, policy).await?;
    if !result.success {
        return Err(invalid(format!(
            "product self-report failed ({})",
            result.ended
        )));
    }
    let output =
        std::str::from_utf8(&result.stdout).map_err(|_| invalid("invalid product self-report"))?;
    let reported = output
        .split_whitespace()
        .next()
        .ok_or_else(|| invalid("empty product self-report"))?;
    Ok(Evidence {
        version: version::normalize(reported)?,
        pid: result.pid,
        start_id: format!("cold-{}-{}", result.pid, uuid::Uuid::new_v4()),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireAttestation {
    service_pid: u32,
    computer_version: String,
    service_generation: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireStatus {
    attestation: Option<WireAttestation>,
    next_step: Option<String>,
}

pub struct Status {
    /// Product evidence; the host must additionally verify OS process identity.
    pub evidence: Option<Evidence>,
    pub next_step: Option<String>,
}

pub async fn status(cfg: &Config) -> Result<Status> {
    let result = run(
        &cfg.binary,
        &["status", "--json"],
        &cfg.environment(),
        Duration::from_secs(30),
    )
    .await?;
    if !result.success {
        return Err(invalid("product status unavailable"));
    }
    let status: WireStatus =
        serde_json::from_slice(&result.stdout).map_err(|_| invalid("product status invalid"))?;
    let evidence = match status.attestation {
        Some(a) => {
            if a.service_pid <= 1
                || a.service_pid == std::process::id()
                || a.computer_version.is_empty()
                || a.computer_version.len() > 256
                || a.service_generation.trim().is_empty()
                || a.service_generation.len() > 256
            {
                return Err(invalid("product attestation invalid"));
            }
            Some(Evidence {
                version: version::normalize(&a.computer_version)?,
                pid: a.service_pid,
                start_id: a.service_generation,
            })
        }
        None => None,
    };
    // Keep the product's actionable hint, but never pass terminal control bytes
    // or unbounded output into the installer's one-line result.
    let next_step = status
        .next_step
        .filter(|v| !v.trim().is_empty() && v.len() <= 512 && !v.chars().any(char::is_control));
    Ok(Status {
        evidence,
        next_step,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandRecord {
    format_version: u32,
    id: String,
    action: String,
    helper: process::Identity,
    completed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LifecycleRequest {
    protocol_version: u32,
    id: String,
    action: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LifecycleResponse {
    protocol_version: u32,
    completed: bool,
    success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<LifecycleFailure>,
}

fn command_path(cfg: &Config, id: &str) -> Result<std::path::PathBuf> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Err(invalid("invalid lifecycle command identity"));
    }
    Ok(cfg
        .installer_dir
        .join("commands")
        .join(format!("{id}.json")))
}

/// A helper waits for stdin authorization. Its OS identity is durable before
/// it may invoke Computer, and it survives the calling host controller. That
/// closes the late-effect window when K kills a timed-out controller while a
/// product `start` or `stop` is still in flight.
/// Set on the installer's own `raft-computer start`/`stop` (the product
/// helper). Shared contract (slock docs/contracts/computer-os-manager-retirement.md):
/// a stop carrying it is the installer's, so slock keeps the installer's
/// `supervisor-disabled-by-run.json` marker; only a user's or Raft Desktop's
/// stop settles it.
pub const INSTALLER_LIFECYCLE_ENV: &str = "RAFT_COMPUTER_INSTALLER_LIFECYCLE";

fn product_lifecycle_environment(
    cfg: &Config,
) -> std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> {
    let mut environment = cfg.environment();
    environment.insert(INSTALLER_LIFECYCLE_ENV.into(), "1".into());
    environment
}

pub async fn lifecycle(cfg: &Config, action: &str) -> Result<LifecycleResult> {
    if !["start", "stop"].contains(&action) {
        return Err(invalid("invalid product lifecycle action"));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let path = command_path(cfg, &id)?;
    ensure_dir(
        path.parent()
            .ok_or_else(|| invalid("command directory missing"))?,
    )?;
    let mut helper_command = Command::new(std::env::current_exe()?);
    helper_command.envs(cfg.environment());
    for name in Config::OPERATION_ENV {
        helper_command.env_remove(name);
    }
    let mut child = helper_command
        .arg("--product-command")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| invalid("product helper has no pid"))?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| invalid("product helper input missing"))?;
    let output = child
        .stdout
        .take()
        .ok_or_else(|| invalid("product helper output missing"))?;
    let helper =
        process::observe(pid)?.ok_or_else(|| invalid("product helper identity missing"))?;
    write_json(
        &path,
        &CommandRecord {
            format_version: 1,
            id: id.clone(),
            action: action.into(),
            helper,
            completed: false,
        },
    )?;
    let request = LifecycleRequest {
        protocol_version: 1,
        id,
        action: action.into(),
    };
    input.write_all(&serde_json::to_vec(&request)?).await?;
    input.shutdown().await?;
    drop(input);
    let result = timeout(Duration::from_secs(55), async {
        tokio::try_join!(child.wait(), bounded_read(output))
    })
    .await;
    let (status, bytes) = match result {
        Ok(Ok(value)) => value,
        _ => {
            return Err(Error::Uncertain(
                "product lifecycle command has not settled".into(),
            ));
        }
    };
    let response: LifecycleResponse = serde_json::from_slice(&bytes).map_err(|_| {
        Error::Uncertain(format!(
            "product lifecycle response is unreadable ({})",
            status.to_string().replace(": ", " ")
        ))
    })?;
    if !status.success() || response.protocol_version != 1 || !response.completed {
        return Err(Error::Uncertain(
            "product lifecycle command has not settled".into(),
        ));
    }
    let valid_failure = response.failure.as_ref().is_some_and(|failure| {
        !response.success
            && ["nonzero-exit", "command-error"].contains(&failure.kind.as_str())
            && failure.argv == [action]
            && failure.stderr_tail.len() <= DIAGNOSTIC_STDERR_LIMIT
            && !failure.stderr_tail.chars().any(char::is_control)
    });
    if response.success != response.failure.is_none()
        || (response.failure.is_some() && !valid_failure)
    {
        return Err(Error::Uncertain(
            "product lifecycle diagnostic is invalid".into(),
        ));
    }
    let record: CommandRecord = serde_json::from_slice(&fs::read(&path)?)?;
    if !record.completed {
        return Err(Error::Uncertain(
            "product lifecycle completion was not saved".into(),
        ));
    }
    fs::remove_file(&path)?;
    sync_dir(
        path.parent()
            .ok_or_else(|| invalid("command directory missing"))?,
    )?;
    Ok(LifecycleResult {
        success: response.success,
        failure: response.failure,
    })
}

pub async fn serve_lifecycle(cfg: &Config) -> Result<u8> {
    k_carrier::host::isolate_standard_handles()?;
    let mut bytes = Vec::new();
    timeout(
        Duration::from_secs(30),
        tokio::io::stdin().take(16385).read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| invalid("product helper input timeout"))??;
    if bytes.len() > 16384 {
        return Err(invalid("product helper input too large"));
    }
    let request: LifecycleRequest = serde_json::from_slice(&bytes)?;
    if request.protocol_version != 1 || !["start", "stop"].contains(&request.action.as_str()) {
        return Err(invalid("invalid product helper request"));
    }
    let path = command_path(cfg, &request.id)?;
    let mut record: CommandRecord = serde_json::from_slice(&fs::read(&path)?)?;
    if record.format_version != 1
        || record.id != request.id
        || record.action != request.action
        || record.helper.pid != std::process::id()
        || record.completed
        || !process::matches(&record.helper)?
    {
        return Err(invalid("product helper authorization mismatch"));
    }
    let result = run(
        &cfg.binary,
        &[&request.action],
        &product_lifecycle_environment(cfg),
        Duration::from_secs(45),
    )
    .await;
    let completed = !result.as_ref().is_err_and(|e| e.is_uncertain());
    let (success, failure) = match result {
        Ok(result) if result.success => (true, None),
        Ok(result) => {
            let (stderr_tail, stderr_truncated) = diagnostic_stderr(&result.stderr);
            (
                false,
                Some(LifecycleFailure {
                    kind: "nonzero-exit".into(),
                    argv: vec![request.action.clone()],
                    exit_code: result.exit_code,
                    stderr_tail,
                    stderr_truncated,
                }),
            )
        }
        Err(error) if error.is_uncertain() => (false, None),
        Err(_) => (
            false,
            Some(LifecycleFailure {
                kind: "command-error".into(),
                argv: vec![request.action.clone()],
                exit_code: None,
                stderr_tail: String::new(),
                stderr_truncated: false,
            }),
        ),
    };
    if completed {
        record.completed = true;
        write_json(&path, &record)?;
    }
    let mut bytes = serde_json::to_vec(&LifecycleResponse {
        protocol_version: 1,
        completed,
        success,
        failure,
    })?;
    bytes.push(b'\n');
    let mut output = tokio::io::stdout();
    output.write_all(&bytes).await?;
    output.flush().await?;
    Ok(if completed { 0 } else { 3 })
}

pub async fn fence(cfg: &Config) -> Result<()> {
    let directory = cfg.installer_dir.join("commands");
    ensure_dir(&directory)?;
    let deadline = Instant::now() + Duration::from_secs(110);
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() {
            return Err(Error::Uncertain("invalid product command record".into()));
        }
        let record: CommandRecord = serde_json::from_slice(&fs::read(&path)?)?;
        if record.format_version != 1
            || command_path(cfg, &record.id)? != path
            || !["start", "stop"].contains(&record.action.as_str())
        {
            return Err(Error::Uncertain("invalid product command record".into()));
        }
        while process::matches(&record.helper)? {
            if Instant::now() >= deadline {
                return Err(Error::Uncertain("product lifecycle fence timed out".into()));
            }
            sleep(Duration::from_millis(100)).await;
        }
        let latest: CommandRecord = serde_json::from_slice(&fs::read(&path)?)?;
        if latest.id != record.id || latest.helper != record.helper || !latest.completed {
            // A crashed helper cannot prove that its child finished. Retain the
            // evidence for explicit repair; never declare a late effect fenced.
            return Err(Error::Uncertain(
                "product lifecycle helper exited without durable completion".into(),
            ));
        }
        fs::remove_file(path)?;
    }
    sync_dir(&directory)
}

/// Explicit repair first waits for every still-live helper. A helper that died
/// without completion is not accepted by ordinary recovery; repair may stop all
/// identified product processes and preserve those records in quarantine.
pub async fn wait_for_repair(cfg: &Config) -> Result<bool> {
    let directory = cfg.installer_dir.join("commands");
    ensure_dir(&directory)?;
    let deadline = Instant::now() + Duration::from_secs(110);
    let mut abandoned = false;
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .and_then(|name| name.strip_prefix(".k-write-"))
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        {
            continue; // Uncommitted durable-write staging is preserved below.
        }
        let record: CommandRecord = serde_json::from_slice(&fs::read(entry.path())?)?;
        if record.format_version != 1
            || command_path(cfg, &record.id)? != entry.path()
            || !["start", "stop"].contains(&record.action.as_str())
        {
            return Err(Error::Uncertain(
                "unreadable product command lifetime".into(),
            ));
        }
        while process::matches(&record.helper)? {
            if Instant::now() >= deadline {
                return Err(Error::Uncertain(
                    "product helper still active during repair".into(),
                ));
            }
            sleep(Duration::from_millis(100)).await;
        }
        let latest: CommandRecord = serde_json::from_slice(&fs::read(entry.path())?)?;
        if latest.helper != record.helper || latest.id != record.id {
            return Err(Error::Uncertain(
                "product command identity changed during repair".into(),
            ));
        }
        abandoned |= !latest.completed;
    }
    Ok(abandoned)
}

pub async fn preserve_commands_after_stop(
    cfg: &Config,
    id: &str,
) -> Result<Option<std::path::PathBuf>> {
    wait_for_repair(cfg).await?;
    crate::host::require_no_product(
        cfg,
        "product remains active while preserving command records",
    )?;
    quarantine_commands(cfg, id)
}

/// Settles the product command of a helper that ended without its completion
/// record, so ordinary recovery can go on; None when there is none. The
/// record alone cannot say whether the command it started is over, so the
/// command itself is ended: every controller and helper has exited (nothing
/// can start another), then every `start` or `stop` of this installation is
/// terminated and proven gone. The service is left to the recovery, which
/// stops it as usual. A product process whose command cannot be read could be
/// either, so the record stays and the result is uncertain, as before.
pub async fn settle_lost_commands(cfg: &Config, id: &str) -> Result<Option<std::path::PathBuf>> {
    crate::host::fence_controllers(cfg).await?;
    if !wait_for_repair(cfg).await? {
        return Ok(None);
    }
    let mut lost = Vec::new();
    for process in crate::host::installed_product_processes(cfg)? {
        match process::command_word(&process).as_str() {
            "start" | "stop" => lost.push(process),
            process::UNREADABLE_COMMAND if !process::is_gone(&process) => {
                return Err(Error::Uncertain(
                    "a product process may be an unfinished lifecycle command".into(),
                ));
            }
            _ => {}
        }
    }
    process::terminate(&lost).await?;
    quarantine_commands(cfg, id)
}

/// Keeps the command records as evidence, out of the way of `fence`.
fn quarantine_commands(cfg: &Config, id: &str) -> Result<Option<std::path::PathBuf>> {
    let directory = cfg.installer_dir.join("commands");
    if fs::read_dir(&directory)?.next().is_none() {
        return Ok(None);
    }
    let parent = cfg.installer_dir.join("quarantine");
    ensure_dir(&parent)?;
    let destination = parent.join(format!(
        "commands-{}-{}",
        k_carrier::artifact::sha256(id.as_bytes()),
        uuid::Uuid::new_v4()
    ));
    fs::rename(&directory, &destination)?;
    sync_dir(&cfg.installer_dir)?;
    sync_dir(&parent)?;
    Ok(Some(destination))
}

#[cfg(test)]
mod installer_lifecycle_env_tests {
    use super::*;

    #[test]
    fn the_product_helper_marks_its_lifecycle_commands_as_the_installers() {
        let cfg = Config::load().unwrap();
        let environment = product_lifecycle_environment(&cfg);
        assert_eq!(
            environment.get(std::ffi::OsStr::new(INSTALLER_LIFECYCLE_ENV)),
            Some(&std::ffi::OsString::from("1"))
        );
        assert!(environment.contains_key(std::ffi::OsStr::new("RAFT_HOME")));
        assert!(
            !cfg.environment()
                .contains_key(std::ffi::OsStr::new(INSTALLER_LIFECYCLE_ENV)),
            "only the product helper carries it"
        );
    }
}

#[cfg(all(test, unix))]
mod bounded_run_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) fn script(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("product");
        // Written by a child: were it this process, a parallel test's fork could
        // briefly inherit the writable handle, and the script's start would be
        // refused with ETXTBSY.
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", "printf '%s' \"$2\" > \"$1\"", "sh"])
            .arg(&path)
            .arg(format!("#!/bin/sh\n{body}\n"))
            .status()
            .unwrap();
        assert!(written.success());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn bounds(budget: Duration, policy: Policy) -> Bounds {
        Bounds {
            budget,
            policy,
            kill_wait: KILL_WAIT,
            kill: true,
        }
    }

    #[tokio::test]
    async fn a_command_past_its_budget_is_killed_and_reported_as_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let product = script(dir.path(), "sleep 30");
        for policy in [Policy::Routine, Policy::FirstRun] {
            let started = std::time::Instant::now();
            let error = run_bounded(
                &product,
                &["--version"],
                &BTreeMap::new(),
                Duration::from_millis(300),
                policy,
            )
            .await
            .err()
            .unwrap();
            assert!(timed_out(&error), "{error}");
            assert!(!error.is_uncertain());
            // Killed, not waited out.
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }

    #[tokio::test]
    async fn a_command_within_its_budget_reports_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let product = script(dir.path(), "echo 1.25.3");
        let result = run_bounded(
            &product,
            &["--version"],
            &BTreeMap::new(),
            Duration::from_secs(20),
            Policy::FirstRun,
        )
        .await
        .unwrap();
        assert!(result.success);
        assert_eq!(result.stdout, b"1.25.3\n");
    }

    /// A first run's start that does not return (an exec waiting for the
    /// operating system's scan) is abandoned at the deadline.
    #[tokio::test]
    async fn a_first_run_start_that_does_not_return_is_abandoned_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let product = script(dir.path(), "echo 1.25.3");
        let started = std::time::Instant::now();
        let error = run_with(
            command(&product, &["--version"], &BTreeMap::new()),
            bounds(Duration::from_millis(300), Policy::FirstRun),
            |mut command| {
                std::thread::sleep(Duration::from_secs(3));
                command.spawn()
            },
        )
        .await
        .err()
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert!(timed_out(&error), "{error}");
        assert!(
            error.to_string().ends_with("its start had not returned"),
            "{error}"
        );
    }

    /// What the system said when the program did not start, or how it ended,
    /// reaches the candidate check's diagnostic (#proj-raft-computer:#261).
    #[tokio::test]
    async fn a_failed_first_run_says_why() {
        for policy in [Policy::FirstRun, Policy::Routine] {
            for (refusal, said) in [
                (std::io::Error::from_raw_os_error(225), "os error 225"),
                (std::io::ErrorKind::NotFound.into(), "NotFound"),
            ] {
                let error = run_with(
                    Command::new("unused"),
                    bounds(Duration::from_secs(20), policy),
                    |_| Err(refusal),
                )
                .await
                .err()
                .unwrap();
                assert_eq!(
                    error.to_string(),
                    format!("product command could not start ({said})")
                );
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load().unwrap();
        for (body, ended) in [
            ("exit 7", "exit status 7"),
            ("kill -9 $$", "signal 9 (SIGKILL)"),
        ] {
            let product = script(dir.path(), body);
            let error = crate::artifact::self_check(
                &product,
                &cfg,
                "1.25.3",
                &crate::report::PhaseLog::default(),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                error.starts_with(&format!(
                    "CANDIDATE_CHECK_FAILED: product self-report failed ({ended}"
                )),
                "{error}"
            );
        }
    }

    /// A routine command's start is outside its budget, as before: a slow
    /// start (a rescan of the installed binary) still lets it answer.
    #[tokio::test]
    async fn a_routine_start_does_not_count_against_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let product = script(dir.path(), "echo 1.25.3");
        let result = run_with(
            command(&product, &["--version"], &BTreeMap::new()),
            bounds(Duration::from_millis(500), Policy::Routine),
            |mut command| {
                std::thread::sleep(Duration::from_secs(1));
                command.spawn()
            },
        )
        .await
        .unwrap();
        assert_eq!(result.stdout, b"1.25.3\n");
    }

    /// A process still alive after its kill: a first run reports the
    /// timeout and says so; a routine command stays uncertain.
    #[tokio::test]
    async fn a_process_that_outlives_its_kill() {
        let dir = tempfile::tempdir().unwrap();
        let product = script(dir.path(), "sleep 30");
        for policy in [Policy::FirstRun, Policy::Routine] {
            let error = run_with(
                command(&product, &["--version"], &BTreeMap::new()),
                Bounds {
                    budget: Duration::from_millis(200),
                    policy,
                    kill_wait: Duration::from_millis(200),
                    // Not killed here, so it is still running at the wait.
                    kill: false,
                },
                |mut command| command.spawn(),
            )
            .await
            .err()
            .unwrap();
            match policy {
                Policy::FirstRun => {
                    assert!(timed_out(&error), "{error}");
                    assert!(error.to_string().contains("it had not exited"), "{error}");
                }
                Policy::Routine => assert!(error.is_uncertain(), "{error}"),
            }
        }
    }

    /// A first run whose output cannot be read and which outlives its kill
    /// is not uncertain either.
    #[tokio::test]
    async fn a_first_run_with_unreadable_output_never_turns_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        // More than the 1 MiB output limit, then stay alive.
        let product = script(dir.path(), "head -c 2000000 /dev/zero; sleep 30");
        let error = run_with(
            command(&product, &["--version"], &BTreeMap::new()),
            Bounds {
                budget: Duration::from_secs(20),
                policy: Policy::FirstRun,
                kill_wait: Duration::from_millis(200),
                kill: false,
            },
            |mut command| command.spawn(),
        )
        .await
        .err()
        .unwrap();
        assert!(!error.is_uncertain(), "{error}");
        assert!(
            error.to_string().contains("output could not be read"),
            "{error}"
        );
    }

    /// The first-run budget is what the checks use: a binary that takes 21 s
    /// to answer fails the routine check and passes the first-run one, the
    /// candidate check and the check of a published program.
    #[tokio::test]
    async fn first_run_checks_wait_past_the_routine_budget() {
        assert_eq!(SELF_REPORT_BUDGET, Duration::from_secs(20));
        assert_eq!(FIRST_RUN_BUDGET, Duration::from_secs(120));
        let dir = tempfile::tempdir().unwrap();
        let product = script(dir.path(), "sleep 21; echo 1.25.3");
        let mut cfg = Config::load().unwrap();
        cfg.binary = product.clone();
        let phases = crate::report::PhaseLog::default();
        let (routine, first, candidate, published) = tokio::join!(
            self_report(&product, &cfg),
            first_run_report(&product, &cfg),
            crate::artifact::self_check(&product, &cfg, "1.25.3", &phases),
            crate::operation::published_report(&cfg),
        );
        assert!(timed_out(&routine.err().unwrap()));
        assert_eq!(first.unwrap().version, "1.25.3");
        candidate.unwrap();
        assert_eq!(published.unwrap().version, "1.25.3");
        assert!(phases.total("candidate_check") >= Duration::from_secs(21));
    }

    #[test]
    fn only_a_timeout_reads_as_one() {
        assert!(timed_out(&invalid(format!(
            "{COMMAND_TIMED_OUT} after 120 s; it had not exited 5 s after it was killed"
        ))));
        assert!(!timed_out(&invalid("product self-report failed")));
        assert!(!timed_out(&Error::Uncertain(COMMAND_TIMED_OUT.into())));
    }
}
