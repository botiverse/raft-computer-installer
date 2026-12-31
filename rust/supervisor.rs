//! Supervise the complete product operation, including fresh install and
//! repair, rather than only the K upgrade portion. Retry only after worker exit.
use crate::{
    Error, Result,
    config::Config,
    presence::{ANSWER_LIMIT, Presence},
    report::FailureCode,
    request::{FIRST_RUN_ERROR_LIMIT, Reply, Request},
};
use k_carrier::{
    artifact::sha256,
    error::invalid,
    storage::{ensure_dir, write_durable, write_json},
};
use std::{fs, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

/// The first worker's deadline: release resolution, downloads, the
/// candidate's first check and K's transaction (runner::UPGRADE_HOST_BUDGET_MS
/// bounds the preparation inside it).
pub const FIRST_ATTEMPT_BUDGET: Duration = Duration::from_secs(1200);
/// Each recovery worker's deadline.
pub const RECOVERY_ATTEMPT_BUDGET: Duration = Duration::from_secs(360);

/// The first worker and two recovery workers.
const ATTEMPTS: usize = 3;

/// `repairs`: this run repairs what an earlier installation left, so it does
/// a first run's work (downloads and the first check). It gets what the runs
/// before it left of the first run's time, never less than a recovery's.
///
/// A worker that may ask for consent gets the time the question may take on
/// top, so a late yes leaves the work as much time as an early one.
fn attempt_budget(attempt: usize, repairs: bool, elapsed: Duration, request: &Request) -> Duration {
    let work = if attempt == 0 {
        FIRST_ATTEMPT_BUDGET
    } else if repairs {
        FIRST_ATTEMPT_BUDGET
            .saturating_sub(elapsed)
            .max(RECOVERY_ATTEMPT_BUDGET)
    } else {
        RECOVERY_ATTEMPT_BUDGET
    };
    if request.presence == Presence::Attended && !request.yes {
        work + ANSWER_LIMIT
    } else {
        work
    }
}

/// The longest every worker of one request may take together. A run that
/// repairs only gets time an earlier one left, so it does not add to this.
pub fn total_budget(request: &Request) -> Duration {
    (0..ATTEMPTS)
        .map(|attempt| attempt_budget(attempt, false, Duration::ZERO, request))
        .sum()
}

pub async fn run(cfg: &Config, request: &Request) -> Result<Reply> {
    request.validate()?;
    let root = cfg.scratch().join("supervisors");
    ensure_dir(&root)?;
    let directory = tempfile::Builder::new()
        .prefix("operation-")
        .tempdir_in(root)?;
    let executable = directory.path().join(if cfg!(windows) {
        "installer.exe"
    } else {
        "installer"
    });
    let bytes = fs::read(std::env::current_exe()?)?;
    write_durable(&executable, &bytes, true)?;
    persist_durable_installer(cfg, &bytes)?;
    let digest = sha256(&bytes);
    let owner = crate::process::observe(std::process::id())?
        .ok_or_else(|| invalid("supervisor identity is unavailable"))?;
    write_json(
        &directory.path().join("recovery.json"),
        &serde_json::json!({
            "formatVersion":1,"sha256":digest,"size":bytes.len(),"request":request,"owner":owner
        }),
    )?;
    let mut last = Reply::failure(
        &request.id,
        3,
        String::from(
            "The installation could not be completed or recovered. Run the same install command again.",
        ),
        FailureCode::RecoveryUnresolved,
        "The installation could not be completed or recovered.",
    );
    // The first failure a run leaves without a receipt. Later runs only see
    // what it left behind, and without this their error would be the only one
    // reported.
    let mut first_run_error = None;
    let started = std::time::Instant::now();
    for attempt in 0..ATTEMPTS {
        // Verify every execution, including retries of the retained copy.
        if sha256(&fs::read(&executable)?) != digest {
            return Err(invalid("supervisor executable identity changed"));
        }
        let mut next = request.clone();
        next.recovery_only |= attempt != 0;
        next.first_run_error = first_run_error.clone();
        let mut child = Command::new(&executable)
            .arg("--operation-worker")
            .envs(cfg.environment())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| invalid("worker stdin missing"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| invalid("worker stdout missing"))?;
        // The first operation includes preparation and artifact transfer.
        // Recovery receives a shorter, independent deadline.
        let repairs = crate::operation::awaits_repair(cfg, &request.id);
        let budget = attempt_budget(attempt, repairs, started.elapsed(), request);
        let result = timeout(budget, async {
            input.write_all(&serde_json::to_vec(&next)?).await?;
            input.shutdown().await?;
            drop(input);
            let mut bytes = Vec::new();
            output.take(65537).read_to_end(&mut bytes).await?;
            let status = child.wait().await?;
            if bytes.len() > 65536 {
                return Err(invalid("worker response too large"));
            }
            let reply: Reply = serde_json::from_slice(&bytes)?;
            reply.validate(&request.id)?;
            if status.code() != Some(i32::from(reply.exit_code)) {
                return Err(invalid("worker exit does not match its response"));
            }
            Ok::<_, Error>(reply)
        })
        .await;
        match result {
            Ok(Ok(reply)) => {
                if reply.exit_code == 2 && next.recovery_only && reply.receipt.is_none() {
                    // A busy recovery has not settled the original operation.
                    // Preserve its executable/request and its unresolved status.
                    last = Reply::failure(
                        &request.id,
                        3,
                        String::from(
                            "Recovery is blocked by another installation still running. Run the same install command again after it finishes.",
                        ),
                        FailureCode::RecoveryUnresolved,
                        "Recovery is blocked by another installation still running.",
                    );
                } else if reply.exit_code != 3 {
                    if reply.exit_code <= 1 && reply.receipt.is_some() {
                        // Housekeeping does not change the durable result or
                        // need intervention; retry on the next invocation.
                        let _ = remove_finished_supervisors(cfg, directory.path());
                    }
                    return Ok(reply);
                } else {
                    if first_run_error.is_none() && reply.receipt.is_none() {
                        first_run_error = reply
                            .diagnostic
                            .as_deref()
                            .map(|error| run_error(attempt, error));
                    }
                    last = reply;
                }
            }
            answer => {
                let _ = child.start_kill();
                let ended = timeout(Duration::from_secs(5), child.wait()).await;
                if first_run_error.is_none() {
                    first_run_error = Some(run_error(
                        attempt,
                        &match (&answer, &ended) {
                            (Err(_), _) => format!("ran out of time ({} s)", budget.as_secs()),
                            (_, Ok(Ok(status))) => format!("ended without an answer ({status})"),
                            _ => "ended without an answer".into(),
                        },
                    ));
                }
                if !matches!(ended, Ok(Ok(_))) {
                    let _retained = directory.keep();
                    // Killed: it writes nothing more.
                    return Ok(given_up(
                        cfg,
                        request,
                        Reply::failure(
                            &request.id,
                            3,
                            "The previous installation step has not exited. Recovery must wait for it.",
                            FailureCode::RecoveryUnresolved,
                            "The previous installation step has not exited.",
                        ),
                    ));
                }
            }
        }
    }
    // Preserve the exact executable and request when automatic recovery stops.
    let _retained = directory.keep();
    if last.receipt.is_none()
        && let Some(error) = first_run_error
    {
        last.diagnostic = Some(match last.diagnostic.take() {
            Some(diagnostic) => format!("{diagnostic}; {error}"),
            None => error,
        });
    }
    Ok(given_up(cfg, request, last))
}

/// `error` with the run it ended, for `Request::first_run_error`.
fn run_error(attempt: usize, error: &str) -> String {
    let run = ["first", "second", "third"].get(attempt).unwrap_or(&"last");
    bounded(&format!("{run} run: {error}"))
}

/// One line of at most `FIRST_RUN_ERROR_LIMIT` bytes.
fn bounded(text: &str) -> String {
    let mut line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    while line.len() > FIRST_RUN_ERROR_LIMIT {
        line.pop();
    }
    line
}

/// Automatic recovery stopped, and every worker has exited. A worker that
/// timed out wrote no receipt, so persist this unresolved answer as one (the
/// same request's later run may still replace it: `Receipt::finish`).
/// Create-only: a receipt a worker did write stays.
fn given_up(cfg: &Config, request: &Request, reply: Reply) -> Reply {
    if reply.receipt.is_some() {
        return reply;
    }
    match crate::settle::settle(cfg, request, &reply, crate::settle::Claim::Own) {
        Some(receipt) => Reply::receipt(receipt),
        None => reply,
    }
}

fn remove_finished_supervisors(cfg: &Config, current: &std::path::Path) -> Result<()> {
    for name in ["active.json", "cleanup.json", "metadata-damage.json"] {
        if k_carrier::storage::exists(&cfg.installer_dir.join(name))? {
            return Ok(());
        }
    }
    for entry in fs::read_dir(cfg.scratch().join("supervisors"))? {
        let entry = entry?;
        if entry.path() == current
            || !entry.file_type()?.is_dir()
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with("operation-")
        {
            continue;
        }
        let record = entry.path().join("recovery.json");
        if !fs::symlink_metadata(&record)
            .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink() && m.len() <= 65536)
        {
            continue;
        }
        let saved: serde_json::Value = match serde_json::from_slice(&fs::read(record)?) {
            Ok(saved) => saved,
            Err(_) => continue,
        };
        let Some(owner) = saved.get("owner") else {
            continue;
        };
        let owner: crate::process::Identity = match serde_json::from_value(owner.clone()) {
            Ok(owner) => owner,
            Err(_) => continue,
        };
        if !matches!(crate::process::matches(&owner), Ok(false)) {
            continue;
        }
        let executable = entry.path().join(if cfg!(windows) {
            "installer.exe"
        } else {
            "installer"
        });
        if !crate::process::installed(&executable)?.is_empty() {
            continue;
        }
        k_carrier::storage::remove_dir(&entry.path())?;
    }
    Ok(())
}

/// Refresh the stable installer copy that failure hints print. It lives
/// outside the scratch supervisors (which are cleaned once operations settle)
/// and is overwritten atomically only when the bytes change, so a hint stays
/// runnable after this process exits.
fn persist_durable_installer(cfg: &Config, bytes: &[u8]) -> Result<()> {
    let durable = cfg.durable_binary();
    if let Ok(existing) = fs::read(&durable)
        && sha256(&existing) == sha256(bytes)
    {
        return Ok(());
    }
    let parent = durable
        .parent()
        .ok_or_else(|| invalid("invalid durable binary path"))?;
    ensure_dir(parent)?;
    write_durable(&durable, bytes, true)
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn request(presence: Presence, yes: bool) -> Request {
        Request {
            protocol_version: 1,
            id: "budget".into(),
            command: "install".into(),
            version: None,
            channel: None,
            yes,
            allow_downgrade: false,
            presence,
            approved_by: "terminal operator".into(),
            recovery_only: false,
            waiting_caller: None,
            escape_failure: None,
            first_run_error: None,
        }
    }

    #[test]
    fn a_run_that_repairs_gets_the_time_the_first_run_left() {
        let secs = Duration::from_secs;
        let quiet = request(Presence::Unattended, false);
        let budget = |attempt, repairs, elapsed| attempt_budget(attempt, repairs, elapsed, &quiet);
        assert_eq!(budget(0, false, secs(0)), FIRST_ATTEMPT_BUDGET);
        assert_eq!(budget(1, true, secs(50)), secs(1150));
        assert_eq!(budget(1, true, secs(1200)), RECOVERY_ATTEMPT_BUDGET);
        assert_eq!(budget(1, false, secs(50)), RECOVERY_ATTEMPT_BUDGET);
    }

    #[test]
    fn a_worker_that_may_ask_gets_the_time_the_question_takes() {
        let elapsed = Duration::from_secs(50);
        for attempt in 0..ATTEMPTS {
            for repairs in [false, true] {
                let budget = |presence, yes| {
                    attempt_budget(attempt, repairs, elapsed, &request(presence, yes))
                };
                let agreed = budget(Presence::Attended, true);
                assert_eq!(budget(Presence::Unattended, false), agreed);
                assert_eq!(budget(Presence::Attended, false), agreed + ANSWER_LIMIT);
            }
        }
    }

    #[test]
    fn runs_that_repair_stay_within_the_total() {
        for asks in [false, true] {
            let request = request(Presence::Attended, !asks);
            // How long the first run took before the later ones repair.
            for first in [0, 50, 840, 1200, 1500] {
                let first = Duration::from_secs(first).min(attempt_budget(
                    0,
                    false,
                    Duration::ZERO,
                    &request,
                ));
                let elapsed = (1..ATTEMPTS).fold(first, |elapsed, attempt| {
                    elapsed + attempt_budget(attempt, true, elapsed, &request)
                });
                assert!(elapsed <= total_budget(&request));
            }
        }
    }

    #[test]
    fn a_run_error_names_its_run_and_stays_bounded() {
        assert_eq!(run_error(1, "ran out"), "second run: ran out");
        assert_eq!(run_error(0, &"x".repeat(400)).len(), FIRST_RUN_ERROR_LIMIT);
    }
}

#[cfg(test)]
mod give_up_tests {
    use super::*;
    use crate::{
        presence::Presence,
        report::{self, Outcome},
    };

    /// Every worker ends without a valid reply (this test binary stands in
    /// for the worker: it rejects `--operation-worker` and exits, as a worker
    /// killed at its deadline leaves no reply), so the supervisor gives up.
    /// The request is a terminal run's, not a web upgrade's: the CLI writes
    /// nothing for it, so the receipt can only be the supervisor's own.
    #[tokio::test]
    async fn a_supervisor_that_gives_up_persists_its_answer_as_the_receipt() {
        let home = tempfile::tempdir().unwrap();
        let state_home = home.path().join(".raft");
        let cfg = Config {
            user_home: home.path().to_path_buf(),
            k_state: state_home.join("computer/k"),
            installer_dir: state_home.join("computer/installer"),
            state_home,
            install_dir: home.path().join(".local/bin"),
            binary: home.path().join(".local/bin/raft-computer"),
            sidecar: home.path().join(".local/bin/photon_rs_bg.wasm"),
            hands_origin: "https://hands.build".into(),
            hands_app: "raft-computer-cli".into(),
            waiting_caller: None,
        };
        let request = Request {
            protocol_version: 1,
            id: "local-given-up".into(),
            command: "upgrade".into(),
            version: Some("1.25.3".into()),
            channel: None,
            yes: true,
            allow_downgrade: false,
            presence: Presence::Unattended,
            approved_by: "terminal operator".into(),
            recovery_only: false,
            waiting_caller: None,
            escape_failure: None,
            first_run_error: None,
        };
        assert!(!crate::settle::from_web(&request));
        let reply = run(&cfg, &request).await.unwrap();
        assert_eq!(reply.exit_code, 3);
        let receipt = report::read(&cfg, "local-given-up").unwrap().unwrap();
        assert_eq!(reply.receipt.as_ref(), Some(&receipt));
        assert_eq!(receipt.outcome, Outcome::Unresolved);
        assert_eq!(receipt.code, Some(FailureCode::RecoveryUnresolved));
        assert_eq!(
            receipt.reason.as_deref(),
            Some(crate::settle::UNRESOLVED_REASON)
        );
        assert_eq!(
            receipt.detail.get("requestReason").map(String::as_str),
            Some("The installation could not be completed or recovered.")
        );
        assert_eq!(receipt.target_version.as_deref(), Some("1.25.3"));
        let diagnostic = receipt.detail.get("diagnostic").unwrap();
        assert!(
            diagnostic.starts_with("first run: ended without an answer (exit"),
            "{diagnostic}"
        );
    }
}
