//! `virtuaos services` — systemd service management for the Virtua stack.
//!
//! Lists the AuxiNux/Virtua services with their active state and lets the
//! operator restart or inspect them without reaching for raw `systemctl`.

use anyhow::{bail, Context, Result};
use owo_colors::OwoColorize;
use std::io::{self, IsTerminal, Write};
use std::process::Command;

/// Services that make up the Virtua host stack.
const SERVICES: &[&str] = &[
    "auxinuxvirtual-runner",
    "auxinuxvirtual-api",
    "docker",
    "containerd",
    "virtqemud",
    "libvirtd",
];

fn capture(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn require_root() -> Result<()> {
    crate::util::require_root("Service management requires root. Run this command with sudo")
}

fn active_state(unit: &str) -> String {
    capture("systemctl", &["is-active", unit]).unwrap_or_else(|| "unknown".into())
}

fn enabled_state(unit: &str) -> String {
    capture("systemctl", &["is-enabled", unit]).unwrap_or_else(|| "unknown".into())
}

/// `vos services` — list the Virtua stack services and their state.
pub fn list() -> Result<()> {
    println!("{:<28} {:<12} {:<12}", "SERVICE".bold(), "STATE".bold(), "ENABLED".bold());
    for unit in SERVICES {
        let state = active_state(unit);
        let enabled = enabled_state(unit);
        let state_colored = if state == "active" {
            state.green().to_string()
        } else if state == "failed" {
            state.red().to_string()
        } else {
            state.yellow().to_string()
        };
        println!("{:<28} {:<12} {:<12}", unit, state_colored, enabled);
    }
    Ok(())
}

/// `vos services restart <unit>` — restart a service (defaults to the whole
/// stack, which requires confirmation: it restarts docker/containerd/libvirt).
pub fn restart(unit: Option<&str>, yes: bool) -> Result<()> {
    require_root()?;
    let targets: Vec<&str> = match unit {
        Some(u) => vec![u],
        None => {
            if !yes {
                if !io::stdin().is_terminal() {
                    bail!("restarting the whole stack requires confirmation; rerun with --yes");
                }
                println!(
                    "{} This restarts the WHOLE stack: {}",
                    "⚠".yellow(),
                    SERVICES.join(", ")
                );
                print!("Continue? [y/N] ");
                io::stdout().flush()?;
                let mut answer = String::new();
                io::stdin().read_line(&mut answer)?;
                if !crate::util::is_yes(&answer) {
                    println!("Aborted.");
                    return Ok(());
                }
            }
            SERVICES.to_vec()
        }
    };
    let mut failed: Vec<&str> = Vec::new();
    for t in targets {
        // `--`: a unit name is never parsed as a systemctl option.
        let status = Command::new("systemctl")
            .args(["restart", "--", t])
            .status()
            .with_context(|| format!("failed to restart {t}"))?;
        if status.success() {
            println!("{} {t}: restarted", "●".green());
        } else {
            println!("{} {t}: restart failed", "✗".red());
            failed.push(t);
        }
    }
    // Non-zero exit when something did not restart (it used to exit 0, so a
    // script could not tell a failed restart from a successful one).
    if !failed.is_empty() {
        bail!("restart failed: {}", failed.join(", "));
    }
    Ok(())
}

/// `vos services status <unit>` — detailed status of one service.
pub fn status(unit: &str) -> Result<()> {
    let state = active_state(unit);
    let enabled = enabled_state(unit);
    println!("  {:<12} {}", "Service", unit);
    println!("  {:<12} {}", "State", if state == "active" { state.green().to_string() } else { state.red().to_string() });
    println!("  {:<12} {}", "Enabled", enabled);
    Ok(())
}
