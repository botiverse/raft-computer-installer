use crate::{
    Result,
    presence::Presence,
    report::{FailureCode, Outcome, Receipt},
    source, version,
    world::World,
};
use k_carrier::error::invalid;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub protocol_version: u32,
    pub id: String,
    pub command: String,
    pub version: Option<String>,
    pub channel: Option<String>,
    pub yes: bool,
    pub allow_downgrade: bool,
    pub presence: Presence,
    pub approved_by: String,
    pub recovery_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_caller: Option<crate::process::Identity>,
    /// Why this run could not move out of the systemd unit that runs the
    /// service (cli.rs, from systemd-run's or the copy's stderr), kept as the
    /// held receipt's `detail.diagnostic`. Set by the CLI only, never read from
    /// the environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escape_failure: Option<String>,
    /// How this request's first run ended, when it left no receipt, or the
    /// first later one that said why ("first run: ..."): set by the
    /// supervisor for the runs after it, so what they report can name it.
    /// Never saved with an operation's plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_run_error: Option<String>,
}

/// The longest `Request::first_run_error`: with the text before it, it fits
/// the 300 characters a Computer relays of a diagnostic.
pub const FIRST_RUN_ERROR_LIMIT: usize = 160;

impl Request {
    pub fn validate(&self) -> Result<()> {
        if self.protocol_version != 1
            || self.id.is_empty()
            || self.id.trim() != self.id
            || self.id.encode_utf16().count() > 256
            || self.id.chars().any(char::is_control)
            || !["install", "upgrade", "repair", "status", "recover"]
                .contains(&self.command.as_str())
            || self.approved_by.trim().is_empty()
            || self.approved_by.len() > 256
            || self.approved_by.chars().any(char::is_control)
            || (self.version.is_some() && self.channel.is_some())
        {
            return Err(invalid("invalid request"));
        }
        if let Some(caller) = &self.waiting_caller
            && (caller.pid <= 1
                || caller.created.is_empty()
                || caller.created.len() > 256
                || !caller.executable.is_absolute())
        {
            return Err(invalid("invalid waiting caller identity"));
        }
        if let Some(note) = &self.escape_failure
            && (note.len() > crate::systemd::ESCAPE_NOTE_LIMIT
                || note.chars().any(char::is_control))
        {
            return Err(invalid("invalid escape note"));
        }
        if let Some(error) = &self.first_run_error
            && (error.len() > FIRST_RUN_ERROR_LIMIT || error.chars().any(char::is_control))
        {
            return Err(invalid("invalid first run error"));
        }
        if let Some(version) = &self.version {
            version::exact(version)?;
        }
        if let Some(channel) = &self.channel {
            source::parse_channel(channel)?;
        }
        if ["status", "recover"].contains(&self.command.as_str())
            && (self.version.is_some() || self.channel.is_some())
        {
            return Err(invalid("status and recover do not select a release"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Reply {
    pub protocol_version: u32,
    pub id: String,
    pub exit_code: u8,
    pub line: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<FailureCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    /// The one runnable next step, when the reply has one apart from `line`
    /// (a failure reported before any operation started).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    pub receipt: Option<Receipt>,
    pub world: Option<World>,
}

impl Reply {
    pub fn plain(id: &str, exit_code: u8, line: impl Into<String>) -> Self {
        debug_assert_eq!(exit_code, 0, "non-success replies require reason and code");
        Self {
            protocol_version: 1,
            id: id.into(),
            exit_code,
            line: line.into(),
            reason: None,
            code: None,
            diagnostic: None,
            next_step: None,
            receipt: None,
            world: None,
        }
    }
    pub fn failure(
        id: &str,
        exit_code: u8,
        line: impl Into<String>,
        code: FailureCode,
        reason: impl Into<String>,
    ) -> Self {
        debug_assert_ne!(exit_code, 0, "success replies cannot carry failure fields");
        Self {
            protocol_version: 1,
            id: id.into(),
            exit_code,
            line: line.into(),
            reason: Some(reason.into()),
            code: Some(code),
            diagnostic: None,
            next_step: None,
            receipt: None,
            world: None,
        }
    }
    pub fn receipt(receipt: Receipt) -> Self {
        let (reason, code) = if receipt.exit_code == 0 {
            (None, None)
        } else {
            (
                Some(receipt.reason.clone().unwrap_or_else(|| {
                    "A previous installation did not complete successfully.".into()
                })),
                Some(receipt.code.unwrap_or(FailureCode::LegacyFailure)),
            )
        };
        Self {
            protocol_version: 1,
            id: receipt.id.clone(),
            exit_code: receipt.exit_code,
            line: receipt.line.clone(),
            reason,
            code,
            diagnostic: None,
            next_step: None,
            receipt: Some(receipt),
            world: None,
        }
    }
    pub fn with_next_step(mut self, next_step: impl Into<String>) -> Self {
        self.next_step = Some(next_step.into());
        self
    }
    pub fn with_diagnostic(mut self, diagnostic: impl Into<String>) -> Self {
        self.diagnostic = Some(diagnostic.into());
        self
    }
    fn replay_line(receipt: &Receipt) -> String {
        let result = match receipt.outcome {
            Outcome::Installed => "installed",
            Outcome::Promoted => "upgraded",
            Outcome::Repaired => "reinstalled",
            Outcome::UpToDate => "already up to date",
            Outcome::Failed => "failed",
            Outcome::RolledBack => "rolled back",
            Outcome::Held => "held",
            Outcome::Unresolved => "unresolved",
        };
        // Replay lines are validated against the supervisor's regeneration of
        // the same line (see `validate`), and the supervisor may run from a
        // different path than the worker — this line must stay free of
        // process-local values like the current executable path.
        format!(
            "Previous operation: {result}. Run the same install command again for the current installation and service state."
        )
    }
    pub fn replay(receipt: Receipt) -> Self {
        let line = Self::replay_line(&receipt);
        Self {
            line,
            ..Self::receipt(receipt)
        }
    }
    pub fn validate(&self, expected: &str) -> Result<()> {
        if self.protocol_version != 1
            || self.id != expected
            || self.exit_code > 3
            || self.line.trim().is_empty()
            || self.line.len() > 2048
            || self.line.chars().any(char::is_control)
            || self.reason.as_ref().is_some_and(|reason| {
                reason.trim().is_empty()
                    || reason.len() > 2048
                    || reason.chars().any(char::is_control)
            })
            || self.diagnostic.as_ref().is_some_and(|diagnostic| {
                diagnostic.trim().is_empty()
                    || diagnostic.len() > 2048
                    || diagnostic.chars().any(char::is_control)
            })
            || self
                .code
                .is_some_and(|code| self.line.contains(code.as_str()))
            || matches!(
                (&self.reason, &self.code),
                (Some(_), None) | (None, Some(_))
            )
            || (self.exit_code == 0 && (self.reason.is_some() || self.code.is_some()))
            || self.next_step.as_ref().is_some_and(|step| {
                step.trim().is_empty() || step.len() > 512 || step.chars().any(char::is_control)
            })
            || (self.exit_code == 0 && self.diagnostic.is_some())
            || (self.exit_code != 0 && (self.reason.is_none() || self.code.is_none()))
        {
            return Err(invalid("invalid response"));
        }
        if let Some(receipt) = &self.receipt {
            receipt.validate()?;
            if receipt.id != self.id
                || receipt.exit_code != self.exit_code
                || (receipt.reason.is_some() && receipt.reason != self.reason)
                || (receipt.code.is_some() && receipt.code != self.code)
                || (receipt.line != self.line && Self::replay_line(receipt) != self.line)
            {
                return Err(invalid("response receipt mismatch"));
            }
        }
        Ok(())
    }
}
