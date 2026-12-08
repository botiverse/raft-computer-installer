use crate::Result;
use k_carrier::error::invalid;
use std::cmp::Ordering;

/// Explicit CLI versions may use a leading v. Manifest identities are exact.
pub fn normalize(value: &str) -> Result<String> {
    let value = value.trim().strip_prefix('v').unwrap_or(value.trim());
    exact(value)?;
    Ok(value.into())
}

pub fn exact(value: &str) -> Result<semver::Version> {
    if value.len() > 256 {
        return Err(invalid("invalid release version"));
    }
    semver::Version::parse(value).map_err(|_| invalid("invalid release version"))
}

pub fn compare(a: &str, b: &str) -> Result<Ordering> {
    let mut a = exact(a)?;
    let mut b = exact(b)?;
    // Build metadata is identity, but never SemVer precedence.
    a.build = semver::BuildMetadata::EMPTY;
    b.build = semver::BuildMetadata::EMPTY;
    Ok(a.cmp(&b))
}

/// Whether a program that reports `reported` (its `--version` or its live
/// `computerVersion`) is a build of the Hands release named `release`.
///
/// They are equal, with one exception: a release candidate. Hands names it
/// `X-rc.N` while the program reports `X`, because the candidate's bytes are
/// the ones later published as `X` unchanged (never rebuilt). Only that
/// exact pairing matches: the same `X`, `N` a positive integer, no build
/// metadata on either side. The release name stays the identity everywhere
/// else (K's slots, receipts, sidecar cache, already-installed and downgrade
/// decisions); only a self-report is compared through this.
pub fn reports(release: &str, reported: &str) -> bool {
    if release == reported {
        return true;
    }
    let (Ok(release), Ok(program)) = (exact(release), exact(reported)) else {
        return false;
    };
    let candidate = release.pre.as_str().strip_prefix("rc.").is_some_and(|n| {
        !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
    });
    candidate
        && release.build.is_empty()
        && program.pre.is_empty()
        && program.build.is_empty()
        && (release.major, release.minor, release.patch)
            == (program.major, program.minor, program.patch)
}

/// The version the program of release `release` reports: `X` for a release
/// candidate `X-rc.N` (the exact shape [`reports`] accepts), otherwise the
/// release name itself. Only for checks about what the program *is* (Raft
/// Desktop's minimum Computer version), never for identity or ordering of
/// releases.
pub fn program(release: &str) -> String {
    match exact(release) {
        Ok(parsed) => {
            let plain = format!("{}.{}.{}", parsed.major, parsed.minor, parsed.patch);
            if plain != release && reports(release, &plain) {
                plain
            } else {
                release.into()
            }
        }
        Err(_) => release.into(),
    }
}

/// `evidence` with the release name it belongs to, when the program reported
/// that release by its own version (see [`reports`]); otherwise unchanged,
/// so a mismatch still reads as one.
pub fn as_release(
    mut evidence: k_carrier::state::Evidence,
    release: &str,
) -> k_carrier::state::Evidence {
    if evidence.version != release && reports(release, &evidence.version) {
        evidence.version = release.into();
    }
    evidence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_candidate_release_is_reported_by_its_plain_version_only() {
        assert!(reports("1.62.0", "1.62.0"));
        assert!(reports("1.62.0-rc.1", "1.62.0"));
        assert!(reports("1.62.0-rc.12", "1.62.0"));
        assert!(reports(
            "1.62.0-staging.1.sha.abc",
            "1.62.0-staging.1.sha.abc"
        ));
        // Every other pairing is a mismatch.
        for (release, reported) in [
            ("1.62.0", "1.62.0-rc.1"),
            ("1.62.0-rc.1", "1.62.1"),
            ("1.62.0-rc.1", "1.61.0"),
            ("1.62.0-rc.1", "1.62.0-rc.1.1"),
            ("1.62.0-rc.2", "1.62.0-rc.1"),
            ("1.62.0-rc.0", "1.62.0"),
            ("1.62.0-rc.01", "1.62.0"),
            ("1.62.0-rc.", "1.62.0"),
            ("1.62.0-rc.x", "1.62.0"),
            ("1.62.0-rc.1.2", "1.62.0"),
            ("1.62.0-rc1", "1.62.0"),
            ("1.62.0-beta.1", "1.62.0"),
            ("1.62.0-staging.1", "1.62.0"),
            ("1.62.0-rc.1+b", "1.62.0"),
            ("1.62.0-rc.1", "1.62.0+b"),
            ("1.62.0-rc.1", "v1.62.0"),
            ("1.62.0-rc.1", ""),
        ] {
            assert!(!reports(release, reported), "{release} / {reported}");
        }
    }

    #[test]
    fn candidate_releases_order_as_upgrades_up_to_their_stable_release() {
        // rc.1 -> rc.2 on the candidate channel is an upgrade, not a downgrade;
        // a candidate's stable release (same bytes) is newer than it.
        assert_eq!(
            compare("1.62.0-rc.2", "1.62.0-rc.1").unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            compare("1.62.0-rc.10", "1.62.0-rc.9").unwrap(),
            Ordering::Greater
        );
        assert_eq!(compare("1.62.0", "1.62.0-rc.2").unwrap(), Ordering::Greater);
        assert_eq!(compare("1.62.0-rc.1", "1.61.0").unwrap(), Ordering::Greater);
    }

    #[test]
    fn a_candidate_release_runs_the_program_of_its_plain_version() {
        assert_eq!(program("1.63.0-rc.1"), "1.63.0");
        assert_eq!(program("1.63.0-rc.12"), "1.63.0");
        for release in [
            "1.63.0",
            "1.63.0-beta.1",
            "1.63.0-rc.0",
            "1.63.0-rc.1.2",
            "1.63.0-rc.1+b",
            "1.63.0-staging.1.sha.abc",
            "not-a-version",
        ] {
            assert_eq!(program(release), release);
        }
    }

    #[test]
    fn evidence_takes_the_release_name_only_for_a_matching_report() {
        let evidence = |version: &str| k_carrier::state::Evidence {
            version: version.into(),
            pid: 42,
            start_id: "s".into(),
        };
        assert_eq!(
            as_release(evidence("1.62.0"), "1.62.0-rc.2").version,
            "1.62.0-rc.2"
        );
        assert_eq!(
            as_release(evidence("1.61.0"), "1.62.0-rc.2").version,
            "1.61.0"
        );
        assert_eq!(as_release(evidence("1.62.0"), "1.62.0").version, "1.62.0");
    }
}
