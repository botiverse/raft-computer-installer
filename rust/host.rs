//! Product lifecycle controller, launched separately by K's CommandHost.
//! The durable mode belongs to one operation and is never inferred anew during
//! recovery. Running images live at the installed path, outside K's slots.
use crate::{Error, Result, artifact, computer, config::Config, process, version};
use k_carrier::{
    error::invalid,
    state::{Evidence, OperationRead, Slot},
    storage::{FileStore, ensure_dir, now_ms, sync_dir, write_durable, write_json},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, sleep, sleep_until, timeout},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProductState {
    pub format_version: u32,
    pub operation_id: String,
    pub target_version: String,
    pub from_version: String,
    pub running: bool,
    pub setup_known: bool,
    pub next_step: Option<String>,
    pub initial_processes: Vec<process::Identity>,
    pub forced_stops: Vec<u32>,
    pub last_start: Option<Start>,
    #[serde(default)]
    pub waiting_caller: Option<process::Identity>,
    /// The systemd unit running the service when the operation began; the
    /// product is then stopped and started through `systemctl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_unit: Option<crate::systemd::ServiceUnit>,
    /// The supervisor Raft Desktop registered for this home when the
    /// operation began (host_supervisor.rs); it then stops and starts the
    /// product, ahead of any systemd unit found at runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_supervisor: Option<crate::host_supervisor::HostSupervisor>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Start {
    pub slot: Slot,
    pub version: String,
    pub succeeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_diagnostic: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartDiagnostic {
    format_version: u32,
    operation_id: String,
    slot: Slot,
    version: String,
    action: String,
    argv: Vec<String>,
    failure: String,
    exit_code: Option<i32>,
    stderr_tail: String,
    stderr_truncated: bool,
    recorded_at_ms: u64,
}

struct ProductStartError {
    error: Error,
    failure: computer::LifecycleFailure,
}

const START_DIAGNOSTIC_LIMIT: usize = 16;

pub struct Answer {
    pub running: bool,
    pub setup_known: bool,
    pub next_step: Option<String>,
    pub processes: Vec<process::Identity>,
}

pub async fn bind_recovery_caller(cfg: &Config, operation_id: &str) -> Result<()> {
    // The normal recovery path diagnoses missing/corrupt transaction state.
    let Ok(mut record) = read(cfg) else {
        return Ok(());
    };
    if record.operation_id != operation_id {
        return Ok(());
    }
    // execute() already holds the installer gate: a live CLI is not another
    // active installer. A predecessor's orphaned waiter may be terminated;
    // only this invocation's waiting caller must survive. Reuse OS-attested
    // termination, never a persisted PID alone, including after image rename.
    if let Some(previous) = &record.waiting_caller
        && !cfg
            .waiting_caller
            .as_ref()
            .is_some_and(|caller| process::same_instance(previous, caller))
        && let Some(live) = process::observe(previous.pid)?
        && process::same_instance(previous, &live)
    {
        process::terminate(&[live]).await?;
    }
    // Preserve the original running/stopped intent. The old waiter is not a
    // service to restart. A standalone recovery has no replacement caller.
    record.waiting_caller = cfg.waiting_caller.clone();
    save(cfg, &record)
}

/// Executables an existing product process may run from. Besides the installed
/// binary, a legacy two-layer installation keeps a launcher at the binary path
/// that execs into K's slot artifact, so its live processes run from the slot.
/// Post-install proof (`live_evidence`) still requires the installed binary.
pub fn product_executables(cfg: &Config) -> [PathBuf; 3] {
    let store = FileStore::new(&cfg.k_state);
    [
        cfg.binary.clone(),
        store.artifact(Slot::Stable),
        store.artifact(Slot::Experiment),
    ]
}

/// Several state homes (`RAFT_HOME`) can run one installed binary, but each
/// has its own K state and service. A process on the shared binary whose
/// environment names another home is that home's Computer, not this
/// installation's: stopping it for this upgrade would leave it down, and it
/// keeps running its old image after publication. Slot artifacts live under
/// this home's K state, and a process whose home cannot be read counts as
/// this one.
fn of_this_state_home(cfg: &Config, identity: &process::Identity) -> Result<bool> {
    if !process::same_path(&identity.executable, &cfg.binary) {
        return Ok(true);
    }
    let Some(environment) = process::environment(identity)? else {
        return Ok(true);
    };
    Ok(crate::config::state_home_of(&environment)
        .is_none_or(|home| process::same_path(&home, &cfg.state_home)))
}

/// This installation's running product: every OS-identified instance of a
/// product executable, except the waiting caller, another state home's
/// Computer, and a client invocation (`process::CLIENT_ENTRIES`: an agent's
/// `raft` command, or Raft Desktop reading the status). A client is
/// short-lived and not the service: counting it could fail an upgrade as
/// "product service restarted while stopping" or "product became active
/// before publication" whenever one ran at that moment.
pub fn installed_product_processes(cfg: &Config) -> Result<Vec<process::Identity>> {
    let caller = cfg.waiting_caller.as_ref();
    let mut processes = Vec::new();
    for executable in product_executables(cfg) {
        for identity in process::installed(&executable)? {
            if !caller.is_some_and(|c| process::same_instance(c, &identity))
                && !processes.contains(&identity)
                && of_this_state_home(cfg, &identity)?
                && !process::is_client_invocation(&identity)
                // Last: a client that exited meanwhile could not be recognised.
                && !process::is_gone(&identity)
            {
                processes.push(identity);
            }
        }
    }
    processes.sort_by_key(|p| p.pid);
    Ok(processes)
}

/// Refuses to go on while the product runs. The error is `what` and the
/// command each process runs, so a report tells the service from a command
/// somebody ran at that moment.
pub fn require_no_product(cfg: &Config, what: &str) -> Result<()> {
    let processes = installed_product_processes(cfg)?;
    if processes.is_empty() {
        return Ok(());
    }
    let mut commands: Vec<_> = processes.iter().map(process::command_word).collect();
    commands.sort();
    commands.dedup();
    commands.truncate(3);
    Err(Error::Uncertain(format!(
        "{what} (running: {})",
        commands.join(", ")
    )))
}

/// How far up the process tree to look for this installation's Computer.
const ANCESTOR_LIMIT: usize = 64;

/// This installation's running Computer, when it is an ancestor of `caller`
/// (the waiting CLI). That is a local command started from inside the
/// Computer, for example by one of its agents: stopping the service stops
/// everything the Computer started, this installer included, so the upgrade
/// would die halfway and leave the service down.
pub fn product_ancestor(
    cfg: &Config,
    caller: &process::Identity,
) -> Result<Option<process::Identity>> {
    let products = installed_product_processes(cfg)?;
    if products.is_empty() {
        return Ok(None);
    }
    ancestor_among(&products, caller, process::parent_of, process::observe)
}

/// The walk behind `product_ancestor`, over injectable process queries.
///
/// Windows records a parent PID once, at creation, and never updates it: when
/// that parent exits, its PID can be reused by any later process, the
/// Computer's service included. A "parent" created after its child is such a
/// reuse, not the child's parent, so the real ancestry ends there. This made a
/// CI upgrade run as an ordinary child of the test harness be refused as
/// started from inside the Computer (#proj-raft-computer:#49). Unix reparents
/// orphans to an older process, so the rule never cuts a real ancestry there.
/// When either creation time is unknown the link is followed, as before.
fn ancestor_among<P, O>(
    products: &[process::Identity],
    caller: &process::Identity,
    mut parent_of: P,
    mut observe: O,
) -> Result<Option<process::Identity>>
where
    P: FnMut(u32) -> Result<Option<u32>>,
    O: FnMut(u32) -> Result<Option<process::Identity>>,
{
    let mut child = Some(caller.clone());
    let mut pid = caller.pid;
    let mut seen = vec![pid];
    for _ in 0..ANCESTOR_LIMIT {
        let Some(parent) = parent_of(pid)? else {
            return Ok(None);
        };
        if seen.contains(&parent) {
            return Ok(None);
        }
        seen.push(parent);
        // Only for the creation order: an unobservable parent (another user,
        // a protected process) is walked through as before.
        let observed = observe(parent).ok().flatten();
        if let (Some(parent), Some(child)) = (&observed, &child)
            && process::created_after(parent, child) == Some(true)
        {
            return Ok(None);
        }
        if let Some(product) = products.iter().find(|product| product.pid == parent)
            && observe(parent)?.is_some_and(|identity| process::same_instance(&identity, product))
        {
            return Ok(Some(product.clone()));
        }
        child = observed;
        pid = parent;
    }
    Ok(None)
}

/// Attest a status-reported product pid against any executable a product
/// process may run from, preferring the installed binary's diagnostic.
fn attest_product(cfg: &Config, pid: u32) -> Result<process::Identity> {
    let mut first_error = None;
    for executable in product_executables(cfg) {
        match process::attest(pid, &executable) {
            Ok(identity) => return Ok(identity),
            Err(error) if error.is_uncertain() => return Err(error),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error.expect("product_executables is non-empty"))
}

pub async fn answer(cfg: &Config) -> Result<Answer> {
    let status = match computer::status(cfg).await {
        Ok(status) => Some(status),
        Err(error) if error.is_uncertain() => return Err(error),
        Err(_) => None,
    };
    let mut processes = installed_product_processes(cfg)?;
    if let Some(evidence) = status.as_ref().and_then(|s| s.evidence.as_ref()) {
        let identity = attest_product(cfg, evidence.pid)?;
        if !processes.contains(&identity) {
            processes.push(identity);
        }
    }
    Ok(Answer {
        running: !processes.is_empty(),
        setup_known: status.is_some(),
        next_step: status.and_then(|s| s.next_step),
        processes,
    })
}

fn state_path(cfg: &Config) -> PathBuf {
    cfg.installer_dir.join("product-state.json")
}

fn operation(cfg: &Config) -> Result<k_carrier::state::Operation> {
    match FileStore::new(&cfg.k_state).read_operation() {
        OperationRead::Observed { operation } => Ok(operation),
        _ => Err(Error::Uncertain(
            "product state has no readable transaction identity".into(),
        )),
    }
}

pub async fn prepare(
    cfg: &Config,
    path: &std::path::Path,
    release: &k_carrier::artifact::Release,
    phases: &crate::report::PhaseLog,
) -> Result<()> {
    artifact::check_candidate(cfg, path, release, phases).await?;
    let operation = operation(cfg)?;
    if operation.target_version != release.version || operation.outcome.is_some() {
        return Err(invalid("candidate preparation transaction mismatch"));
    }
    // Both sides of a rollback must have locally available, verified sidecars.
    artifact::saved_sidecar(cfg, &operation.from_version)?;
    let answer = answer(cfg).await?;
    let service_unit = crate::systemd::product_unit(cfg).await?;
    let host_supervisor = registered_supervisor(cfg).await?;
    save(
        cfg,
        &ProductState {
            format_version: 1,
            operation_id: operation.id,
            target_version: operation.target_version,
            from_version: operation.from_version,
            running: answer.running,
            setup_known: answer.setup_known,
            next_step: answer.next_step,
            initial_processes: answer.processes,
            forced_stops: vec![],
            last_start: None,
            waiting_caller: cfg.waiting_caller.clone(),
            service_unit,
            host_supervisor,
        },
    )
}

/// The registered supervisor, or None. A registration that is not understood
/// never reads as "none" (operation.rs holds it before K starts; finding one
/// here means it changed mid-operation).
pub async fn registered_supervisor(
    cfg: &Config,
) -> Result<Option<crate::host_supervisor::HostSupervisor>> {
    match crate::host_supervisor::resolve(cfg).await {
        crate::host_supervisor::Registration::Absent => Ok(None),
        crate::host_supervisor::Registration::Registered(supervisor) => Ok(Some(supervisor)),
        crate::host_supervisor::Registration::Unknown(detail) => Err(Error::Uncertain(format!(
            "the service registration is not understood: {detail}"
        ))),
    }
}

pub fn read(cfg: &Config) -> Result<ProductState> {
    let operation = operation(cfg)?;
    let bytes = fs::read(state_path(cfg))
        .map_err(|_| Error::Uncertain("product state is missing or unreadable".into()))?;
    if bytes.len() > 65536 {
        return Err(Error::Uncertain("product state is too large".into()));
    }
    let record: ProductState = serde_json::from_slice(&bytes)
        .map_err(|_| Error::Uncertain("product state is invalid".into()))?;
    if record.format_version != 1
        || record.operation_id != operation.id
        || record.target_version != operation.target_version
        || record.from_version != operation.from_version
    {
        return Err(Error::Uncertain(
            "product state belongs to a different transaction".into(),
        ));
    }
    Ok(record)
}

fn save(cfg: &Config, record: &ProductState) -> Result<()> {
    write_json(&state_path(cfg), record)
}

pub async fn live_evidence(cfg: &Config) -> Result<Evidence> {
    let status = computer::status(cfg).await?;
    let evidence = status
        .evidence
        .ok_or_else(|| invalid("product returned no live attestation"))?;
    process::attest(evidence.pid, &cfg.binary)?;
    Ok(evidence)
}

pub async fn stop_product(
    cfg: &Config,
    unit: Option<&crate::systemd::ServiceUnit>,
    supervisor: Option<&crate::host_supervisor::HostSupervisor>,
) -> Result<Vec<u32>> {
    // The product gets the first opportunity to unregister or stop its service;
    // a supervisor (Raft Desktop's registration, or a systemd unit) is stopped
    // through its manager, disabled first so it does not restart it.
    // The bounded fallback acts only on OS-identified instances of this binary.
    match (supervisor, unit) {
        (Some(supervisor), _) => crate::host_supervisor::stop(cfg, supervisor).await?,
        (None, Some(unit)) => crate::systemd::systemctl(unit, "stop").await?,
        (None, None) => {
            let _ = computer::lifecycle(cfg, "stop").await?;
        }
    }
    settle_stopped(cfg, Duration::from_secs(3)).await
}

/// Passes over the product's processes after its stop command. One pass takes
/// up to 23 s (`grace`, then `process::terminate`), so with the 45 s of the
/// plain stop command two fit in the 120 s runner.rs allows for an action. A
/// service manager may use most of those 120 s itself (systemd's usual stop
/// limit is 90 s); a second pass can then run out of time, which ends as
/// uncertain, as a process still there did before.
const STOP_PASSES: usize = 2;

/// Waits for the product's processes and ends those that stay. A process that
/// appears during a pass, such as a command somebody ran, is taken by the next
/// one: stopping may end every product process. One that keeps coming back is
/// an error that names it.
async fn settle_stopped(cfg: &Config, grace: Duration) -> Result<Vec<u32>> {
    let mut forced = Vec::new();
    for _ in 0..STOP_PASSES {
        let processes = installed_product_processes(cfg)?;
        if processes.is_empty() {
            return Ok(forced);
        }
        let remaining = process::wait_gone(&processes, grace).await?;
        forced.extend(process::terminate(&remaining).await?);
    }
    require_no_product(cfg, "product service restarted while stopping")?;
    Ok(forced)
}

/// Repair, and recovery after a lost product command, use the same controller
/// lifetime fence without asking a new controller to accept an abandoned
/// product-command record as completed.
pub async fn fence_controllers(cfg: &Config) -> Result<()> {
    let directory = cfg.k_state.join("controllers");
    if !k_carrier::storage::exists(&directory)? {
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(110);
    for entry in fs::read_dir(&directory)? {
        // The name says it all, as for K: a controller killed while it wrote
        // its record leaves an empty one.
        let name = entry?.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
            .filter(|pid| *pid > 1)
            .ok_or_else(|| Error::Uncertain("controller lifetime record is unreadable".into()))?;
        while k_carrier::lock::process_alive(pid) {
            if Instant::now() >= deadline {
                return Err(Error::Uncertain(
                    "controller is still active during repair".into(),
                ));
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(())
}

fn regular_destination(path: &std::path::Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
            Err(invalid("installed destination is not a regular file"))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn publish(cfg: &Config, slot: Slot) -> Result<String> {
    let store = FileStore::new(&cfg.k_state);
    let version = store
        .version(slot)?
        .ok_or_else(|| invalid("slot is missing"))?;
    version::exact(&version)?;
    let binary = fs::read(store.artifact(slot))?;
    artifact::check_platform(&binary)?;
    let sidecar = artifact::saved_sidecar(cfg, &version)?
        .map(fs::read)
        .transpose()?;
    regular_destination(&cfg.binary)?;
    regular_destination(&cfg.sidecar)?;
    let directory = cfg
        .binary
        .parent()
        .ok_or_else(|| invalid("installed directory is missing"))?;
    ensure_dir(directory)?;
    // With service stopped and intent durable, interruption between these two
    // writes is recovered by republishing a complete slot and its sidecar.
    match sidecar {
        Some(bytes) => write_durable(&cfg.sidecar, &bytes, false)?,
        None => match fs::remove_file(&cfg.sidecar) {
            Ok(()) => sync_dir(directory)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        },
    }
    write_durable(&cfg.binary, &binary, true)?;
    publish_launcher(cfg);
    Ok(version)
}

pub const LAUNCHER_NAME: &str = "raft-computer-launch.exe";

/// Keep `raft-computer-launch.exe` next to the published binary at this
/// installer's version. Best effort: the product is stopped (so the launcher
/// has exited), and a launcher that could not be replaced is an older
/// working one, never a reason to fail or roll back the Computer.
#[cfg(not(windows))]
fn publish_launcher(_: &Config) {}

#[cfg(windows)]
#[allow(clippy::const_is_empty)] // empty in builds that embedded no launcher
fn publish_launcher(cfg: &Config) {
    // Embedded at build time (build.rs).
    const LAUNCHER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/raft-computer-launch.bin"));
    if LAUNCHER.is_empty() {
        return;
    }
    // Only a machine Raft Desktop registered with a logon task runs the launcher.
    if !matches!(
        crate::host_supervisor::read(cfg),
        crate::host_supervisor::Registration::Registered(ref supervisor)
            if supervisor.kind == crate::host_supervisor::Kind::WindowsTask
    ) {
        return;
    }
    let Some(directory) = cfg.binary.parent() else {
        return;
    };
    let destination = directory.join(LAUNCHER_NAME);
    if fs::read(&destination).is_ok_and(|existing| existing == LAUNCHER) {
        return;
    }
    let _ = write_durable(&destination, LAUNCHER, true);
}

async fn start_product_attempt(
    cfg: &Config,
    unit: Option<&crate::systemd::ServiceUnit>,
    supervisor: Option<&crate::host_supervisor::HostSupervisor>,
) -> std::result::Result<Evidence, ProductStartError> {
    if let Some(supervisor) = supervisor {
        // Started through the supervisor, which enables it: nothing left to restore.
        let started = crate::host_supervisor::start(cfg, supervisor).await;
        if started.is_ok() {
            crate::host_supervisor::clear_disabled_marker(cfg);
        }
        started.map_err(|error| ProductStartError {
            failure: computer::LifecycleFailure {
                kind: "command-error".into(),
                argv: vec!["start".into()],
                exit_code: None,
                stderr_tail: error.to_string(),
                stderr_truncated: false,
            },
            error,
        })?;
        return wait_ready(cfg, vec!["start".into()]).await;
    }
    if let Some(unit) = unit {
        crate::systemd::systemctl(unit, "start")
            .await
            .map_err(|error| ProductStartError {
                failure: computer::LifecycleFailure {
                    kind: "command-error".into(),
                    argv: vec!["start".into()],
                    exit_code: None,
                    stderr_tail: error.to_string(),
                    stderr_truncated: false,
                },
                error,
            })?;
        return wait_ready(cfg, vec!["start".into()]).await;
    }
    let lifecycle = computer::lifecycle(cfg, "start")
        .await
        .map_err(|error| ProductStartError {
            error,
            failure: computer::LifecycleFailure {
                kind: "lifecycle-unsettled".into(),
                argv: vec!["start".into()],
                exit_code: None,
                stderr_tail: String::new(),
                stderr_truncated: false,
            },
        })?;
    if !lifecycle.success {
        return Err(ProductStartError {
            error: invalid("product start failed"),
            failure: lifecycle.failure.unwrap_or(computer::LifecycleFailure {
                kind: "command-error".into(),
                argv: vec!["start".into()],
                exit_code: None,
                stderr_tail: String::new(),
                stderr_truncated: false,
            }),
        });
    }
    wait_ready(cfg, vec!["start".into()]).await
}

async fn wait_ready(
    cfg: &Config,
    argv: Vec<String>,
) -> std::result::Result<Evidence, ProductStartError> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        match live_evidence(cfg).await {
            Ok(evidence) => return Ok(evidence),
            Err(error) if error.is_uncertain() => {
                return Err(ProductStartError {
                    error,
                    failure: computer::LifecycleFailure {
                        kind: "readiness-uncertain".into(),
                        argv: argv.clone(),
                        exit_code: Some(0),
                        stderr_tail: String::new(),
                        stderr_truncated: false,
                    },
                });
            }
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            return Err(ProductStartError {
                error: invalid("product did not become ready"),
                failure: computer::LifecycleFailure {
                    kind: "readiness-timeout".into(),
                    argv,
                    exit_code: Some(0),
                    stderr_tail: String::new(),
                    stderr_truncated: false,
                },
            });
        }
        sleep(Duration::from_millis(200)).await;
    }
}

/// How long after the `start` action began another `start` command may begin.
/// One connection attempt of the product may hang for 30 s, as long as its
/// `start` command waits, so a single command can miss a network that answers
/// the next attempt; this gives three on a machine that is not slow. It also
/// outlasts the lock of a killed product command (`waits_for_lock`).
/// K ends the action after 120 s (runner.rs `controller`), and a command must
/// end by itself before that: `computer::lifecycle` kills it after 45 s, and
/// a killed one leaves the product's lock behind for up to a minute, which
/// refuses the `stop` and `start` of the rollback.
const START_REPEAT_WINDOW: Duration = Duration::from_secs(65);

/// The product's `start` gave up while its service runs this version and only
/// the connection to the server is missing. Its message names the reason for
/// each server since 1.25.2; any other reason is a fault of this version.
fn waits_for_connection(failure: &computer::LifecycleFailure) -> bool {
    const FAULTS: [&str; 4] = [
        "runner-absent",
        "runner-unattested",
        "runner-version-mismatch",
        "runner-not-managed",
    ];
    failure.kind == "nonzero-exit"
        // What was cut off may name a fault.
        && !failure.stderr_truncated
        && failure.stderr_tail.contains("runner-disconnected")
        && !FAULTS
            .iter()
            .any(|reason| failure.stderr_tail.contains(reason))
}

/// The product's `start` was refused because another command holds the
/// product's lock, and did nothing. A killed command (always how one is ended
/// on Windows) leaves its lock behind, and nobody may take it for 60 s.
fn waits_for_lock(failure: &computer::LifecycleFailure) -> bool {
    failure.kind == "nonzero-exit" && failure.stderr_tail.contains("CONCURRENT_OPERATION")
}

/// Runs `attempt` (one `start`), and again while it fails for a reason that
/// `passes` with time, as long as one may begin before `last_begin`. `start`
/// on a running service starts nothing: it waits for the service that is
/// there. Not connecting in time stays a failure: a version that cannot
/// connect could not be repaired remotely.
async fn start_while_it_passes<T, F>(
    last_begin: Instant,
    passes: impl Fn(&computer::LifecycleFailure) -> bool,
    mut attempt: impl FnMut() -> F,
) -> std::result::Result<T, ProductStartError>
where
    F: Future<Output = std::result::Result<T, ProductStartError>>,
{
    loop {
        let failure = match attempt().await {
            Err(failure) if passes(&failure.failure) => failure,
            result => return result,
        };
        let next = Instant::now() + Duration::from_secs(1);
        if next > last_begin {
            return Err(failure);
        }
        sleep_until(next).await;
    }
}

pub async fn start_product(
    cfg: &Config,
    unit: Option<&crate::systemd::ServiceUnit>,
    supervisor: Option<&crate::host_supervisor::HostSupervisor>,
) -> Result<Evidence> {
    start_while_it_passes(Instant::now() + START_REPEAT_WINDOW, waits_for_lock, || {
        start_product_attempt(cfg, unit, supervisor)
    })
    .await
    .map_err(|failure| failure.error)
}

fn preserve_start_failure(
    cfg: &Config,
    record: &ProductState,
    slot: Slot,
    version: &str,
    failure: &computer::LifecycleFailure,
) -> Result<String> {
    let directory = cfg.installer_dir.join("diagnostics");
    ensure_dir(&directory)?;
    let name = format!("{}.json", uuid::Uuid::new_v4());
    write_json(
        &directory.join(&name),
        &StartDiagnostic {
            format_version: 1,
            operation_id: record.operation_id.clone(),
            slot,
            version: version.into(),
            action: "start".into(),
            argv: failure.argv.clone(),
            failure: failure.kind.clone(),
            exit_code: failure.exit_code,
            stderr_tail: failure.stderr_tail.clone(),
            stderr_truncated: failure.stderr_truncated,
            recorded_at_ms: now_ms(),
        },
    )?;
    // Keep the private evidence useful without turning repeated failures into
    // unbounded state. Cleanup is best-effort and never changes rollback.
    let _ = prune_start_diagnostics(&directory);
    Ok(format!("diagnostics/{name}"))
}

fn prune_start_diagnostics(directory: &std::path::Path) -> Result<()> {
    let mut diagnostics = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !entry.file_type()?.is_file()
            || !name.ends_with(".json")
            || uuid::Uuid::parse_str(name.trim_end_matches(".json")).is_err()
        {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        let Ok(diagnostic) = serde_json::from_slice::<StartDiagnostic>(&bytes) else {
            continue;
        };
        diagnostics.push((diagnostic.recorded_at_ms, entry.path()));
    }
    diagnostics.sort_by_key(|(recorded_at_ms, _)| *recorded_at_ms);
    let excess = diagnostics.len().saturating_sub(START_DIAGNOSTIC_LIMIT);
    for (_, path) in diagnostics.into_iter().take(excess) {
        fs::remove_file(path)?;
    }
    if excess > 0 {
        sync_dir(directory)?;
    }
    Ok(())
}

pub fn latest_start_failure_diagnostic(cfg: &Config, operation_id: &str) -> Result<Option<String>> {
    let directory = cfg.installer_dir.join("diagnostics");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut latest: Option<(u64, String)> = None;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !entry.file_type()?.is_file()
            || !name.ends_with(".json")
            || uuid::Uuid::parse_str(name.trim_end_matches(".json")).is_err()
        {
            continue;
        }
        let bytes = fs::read(entry.path())?;
        if bytes.len() > 65536 {
            return Err(Error::Uncertain("start diagnostic is too large".into()));
        }
        let diagnostic: StartDiagnostic = serde_json::from_slice(&bytes)
            .map_err(|_| Error::Uncertain("start diagnostic is invalid".into()))?;
        if diagnostic.format_version != 1
            || diagnostic.action != "start"
            || diagnostic.argv != ["start"]
            || diagnostic.stderr_tail.len() > 2048
            || diagnostic.stderr_tail.chars().any(char::is_control)
        {
            return Err(Error::Uncertain("start diagnostic is invalid".into()));
        }
        if diagnostic.operation_id == operation_id
            && latest
                .as_ref()
                .is_none_or(|(recorded, _)| diagnostic.recorded_at_ms >= *recorded)
        {
            latest = Some((diagnostic.recorded_at_ms, format!("diagnostics/{name}")));
        }
    }
    Ok(latest.map(|(_, reference)| reference))
}

async fn start(cfg: &Config, slot: Slot) -> Result<()> {
    let began = Instant::now();
    let mut record = read(cfg)?;
    let expected = FileStore::new(&cfg.k_state)
        .version(slot)?
        .ok_or_else(|| invalid("start slot missing"))?;
    record.last_start = Some(Start {
        slot,
        version: expected.clone(),
        succeeded: false,
        failure_diagnostic: None,
    });
    save(cfg, &record)?;
    let attempt = async {
        // A newly appeared process must be settled before replacing bytes. A
        // stopped installation does not authorize stopping a user-started one.
        require_no_product(cfg, "product became active before publication")?;
        publish(cfg, slot)?;
        let evidence = if record.running {
            // The restored version is not waited for until it connects: the
            // recovery workers already start it up to three times.
            let passes = |failure: &computer::LifecycleFailure| {
                waits_for_lock(failure)
                    || (slot == Slot::Experiment && waits_for_connection(failure))
            };
            match start_while_it_passes(began + START_REPEAT_WINDOW, passes, || {
                start_product_attempt(
                    cfg,
                    record.service_unit.as_ref(),
                    record.host_supervisor.as_ref(),
                )
            })
            .await
            {
                Ok(evidence) => evidence,
                Err(failure) => {
                    if let Ok(reference) =
                        preserve_start_failure(cfg, &record, slot, &expected, &failure.failure)
                    {
                        record
                            .last_start
                            .as_mut()
                            .expect("start intent written above")
                            .failure_diagnostic = Some(reference);
                        // Observability failure must not turn an ordinary
                        // candidate failure into an unresolved upgrade.
                        let _ = save(cfg, &record);
                    }
                    return Err(failure.error);
                }
            }
        } else {
            computer::self_report(&cfg.binary, cfg).await?
        };
        if slot == Slot::Stable && !version::reports(&expected, &evidence.version) {
            return Err(invalid("restored stable did not report its version"));
        }
        Ok(())
    }
    .await;
    match attempt {
        Ok(()) => {
            record
                .last_start
                .as_mut()
                .expect("start intent written above")
                .succeeded = true;
            save(cfg, &record)
        }
        Err(error) if slot == Slot::Experiment && !error.is_uncertain() => {
            // Let K's probe judge an ordinary failed candidate start and enter
            // rollback. Stable restoration failure must remain unresolved.
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn probe(cfg: &Config) -> Result<Evidence> {
    let record = read(cfg)?;
    if let Some(start) = record.last_start.as_ref().filter(|start| !start.succeeded) {
        let suffix = start
            .failure_diagnostic
            .as_ref()
            .map(|reference| format!("; private diagnostic {reference}"))
            .unwrap_or_default();
        return Err(invalid(format!(
            "candidate was not started successfully{suffix}"
        )));
    }
    let evidence = if record.running {
        live_evidence(cfg).await?
    } else {
        require_no_product(cfg, "unexpected service on a stopped installation")?;
        computer::self_report(&cfg.binary, cfg).await?
    };
    // K compares this with the release name of the slot it started; a
    // release candidate (`X-rc.N`) reports its plain `X`.
    Ok(match &record.last_start {
        Some(start) => version::as_release(evidence, &start.version),
        None => evidence,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    protocol_version: u32,
    action: String,
    slot: Option<Slot>,
    artifact_path: Option<PathBuf>,
}

async fn dispatch(cfg: &Config, request: Request) -> Result<Value> {
    if request.protocol_version != 1 {
        return Err(invalid("unsupported controller protocol"));
    }
    let mut scoped = cfg.clone();
    if request.action != "fence" {
        scoped.waiting_caller = read(cfg)?.waiting_caller;
    }
    let cfg = &scoped;
    let slot_action = matches!(request.action.as_str(), "start" | "stop");
    if slot_action {
        let slot = request
            .slot
            .ok_or_else(|| invalid("controller slot missing"))?;
        if request.artifact_path.as_ref() != Some(&FileStore::new(&cfg.k_state).artifact(slot)) {
            return Err(invalid("controller artifact does not match slot"));
        }
    } else if request.slot.is_some() || request.artifact_path.is_some() {
        return Err(invalid("unexpected controller slot"));
    }
    match request.action.as_str() {
        "fence" => computer::fence(cfg).await?,
        "quiesce" | "resume" => {
            read(cfg)?;
        }
        "stop" => {
            let mut record = read(cfg)?;
            if record.running {
                record.forced_stops.extend(
                    stop_product(
                        cfg,
                        record.service_unit.as_ref(),
                        record.host_supervisor.as_ref(),
                    )
                    .await?,
                );
                save(cfg, &record)?;
            } else {
                require_no_product(cfg, "unexpected service on a stopped installation")?;
            }
        }
        "start" => {
            start(
                cfg,
                request
                    .slot
                    .ok_or_else(|| invalid("controller slot missing"))?,
            )
            .await?
        }
        "probe" => return Ok(json!({"protocolVersion":1,"ok":true,"evidence":probe(cfg).await?})),
        _ => return Err(invalid("unknown controller action")),
    }
    Ok(json!({"protocolVersion":1,"ok":true}))
}

pub async fn serve(cfg: &Config) -> Result<u8> {
    k_carrier::host::isolate_standard_handles()?;
    let result = async {
        let mut bytes = Vec::new();
        timeout(
            Duration::from_secs(30),
            tokio::io::stdin().take(16385).read_to_end(&mut bytes),
        )
        .await
        .map_err(|_| invalid("controller request timeout"))??;
        if bytes.len() > 16384 {
            return Err(invalid("controller request too large"));
        }
        dispatch(cfg, serde_json::from_slice(&bytes)?).await
    }
    .await;
    let (code, value) = match result {
        Ok(value) => (0, value),
        Err(error) => (
            1,
            json!({"protocolVersion":1,"ok":false,"uncertain":error.is_uncertain(),"error":error.to_string()}),
        ),
    };
    let mut bytes = serde_json::to_vec(&value)?;
    bytes.push(b'\n');
    let mut output = tokio::io::stdout();
    output.write_all(&bytes).await?;
    output.flush().await?;
    Ok(code)
}

#[cfg(test)]
mod connect_wait_tests {
    use super::*;

    const DISCONNECTED: &str = "Timed out waiting for s1 to start. Not ready: runner-disconnected (pid 7 is running this version but not connected to the server).";

    fn failure(kind: &str, stderr: &str) -> ProductStartError {
        ProductStartError {
            error: invalid("product start failed"),
            failure: computer::LifecycleFailure {
                kind: kind.into(),
                argv: vec!["start".into()],
                exit_code: Some(1),
                stderr_tail: stderr.into(),
                stderr_truncated: false,
            },
        }
    }

    /// Runs attempts that each take the given time and fail with the given
    /// failure, `None` being one that succeeds. Returns when each began.
    async fn run(
        attempts: Vec<(u64, Option<(&'static str, &'static str)>)>,
    ) -> (std::result::Result<(), ProductStartError>, Vec<Duration>) {
        let started = Instant::now();
        let mut begun = Vec::new();
        let result =
            start_while_it_passes(started + START_REPEAT_WINDOW, waits_for_connection, || {
                let (seconds, outcome) = attempts[begun.len().min(attempts.len() - 1)];
                begun.push(started.elapsed());
                async move {
                    sleep(Duration::from_secs(seconds)).await;
                    outcome.map_or(Ok(()), |(kind, stderr)| Err(failure(kind, stderr)))
                }
            })
            .await;
        (result, begun)
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_made_by_a_later_attempt_is_a_successful_start() {
        let waiting = Some(("nonzero-exit", DISCONNECTED));
        // The first connection attempt hung for its whole 30 s.
        let (result, begun) = run(vec![(31, waiting), (2, None)]).await;
        assert!(result.is_ok());
        assert_eq!(begun.len(), 2);
        // So did the second.
        let (result, begun) = run(vec![(31, waiting), (31, waiting), (20, None)]).await;
        assert!(result.is_ok());
        assert_eq!(begun.len(), 3);
    }

    /// A command killed by the installer leaves the product's lock behind,
    /// and the rollback is refused: whatever a command takes, its full 45 s
    /// and the 5 s to end it fit in the 120 s of the action.
    #[tokio::test(start_paused = true)]
    async fn no_attempt_begins_that_the_action_s_limit_could_cut_short() {
        for seconds in 0..=45 {
            let (result, begun) = run(vec![(seconds, Some(("nonzero-exit", DISCONNECTED)))]).await;
            let failure = result.unwrap_err().failure;
            assert!(waits_for_connection(&failure), "{seconds}: {failure:?}");
            assert!(begun.len() > 1, "{seconds}");
            let latest_end = *begun.last().unwrap() + Duration::from_secs(45 + 5);
            assert!(
                latest_end < Duration::from_secs(120),
                "{seconds}: {begun:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn any_other_failure_is_final_at_once() {
        for (kind, stderr) in [
            (
                "nonzero-exit",
                "Not ready: runner-absent (no runner process is alive).",
            ),
            (
                "nonzero-exit",
                "Not ready: s1: runner-disconnected (pid 7); s2: runner-version-mismatch (pid 8).",
            ),
            ("nonzero-exit", "s1 refused to start on its configuration"),
            ("nonzero-exit", ""),
            ("command-error", ""),
            ("readiness-timeout", ""),
        ] {
            let (result, begun) = run(vec![(3, Some((kind, stderr)))]).await;
            assert_eq!(result.unwrap_err().failure.stderr_tail, stderr);
            assert_eq!(begun.len(), 1, "{kind} {stderr}");
        }
        // A service that breaks while it is waited for.
        let (result, begun) = run(vec![
            (31, Some(("nonzero-exit", DISCONNECTED))),
            (3, Some(("nonzero-exit", "Not ready: runner-absent"))),
        ])
        .await;
        assert_eq!(
            result.unwrap_err().failure.stderr_tail,
            "Not ready: runner-absent"
        );
        assert_eq!(begun.len(), 2);
    }

    /// The lock of a killed command is free after 60 s at the latest; a
    /// refused `start` ends after about 6 s.
    #[tokio::test(start_paused = true)]
    async fn a_start_refused_for_the_lock_outlasts_the_lock_of_a_killed_command() {
        let started = Instant::now();
        let result = start_while_it_passes(
            started + START_REPEAT_WINDOW,
            waits_for_lock,
            || async move {
                sleep(Duration::from_secs(6)).await;
                if started.elapsed() > Duration::from_secs(60) {
                    return Ok(());
                }
                Err(failure(
                    "nonzero-exit",
                    "What happened (CONCURRENT_OPERATION): Another Computer command is currently mutating state.",
                ))
            },
        )
        .await;
        assert!(result.is_ok());
        assert!(!waits_for_lock(
            &failure("nonzero-exit", DISCONNECTED).failure
        ));
    }

    #[test]
    fn a_reason_that_was_cut_off_is_not_waited_for() {
        let mut cut = failure("nonzero-exit", DISCONNECTED).failure;
        assert!(waits_for_connection(&cut));
        cut.stderr_truncated = true;
        assert!(!waits_for_connection(&cut));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod legacy_layout_tests {
    use super::*;
    use std::process::{Child, Command};

    struct Killed(Child);
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn config(root: &std::path::Path) -> Config {
        let state_home = root.join("state");
        Config {
            user_home: root.to_path_buf(),
            k_state: state_home.join("computer/k"),
            installer_dir: state_home.join("computer/installer"),
            state_home,
            install_dir: root.join("bin"),
            binary: root.join("bin/raft-computer"),
            sidecar: root.join("bin/photon_rs_bg.wasm"),
            hands_origin: String::new(),
            hands_app: String::new(),
            waiting_caller: None,
        }
    }

    /// Arguments that keep a copy of /bin/sh running. Not a copy of /bin/sleep:
    /// where that is one multi-call program (Ubuntu's coreutils), a renamed copy
    /// exits at once. The `:` keeps sh from replacing itself with sleep.
    const SLEEP: [&str; 2] = ["-c", "sleep 30; :"];

    // A legacy two-layer install keeps a launcher at the binary path that execs
    // into K's stable slot, so the live product runs from the slot artifact.
    #[test]
    fn product_running_from_the_stable_slot_is_found_and_attested() {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(root.path());
        let slot_artifact = FileStore::new(&cfg.k_state).artifact(Slot::Stable);
        fs::create_dir_all(slot_artifact.parent().unwrap()).unwrap();
        fs::create_dir_all(&cfg.install_dir).unwrap();
        fs::copy("/bin/sh", &slot_artifact).unwrap();
        fs::write(&cfg.binary, b"#!/bin/sh\nexit 0\n").unwrap();
        // A parallel test's fork can briefly inherit the writable handle from
        // the copy above, so exec may see ETXTBSY until that child execs too.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let child = Killed(loop {
            match Command::new(&slot_artifact).args(SLEEP).spawn() {
                Ok(child) => break child,
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("slot fixture did not start: {error}"),
            }
        });
        let pid = child.0.id();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let identity = loop {
            if let Ok(identity) = attest_product(&cfg, pid) {
                break identity;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "slot process was not attested"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(identity.pid, pid);
        assert!(
            installed_product_processes(&cfg)
                .unwrap()
                .iter()
                .any(|p| p.pid == pid),
            "a live slot process must count as a running product before quarantine",
        );
    }

    fn spawn_binary_copy(cfg: &Config, home: Option<&std::path::Path>) -> Killed {
        if !cfg.binary.exists() {
            fs::create_dir_all(&cfg.install_dir).unwrap();
            fs::copy("/bin/sh", &cfg.binary).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        Killed(loop {
            let mut command = Command::new(&cfg.binary);
            command
                .args(SLEEP)
                .env_remove("RAFT_HOME")
                .env_remove("SLOCK_HOME");
            command.env("HOME", &cfg.user_home);
            if let Some(home) = home {
                command.env("RAFT_HOME", home);
            }
            match command.spawn() {
                Ok(child) => break child,
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("binary fixture did not start: {error}"),
            }
        })
    }

    fn found(cfg: &Config, pid: u32) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if installed_product_processes(cfg)
                .unwrap()
                .iter()
                .any(|p| p.pid == pid)
            {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // Two Computers on one machine share ~/.local/bin/raft-computer with
    // different RAFT_HOMEs; upgrading one stopped the other (2026-10-19).
    #[test]
    fn a_computer_of_another_state_home_on_the_shared_binary_is_not_this_installation() {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(root.path());
        let other = spawn_binary_copy(&cfg, Some(&root.path().join("other-home")));
        let this = spawn_binary_copy(&cfg, Some(&cfg.state_home));
        assert!(
            found(&cfg, this.0.id()),
            "this home's Computer is this installation's product"
        );
        assert!(
            !installed_product_processes(&cfg)
                .unwrap()
                .iter()
                .any(|p| p.pid == other.0.id()),
            "another home's Computer must not be stopped or block this upgrade",
        );
    }

    #[test]
    fn a_computer_without_raft_home_resolves_the_default_home() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = config(root.path());
        // No RAFT_HOME: the process resolves ~/.raft under its HOME.
        cfg.state_home = root.path().join(".raft");
        let default = spawn_binary_copy(&cfg, None);
        assert!(found(&cfg, default.0.id()));
        cfg.state_home = root.path().join("state");
        assert!(!found(&cfg, default.0.id()));
    }

    /// Runs a copy of /bin/sh as the installed binary with `argument` first:
    /// sh reads that file from `directory`, a script that sleeps.
    fn spawn_with_first_argument(
        cfg: &Config,
        directory: &std::path::Path,
        argument: &str,
    ) -> Killed {
        if !cfg.binary.exists() {
            fs::create_dir_all(&cfg.install_dir).unwrap();
            fs::copy("/bin/sh", &cfg.binary).unwrap();
        }
        fs::write(directory.join(argument), "sleep 30\n:\n").unwrap();
        spawn_script(cfg, directory, argument)
    }

    /// Runs the script `argument` in `directory` with the installed binary.
    fn spawn_script(cfg: &Config, directory: &std::path::Path, argument: &str) -> Killed {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        Killed(loop {
            let mut command = Command::new(&cfg.binary);
            command
                .arg(argument)
                .current_dir(directory)
                .env("RAFT_HOME", &cfg.state_home);
            match command.spawn() {
                Ok(child) => break child,
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("binary fixture did not start: {error}"),
            }
        })
    }

    // An agent's `raft` command runs the installed binary as `<binary> __cli`
    // (#proj-raft-computer:#49), and Raft Desktop runs `<binary> status` every
    // few seconds during an upgrade (#proj-raft-computer:#261). Neither is the
    // service to stop or wait for.
    #[test]
    fn a_client_invocation_of_the_binary_is_not_the_running_product() {
        for entry in ["__cli", "status"] {
            let root = tempfile::tempdir().unwrap();
            let cfg = config(root.path());
            let scripts = root.path().join("scripts");
            fs::create_dir_all(&scripts).unwrap();
            let client = spawn_with_first_argument(&cfg, &scripts, entry);
            let service = spawn_with_first_argument(&cfg, &scripts, "__service");
            assert!(found(&cfg, service.0.id()), "the service is the product");
            let identity = process::observe(client.0.id())
                .unwrap()
                .expect("client observed");
            assert!(process::is_client_invocation(&identity));
            assert_eq!(
                require_no_product(&cfg, "product became active before publication")
                    .unwrap_err()
                    .to_string(),
                Error::Uncertain(
                    "product became active before publication (running: __service)".into()
                )
                .to_string(),
            );
            drop(service);
            require_no_product(&cfg, "product became active before publication")
                .expect("only a client is left");
        }
    }

    /// `first` starts the binary's `second` when it is told to stop, and ends
    /// by itself after 20 s, so a failed test leaves nothing running.
    fn respawning(scripts: &std::path::Path, cfg: &Config, first: &str, second: &str) {
        fs::write(
            scripts.join(first),
            format!(
                "trap '\"{}\" {second} & exit 0' TERM\n: > {first}.ready\ni=0\nwhile [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done\n",
                cfg.binary.display()
            ),
        )
        .unwrap();
    }

    /// The script has set its trap.
    fn wait_for(ready: &std::path::Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(std::time::Instant::now() < deadline, "script not ready");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // #proj-raft-computer:#261: one late process failed the whole upgrade as
    // "product service restarted while stopping".
    #[tokio::test]
    async fn a_process_that_appears_while_stopping_is_stopped_too() {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(root.path());
        let scripts = root.path().join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        // Also puts the binary and the script `late` in place.
        drop(spawn_with_first_argument(&cfg, &scripts, "late"));
        respawning(&scripts, &cfg, "__service", "late");
        let service = spawn_script(&cfg, &scripts, "__service");
        assert!(found(&cfg, service.0.id()));
        wait_for(&scripts.join("__service.ready"));
        let forced = settle_stopped(&cfg, Duration::from_millis(100))
            .await
            .expect("the late process is stopped too");
        assert_eq!(forced.len(), 2, "the service, then the late process");
        assert!(installed_product_processes(&cfg).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_service_that_keeps_coming_back_is_named() {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(root.path());
        let scripts = root.path().join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        drop(spawn_with_first_argument(&cfg, &scripts, "last"));
        respawning(&scripts, &cfg, "__service", "again");
        respawning(&scripts, &cfg, "again", "last");
        let service = spawn_script(&cfg, &scripts, "__service");
        assert!(found(&cfg, service.0.id()));
        wait_for(&scripts.join("__service.ready"));
        let error = settle_stopped(&cfg, Duration::from_millis(500))
            .await
            .unwrap_err();
        assert!(error.is_uncertain());
        assert!(
            error
                .to_string()
                .contains("product service restarted while stopping (running: last)"),
            "{error}"
        );
        process::terminate(&installed_product_processes(&cfg).unwrap())
            .await
            .unwrap();
    }

    #[test]
    fn unrelated_process_is_not_attested() {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(root.path());
        let child = Killed(Command::new("/bin/sleep").arg("30").spawn().unwrap());
        std::thread::sleep(Duration::from_millis(50));
        assert!(attest_product(&cfg, child.0.id()).is_err());
        assert!(
            !installed_product_processes(&cfg)
                .unwrap()
                .iter()
                .any(|p| p.pid == child.0.id())
        );
    }
}

#[cfg(test)]
mod ancestor_tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A process created at `instant`, in this platform's creation format.
    fn process(pid: u32, instant: u64) -> process::Identity {
        process::Identity {
            pid,
            executable: PathBuf::from(format!("/p/{pid}")),
            created: process::test_creation(instant),
        }
    }

    /// `tree` maps a pid to (parent pid, creation instant).
    fn walk(
        products: &[process::Identity],
        caller: &process::Identity,
        tree: &BTreeMap<u32, (u32, Option<u64>)>,
    ) -> Option<u32> {
        ancestor_among(
            products,
            caller,
            |pid| Ok(tree.get(&pid).map(|(parent, _)| *parent)),
            |pid| {
                Ok(products
                    .iter()
                    .find(|product| product.pid == pid)
                    .cloned()
                    .or_else(|| {
                        tree.get(&pid)
                            .and_then(|(_, created)| created.map(|at| process(pid, at)))
                    }))
            },
        )
        .unwrap()
        .map(|product| product.pid)
    }

    #[test]
    fn a_computer_above_the_caller_is_found() {
        let product = process(708, 100);
        let caller = process(50, 300);
        // caller 50 -> shell 40 -> computer 708
        let tree = BTreeMap::from([(50, (40, Some(300))), (40, (708, Some(200)))]);
        assert_eq!(walk(&[product], &caller, &tree), Some(708));
    }

    // #proj-raft-computer:#49 (Windows CI): the harness's ancestor 30 was
    // started by a process that had long exited; the Computer started later
    // was given that PID. It is not 30's parent.
    #[test]
    fn a_reused_parent_pid_newer_than_its_child_is_not_an_ancestor() {
        let product = process(708, 500);
        let caller = process(50, 900);
        let tree = BTreeMap::from([
            (50, (40, Some(900))),
            (40, (30, Some(800))),
            (30, (708, Some(10))),
        ]);
        assert_eq!(walk(&[product], &caller, &tree), None);
    }

    #[test]
    fn an_unknown_creation_time_keeps_the_link() {
        let product = process(708, 500);
        let caller = process(50, 900);
        // 30 cannot be observed (another user, protected): its link is kept.
        let tree = BTreeMap::from([(50, (30, Some(900))), (30, (708, None))]);
        assert_eq!(walk(&[product], &caller, &tree), Some(708));
    }
}
