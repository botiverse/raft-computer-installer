//! Preparation completes before any service is stopped or installed bytes
//! are replaced. Sidecar identity is retained for offline recovery.
use crate::{
    Result, computer,
    config::{BIN_NAME, Config, SIDECAR_NAME, platform},
    report::{
        CANDIDATE_DOWNLOAD_KEY, DownloadProgress, PhaseLog, ProgressSink, SIDECAR_DOWNLOAD_KEY,
    },
    source::Manifest,
    version,
};
use k_carrier::{
    artifact::{Downloader, Progress, Release, TransferPolicy, partial_path, sha256},
    error::invalid,
    storage::{ensure_dir, write_durable, write_json},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

const PROGRESS_BAR_WIDTH: u64 = 30;
/// A download failure is user-facing and starts with this text, so the
/// operation can print why the download failed instead of a bare retry.
const DOWNLOAD_FAILURE: &str = "Could not download ";

pub fn is_download_failure(error: &crate::Error) -> bool {
    matches!(error, crate::Error::Invalid(message) if message.starts_with(DOWNLOAD_FAILURE))
}

/// Name the failed download, its URL and the cause in user language. Errors
/// that are not transfer failures pass through unchanged.
fn download_failure(label: &str, release: &Release, error: crate::Error) -> crate::Error {
    let url = release.gzip.as_ref().map_or(&release.url, |gzip| &gzip.url);
    let Ok(url) = reqwest::Url::parse(url) else {
        return error;
    };
    let host = url.host_str().unwrap_or_default().to_owned();
    let cause = match &error {
        crate::Error::Http(error) if error.is_timeout() => "the download timed out".into(),
        crate::Error::Http(error) if crate::source::certificate_rejected(error) => {
            crate::source::CERTIFICATE_REJECTED.into()
        }
        crate::Error::Http(error) if error.is_connect() => "the connection failed".into(),
        crate::Error::Http(error) if error.is_redirect() => "it redirected too many times".into(),
        crate::Error::Http(_) => "the download failed".into(),
        crate::Error::Invalid(message) => {
            if message.starts_with("SHA256_MISMATCH") || message.starts_with("SIZE_MISMATCH") {
                format!(
                    "the downloaded file does not match the published release; a company firewall or proxy may have replaced it. Ask your network administrator to allow {host}, cdn.hands.build and *.r2.cloudflarestorage.com"
                )
            } else if let Some(detail) = message.strip_prefix("DOWNLOAD_FAILED: ") {
                if detail == STALLED_DETAIL {
                    stalled_cause()
                } else if detail == "overall timeout" {
                    "the connection was too slow to finish the download in time".into()
                } else if detail.ends_with("timeout") {
                    "the download timed out".into()
                } else if let Some(status) = detail.strip_prefix("HTTP ") {
                    format!("the server returned HTTP {status}")
                } else {
                    format!("the download failed ({detail})")
                }
            } else {
                return error;
            }
        }
        _ => return error,
    };
    invalid(format!(
        "{DOWNLOAD_FAILURE}{label} from {}: {cause}",
        crate::source::shown_url(&url)
    ))
}

/// K's error text for a candidate it failed to download (an upgrade's
/// candidate is fetched inside K, which reports its error as text), in the
/// words of `download_failure`. None when the text is not a transfer failure.
pub fn named_download_failure(label: &str, release: &Release, message: &str) -> Option<String> {
    let error = download_failure(label, release, invalid(message));
    is_download_failure(&error).then(|| error.to_string())
}

/// Pauses before the second to the fifth attempt of one download. Each
/// attempt resumes from the partial file the previous one left behind (K
/// sends `Range: bytes=<partial size>-`). Five attempts, up from three: an
/// unstable edge (Cloudflare incident 88hc76jnq2gn) cut ~42 MB packages
/// more often than three attempts could absorb.
const DOWNLOAD_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(9),
    Duration::from_secs(27),
];

/// A transfer that receives no byte for this long is stalled, and its
/// attempt ends: K's idle timeout between two body chunks, whose default
/// this already was, now named and set explicitly. 30 s: by then TCP has
/// backed off through about five retransmissions, so the connection is gone
/// rather than slow, and a CDN does not pause a body it is sending that long.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The installer's own downloads for one request (a fresh install's or
/// repair's support file and Raft Computer; an upgrade's support file and
/// candidate): every attempt and the pauses between them end this long
/// after the first began, whatever the size. Within it an attempt goes on
/// as long as bytes arrive (`attempt_policy`: only a `STALL_TIMEOUT` with
/// no byte ends it) and the next resumes from the partial file, so a slow
/// but steady link is judged by this cap alone, not by an average rate.
///
/// 15 minutes. Before, a fresh install had 600 s and an upgrade's candidate
/// K's size-based budget (its size over 64 KiB/s plus 30 s: ~838 s for the
/// Computer's ~53 MB gzip); links slower than that on average failed after
/// running the whole budget. It is not longer because the first worker is
/// killed at `supervisor::FIRST_ATTEMPT_BUDGET` (20 minutes), which must
/// also hold the candidate's preparation (`runner::UPGRADE_HOST_BUDGET_MS`,
/// 300 s) or an install's two checks: a download cut there would end with
/// no receipt and no word of how far it got. That budget is not raised
/// either: the Server gives an upgrade request 30 minutes
/// (computerUpgradeRequestService.ts UPGRADE_REQUEST_DEADLINE_MS), which
/// also holds the Computer's fetch of this installer (up to 180 s), the
/// handover, the restart, the reconnect and a recovery worker.
pub const DOWNLOAD_CAP: Duration = Duration::from_secs(900);

/// When the installer's downloads for a request that starts them now end
/// (`DOWNLOAD_CAP`).
pub fn download_deadline() -> Instant {
    Instant::now() + DOWNLOAD_CAP
}

/// K's error for a stalled attempt.
const STALLED_DETAIL: &str = "idle timeout";

fn stalled_cause() -> String {
    format!(
        "the download stopped receiving data for {} s; check this computer's internet connection",
        STALL_TIMEOUT.as_secs()
    )
}

/// The download ended because no data arrived: K's error text (an upgrade's
/// recorded cause) or the user-facing failure built from it.
pub fn download_stalled(message: &str) -> bool {
    message.contains(&format!("DOWNLOAD_FAILED: {STALLED_DETAIL}"))
        || (message.starts_with(DOWNLOAD_FAILURE) && message.contains(&stalled_cause()))
}

/// One attempt's policy: K's first-response and stall timeouts, and at most
/// `remaining` overall. K's required rate drops to one byte per second, so
/// the overall bound is `remaining` for any file of a few hundred bytes or
/// more: progress is judged by the stall timeout, not by an average rate.
fn attempt_policy(policy: TransferPolicy, remaining: Duration) -> TransferPolicy {
    let remaining = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
    TransferPolicy {
        minimum_bytes_per_second: 1,
        maximum_overall_ms: remaining.max(policy.response_ms),
        ..policy
    }
}

/// The least overall time an upgrade candidate's single attempt gets. K
/// budgets a transfer at its size over 64 KiB/s plus the 30 s first-response
/// allowance, so a small file on a slow link (#proj-raft-computer:#49)
/// failed after well under a minute, every time.
const MINIMUM_ATTEMPT_MS: u64 = 120_000;

/// K's policy exposes no minimum overall budget, so the floor is reached by
/// lowering the required rate for a small transfer until its size takes at
/// least the floor minus the first-response allowance. Large transfers,
/// whose own budget exceeds the floor, keep K's size-based budget (~14
/// minutes for the Computer's ~53 MB gzip).
fn with_minimum_attempt(policy: TransferPolicy, size: u64) -> TransferPolicy {
    let body_ms = MINIMUM_ATTEMPT_MS.saturating_sub(policy.response_ms);
    if body_ms == 0 {
        return policy;
    }
    // Rounded down, so size / rate is never shorter than body_ms.
    let rate = u64::try_from(u128::from(size) * 1000 / u128::from(body_ms))
        .unwrap_or(u64::MAX)
        .max(1);
    TransferPolicy {
        minimum_bytes_per_second: policy.minimum_bytes_per_second.min(rate),
        maximum_overall_ms: policy.maximum_overall_ms.max(MINIMUM_ATTEMPT_MS),
        ..policy
    }
}

/// A failure the same request may not repeat: a timeout, a dropped or refused
/// connection, or a server error (5xx). A refusal (4xx), bytes that do not
/// match the release, a rejected certificate, a redirect loop and local I/O
/// errors are final.
fn transient(error: &crate::Error) -> bool {
    match error {
        crate::Error::Http(error) => {
            !crate::source::certificate_rejected(error)
                && (error.is_timeout()
                    || error.is_connect()
                    || error.is_request()
                    || error.is_body()
                    || error.is_decode())
        }
        crate::Error::Invalid(message) => {
            message
                .strip_prefix("DOWNLOAD_FAILED: ")
                .is_some_and(|detail| {
                    detail.ends_with(" timeout")
                        || detail
                            .strip_prefix("HTTP ")
                            .is_some_and(|status| status.starts_with('5'))
                })
        }
        _ => false,
    }
}

/// The server would not continue the partial file: HTTP 416, or a 206 whose
/// Content-Range is missing, unreadable or does not continue it (K checks
/// it). K keeps the partial file then, so every later attempt and run would
/// fail the same way; only a transfer from the first byte can succeed.
fn resume_refused(error: &crate::Error) -> bool {
    let crate::Error::Invalid(message) = error else {
        return false;
    };
    let Some(detail) = message.strip_prefix("DOWNLOAD_FAILED: ") else {
        return false;
    };
    detail.starts_with("HTTP 416") || detail.ends_with(" Content-Range")
}

/// HTTP 403. A release download redirects to a presigned object-storage URL;
/// one that refuses a resume may have expired, so the transfer restarts from
/// the release URL (a fresh redirect) once. Without a partial file, or a
/// second time, a 403 is final as before.
fn forbidden(error: &crate::Error) -> bool {
    let crate::Error::Invalid(message) = error else {
        return false;
    };
    message.starts_with("DOWNLOAD_FAILED: HTTP 403")
}

/// The partial file K resumes from: present, not empty and shorter than the
/// transfer (K starts over from a file that is not).
fn resumes(partial: &Path, size: u64) -> bool {
    fs::symlink_metadata(partial)
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0 && meta.len() < size)
}

fn remove_partial(partial: &Path) -> Result<()> {
    match fs::remove_file(partial) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// A download with the installer's retries whose transfers and progress
/// are reported to `phases` under `key`.
async fn download(
    phases: &PhaseLog,
    key: &'static str,
    release: &Release,
    resume_dir: &Path,
    label: &'static str,
    ends: Instant,
) -> Result<Vec<u8>> {
    download_with_retries(
        &reporting_downloader(phases, key)?,
        Some(&phases.progress_sink(key)),
        release,
        resume_dir,
        label,
        &DOWNLOAD_RETRY_DELAYS,
        ends,
    )
    .await
}

/// The bytes a release transfers: its gzip representation when it has one.
fn transfer_size(release: &Release) -> u64 {
    release.gzip.as_ref().map_or(release.size, |gzip| gzip.size)
}

/// The URL a release transfers from, which names K's partial file.
fn transfer_url(release: &Release) -> &str {
    release.gzip.as_ref().map_or(&release.url, |gzip| &gzip.url)
}

/// The installer's downloader (`source::downloader`), whose transfers are
/// reported to `phases` under `key`.
fn reporting_downloader(phases: &PhaseLog, key: &'static str) -> Result<Downloader> {
    Ok(Downloader {
        report: Some(phases.transfer_sink(key)),
        ..crate::source::downloader()?
    })
}

/// The installer's downloader for an upgrade's candidate: the installer's
/// roots, proxy settings and stall timeout (`source::downloader`), and K's
/// size-based budget with at least `MINIMUM_ATTEMPT_MS` for its transfer.
/// K's runner downloads the candidate with this, not with K's own
/// `Downloader::new()`, in a single attempt, should it refuse the package
/// the installer downloaded (`acquire_upgrade_candidate`).
pub fn release_downloader(release: &Release) -> Result<Downloader> {
    let downloader = crate::source::downloader()?;
    Ok(Downloader {
        policy: with_minimum_attempt(downloader.policy, transfer_size(release)),
        ..downloader
    })
}

/// Downloads an upgrade's candidate before K runs, with the installer's
/// retries (`DOWNLOAD_RETRY_DELAYS`, each attempt resuming from the partial
/// file) until `ends` (`download_deadline`, shared with the support file
/// before it, so both together take at most `DOWNLOAD_CAP`; it was K's
/// size-based budget, ~838 s for the ~53 MB gzip), and stores it as the
/// prefetched package (`prefetch::store`), which the upgrade then hands to
/// K (`prefetch::place`): K uses it without a request. K fetched it in one
/// attempt, so one dropped or slow transfer failed the upgrade.
/// Nothing when the service already prefetched it. A failure is the
/// user-facing `download_failure`; nothing was changed.
///
/// A problem with the prefetch cache never fails the upgrade: a cache that
/// cannot be read counts as empty (the package is downloaded), and a
/// package that cannot be stored there is left for K to download itself,
/// as before this download existed. `Ok(Some(error))` is that problem, for
/// `detail.prefetchError`.
pub async fn acquire_upgrade_candidate(
    cfg: &Config,
    manifest: &Manifest,
    phases: &PhaseLog,
    ends: Instant,
) -> Result<Option<crate::Error>> {
    let downloader = reporting_downloader(phases, CANDIDATE_DOWNLOAD_KEY)?;
    let progress = phases.progress_sink(CANDIDATE_DOWNLOAD_KEY);
    acquire_upgrade_candidate_with(cfg, manifest, &downloader, Some(&progress), ends).await
}

/// `acquire_upgrade_candidate` with its downloader given (tests use one
/// that ignores the environment's proxy); the schedule is the real one.
async fn acquire_upgrade_candidate_with(
    cfg: &Config,
    manifest: &Manifest,
    downloader: &Downloader,
    progress: Option<&ProgressSink>,
    ends: Instant,
) -> Result<Option<crate::Error>> {
    let unreadable = match crate::prefetch::present(cfg, manifest) {
        Ok(true) => return Ok(None),
        Ok(false) => None,
        Err(error) => Some(error),
    };
    let unstored = fetch_upgrade_candidate(
        cfg,
        manifest,
        downloader,
        progress,
        &DOWNLOAD_RETRY_DELAYS,
        ends,
    )
    .await?;
    Ok(unstored.or(unreadable))
}

/// Downloads the candidate and stores it as the prefetched package.
/// `Ok(Some(error))`: it was downloaded but could not be stored.
async fn fetch_upgrade_candidate(
    cfg: &Config,
    manifest: &Manifest,
    downloader: &Downloader,
    progress: Option<&ProgressSink>,
    delays: &[Duration],
    ends: Instant,
) -> Result<Option<crate::Error>> {
    version::exact(&manifest.version)?;
    let scratch = cfg.scratch();
    ensure_dir(&scratch)?;
    let release = &manifest.release;
    // The decoded bytes are not kept: K decodes the package again from the
    // stored file.
    download_with_retries(
        downloader,
        progress,
        release,
        &scratch,
        "Raft Computer",
        delays,
        ends,
    )
    .await?;
    let partial = partial_path(&scratch, transfer_url(release));
    Ok(crate::prefetch::store(cfg, manifest, &partial).err())
}

/// The bytes of a partial file on disk (none when it is missing).
fn on_disk(partial: &Path) -> u64 {
    fs::symlink_metadata(partial).map_or(0, |meta| meta.len())
}

/// A download failure (`download_failure`) ending with how far the download
/// got, as raw numbers for machines: `<the failure> [received_bytes=<n>
/// total_bytes=<n> attempt=<n> elapsed_ms=<n>]`. The failure's own words
/// stay a prefix, so whatever matches them (`download_stalled`, the Server's
/// and the Computer's readers of the reason) still does. Other errors pass
/// through unchanged.
fn with_progress(error: crate::Error, progress: &DownloadProgress) -> crate::Error {
    match error {
        crate::Error::Invalid(message) if message.starts_with(DOWNLOAD_FAILURE) => {
            invalid(format!("{message} [{}]", progress.fields()))
        }
        error => error,
    }
}

/// The `[received_bytes=... elapsed_ms=...]` a download failure ends with
/// (`with_progress`), with its leading space; None without one.
pub fn progress_suffix(message: &str) -> Option<&str> {
    let at = message.rfind(" [received_bytes=")?;
    let suffix = &message[at..];
    suffix.ends_with(']').then_some(suffix)
}

/// One download, in up to `delays.len() + 1` attempts until `ends`, each
/// resuming from the partial file the one before left. After each attempt
/// its progress goes to `progress`; a failure ends with it (`with_progress`).
async fn download_with_retries(
    downloader: &Downloader,
    progress: Option<&ProgressSink>,
    release: &Release,
    resume_dir: &Path,
    label: &'static str,
    delays: &[Duration],
    ends: Instant,
) -> Result<Vec<u8>> {
    let partial = partial_path(resume_dir, transfer_url(release));
    let mut delays = delays.iter();
    let mut restarted_after_forbidden = false;
    let started = Instant::now();
    let mut attempts = 0_u32;
    loop {
        let resuming = resumes(&partial, transfer_size(release));
        let attempt = Downloader {
            client: downloader.client.clone(),
            policy: attempt_policy(
                downloader.policy,
                ends.saturating_duration_since(Instant::now()),
            ),
            report: downloader.report.clone(),
        };
        let result = attempt
            .download(release, Some(resume_dir), Some(download_progress(label)))
            .await;
        attempts += 1;
        // K reported the attempt's transfer before it returned; this goes
        // with it. Measured before a refused resume removes the file.
        let got = DownloadProgress {
            received_bytes: match &result {
                Ok(_) => transfer_size(release),
                Err(_) => on_disk(&partial),
            },
            total_bytes: transfer_size(release),
            attempt: attempts,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        };
        if let Some(progress) = progress {
            progress(&got);
        }
        let error = match result {
            Ok(bytes) => return Ok(bytes),
            Err(error) => error,
        };
        // A resume the server refused starts over from the first byte. A
        // 200 answer to the Range request already does, inside K.
        let restart = resuming
            && (resume_refused(&error) || (forbidden(&error) && !restarted_after_forbidden));
        if restart {
            restarted_after_forbidden |= forbidden(&error);
            remove_partial(&partial)?;
        }
        // Another attempt only while it would still have time to be answered.
        let delay = delays.next().filter(|delay| {
            Instant::now() + **delay + Duration::from_millis(downloader.policy.response_ms) <= ends
        });
        match delay {
            Some(delay) if restart => {
                eprintln!("The {label} download could not resume; starting over.");
                tokio::time::sleep(*delay).await;
            }
            Some(delay) if download_stalled(&error.to_string()) => {
                eprintln!("The {label} download stopped receiving data; trying again.");
                tokio::time::sleep(*delay).await;
            }
            Some(delay) if transient(&error) => {
                eprintln!("The {label} download was interrupted; trying again.");
                tokio::time::sleep(*delay).await;
            }
            _ => return Err(with_progress(download_failure(label, release, error), &got)),
        }
    }
}

/// One redrawn terminal line: `Downloading Raft Computer [#######·····]  42%`.
fn progress_line(label: &str, percent: u64) -> String {
    let percent = percent.min(100);
    let filled = (percent * PROGRESS_BAR_WIDTH / 100) as usize;
    let empty = PROGRESS_BAR_WIDTH as usize - filled;
    format!(
        "Downloading {label} [{}{}] {percent:>3}%",
        "#".repeat(filled),
        "-".repeat(empty)
    )
}

/// Ends an unfinished redrawn line when the download stops early (error or
/// abort), so the next message starts on its own line.
struct TerminalLine {
    open: Mutex<bool>,
}

impl Drop for TerminalLine {
    fn drop(&mut self) {
        if self.open.lock().map(|open| *open).unwrap_or(false) {
            eprintln!();
        }
    }
}

fn download_progress(label: &'static str) -> Progress {
    use std::io::{IsTerminal, Write};
    // A terminal gets one line redrawn in place; logs, CI and redirected
    // output keep one plain line per 10% so they stay readable.
    if std::io::stderr().is_terminal() {
        eprint!("\r{}", progress_line(label, 0));
        let _ = std::io::stderr().flush();
        let line = Arc::new(TerminalLine {
            open: Mutex::new(true),
        });
        let last_percent = Arc::new(Mutex::new(0_u64));
        return Arc::new(move |received, total| {
            if total == 0 {
                return;
            }
            let percent = received
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0)
                .min(100);
            let Ok(mut last) = last_percent.lock() else {
                return;
            };
            if percent <= *last {
                return;
            }
            *last = percent;
            let mut stderr = std::io::stderr();
            let _ = write!(stderr, "\r{}", progress_line(label, percent));
            if percent == 100 {
                let _ = writeln!(stderr);
                if let Ok(mut open) = line.open.lock() {
                    *open = false;
                }
            }
            let _ = stderr.flush();
        });
    }
    eprintln!("Downloading {label}: 0%");
    let last_bucket = Arc::new(Mutex::new(0_u64));
    Arc::new(move |received, total| {
        if total == 0 {
            return;
        }
        let percent = received
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0)
            .min(100);
        let bucket = if percent == 100 {
            100
        } else {
            percent / 10 * 10
        };
        let Ok(mut last) = last_bucket.lock() else {
            return;
        };
        if bucket > *last {
            *last = bucket;
            eprintln!("Downloading {label}: {bucket}%");
        }
    })
}

fn u16le(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn u32le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn u32be(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

pub fn check_platform(bytes: &[u8]) -> Result<()> {
    let (os, arch) = platform()?;
    let mismatch = || invalid("downloaded executable does not match this platform");
    if bytes.starts_with(b"\x7fELF") {
        let machine = if arch == "x64" { 0x3e } else { 0xb7 };
        if os == "linux"
            && bytes.len() >= 64
            && bytes[4] == 2
            && bytes[5] == 1
            && matches!(u16le(bytes, 16), Some(2 | 3))
            && u16le(bytes, 18) == Some(machine)
        {
            return Ok(());
        }
        return Err(mismatch());
    }
    if bytes.starts_with(b"MZ") {
        if os != "win32" {
            return Err(mismatch());
        }
        let pe = u32le(bytes, 0x3c).ok_or_else(mismatch)? as usize;
        let header = bytes.get(pe..).ok_or_else(mismatch)?;
        if header.starts_with(b"PE\0\0")
            && u16le(header, 4) == Some(0x8664)
            && u16le(header, 24) == Some(0x20b)
            && u16le(header, 22).is_some_and(|flags| flags & 2 != 0)
        {
            return Ok(());
        }
        return Err(mismatch());
    }
    let cpu = if arch == "x64" {
        0x01000007
    } else {
        0x0100000c
    };
    if u32le(bytes, 0) == Some(0xfeedfacf) {
        if os == "darwin"
            && bytes.len() >= 32
            && u32le(bytes, 4) == Some(cpu)
            && u32le(bytes, 12) == Some(2)
        {
            return Ok(());
        }
        return Err(mismatch());
    }
    // A universal executable must actually contain a usable slice for this
    // CPU. Merely recognizing the fat magic does not establish compatibility.
    if matches!(u32be(bytes, 0), Some(0xcafebabe | 0xcafebabf)) {
        if os != "darwin" {
            return Err(mismatch());
        }
        let wide = u32be(bytes, 0) == Some(0xcafebabf);
        let count = u32be(bytes, 4).ok_or_else(mismatch)? as usize;
        let stride = if wide { 32 } else { 20 };
        if count > 64 || bytes.len() < 8 + count * stride {
            return Err(mismatch());
        }
        for i in 0..count {
            let at = 8 + i * stride;
            if u32be(bytes, at) != Some(cpu) {
                continue;
            }
            let (offset, size) = if wide {
                let offset =
                    u64::from_be_bytes(bytes[at + 8..at + 16].try_into().map_err(|_| mismatch())?);
                let size =
                    u64::from_be_bytes(bytes[at + 16..at + 24].try_into().map_err(|_| mismatch())?);
                (
                    usize::try_from(offset).map_err(|_| mismatch())?,
                    usize::try_from(size).map_err(|_| mismatch())?,
                )
            } else {
                (
                    u32be(bytes, at + 8).ok_or_else(mismatch)? as usize,
                    u32be(bytes, at + 12).ok_or_else(mismatch)? as usize,
                )
            };
            let end = offset.checked_add(size).ok_or_else(mismatch)?;
            let slice = bytes.get(offset..end).ok_or_else(mismatch)?;
            if slice.len() >= 32
                && u32le(slice, 0) == Some(0xfeedfacf)
                && u32le(slice, 4) == Some(cpu)
                && u32le(slice, 12) == Some(2)
            {
                return Ok(());
            }
        }
    }
    Err(mismatch())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SidecarIdentity {
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SidecarRecord {
    pub format_version: u32,
    pub version: String,
    /// None is explicit absence, not a missing or unreadable record.
    pub sidecar: Option<SidecarIdentity>,
}

fn verify(bytes: &[u8], identity: &SidecarIdentity) -> Result<()> {
    if bytes.len() as u64 != identity.size || sha256(bytes) != identity.sha256 {
        return Err(invalid("cached sidecar identity mismatch"));
    }
    Ok(())
}

/// The sidecar identity recorded for `version` (None: the release has
/// none), without reading the saved bytes.
pub fn saved_sidecar_identity(cfg: &Config, version: &str) -> Result<Option<SidecarIdentity>> {
    let dir = cfg.sidecar_dir(version)?;
    let record: SidecarRecord = serde_json::from_slice(&fs::read(dir.join("identity.json"))?)?;
    if record.format_version != 1 || record.version != version {
        return Err(invalid("invalid sidecar record"));
    }
    Ok(record.sidecar)
}

pub fn saved_sidecar(cfg: &Config, version: &str) -> Result<Option<PathBuf>> {
    let dir = cfg.sidecar_dir(version)?;
    match saved_sidecar_identity(cfg, version)? {
        Some(identity) => {
            let path = dir.join(SIDECAR_NAME);
            verify(&fs::read(&path)?, &identity)?;
            Ok(Some(path))
        }
        None => Ok(None),
    }
}

/// Observe without adopting or rewriting anything. A missing record is allowed
/// for installations made before the native installer; once recorded, explicit
/// absence and the exact saved bytes are part of the managed installation.
pub fn check_installed_sidecar(cfg: &Config, version: &str) -> Result<()> {
    let installed = match fs::symlink_metadata(&cfg.sidecar) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            Some(fs::read(&cfg.sidecar)?)
        }
        Ok(_) => return Err(invalid("installed sidecar is not a regular file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let dir = cfg.sidecar_dir(version)?;
    if !k_carrier::storage::exists(&dir)? {
        return Ok(());
    }
    // An existing cache directory with no identity is interrupted/corrupt
    // native state, not evidence of a legacy installation without a sidecar.
    match (saved_sidecar(cfg, version)?, installed) {
        (None, None) => Ok(()),
        (Some(saved), Some(installed)) if fs::read(&saved)? == installed => Ok(()),
        _ => Err(invalid("installed sidecar differs from its saved identity")),
    }
}

/// Adopt the sidecar belonging to an existing, self-checked installation before
/// its first native transaction. Existing records retain their original identity.
/// Caller holds both product and K gates, and has proved installed == stable
/// for a pre-existing managed installation (or is bootstrapping trusted bytes).
pub fn adopt_installed_sidecar(cfg: &Config, version: &str) -> Result<()> {
    let dir = cfg.sidecar_dir(version)?;
    let record_path = dir.join("identity.json");
    if k_carrier::storage::exists(&record_path)? {
        check_installed_sidecar(cfg, version)?;
        return Ok(());
    }
    let bytes = match fs::symlink_metadata(&cfg.sidecar) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            Some(fs::read(&cfg.sidecar)?)
        }
        Ok(_) => return Err(invalid("installed sidecar is not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    ensure_dir(&dir)?;
    let sidecar = match bytes {
        Some(bytes) => {
            let identity = SidecarIdentity {
                sha256: sha256(&bytes),
                size: bytes.len() as u64,
            };
            write_durable(&dir.join(SIDECAR_NAME), &bytes, false)?;
            Some(identity)
        }
        None => None,
    };
    write_json(
        &record_path,
        &SidecarRecord {
            format_version: 1,
            version: version.into(),
            sidecar,
        },
    )
}

/// `ends`: when the request's downloads end (`download_deadline`), shared
/// with the Raft Computer download after it on a fresh install.
/// A download's last transfer goes to `phases` (`SIDECAR_DOWNLOAD_KEY`).
pub async fn acquire_sidecar(
    cfg: &Config,
    manifest: &Manifest,
    ends: Instant,
    phases: &PhaseLog,
) -> Result<Option<PathBuf>> {
    let dir = cfg.sidecar_dir(&manifest.version)?;
    ensure_dir(&dir)?;
    let record = SidecarRecord {
        format_version: 1,
        version: manifest.version.clone(),
        sidecar: manifest.sidecar.as_ref().map(|r| SidecarIdentity {
            sha256: r.sha256.clone(),
            size: r.size,
        }),
    };
    let record_path = dir.join("identity.json");
    match fs::read(&record_path) {
        Ok(bytes) => {
            let old: SidecarRecord = serde_json::from_slice(&bytes)?;
            if old != record {
                return Err(invalid(
                    "release sidecar identity changed for an immutable version",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let path = match (&manifest.sidecar, &record.sidecar) {
        (Some(release), Some(identity)) => {
            let path = dir.join(SIDECAR_NAME);
            if !fs::read(&path).is_ok_and(|bytes| verify(&bytes, identity).is_ok()) {
                let bytes = download(
                    phases,
                    SIDECAR_DOWNLOAD_KEY,
                    release,
                    &dir,
                    "Raft Computer support file",
                    ends,
                )
                .await?;
                write_durable(&path, &bytes, false)?;
            }
            Some(path)
        }
        (None, None) => None,
        _ => return Err(invalid("invalid sidecar identity")),
    };
    write_json(&record_path, &record)?;
    Ok(path)
}

pub struct PreparedArtifact {
    // Own the staging directory until bootstrap has consumed its bytes.
    _directory: tempfile::TempDir,
    pub path: PathBuf,
    pub version: String,
    pub sidecar_quarantine: Option<PathBuf>,
}

pub async fn acquire(
    cfg: &Config,
    manifest: &Manifest,
    phases: &crate::report::PhaseLog,
) -> Result<PreparedArtifact> {
    version::exact(&manifest.version)?;
    let scratch = cfg.scratch();
    ensure_dir(&scratch)?;
    // One deadline for both downloads: they share the first worker.
    let ends = download_deadline();
    let sidecar = acquire_sidecar(cfg, manifest, ends, phases).await?;
    let bytes = download(
        phases,
        CANDIDATE_DOWNLOAD_KEY,
        &manifest.release,
        &scratch,
        "Raft Computer",
        ends,
    )
    .await?;
    check_platform(&bytes)?;
    let directory = tempfile::Builder::new()
        .prefix("candidate-")
        .tempdir_in(&scratch)?;
    let path = directory.path().join(BIN_NAME);
    write_durable(&path, &bytes, true)?;
    if let Some(sidecar) = sidecar {
        write_durable(
            &directory.path().join(SIDECAR_NAME),
            &fs::read(sidecar)?,
            false,
        )?;
    }
    self_check(&path, cfg, &manifest.version, phases).await?;
    Ok(PreparedArtifact {
        _directory: directory,
        path,
        version: manifest.version.clone(),
        sidecar_quarantine: None,
    })
}

/// Repair prepares a complete candidate independently of a damaged sidecar
/// cache. Only after download and self-check succeed may the old cache move
/// aside; product data and the installed binary remain untouched here.
pub async fn acquire_repair(
    cfg: &Config,
    manifest: &Manifest,
    phases: &crate::report::PhaseLog,
) -> Result<PreparedArtifact> {
    version::exact(&manifest.version)?;
    ensure_dir(&cfg.scratch())?;
    let ends = download_deadline();
    // The package may be here already, for the upgrade this repair replaces:
    // a connection that cannot download it would fail every repair. The
    // downloader checks its digest and downloads what does not match, so a
    // cache that cannot be used only means a download.
    let _ = crate::prefetch::place_in(cfg, manifest, &cfg.scratch());
    let bytes = download(
        phases,
        CANDIDATE_DOWNLOAD_KEY,
        &manifest.release,
        &cfg.scratch(),
        "Raft Computer",
        ends,
    )
    .await?;
    check_platform(&bytes)?;
    let directory = tempfile::Builder::new()
        .prefix("repair-candidate-")
        .tempdir_in(cfg.scratch())?;
    let path = directory.path().join(BIN_NAME);
    write_durable(&path, &bytes, true)?;
    let sidecar = match &manifest.sidecar {
        Some(release) => {
            // Only bytes that match this release are reused.
            let saved = fs::read(cfg.sidecar_dir(&manifest.version)?.join(SIDECAR_NAME))
                .ok()
                .filter(|bytes| {
                    k_carrier::artifact::verify(bytes, release.size, &release.sha256).is_ok()
                });
            let bytes = match saved {
                Some(bytes) => bytes,
                None => {
                    download(
                        phases,
                        SIDECAR_DOWNLOAD_KEY,
                        release,
                        &cfg.scratch(),
                        "Raft Computer support file",
                        ends,
                    )
                    .await?
                }
            };
            write_durable(&directory.path().join(SIDECAR_NAME), &bytes, false)?;
            Some(bytes)
        }
        None => None,
    };
    self_check(&path, cfg, &manifest.version, phases).await?;
    let record = SidecarRecord {
        format_version: 1,
        version: manifest.version.clone(),
        sidecar: manifest.sidecar.as_ref().map(|release| SidecarIdentity {
            sha256: release.sha256.clone(),
            size: release.size,
        }),
    };
    let cache = cfg.sidecar_dir(&manifest.version)?;
    if let Ok(bytes) = fs::read(cache.join("identity.json"))
        && let Ok(old) = serde_json::from_slice::<SidecarRecord>(&bytes)
        && old.format_version == 1
        && old.version == manifest.version
        && old != record
    {
        return Err(invalid(
            "release sidecar identity changed for an immutable version",
        ));
    }
    // Stage the replacement identity and bytes together before either rename.
    let replacement = directory.path().join("sidecar-cache");
    ensure_dir(&replacement)?;
    if let Some(bytes) = &sidecar {
        write_durable(&replacement.join(SIDECAR_NAME), bytes, false)?;
    }
    write_json(&replacement.join("identity.json"), &record)?;
    let sidecar_quarantine = if k_carrier::storage::exists(&cache)? {
        let meta = fs::symlink_metadata(&cache)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(invalid("sidecar cache is not an owned directory"));
        }
        let destination = cfg.installer_dir.join("quarantine").join(format!(
            "sidecar-{}-{}",
            manifest.version,
            uuid::Uuid::new_v4()
        ));
        ensure_dir(
            destination
                .parent()
                .ok_or_else(|| invalid("sidecar quarantine directory missing"))?,
        )?;
        k_carrier::storage::rename_durable(&cache, &destination)?;
        Some(destination)
    } else {
        None
    };
    ensure_dir(
        cache
            .parent()
            .ok_or_else(|| invalid("sidecar cache directory missing"))?,
    )?;
    k_carrier::storage::rename_durable(&replacement, &cache)?;
    Ok(PreparedArtifact {
        _directory: directory,
        path,
        version: manifest.version.clone(),
        sidecar_quarantine,
    })
}

/// K calls this on its staged incoming binary before it writes handover intent.
pub async fn check_candidate(
    cfg: &Config,
    path: &Path,
    release: &Release,
    phases: &crate::report::PhaseLog,
) -> Result<()> {
    let bytes = fs::read(path)?;
    check_platform(&bytes)?;
    // Keep product sidecars out of K's incoming/slot layout. Execute an exact
    // copy beside its verified sidecar in installer-owned temporary staging.
    let scratch = cfg.scratch();
    ensure_dir(&scratch)?;
    let directory = tempfile::Builder::new()
        .prefix("candidate-check-")
        .tempdir_in(scratch)?;
    let candidate = directory.path().join(BIN_NAME);
    write_durable(&candidate, &bytes, true)?;
    if let Some(sidecar) = saved_sidecar(cfg, &release.version)? {
        write_durable(
            &directory.path().join(SIDECAR_NAME),
            &fs::read(sidecar)?,
            false,
        )?;
    }
    self_check(&candidate, cfg, &release.version, phases).await
}

/// Error prefixes of a candidate that failed its first check, kept in the
/// receipt's diagnostic (K records an upgrade's candidate error as text) and
/// read back by `candidate_check_failure`.
pub const CANDIDATE_CHECK_TIMED_OUT: &str = "CANDIDATE_CHECK_TIMED_OUT";
pub const CANDIDATE_CHECK_FAILED: &str = "CANDIDATE_CHECK_FAILED";

/// The first execution of a just-written candidate: `--version` must name
/// the selected version within `computer::FIRST_RUN_BUDGET`. Timed as the
/// `candidate_check` phase.
pub(crate) async fn self_check(
    path: &Path,
    cfg: &Config,
    expected: &str,
    phases: &crate::report::PhaseLog,
) -> Result<()> {
    let started = std::time::Instant::now();
    let report = computer::first_run_report(path, cfg).await;
    phases.add("candidate_check", started.elapsed());
    candidate_check_result(report, expected)
}

/// A candidate's `--version` result, in the words `candidate_check_failure`
/// reads back.
fn candidate_check_result(
    report: Result<k_carrier::state::Evidence>,
    expected: &str,
) -> Result<()> {
    match report {
        Ok(evidence) if version::reports(expected, &evidence.version) => Ok(()),
        Ok(evidence) => Err(invalid(format!(
            "{CANDIDATE_CHECK_FAILED}: candidate self-report version mismatch: it reported {} instead of {expected}",
            evidence.version
        ))),
        Err(error) if computer::timed_out(&error) => {
            Err(invalid(format!("{CANDIDATE_CHECK_TIMED_OUT}: {error}")))
        }
        Err(crate::Error::Invalid(message)) => {
            Err(invalid(format!("{CANDIDATE_CHECK_FAILED}: {message}")))
        }
        Err(error) => Err(error),
    }
}

/// The receipt code of a candidate check failure named in `message` (an
/// error's text, or a diagnostic that carries it), if it is one.
pub fn candidate_check_failure(message: &str) -> Option<crate::report::FailureCode> {
    use crate::report::FailureCode;
    if message.contains(CANDIDATE_CHECK_TIMED_OUT) {
        Some(FailureCode::CandidateCheckTimedOut)
    } else if message.contains(CANDIDATE_CHECK_FAILED) {
        Some(FailureCode::CandidateCheckFailed)
    } else {
        None
    }
}

#[cfg(test)]
mod progress_tests {
    use super::progress_line;

    #[test]
    fn progress_line_draws_a_fixed_width_bar() {
        assert_eq!(
            progress_line("Raft Computer", 0),
            "Downloading Raft Computer [------------------------------]   0%"
        );
        assert_eq!(
            progress_line("Raft Computer", 42),
            "Downloading Raft Computer [############------------------]  42%"
        );
        assert_eq!(
            progress_line("Raft Computer", 100),
            "Downloading Raft Computer [##############################] 100%"
        );
        assert_eq!(progress_line("x", 250), progress_line("x", 100));
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    /// What the test server does with one connection.
    #[derive(Clone, Copy)]
    enum Reply {
        /// Read the request and never answer.
        Stall,
        /// Answer 200 with the full length but send only the first `n` bytes, then close.
        Drop(usize),
        /// Answer with this status and no body.
        Status(u16),
        /// Answer the request in full, honouring a Range header.
        Serve,
        /// Answer 200 with the whole body, ignoring a Range header.
        Full,
        /// Answer 206 from the first byte, whatever the Range header asks.
        Shifted,
        /// Answer 302 to `/object` on this server, as Hands redirects a
        /// release download to a presigned object-storage URL.
        Redirect,
        /// Answer as `Serve` (honouring a Range header), `piece` bytes at a
        /// time with `pause_ms` between them.
        Trickle { piece: usize, pause_ms: u64 },
        /// Answer as `Serve`, send `n` bytes of the body, then keep the
        /// connection open and send nothing more.
        StallAfter(usize),
        /// As `Trickle` for `pieces` pieces, then as `StallAfter`.
        TrickleThenStall {
            piece: usize,
            pause_ms: u64,
            pieces: usize,
        },
    }

    struct Server {
        url: String,
        requests: mpsc::Receiver<String>,
    }

    impl Server {
        fn start(body: Vec<u8>, script: Vec<Reply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/file", listener.local_addr().unwrap());
            let (sender, requests) = mpsc::channel();
            std::thread::spawn(move || {
                let mut held = Vec::new();
                for reply in script {
                    let Ok((mut stream, _)) = listener.accept() else {
                        return;
                    };
                    let request = read_request(&mut stream);
                    let _ = sender.send(request.clone());
                    match reply {
                        Reply::Stall => held.push(stream),
                        Reply::Drop(n) => {
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(&body[..n]);
                            let _ = stream.flush();
                        }
                        Reply::Status(status) => {
                            let _ = write!(
                                stream,
                                "HTTP/1.1 {status} Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                        }
                        Reply::Serve => serve(&mut stream, &request, &body),
                        Reply::Full => serve(&mut stream, "", &body),
                        Reply::Shifted => serve(&mut stream, "range: bytes=0-", &body),
                        Reply::Redirect => {
                            let _ = write!(
                                stream,
                                "HTTP/1.1 302 Found\r\nLocation: /object\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                        }
                        Reply::Trickle { piece, pause_ms } => {
                            let rest = head(&mut stream, &request, &body);
                            for part in rest.chunks(piece) {
                                std::thread::sleep(Duration::from_millis(pause_ms));
                                if stream
                                    .write_all(part)
                                    .and_then(|()| stream.flush())
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Reply::TrickleThenStall {
                            piece,
                            pause_ms,
                            pieces,
                        } => {
                            let rest = head(&mut stream, &request, &body);
                            for part in rest.chunks(piece).take(pieces) {
                                std::thread::sleep(Duration::from_millis(pause_ms));
                                let _ = stream.write_all(part).and_then(|()| stream.flush());
                            }
                            held.push(stream);
                        }
                        Reply::StallAfter(n) => {
                            let rest = head(&mut stream, &request, &body);
                            let _ = stream.write_all(&rest[..n.min(rest.len())]);
                            let _ = stream.flush();
                            held.push(stream);
                        }
                    }
                }
                // A stalled connection stays open after the script ends, so
                // the last attempt sees a stall, not a closed connection.
                if !held.is_empty() {
                    std::thread::sleep(Duration::from_secs(60));
                }
            });
            Self { url, requests }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.try_iter().collect()
        }
    }

    fn read_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0_u8; 1];
        while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
            request.push(byte[0]);
        }
        String::from_utf8_lossy(&request).to_ascii_lowercase()
    }

    fn serve(stream: &mut TcpStream, request: &str, body: &[u8]) {
        let rest = head(stream, request, body);
        let _ = stream.write_all(rest);
        let _ = stream.flush();
    }

    /// Write the status line and headers for `request` (200, or 206 for a
    /// Range header) and return the body bytes that answer it.
    fn head<'a>(stream: &mut impl Write, request: &str, body: &'a [u8]) -> &'a [u8] {
        let offset = request
            .lines()
            .find_map(|line| line.strip_prefix("range: bytes="))
            .and_then(|range| range.trim().strip_suffix('-'))
            .and_then(|first| first.parse::<usize>().ok());
        let _ = match offset {
            Some(first) => write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {first}-{}/{}\r\nConnection: close\r\n\r\n",
                body.len() - first,
                body.len() - 1,
                body.len()
            ),
            None => write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            ),
        };
        let _ = stream.flush();
        &body[offset.unwrap_or(0)..]
    }

    fn body() -> Vec<u8> {
        (0..64 * 1024).map(|i| (i % 251) as u8).collect()
    }

    fn release(url: &str, body: &[u8]) -> Release {
        Release {
            version: "1.0.0".into(),
            url: url.into(),
            sha256: sha256(body),
            size: body.len() as u64,
            gzip: None,
        }
    }

    /// A client that ignores any proxy in the test environment, and a short
    /// first-response allowance so a stall costs the test little time.
    fn downloader() -> Downloader {
        Downloader {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            policy: TransferPolicy {
                response_ms: 500,
                idle_ms: 500,
                ..TransferPolicy::default()
            },
            report: None,
        }
    }

    const NO_WAIT: [Duration; 4] = [Duration::from_millis(10); 4];

    /// The Range header of a retry after `Reply::Drop(20_000)`.
    const RESUMED: &str = "range: bytes=20000-";

    async fn fetch(server: &Server, body: &[u8], dir: &Path) -> Result<Vec<u8>> {
        fetch_within(server, body, dir, DOWNLOAD_CAP).await
    }

    async fn fetch_within(
        server: &Server,
        body: &[u8],
        dir: &Path,
        deadline: Duration,
    ) -> Result<Vec<u8>> {
        download_with_retries(
            &downloader(),
            None,
            &release(&server.url, body),
            dir,
            "Raft Computer support file",
            &NO_WAIT,
            Instant::now() + deadline,
        )
        .await
    }

    #[tokio::test]
    async fn a_dropped_connection_is_retried_from_the_partial_file() {
        let body = body();
        let server = Server::start(body.clone(), vec![Reply::Drop(20_000), Reply::Serve]);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fetch(&server, &body, dir.path()).await.unwrap(), body);
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(!requests[0].contains("range:"), "{}", requests[0]);
        assert!(
            requests[1].contains("range: bytes=20000-"),
            "the retry resumes: {}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn a_stalled_response_and_a_server_error_are_retried() {
        let body = body();
        let server = Server::start(
            body.clone(),
            vec![Reply::Stall, Reply::Status(503), Reply::Serve],
        );
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fetch(&server, &body, dir.path()).await.unwrap(), body);
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn five_transient_failures_fail_the_download() {
        let body = body();
        let server = Server::start(
            body.clone(),
            vec![
                Reply::Status(502),
                Reply::Status(503),
                Reply::Status(500),
                Reply::Status(503),
                Reply::Status(504),
                Reply::Serve,
            ],
        );
        let dir = tempfile::tempdir().unwrap();
        let error = fetch(&server, &body, dir.path()).await.unwrap_err();
        assert!(is_download_failure(&error), "{error}");
        assert!(error.to_string().contains("HTTP 504"), "{error}");
        assert_eq!(server.requests().len(), 5);
    }

    #[tokio::test]
    async fn a_resume_answered_in_full_starts_over() {
        let body = body();
        let server = Server::start(body.clone(), vec![Reply::Drop(20_000), Reply::Full]);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fetch(&server, &body, dir.path()).await.unwrap(), body);
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[1].contains(RESUMED), "{requests:?}");
    }

    // A 416, or a 206 that does not continue the partial file, used to be
    // final and left that file behind: every later run failed the same way.
    #[tokio::test]
    async fn a_refused_resume_starts_over_from_the_first_byte() {
        for refusal in [Reply::Status(416), Reply::Shifted] {
            let body = body();
            let server = Server::start(
                body.clone(),
                vec![Reply::Drop(20_000), refusal, Reply::Serve],
            );
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(fetch(&server, &body, dir.path()).await.unwrap(), body);
            let requests = server.requests();
            assert_eq!(requests.len(), 3, "{requests:?}");
            assert!(requests[1].contains(RESUMED), "{requests:?}");
            assert!(!requests[2].contains("range:"), "{requests:?}");
        }
    }

    #[tokio::test]
    async fn a_refused_resume_on_the_last_attempt_leaves_no_partial_file() {
        let body = body();
        let script = vec![Reply::Drop(20_000), Reply::Status(416)];
        let server = Server::start(body.clone(), script);
        let dir = tempfile::tempdir().unwrap();
        let release = release(&server.url, &body);
        let retry = [Duration::from_millis(10)];
        let label = "Raft Computer";
        let downloader = downloader();
        let ends = download_deadline();
        let fetched =
            download_with_retries(&downloader, None, &release, dir.path(), label, &retry, ends);
        let error = fetched.await.unwrap_err();
        assert!(error.to_string().contains("HTTP 416"), "{error}");
        assert_eq!(server.requests().len(), 2);
        assert!(!partial_path(dir.path(), &server.url).exists());
    }

    // Hands redirects a release download to a presigned URL, which may have
    // expired by the time a resume is sent: the fetch restarts from the
    // release URL (a fresh redirect) once.
    #[tokio::test]
    async fn a_resume_follows_the_redirect_and_a_forbidden_one_restarts_once() {
        let body = body();
        let server = Server::start(
            body.clone(),
            vec![
                Reply::Drop(20_000),
                Reply::Redirect,
                Reply::Status(403),
                Reply::Redirect,
                Reply::Serve,
            ],
        );
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fetch(&server, &body, dir.path()).await.unwrap(), body);
        let requests = server.requests();
        assert_eq!(requests.len(), 5, "{requests:?}");
        assert!(requests[2].starts_with("get /object "), "{requests:?}");
        assert!(
            requests[2].contains(RESUMED),
            "the Range header reaches the redirect target: {requests:?}"
        );
        assert!(!requests[3].contains("range:"), "{requests:?}");
        assert!(!requests[4].contains("range:"), "{requests:?}");

        // A second forbidden resume is final, as a 403 without one is.
        let server = Server::start(
            body.clone(),
            vec![
                Reply::Drop(20_000),
                Reply::Status(403),
                Reply::Drop(20_000),
                Reply::Status(403),
                Reply::Serve,
            ],
        );
        let dir = tempfile::tempdir().unwrap();
        let error = fetch(&server, &body, dir.path()).await.unwrap_err();
        assert!(error.to_string().contains("HTTP 403"), "{error}");
        assert_eq!(server.requests().len(), 4);
        let server = Server::start(body.clone(), vec![Reply::Status(403), Reply::Serve]);
        let dir = tempfile::tempdir().unwrap();
        let error = fetch(&server, &body, dir.path()).await.unwrap_err();
        assert!(error.to_string().contains("HTTP 403"), "{error}");
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_resumed_file_that_does_not_match_fails_and_is_removed() {
        let body = body();
        // The first 20000 bytes match; the resumed rest does not.
        let mut served = body.clone();
        *served.last_mut().unwrap() ^= 1;
        let server = Server::start(
            served,
            vec![Reply::Drop(20_000), Reply::Serve, Reply::Serve],
        );
        let dir = tempfile::tempdir().unwrap();
        let error = fetch(&server, &body, dir.path()).await.unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("does not match the published release"),
            "{message}"
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[1].contains(RESUMED), "{requests:?}");
        assert!(!partial_path(dir.path(), &server.url).exists());
    }

    #[test]
    fn a_refused_resume_is_told_from_other_failures() {
        for message in [
            "DOWNLOAD_FAILED: HTTP 416 Range Not Satisfiable",
            "DOWNLOAD_FAILED: mismatched Content-Range",
            "DOWNLOAD_FAILED: missing Content-Range",
            "DOWNLOAD_FAILED: invalid Content-Range",
        ] {
            assert!(resume_refused(&invalid(message)), "{message}");
        }
        for message in [
            "DOWNLOAD_FAILED: HTTP 403 Forbidden",
            "DOWNLOAD_FAILED: idle timeout",
            "SHA256_MISMATCH",
        ] {
            assert!(!resume_refused(&invalid(message)), "{message}");
        }
        let refused = invalid("DOWNLOAD_FAILED: HTTP 403 Forbidden");
        assert!(forbidden(&refused));
        let not_found = invalid("DOWNLOAD_FAILED: HTTP 404 Not Found");
        assert!(!forbidden(&not_found));
    }

    #[tokio::test]
    async fn a_refusal_is_not_retried() {
        let body = body();
        let server = Server::start(body.clone(), vec![Reply::Status(404), Reply::Serve]);
        let dir = tempfile::tempdir().unwrap();
        let error = fetch(&server, &body, dir.path()).await.unwrap_err();
        assert!(error.to_string().contains("HTTP 404"), "{error}");
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn every_attempt_reports_its_transfer_and_the_failed_one_is_kept() {
        let body = body();
        let server = Server::start(
            body.clone(),
            vec![Reply::StallAfter(1000), Reply::Status(404)],
        );
        let dir = tempfile::tempdir().unwrap();
        let phases = PhaseLog::default();
        let downloader = Downloader {
            report: Some(phases.transfer_sink(SIDECAR_DOWNLOAD_KEY)),
            ..downloader()
        };
        let error = download_with_retries(
            &downloader,
            Some(&phases.progress_sink(SIDECAR_DOWNLOAD_KEY)),
            &release(&server.url, &body),
            dir.path(),
            "Raft Computer support file",
            &NO_WAIT,
            Instant::now() + DOWNLOAD_CAP,
        )
        .await
        .unwrap_err();
        let error = error.to_string();
        assert!(error.contains("HTTP 404"), "{error}");
        // The failure ends with how far the download got: the 1000 bytes
        // the stalled attempt left on disk, of 65536, after two attempts.
        let (sentence, fields) = error.split_once(" [").unwrap();
        assert!(
            sentence.ends_with(": the server returned HTTP 404 Not Found"),
            "{error}"
        );
        let elapsed = fields
            .strip_prefix("received_bytes=1000 total_bytes=65536 attempt=2 elapsed_ms=")
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or_else(|| panic!("{error}"));
        assert!(elapsed.parse::<u64>().unwrap() >= 500, "{error}");
        assert_eq!(
            progress_suffix(&error),
            Some(format!(" [{fields}").as_str())
        );
        let mut detail = std::collections::BTreeMap::new();
        phases.drain_into(&mut detail);
        let line = &detail[SIDECAR_DOWNLOAD_KEY];
        assert!(
            line.starts_with("no cf-ray, HTTP 404, ")
                && line
                    .contains(" ms, received_bytes=1000 total_bytes=65536 attempt=2 elapsed_ms="),
            "{line}"
        );
        assert!(!detail.contains_key(CANDIDATE_DOWNLOAD_KEY));
    }

    #[tokio::test]
    async fn bytes_that_do_not_match_the_release_are_not_retried() {
        let body = body();
        let mut other = body.clone();
        other[0] ^= 1;
        let server = Server::start(other, vec![Reply::Serve, Reply::Serve]);
        let dir = tempfile::tempdir().unwrap();
        let error = fetch(&server, &body, dir.path()).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not match the published release"),
            "{error}"
        );
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn transient_failures_are_told_from_final_ones() {
        for message in [
            "DOWNLOAD_FAILED: response timeout",
            "DOWNLOAD_FAILED: idle timeout",
            "DOWNLOAD_FAILED: overall timeout",
            "DOWNLOAD_FAILED: HTTP 500 Internal Server Error",
            "DOWNLOAD_FAILED: HTTP 503 Service Unavailable",
        ] {
            assert!(transient(&invalid(message)), "{message}");
        }
        for message in [
            "DOWNLOAD_FAILED: HTTP 404 Not Found",
            "DOWNLOAD_FAILED: HTTP 403 Forbidden",
            "DOWNLOAD_FAILED: mismatched Content-Range",
            "SHA256_MISMATCH",
            "SIZE_MISMATCH: response exceeds declared size",
            "MANIFEST_INVALID",
        ] {
            assert!(!transient(&invalid(message)), "{message}");
        }
        assert!(!transient(&crate::Error::Io(std::io::Error::other("disk"))));
    }

    #[tokio::test]
    async fn a_refused_connection_is_transient() {
        // Bound but never listening: connections are refused, and the port stays
        // ours, so a test running in parallel cannot start a server on it.
        let socket =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        socket
            .bind(
                &"127.0.0.1:0"
                    .parse::<std::net::SocketAddr>()
                    .unwrap()
                    .into(),
            )
            .unwrap();
        let port = socket.local_addr().unwrap().as_socket().unwrap().port();
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(transient(&crate::Error::Http(error)));
    }

    /// A transfer that keeps receiving data is not stalled, however long
    /// it takes: here eight times the stall timeout, in 2 KiB pieces.
    #[tokio::test]
    async fn a_slow_transfer_that_keeps_receiving_data_completes() {
        let body = body();
        let trickle = Reply::Trickle {
            piece: 2 * 1024,
            pause_ms: 125,
        };
        let server = Server::start(body.clone(), vec![trickle]);
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        assert_eq!(fetch(&server, &body, dir.path()).await.unwrap(), body);
        assert!(
            started.elapsed() >= Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(server.requests().len(), 1, "one attempt, never stalled");
    }

    /// 11-15: a transfer that stops sending mid-body ends after the stall
    /// timeout, not at its overall budget; each retry resumes where it
    /// stopped, and the last one fails as stalled.
    #[tokio::test]
    async fn a_transfer_that_stops_sending_fails_fast_as_stalled() {
        let body = body();
        let script = vec![Reply::StallAfter(10_000); 5];
        let server = Server::start(body.clone(), script);
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let error = fetch(&server, &body, dir.path()).await.unwrap_err();
        // Five attempts of 500 ms each, far from the deadline.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert!(is_download_failure(&error), "{error}");
        assert!(download_stalled(&error.to_string()), "{error}");
        let text = error.to_string();
        let sentence = format!(
            "Could not download Raft Computer support file from {}: the download stopped receiving data for 30 s; check this computer's internet connection",
            server.url
        );
        // The sentence, then exactly how far it got: 50000 bytes on disk
        // (five times 10000, each attempt resuming) of 65536, five attempts.
        let elapsed = text
            .strip_prefix(&format!(
                "{sentence} [received_bytes=50000 total_bytes=65536 attempt=5 elapsed_ms="
            ))
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(elapsed.parse::<u64>().unwrap() < 10_000, "{text}");
        // A stall's receipt reason is its fixed text, then the same fields.
        let (_, (code, reason)) = crate::operation::failed_untouched(&error, "1.48.0");
        assert_eq!(code, crate::report::FailureCode::DownloadStalled);
        assert_eq!(
            reason,
            format!(
                "The Raft Computer download stopped receiving data. Check this computer's internet connection and try again.{}",
                progress_suffix(&text).unwrap()
            )
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 5, "{requests:?}");
        assert!(!requests[0].contains("range:"), "{requests:?}");
        for (attempt, request) in requests.iter().enumerate().skip(1) {
            let resumed = format!("range: bytes={}-", attempt * 10_000);
            assert!(request.contains(&resumed), "{attempt}: {requests:?}");
        }
        // The partial file is kept: the next run resumes from it.
        let partial = partial_path(dir.path(), &server.url);
        assert_eq!(fs::metadata(partial).unwrap().len(), 50_000);
    }

    #[tokio::test]
    async fn a_stalled_transfer_resumes_and_completes() {
        let body = body();
        let script = vec![Reply::StallAfter(20_000), Reply::Serve];
        let server = Server::start(body.clone(), script);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fetch(&server, &body, dir.path()).await.unwrap(), body);
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[1].contains(RESUMED), "{requests:?}");
    }

    /// Retries never run past the deadline: a transfer still trickling at
    /// it fails then, not one attempt's size-based budget later.
    #[tokio::test]
    async fn the_deadline_bounds_every_attempt_together() {
        let body = body();
        let trickle = Reply::Trickle {
            piece: 1024,
            pause_ms: 100,
        };
        let server = Server::start(body.clone(), vec![trickle; 5]);
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let deadline = Duration::from_millis(1500);
        let error = fetch_within(&server, &body, dir.path(), deadline)
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert!(!download_stalled(&error.to_string()), "{error}");
        assert!(
            error.to_string().contains(
                "the connection was too slow to finish the download in time [received_bytes="
            ),
            "{error}"
        );
        assert_eq!(server.requests().len(), 1);
    }

    /// A retry gets what is left of the deadline, not a new one: the first
    /// attempt runs ~2.5 s (2 s of data, then a stall), the second trickles
    /// past the deadline and ends at it (4 s), not 4 s after it began.
    #[tokio::test]
    async fn a_retry_gets_only_the_time_left() {
        let body = body();
        let script = vec![
            Reply::TrickleThenStall {
                piece: 1024,
                pause_ms: 200,
                pieces: 10,
            },
            Reply::Trickle {
                piece: 1024,
                pause_ms: 100,
            },
        ];
        let server = Server::start(body.clone(), script);
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let deadline = Duration::from_secs(4);
        let error = fetch_within(&server, &body, dir.path(), deadline)
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(3900), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(5500), "{elapsed:?}");
        assert!(
            error.to_string().contains(
                "the connection was too slow to finish the download in time [received_bytes="
            ),
            "{error}"
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[1].contains("range: bytes=10240-"), "{requests:?}");
        // The bytes received count the resumed prefix: the partial file.
        let partial = fs::metadata(partial_path(dir.path(), &server.url))
            .unwrap()
            .len();
        assert!(partial > 10_240, "{partial}");
        let text = error.to_string();
        assert!(
            text.contains(&format!(
                " [received_bytes={partial} total_bytes=65536 attempt=2 elapsed_ms="
            )),
            "{text}"
        );
    }

    /// An attempt is bounded by what is left of the deadline, whatever the
    /// size (K's default gives ~14 minutes to 53 MB, 30 to 150 MB), and
    /// keeps the first-response and stall timeouts it is given.
    #[test]
    fn an_attempt_gets_the_rest_of_the_deadline_whatever_its_size() {
        let policy = crate::source::downloader().unwrap().policy;
        assert_eq!(policy.idle_ms, 30_000);
        let default = TransferPolicy::default();
        assert!(default.budgets(53_000_000).unwrap().overall_ms > 13 * 60_000);
        for size in [1024 * 1024_u64, 5 * 1024 * 1024, 53_000_000, 150_000_000] {
            for remaining in [DOWNLOAD_CAP, Duration::from_secs(45)] {
                let budgets = attempt_policy(policy, remaining).budgets(size).unwrap();
                assert_eq!(budgets.overall_ms, remaining.as_millis() as u64, "{size}");
                assert_eq!(budgets.response_ms, policy.response_ms);
                assert_eq!(budgets.idle_ms, policy.idle_ms);
            }
        }
    }

    #[test]
    fn a_stall_is_told_from_other_failures() {
        assert!(download_stalled("DOWNLOAD_FAILED: idle timeout"));
        assert!(download_stalled(
            "upgrade still requires recovery: DOWNLOAD_FAILED: idle timeout"
        ));
        let release = release("https://hands.example/dl/file", b"x");
        let named =
            named_download_failure("Raft Computer", &release, "DOWNLOAD_FAILED: idle timeout")
                .unwrap();
        assert!(download_stalled(&named), "{named}");
        for message in [
            "DOWNLOAD_FAILED: overall timeout",
            "DOWNLOAD_FAILED: response timeout",
            "DOWNLOAD_FAILED: HTTP 503 Service Unavailable",
            "stopped receiving data",
        ] {
            assert!(!download_stalled(message), "{message}");
        }
    }

    fn upgrade_cfg() -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::load().unwrap();
        cfg.state_home = dir.path().to_path_buf();
        cfg.k_state = dir.path().join("computer/k");
        cfg.installer_dir = dir.path().join("computer/installer");
        (dir, cfg)
    }

    fn upgrade_manifest(url: &str, body: &[u8]) -> Manifest {
        Manifest {
            version: "1.48.0".into(),
            release: release(url, body),
            sidecar: None,
        }
    }

    /// Production (1.25.19 -> 1.48.0): K fetched an upgrade's candidate in
    /// one attempt, so one cut body or stall failed the upgrade. Now a
    /// dropped body and a stall are retried, each attempt resuming where
    /// the last stopped, and K then uses the stored package without a
    /// request.
    #[tokio::test]
    async fn an_upgrade_candidate_is_retried_resumed_and_handed_to_k() {
        let body = body();
        let script = vec![Reply::Drop(20_000), Reply::StallAfter(10_000), Reply::Serve];
        let server = Server::start(body.clone(), script);
        let (_dir, cfg) = upgrade_cfg();
        let manifest = upgrade_manifest(&server.url, &body);
        let ends = Instant::now() + DOWNLOAD_CAP;
        let unusable =
            fetch_upgrade_candidate(&cfg, &manifest, &downloader(), None, &NO_WAIT, ends)
                .await
                .unwrap();
        assert!(unusable.is_none(), "{unusable:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(!requests[0].contains("range:"), "{requests:?}");
        assert!(requests[1].contains(RESUMED), "{requests:?}");
        assert!(requests[2].contains("range: bytes=30000-"), "{requests:?}");
        assert!(crate::prefetch::present(&cfg, &manifest).unwrap());
        assert!(!partial_path(&cfg.scratch(), &server.url).exists());

        // The upgrade hands it to K, which uses it without a request.
        assert!(crate::prefetch::place(&cfg, &manifest).unwrap());
        let sent = Arc::new(Mutex::new(0));
        let seen = sent.clone();
        let k = Downloader {
            report: Some(Arc::new(move |_: &k_carrier::artifact::TransferReport| {
                *seen.lock().unwrap() += 1
            })),
            ..downloader()
        };
        let incoming = cfg.k_state.join("incoming");
        let bytes = k
            .download(&manifest.release, Some(&incoming), None)
            .await
            .unwrap();
        assert_eq!(bytes, body);
        assert_eq!(*sent.lock().unwrap(), 0, "K sent no request");
    }

    /// Every attempt failing fails the upgrade as download_failed, in the
    /// words of `download_failure`, not install_failed; the partial file
    /// stays for the next run to resume.
    #[tokio::test]
    async fn an_upgrade_candidate_that_never_arrives_fails_as_download_failed() {
        let body = body();
        let mut script = vec![Reply::Drop(20_000)];
        script.extend([Reply::Status(503); 4]);
        let server = Server::start(body.clone(), script);
        let (_dir, cfg) = upgrade_cfg();
        let manifest = upgrade_manifest(&server.url, &body);
        let ends = Instant::now() + DOWNLOAD_CAP;
        let error = fetch_upgrade_candidate(&cfg, &manifest, &downloader(), None, &NO_WAIT, ends)
            .await
            .unwrap_err();
        assert_eq!(server.requests().len(), 5);
        assert!(is_download_failure(&error), "{error}");
        let (line, (code, reason)) = crate::operation::failed_untouched(&error, "1.48.0");
        assert_eq!(code, crate::report::FailureCode::DownloadFailed);
        assert!(
            reason.starts_with("Could not download Raft Computer from http://127.0.0.1:"),
            "{reason}"
        );
        let (sentence, fields) = reason.split_once(" [").unwrap();
        assert!(
            sentence.ends_with(": the server returned HTTP 503 Service Unavailable"),
            "{reason}"
        );
        // The 20000 bytes of the first attempt stay on disk.
        assert!(
            fields.starts_with("received_bytes=20000 total_bytes=65536 attempt=5 elapsed_ms=")
                && fields.ends_with("]. Nothing was changed."),
            "{reason}"
        );
        assert!(line.ends_with("Nothing was changed. Run the same install command again."));
        assert!(!crate::prefetch::present(&cfg, &manifest).unwrap());
        let partial = partial_path(&cfg.scratch(), &server.url);
        assert_eq!(fs::metadata(partial).unwrap().len(), 20_000);
    }

    /// All attempts and pauses end at the deadline: a transfer that keeps
    /// receiving data too slowly ends there, says the connection was too
    /// slow, and starts no attempt that could not be answered in time.
    #[tokio::test]
    async fn an_upgrade_candidate_download_ends_at_its_deadline() {
        let body = body();
        let trickle = Reply::Trickle {
            piece: 1024,
            pause_ms: 100,
        };
        let server = Server::start(body.clone(), vec![trickle; 5]);
        let (_dir, cfg) = upgrade_cfg();
        let manifest = upgrade_manifest(&server.url, &body);
        let started = Instant::now();
        let deadline = Duration::from_millis(1500);
        let error = fetch_upgrade_candidate(
            &cfg,
            &manifest,
            &downloader(),
            None,
            &NO_WAIT,
            started + deadline,
        )
        .await
        .unwrap_err();
        let elapsed = started.elapsed();
        // tokio's timer wheel has millisecond resolution and may fire a
        // fraction of a millisecond before the requested instant (seen on
        // arm64: 1.499859s for a 1.5s deadline), so allow a few ms early.
        assert!(
            elapsed + Duration::from_millis(5) >= deadline,
            "{elapsed:?}"
        );
        assert!(elapsed < deadline + Duration::from_secs(1), "{elapsed:?}");
        assert_eq!(server.requests().len(), 1, "no attempt after the deadline");
        let (_, (code, reason)) = crate::operation::failed_untouched(&error, "1.48.0");
        assert_eq!(code, crate::report::FailureCode::DownloadFailed);
        assert!(
            reason.contains("the connection was too slow to finish the download in time"),
            "{reason}"
        );
    }

    /// Serves `body` from this runtime, `piece` bytes every `pause` (of
    /// tokio's clock, paused in the tests that use it), answering a Range
    /// request with 206 like `head`. Returns the URL.
    async fn trickling_server(body: Vec<u8>, piece: usize, pause: Duration) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                // Each piece goes out when written: with Nagle's algorithm
                // a small piece would wait for an acknowledgement in real
                // time while the paused clock runs on to a stall.
                stream.set_nodelay(true).unwrap();
                let body = body.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut byte = [0_u8; 1];
                    while !request.ends_with(b"\r\n\r\n")
                        && stream.read(&mut byte).await.unwrap_or(0) == 1
                    {
                        request.push(byte[0]);
                    }
                    let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let mut header = Vec::new();
                    let rest = head(&mut header, &request, &body);
                    if stream.write_all(&header).await.is_err() {
                        return;
                    }
                    for part in rest.chunks(piece) {
                        tokio::time::sleep(pause).await;
                        if stream.write_all(part).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        url
    }

    /// Runs `future` while moving the paused clock on by hand, 50 ms at a
    /// time, and never lets the runtime go idle. Left to itself, a paused
    /// runtime with nothing ready jumps to the next timer even while bytes
    /// are on their way over loopback, so a client's 30 s timeout fires
    /// before it sees a request or a piece the server already sent.
    async fn with_running_clock<F: std::future::Future>(future: F) -> F::Output {
        let clock = async {
            loop {
                // Real time for the kernel to deliver what was written.
                std::thread::sleep(Duration::from_micros(100));
                tokio::time::advance(Duration::from_millis(50)).await;
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            output = future => output,
            () = clock => unreachable!(),
        }
    }

    /// `received_bytes`, `attempt` and `elapsed_ms` of a failure that ends
    /// with exactly ` [received_bytes=<n> total_bytes=65536 attempt=<n>
    /// elapsed_ms=<n>]` (`with_progress`): raw numbers and nothing else.
    fn progress_fields(text: &str) -> (u64, u32, u64) {
        let suffix = progress_suffix(text).unwrap_or_else(|| panic!("{text}"));
        let fields = suffix
            .strip_prefix(" [")
            .and_then(|fields| fields.strip_suffix(']'))
            .unwrap();
        let values: Vec<(&str, &str)> = fields
            .split(' ')
            .map(|field| field.split_once('=').unwrap())
            .collect();
        let names: Vec<&str> = values.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            ["received_bytes", "total_bytes", "attempt", "elapsed_ms"],
            "{text}"
        );
        assert!(
            values
                .iter()
                .all(|(_, value)| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())),
            "{text}"
        );
        assert_eq!(values[1].1, "65536", "{text}");
        (
            values[0].1.parse().unwrap(),
            values[2].1.parse().unwrap(),
            values[3].1.parse().unwrap(),
        )
    }

    /// The real downloader's policy (30 s first response, 30 s stall) on a
    /// client that ignores the environment's proxy, reporting to `phases`.
    fn real_downloader(phases: &PhaseLog) -> Downloader {
        Downloader {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            policy: crate::source::downloader().unwrap().policy,
            report: Some(phases.transfer_sink(CANDIDATE_DOWNLOAD_KEY)),
        }
    }

    /// A link that keeps delivering, however slowly, is not failed by an
    /// average rate. 512 bytes every 2 s (256 B/s) take 256 s for the 64 KiB
    /// candidate: K's size-based budget, which bounded every attempt of an
    /// upgrade's candidate before, was 120 s for it (and ~838 s for the
    /// ~53 MB gzip, which links under ~64 KiB/s did not finish in). Within
    /// `DOWNLOAD_CAP` the one attempt runs to the end.
    #[tokio::test(start_paused = true)]
    async fn a_slow_but_steady_upgrade_candidate_download_succeeds_within_the_cap() {
        let body = body();
        let url = trickling_server(body.clone(), 512, Duration::from_secs(2)).await;
        let (_dir, cfg) = upgrade_cfg();
        let manifest = upgrade_manifest(&url, &body);
        let old_budget = release_downloader(&manifest.release)
            .unwrap()
            .policy
            .budgets(body.len() as u64)
            .unwrap()
            .overall_ms;
        assert!(old_budget < 121_000, "{old_budget}");
        let phases = PhaseLog::default();
        let started = Instant::now();
        let unusable = with_running_clock(acquire_upgrade_candidate_with(
            &cfg,
            &manifest,
            &real_downloader(&phases),
            Some(&phases.progress_sink(CANDIDATE_DOWNLOAD_KEY)),
            download_deadline(),
        ))
        .await
        .unwrap();
        let elapsed = started.elapsed();
        assert!(unusable.is_none(), "{unusable:?}");
        assert!(crate::prefetch::present(&cfg, &manifest).unwrap());
        assert!(elapsed >= Duration::from_secs(256), "{elapsed:?}");
        assert!(
            elapsed > Duration::from_millis(old_budget) * 2,
            "{elapsed:?}"
        );
        assert!(elapsed < DOWNLOAD_CAP, "{elapsed:?}");
        let mut detail = std::collections::BTreeMap::new();
        phases.drain_into(&mut detail);
        let line = &detail[CANDIDATE_DOWNLOAD_KEY];
        assert!(
            line.starts_with("no cf-ray, HTTP 200, 65536 bytes received, ")
                && line
                    .contains(" ms, received_bytes=65536 total_bytes=65536 attempt=1 elapsed_ms="),
            "{line}"
        );
    }

    /// The cap still ends a download that is too slow for it: 64 bytes a
    /// second never stall, and would take 1024 s for 64 KiB. The attempt
    /// ends at `DOWNLOAD_CAP`, no other starts, and the failure says the
    /// connection was too slow, then exactly how far it got: the bytes on
    /// disk, the size, the attempts and the time since the first began.
    #[tokio::test(start_paused = true)]
    async fn the_cap_ends_a_download_too_slow_for_it_and_says_how_far_it_got() {
        let body = body();
        let url = trickling_server(body.clone(), 64, Duration::from_secs(1)).await;
        let (_dir, cfg) = upgrade_cfg();
        let manifest = upgrade_manifest(&url, &body);
        let phases = PhaseLog::default();
        let started = Instant::now();
        let error = with_running_clock(acquire_upgrade_candidate_with(
            &cfg,
            &manifest,
            &real_downloader(&phases),
            Some(&phases.progress_sink(CANDIDATE_DOWNLOAD_KEY)),
            started + DOWNLOAD_CAP,
        ))
        .await
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(elapsed >= DOWNLOAD_CAP, "{elapsed:?}");
        assert!(
            elapsed < DOWNLOAD_CAP + Duration::from_secs(1),
            "{elapsed:?}"
        );
        assert!(is_download_failure(&error), "{error}");
        let text = error.to_string();
        let (received, attempt, elapsed_ms) = progress_fields(&text);
        // The bytes on disk, about 900 pieces of 64 bytes, in one attempt
        // that ran the whole cap.
        let on_disk = fs::metadata(partial_path(&cfg.scratch(), &url))
            .unwrap()
            .len();
        assert_eq!(received, on_disk);
        assert!((56_000..=57_700).contains(&received), "{received}");
        assert_eq!(attempt, 1);
        let cap_ms = DOWNLOAD_CAP.as_millis() as u64;
        // Counted from the first attempt, a clock step after `started`.
        assert!(
            (cap_ms - 1000..=cap_ms + 1000).contains(&elapsed_ms),
            "{text}"
        );
        let suffix = format!(
            " [received_bytes={received} total_bytes=65536 attempt=1 elapsed_ms={elapsed_ms}]"
        );
        assert!(
            text.starts_with("Could not download Raft Computer from http://127.0.0.1:"),
            "{text}"
        );
        assert!(
            text.ends_with(&format!(
                ": the connection was too slow to finish the download in time{suffix}"
            )),
            "{text}"
        );
        assert!(!download_stalled(&text));
        // The receipt's reason keeps the classified words as its prefix.
        let (line, (code, reason)) = crate::operation::failed_untouched(&error, "1.48.0");
        assert_eq!(code, crate::report::FailureCode::DownloadFailed);
        assert!(
            reason.ends_with(&format!(
                "too slow to finish the download in time{suffix}. Nothing was changed."
            )),
            "{reason}"
        );
        assert!(line.contains(&suffix), "{line}");
        let mut detail = std::collections::BTreeMap::new();
        phases.drain_into(&mut detail);
        let line = &detail[CANDIDATE_DOWNLOAD_KEY];
        assert!(
            line.ends_with(&format!(
                " ms, received_bytes={received} total_bytes=65536 attempt=1 elapsed_ms={elapsed_ms}"
            )),
            "{line}"
        );
    }

    /// The upgrade's real schedule under the cap: on paused time against a
    /// server that never answers, each attempt ends at its 30 s
    /// first-response timeout, and all five (at 0, 31, 64, 103 and 160 s)
    /// fit in `DOWNLOAD_CAP`; the failure says so.
    #[tokio::test(start_paused = true)]
    async fn an_upgrade_candidate_download_that_is_never_answered_makes_five_attempts() {
        // Accepts connections (the kernel's backlog) and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let body = body();
        let (_dir, cfg) = upgrade_cfg();
        let manifest = upgrade_manifest(&url, &body);
        let attempts = Arc::new(Mutex::new(0));
        let counted = attempts.clone();
        let downloader = Downloader {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            policy: crate::source::downloader().unwrap().policy,
            report: Some(Arc::new(move |_: &k_carrier::artifact::TransferReport| {
                *counted.lock().unwrap() += 1
            })),
        };
        assert_eq!(downloader.policy.response_ms, 30_000);
        let started = Instant::now();
        let error =
            acquire_upgrade_candidate_with(&cfg, &manifest, &downloader, None, download_deadline())
                .await
                .unwrap_err();
        let elapsed = started.elapsed();
        assert!(is_download_failure(&error), "{error}");
        assert!(elapsed >= Duration::from_secs(190), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(191), "{elapsed:?}");
        assert_eq!(*attempts.lock().unwrap(), 5);
        let text = error.to_string();
        assert!(
            text.contains(
                ": the download timed out [received_bytes=0 total_bytes=65536 attempt=5 elapsed_ms="
            ),
            "{text}"
        );
        drop(listener);
    }

    /// The prefetched package's path for `manifest`.
    #[cfg(unix)]
    fn cached(cfg: &Config, manifest: &Manifest) -> PathBuf {
        crate::prefetch::root(cfg)
            .join(&manifest.version)
            .join(&manifest.release.sha256)
    }

    /// Whether this process is refused by `mode` (not so for root).
    #[cfg(unix)]
    fn refused(path: &Path) -> bool {
        fs::read_dir(path).is_err() || fs::File::create(path.join(".probe")).is_err()
    }

    /// A prefetch cache that cannot be read never fails the upgrade: it
    /// counts as empty, the package is downloaded and stored, and the
    /// problem goes to `detail.prefetchError`.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_prefetch_cache_is_downloaded_past_and_recorded() {
        use std::os::unix::fs::PermissionsExt;
        let body = body();
        let server = Server::start(body.clone(), vec![Reply::Serve]);
        let (_dir, cfg) = upgrade_cfg();
        let manifest = upgrade_manifest(&server.url, &body);
        // A package of the right size that cannot be read.
        let path = cached(&cfg, &manifest);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_ok() {
            return; // root reads anything
        }
        assert!(crate::prefetch::present(&cfg, &manifest).is_err());
        let unusable = acquire_upgrade_candidate_with(
            &cfg,
            &manifest,
            &downloader(),
            None,
            download_deadline(),
        )
        .await
        .unwrap()
        .expect("the cache problem");
        assert_eq!(server.requests().len(), 1, "downloaded");
        assert!(crate::prefetch::present(&cfg, &manifest).unwrap(), "stored");
        let mut detail = std::collections::BTreeMap::new();
        crate::operation::record_prefetch_error(&mut detail, &unusable);
        assert!(
            detail["prefetchError"].contains("ermission denied"),
            "{detail:?}"
        );
    }

    /// A downloaded package that cannot be stored in the prefetch cache
    /// never fails the upgrade: K downloads it itself, as before, and the
    /// problem goes to `detail.prefetchError`.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unwritable_prefetch_cache_leaves_the_download_to_k() {
        use std::os::unix::fs::PermissionsExt;
        let body = body();
        let server = Server::start(body.clone(), vec![Reply::Serve, Reply::Serve]);
        let (_dir, cfg) = upgrade_cfg();
        let manifest = upgrade_manifest(&server.url, &body);
        let version_dir = cached(&cfg, &manifest).parent().unwrap().to_path_buf();
        fs::create_dir_all(&version_dir).unwrap();
        fs::set_permissions(&version_dir, fs::Permissions::from_mode(0o555)).unwrap();
        if !refused(&version_dir) {
            return; // root writes anywhere
        }
        let unusable = acquire_upgrade_candidate_with(
            &cfg,
            &manifest,
            &downloader(),
            None,
            download_deadline(),
        )
        .await
        .unwrap()
        .expect("the cache problem");
        let mut detail = std::collections::BTreeMap::new();
        crate::operation::record_prefetch_error(&mut detail, &unusable);
        assert!(
            detail["prefetchError"].contains("ermission denied"),
            "{detail:?}"
        );
        // Nothing is placed, and K's own download fetches the candidate.
        assert!(!crate::prefetch::place(&cfg, &manifest).unwrap());
        let bytes = downloader()
            .download(&manifest.release, Some(&cfg.k_state.join("incoming")), None)
            .await
            .unwrap();
        assert_eq!(bytes, body);
        assert_eq!(server.requests().len(), 2, "the installer's and K's");
        fs::set_permissions(&version_dir, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A package the service already prefetched is used without a request.
    #[tokio::test]
    async fn a_prefetched_upgrade_candidate_is_not_downloaded_again() {
        let body = body();
        let (_dir, cfg) = upgrade_cfg();
        // Nothing listens on the discard port: a request would fail.
        let manifest = upgrade_manifest("http://127.0.0.1:9/file", &body);
        let cached = crate::prefetch::root(&cfg)
            .join(&manifest.version)
            .join(&manifest.release.sha256);
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, &body).unwrap();
        let phases = PhaseLog::default();
        let unusable = acquire_upgrade_candidate(&cfg, &manifest, &phases, download_deadline())
            .await
            .unwrap();
        assert!(unusable.is_none(), "{unusable:?}");
        let mut detail = std::collections::BTreeMap::new();
        phases.drain_into(&mut detail);
        assert!(!detail.contains_key(CANDIDATE_DOWNLOAD_KEY), "{detail:?}");
    }
}

#[cfg(test)]
mod candidate_check_tests {
    use super::*;
    use crate::report::FailureCode;
    use k_carrier::state::Evidence;

    fn evidence(version: &str) -> Result<Evidence> {
        Ok(Evidence {
            version: version.into(),
            pid: 42,
            start_id: "cold-42".into(),
        })
    }

    fn code(result: Result<()>) -> Option<FailureCode> {
        candidate_check_failure(&result.unwrap_err().to_string())
    }

    #[test]
    fn a_candidate_that_reports_the_selected_version_passes() {
        candidate_check_result(evidence("1.25.3"), "1.25.3").unwrap();
        // A release candidate `X-rc.N` is the bytes later published as `X`
        // and reports `X`; only that exact pairing passes.
        candidate_check_result(evidence("1.62.0"), "1.62.0-rc.2").unwrap();
        for (reported, release) in [
            ("1.62.1", "1.62.0-rc.2"),
            ("1.62.0-rc.2", "1.62.0"),
            ("1.62.0", "1.62.0-beta.1"),
        ] {
            assert_eq!(
                code(candidate_check_result(evidence(reported), release)),
                Some(FailureCode::CandidateCheckFailed),
                "{reported} for {release}"
            );
        }
    }

    #[test]
    fn a_candidate_check_names_why_it_failed() {
        let timed_out = invalid(format!("{} after 120 s", computer::COMMAND_TIMED_OUT));
        assert_eq!(
            code(candidate_check_result(Err(timed_out), "1.25.3")),
            Some(FailureCode::CandidateCheckTimedOut)
        );
        let lingering = invalid(format!(
            "{} after 120 s; it had not exited 5 s after it was killed",
            computer::COMMAND_TIMED_OUT
        ));
        assert_eq!(
            code(candidate_check_result(Err(lingering), "1.25.3")),
            Some(FailureCode::CandidateCheckTimedOut)
        );
        let mismatch = candidate_check_result(evidence("1.25.2"), "1.25.3");
        assert_eq!(
            mismatch.as_ref().unwrap_err().to_string(),
            "CANDIDATE_CHECK_FAILED: candidate self-report version mismatch: it reported 1.25.2 instead of 1.25.3"
        );
        assert_eq!(code(mismatch), Some(FailureCode::CandidateCheckFailed));
        assert_eq!(
            code(candidate_check_result(
                Err(invalid("product self-report failed")),
                "1.25.3"
            )),
            Some(FailureCode::CandidateCheckFailed)
        );
        // Not the candidate's answer (a local I/O error): no candidate code.
        let io = std::io::Error::other("disk full");
        assert_eq!(code(candidate_check_result(Err(io.into()), "1.25.3")), None);
    }

    /// K keeps the hook's error as the operation reason; the installer reads
    /// it back from `detail.diagnostic`, also after an unresolved run
    /// prefixed it.
    #[test]
    fn the_code_survives_the_diagnostic_text() {
        assert_eq!(
            candidate_check_failure(
                "upgrade still requires recovery: CANDIDATE_CHECK_TIMED_OUT: product command timed out after 120 s"
            ),
            Some(FailureCode::CandidateCheckTimedOut)
        );
        assert_eq!(
            candidate_check_failure("CANDIDATE_PREPARATION_TIMEOUT"),
            None
        );
        assert_eq!(candidate_check_failure("artifact download timed out"), None);
    }
}
