//! Small helpers shared by the subcommands (root check, prompts, locks, curl).

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{self, Write};
use std::os::unix::io::AsRawFd;
use std::process::Command;

/// Is the effective user root?
pub fn is_root() -> bool {
    // geteuid() is always safe to call.
    unsafe { libc::geteuid() == 0 }
}

/// Abort with `hint` unless running as root.
pub fn require_root(hint: &str) -> Result<()> {
    if !is_root() {
        bail!("{hint}");
    }
    Ok(())
}

/// Is `answer` an affirmative (English or French)?
pub fn is_yes(answer: &str) -> bool {
    matches!(
        answer.trim().to_lowercase().as_str(),
        "y" | "yes" | "o" | "oui"
    )
}

/// Prompt for a yes/no answer, defaulting to "no" on empty input / EOF.
pub fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(is_yes(&answer))
}

/// Prompt for a secret without echoing it (terminal echo is switched off for
/// the read and always restored). Falls back to a plain read when stdin is not
/// a terminal (piped input).
pub fn prompt_secret(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    let fd = io::stdin().as_raw_fd();
    // SAFETY: termios is plain old data; tcgetattr/tcsetattr only read/write it.
    let saved = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        (libc::tcgetattr(fd, &mut t) == 0).then_some(t)
    };
    if let Some(mut t) = saved {
        t.c_lflag &= !libc::ECHO;
        t.c_lflag |= libc::ECHONL;
        unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &t) };
    }
    let mut secret = String::new();
    let read = io::stdin().read_line(&mut secret);
    if let Some(t) = saved {
        unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &t) };
    }
    read?;
    Ok(secret.trim_end_matches(['\n', '\r']).to_string())
}

/// Exclusive, non-blocking advisory lock held until dropped.
#[allow(dead_code)]
pub struct Lock(fs::File);

/// Take the lock file `path` or fail with `busy` when another process holds it.
pub fn lock(path: &str, busy: &str) -> Result<Lock> {
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("cannot open {path}"))?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("{busy}");
    }
    Ok(Lock(f))
}

/// `curl` preset for everything fetched from the release server: HTTPS only
/// (also across redirects — a redirect must never downgrade to plain HTTP),
/// fail on HTTP errors, and never hang forever on a dead connection.
pub fn curl() -> Command {
    let mut c = Command::new("curl");
    c.args([
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "15",
        "--retry",
        "2",
    ]);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yes_answers() {
        for a in ["y", "Y", "yes", " oui \n", "O"] {
            assert!(is_yes(a), "{a:?}");
        }
        for a in ["", "n", "no", "non", "yep", "\n"] {
            assert!(!is_yes(a), "{a:?}");
        }
    }
}
