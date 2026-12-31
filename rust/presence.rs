use crate::Result;
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{Read, Write},
    sync::mpsc,
    time::Duration,
};

/// How long the consent question waits. The supervisor gives a worker that may
/// ask this much time on top of its budget (`supervisor::attempt_budget`): the
/// deadline would otherwise kill a waiting worker, or one that was just told
/// yes, and report an interruption.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(300);

/// What came back from the consent question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// Nothing was entered within the limit: possibly nobody saw the question.
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Presence {
    Attended,
    Unattended,
}

/// Retain the terminal opened at entry: presence is decided once, even when
/// stdin is a bootstrap pipeline. Consent questions use this same terminal.
pub struct Interaction {
    pub presence: Presence,
    input: Option<File>,
    output: Option<File>,
}

fn enabled(name: &str) -> bool {
    env::var(name).is_ok_and(|v| {
        !v.is_empty() && !["0", "false", "no"].contains(&v.to_ascii_lowercase().as_str())
    })
}

/// Whether the console the question goes to is where this run's messages go.
/// PowerShell ISE and tools that capture output give their programs a hidden
/// console: it opens like any other, but nobody can see or answer a question
/// there. Their stderr is a pipe, not a console. (`is_terminal` is no use here:
/// it also accepts the pipes of an MSYS terminal, whose console is hidden too.)
/// The copy started outside the Computer service's job is the exception: it has
/// a hidden console of its own while its stderr is still its parent's.
#[cfg(windows)]
fn question_can_be_seen() -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::GetConsoleMode;
    if env::var_os(crate::host_supervisor::BROKE_AWAY_ENV).is_some() {
        return false;
    }
    let mut mode = 0;
    // SAFETY: stderr's handle outlives the call and `mode` is a valid out pointer.
    unsafe { GetConsoleMode(std::io::stderr().as_raw_handle(), &mut mode) != 0 }
}

impl Interaction {
    /// A supervised worker uses the presence decided by its CLI parent. Losing
    /// the terminal does not silently turn an attended request into consent.
    pub fn for_presence(presence: Presence) -> Result<Self> {
        if presence == Presence::Unattended {
            return Ok(Self {
                presence,
                input: None,
                output: None,
            });
        }
        #[cfg(unix)]
        let input = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
        #[cfg(unix)]
        let output = input.try_clone()?;
        #[cfg(windows)]
        let input = OpenOptions::new().read(true).open("CONIN$")?;
        #[cfg(windows)]
        let output = OpenOptions::new().write(true).open("CONOUT$")?;
        Ok(Self {
            presence,
            input: Some(input),
            output: Some(output),
        })
    }

    pub fn detect() -> Self {
        let unattended = Self {
            presence: Presence::Unattended,
            input: None,
            output: None,
        };
        if enabled("CI") || enabled("RAFT_COMPUTER_NON_INTERACTIVE") {
            return unattended;
        }
        #[cfg(windows)]
        if !question_can_be_seen() {
            return unattended;
        }
        #[cfg(unix)]
        let terminal = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .and_then(|input| input.try_clone().map(|output| (input, output)));
        #[cfg(windows)]
        let terminal = OpenOptions::new()
            .read(true)
            .open("CONIN$")
            .and_then(|input| {
                OpenOptions::new()
                    .write(true)
                    .open("CONOUT$")
                    .map(|output| (input, output))
            });
        match terminal {
            Ok((input, output)) => Self {
                presence: Presence::Attended,
                input: Some(input),
                output: Some(output),
            },
            Err(_) => unattended,
        }
    }

    pub fn ask(&mut self, question: &str) -> Result<Answer> {
        let (Some(input), Some(mut output)) = (self.input.take(), self.output.take()) else {
            return Ok(Answer::No);
        };
        write!(output, "{question} [y/N] ")?;
        output.flush()?;
        let answer = answer_within(input, ANSWER_LIMIT)?;
        if answer == Answer::Missing {
            // The next message starts on its own line, not after the question.
            writeln!(output)?;
        }
        Ok(answer)
    }
}

/// Reads one line, for at most `limit`. A terminal read cannot be cancelled, so
/// a thread does it; after the limit it is left behind and ends with the process.
fn answer_within(input: impl Read + Send + 'static, limit: Duration) -> Result<Answer> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(read_answer(input));
    });
    match receive.recv_timeout(limit) {
        Ok(answer) => Ok(answer?),
        Err(_) => Ok(Answer::Missing),
    }
}

fn read_answer(mut input: impl Read) -> std::io::Result<Answer> {
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    let mut too_long = false;
    while input.read(&mut byte)? != 0 {
        if byte[0] == b'\n' {
            break;
        }
        if answer.len() < 256 {
            answer.push(byte[0]);
        } else {
            too_long = true;
        }
    }
    let answer = String::from_utf8_lossy(&answer);
    let yes = !too_long && ["y", "yes"].contains(&answer.trim().to_ascii_lowercase().as_str());
    Ok(if yes { Answer::Yes } else { Answer::No })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(typed: &str) -> Answer {
        answer_within(
            std::io::Cursor::new(typed.to_owned()),
            Duration::from_secs(30),
        )
        .unwrap()
    }

    #[test]
    fn only_yes_is_consent() {
        for typed in ["y\n", "Y\r\n", " yes \n", "yes"] {
            assert_eq!(answer(typed), Answer::Yes, "{typed:?}");
        }
        for typed in ["\n", "n\n", "yep\n", "", "\ny\n"] {
            assert_eq!(answer(typed), Answer::No, "{typed:?}");
        }
        assert_eq!(answer(&format!("y{}\n", " ".repeat(300))), Answer::No);
    }

    #[test]
    fn a_question_nobody_answers_stops_waiting() {
        // The writing end stays open: a terminal with nobody at it.
        let (silent, _open) = std::io::pipe().unwrap();
        assert_eq!(
            answer_within(silent, Duration::from_millis(50)).unwrap(),
            Answer::Missing
        );
    }
}
