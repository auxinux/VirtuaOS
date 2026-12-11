//! `virtuaos os` — VirtuaOS release status and in-place OS upgrades.
//!
//! An upgrade is driven entirely by a remote, declarative manifest fetched
//! from `dep.auxinux.ca/VIRTUAOS/<version>/upgrade.instruction` (JSON, see
//! [`UpgradeInstruction`]). This lets a VirtuaOS release ship apt package
//! changes, file replacements, one-off scripts and shell commands without
//! requiring a new `virtuaos-cli` build for every release.
//!
//! The release tree follows the VirtuaOS channel (`/etc/virtuaos/channel`):
//! PROD → `dep.auxinux.ca/VIRTUAOS/`, DEV → `dep.auxinux.ca/VIRTUAOS/DEV/`.
//! Every `upgrade.instruction` must come with a detached OpenPGP signature
//! (`upgrade.instruction.asc`) made with the repository key; unsigned or badly
//! signed manifests are refused unless `--allow-unsigned` is given.

use crate::channel::{self, Channel};
use crate::util::{self, confirm};
use crate::version::{self, compare as compare_versions, extract_version};
use anyhow::{bail, Context, Result};
use owo_colors::OwoColorize;
use serde::Deserialize;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One `vos os upgrade` at a time (two runs would interleave apt and files).
const UPGRADE_LOCK: &str = "/run/virtuaos-upgrade.lock";

/// Repository signing key (same key as the APT repo) used to verify manifests.
const KEYRING: &str = "/usr/share/keyrings/virtua-archive-keyring.asc";

/// `release.md` of a channel (lists the latest published version).
fn release_md_url(ch: Channel) -> String {
    format!("{}/release.md", ch.release_base_url())
}

/// Base URL of one release (folder = numeric version, e.g. `.../DEV/1.0.4`).
fn release_url(ch: Channel, version: &str) -> String {
    format!("{}/{}", ch.release_base_url(), version::numeric(version))
}

/// Parsed key/value pairs from `/etc/os-release` (the standard
/// freedesktop.org file describing the running distribution).
#[derive(Debug)]
struct OsRelease {
    fields: HashMap<String, String>,
}

/// Result of checking the remote release manifest.
#[derive(Debug)]
struct ReleaseInfo {
    latest: String,
}

/// Declarative upgrade manifest served as `upgrade.instruction` for a given
/// VirtuaOS release. Every field is optional so a release can ship only the
/// steps it actually needs; [`apply_instruction`] executes them in a fixed
/// order (apt update -> full-upgrade -> install -> remove -> files ->
/// downloaded scripts -> commands -> reboot notice).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpgradeInstruction {
    /// Expected target version; checked against the requested version to
    /// catch a stale or mismatched manifest.
    version: Option<String>,
    reboot_required: Option<bool>,
    apt_update: Option<bool>,
    apt_full_upgrade: Option<bool>,
    apt_install: Option<Vec<String>>,
    apt_remove: Option<Vec<String>>,
    /// Files to download and install in place; `downloads` is an alias kept
    /// for older manifests and is merged with `files` at apply time.
    files: Option<Vec<FileInstruction>>,
    downloads: Option<Vec<FileInstruction>>,
    downloaded_scripts: Option<Vec<DownloadedScriptInstruction>>,
    commands: Option<Vec<CommandInstruction>>,
    /// Informational lines printed to the user before anything is applied.
    messages: Option<Vec<String>>,
}

/// One file to fetch and install onto the host filesystem.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileInstruction {
    /// Source URL; defaults to `<channel release URL>/<version>/<dest>` when omitted.
    url: Option<String>,
    /// Destination path on the host. `dest` is an alias for `path`.
    path: Option<String>,
    dest: Option<String>,
    /// Optional `chmod` mode string (e.g. `"0755"`) applied after install.
    mode: Option<String>,
    /// Optional expected SHA-256 (hex) of the downloaded file.
    sha256: Option<String>,
}

/// A helper script to download and execute once, then discard.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadedScriptInstruction {
    url: String,
    /// Where to save the script; defaults to the work dir with the URL's basename.
    path: Option<String>,
    args: Option<Vec<String>>,
    cwd: Option<String>,
    mode: Option<String>,
    description: Option<String>,
    /// Optional expected SHA-256 (hex) of the downloaded script.
    sha256: Option<String>,
}

/// A raw shell command to run via `bash -lc`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommandInstruction {
    run: String,
    description: Option<String>,
}

/// Abort with a helpful message unless running as root (upgrades need to
/// write under `/etc`, `/usr`, run apt, etc.).
fn require_root() -> Result<()> {
    util::require_root("run as root: sudo virtuaos os upgrade")
}

/// Read and parse `/etc/os-release` into a simple key/value map.
fn os_release() -> Result<OsRelease> {
    let text = fs::read_to_string("/etc/os-release")
        .context("cannot read /etc/os-release; `virtuaos os` is only available on VirtuaOS")?;
    let fields = text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            Some((key.to_string(), value.trim_matches('"').to_string()))
        })
        .collect();
    Ok(OsRelease { fields })
}

/// Confirm the host is actually VirtuaOS before touching anything. Uses the
/// `/etc/virtuaos-version` / `/etc/virtuaos-release` markers first: a
/// base-files upgrade can reset `/etc/os-release` to Debian.
fn ensure_virtuaos() -> Result<OsRelease> {
    if !channel::is_virtuaos() {
        bail!("`virtuaos os` is not available on this distribution; this host is not VirtuaOS");
    }
    Ok(os_release().unwrap_or(OsRelease {
        fields: HashMap::new(),
    }))
}

impl OsRelease {
    fn field(&self, key: &str) -> String {
        self.fields.get(key).cloned().unwrap_or_default()
    }

    /// Best-effort detection of the installed VirtuaOS version (pre-release
    /// suffix included). Prefers the `/etc/virtuaos-version` marker written by
    /// the installer / `upgrade.instruction`, falls back to `/etc/os-release`
    /// fields, then finally `"0.0.0"`.
    fn installed_version(&self) -> String {
        if let Ok(version) = fs::read_to_string("/etc/virtuaos-version") {
            if let Some(version) = extract_version(version.trim()) {
                return version;
            }
        }
        for key in ["VERSION_ID", "VERSION", "PRETTY_NAME"] {
            if let Some(version) = extract_version(&self.field(key)) {
                return version;
            }
        }
        "0.0.0".to_string()
    }
}

/// `virtuaos os status` — print the installed vs. latest published version
/// and hint at an upgrade when one is available.
pub fn status() -> Result<()> {
    let rel = ensure_virtuaos()?;
    let installed = rel.installed_version();
    let ch = channel::read().virtuaos;
    println!("{}", "── VirtuaOS release ──────────────────────".dimmed());
    println!("  {:<12} {}", "installed", installed.bold());
    println!("  {:<12} {}", "branch", ch.badge());

    let remote = fetch_release_info(ch)?;
    println!("  {:<12} {}", "available", remote.latest.bold());

    match compare_versions(&installed, &remote.latest) {
        Some(Ordering::Less) => {
            println!(
                "\n{} New VirtuaOS release available: {}",
                "⬆".yellow(),
                remote.latest.bold()
            );
            println!("  Upgrade with: {}", "vos os upgrade".bold());
        }
        Some(Ordering::Equal) => println!("\n{} VirtuaOS is up to date", "✓".green()),
        Some(Ordering::Greater) => println!(
            "\n{} installed version is newer than the public release manifest",
            "ℹ".blue()
        ),
        None => println!(
            "\n{} could not compare versions; check {}",
            "?".yellow(),
            release_md_url(ch)
        ),
    }
    Ok(())
}

/// `virtuaos os upgrade` — fetch the target release's `upgrade.instruction`
/// manifest and apply it. `target_version` pins a specific release instead
/// of "latest"; `reapply` forces re-running the manifest even when the host
/// is already on the target version (useful to refresh branding/files after
/// a manual fix); `yes` skips the confirmation prompt; `allow_unsigned`
/// accepts a manifest without a valid signature (strongly discouraged).
pub fn upgrade(
    target_version: Option<String>,
    reapply: bool,
    yes: bool,
    allow_unsigned: bool,
) -> Result<()> {
    require_root()?;
    let rel = ensure_virtuaos()?;
    let installed = rel.installed_version();
    let ch = channel::read().virtuaos;
    let target = match target_version {
        Some(v) => v,
        None => fetch_release_info(ch)?.latest,
    };
    // The version ends up in a URL and a /tmp path: accept only a plain version.
    if !version::is_valid(&target) {
        bail!("invalid target version `{target}` (expected e.g. 1.0.4 or 1.0.4-BETA)");
    }

    println!("{}", "── VirtuaOS upgrade ──────────────────────".dimmed());
    println!("  {:<12} {}", "installed", installed.bold());
    println!("  {:<12} {}", "target", target.bold());
    println!("  {:<12} {}", "branch", ch.badge());

    // Downgrades are not supported: a manifest only knows how to move forward
    // (e.g. after `vos channel os prod`, PROD may still be behind a DEV BETA).
    if compare_versions(&installed, &target) == Some(Ordering::Greater) {
        println!(
            "\n{} installed {} is newer than {} — downgrades are not supported; nothing applied.",
            "ℹ".blue(),
            installed,
            target
        );
        return Ok(());
    }

    if compare_versions(&installed, &target) == Some(Ordering::Equal) && !reapply {
        println!("\n{} VirtuaOS is already at {}", "✓".green(), target);
        println!(
            "{} Use {} to reapply the same release and refresh branding/files.",
            "ℹ".blue(),
            "vos os upgrade --reapply".bold()
        );
        return Ok(());
    }

    if compare_versions(&installed, &target) == Some(Ordering::Equal) && reapply {
        println!(
            "\n{} Reapplying VirtuaOS {} to refresh files and branding…",
            "ℹ".blue(),
            target.bold()
        );
    }

    if !yes && !confirm(&format!("\nUpgrade VirtuaOS to {target}?"))? {
        println!("Aborted.");
        return Ok(());
    }

    let _lock = util::lock(UPGRADE_LOCK, "another VirtuaOS upgrade is already running")?;
    let workdir_guard = prepare_workdir(&target)?;
    let workdir = workdir_guard.path();
    let base = release_url(ch, &target);
    let instruction_url = format!("{base}/upgrade.instruction");
    let instruction_path = workdir.join("upgrade.instruction");
    download(&instruction_url, &instruction_path)?;

    // Authenticity: the manifest runs commands as root, so it must be signed
    // with the repository key (same trust as apt).
    let sig_path = workdir.join("upgrade.instruction.asc");
    let verified = download(&format!("{instruction_url}.asc"), &sig_path)
        .and_then(|_| verify_signature(&instruction_path, &sig_path));
    match verified {
        Ok(()) => println!("  {:<12} {}", "signature", "valid".green()),
        Err(e) if allow_unsigned => {
            println!(
                "  {:<12} {} ({e}) — continuing because of --allow-unsigned",
                "signature",
                "NOT VERIFIED".red()
            );
        }
        Err(e) => bail!(
            "refusing unsigned/invalid upgrade.instruction: {e}\n\
             (publish {instruction_url}.asc, or rerun with --allow-unsigned at your own risk)"
        ),
    }

    let instruction_text = fs::read_to_string(&instruction_path)
        .with_context(|| format!("cannot read {}", instruction_path.display()))?;
    let instruction: UpgradeInstruction = serde_json::from_str(&instruction_text)
        .with_context(|| format!("invalid JSON in {instruction_url}"))?;

    // Guard against a manifest served for the wrong version (e.g. a stale
    // CDN cache or a copy/paste mistake when publishing the release).
    // A signed manifest must also SAY which release it is: without `version`,
    // any other validly signed manifest could be served at this URL.
    match &instruction.version {
        Some(version) => {
            if version != &target && version::numeric(version) != version::numeric(&target) {
                bail!("upgrade.instruction version mismatch: expected {target}, got {version}");
            }
        }
        None if !allow_unsigned => bail!(
            "upgrade.instruction has no `version` field — refusing a manifest that is not bound to {target}"
        ),
        None => {}
    }

    // A signed manifest must pin every file/script it downloads: the signature
    // covers the manifest only, so an entry without `sha256` would be fetched
    // and installed/executed as root on the sole word of the web server.
    apply_instruction(&base, workdir, instruction, !allow_unsigned)?;
    // Re-render os-release / issue from the (possibly new) version marker.
    if let Err(e) = crate::branding::apply() {
        eprintln!("  {} branding refresh skipped: {e}", "warn".yellow());
    }
    println!("\n{} VirtuaOS upgrade instructions applied.", "✓".green());
    println!("Run {} to verify.", "vos os status".bold());
    Ok(())
}

/// Fetch and parse the channel's `release.md` to find the latest version.
///
/// When the channel publishes `release.md.asc`, the pointer must carry a valid
/// repository signature (a tampered pointer is refused). Channels that do not
/// sign it yet are accepted with a warning — every manifest it points to is
/// signed and version-bound anyway, and downgrades are refused.
fn fetch_release_info(ch: Channel) -> Result<ReleaseInfo> {
    let url = release_md_url(ch);
    let dir = prepare_workdir("release-md")?;
    let md = dir.path().join("release.md");
    download_small(&url, &md)?;
    let sig = dir.path().join("release.md.asc");
    if download_small(&format!("{url}.asc"), &sig).is_ok() {
        verify_signature(&md, &sig).with_context(|| {
            format!("{url} does not match its signature {url}.asc (re-sign it with releases/sign-release.sh)")
        })?;
    } else {
        eprintln!(
            "  {} {url} is not signed (no release.md.asc) — continuing; the upgrade manifest itself is verified",
            "warn".yellow()
        );
    }
    let text = fs::read_to_string(&md).with_context(|| format!("cannot read {url}"))?;
    let latest = parse_latest_version(&text)
        .with_context(|| format!("cannot find a release version in {url}"))?;
    Ok(ReleaseInfo { latest })
}

/// Verify a detached signature with the repository key. Uses `sqv` (what apt
/// itself uses on Debian 13, reads the armored key directly) and falls back to
/// `gpgv` with a dearmored copy of the key.
fn verify_signature(data: &Path, sig: &Path) -> Result<()> {
    if !Path::new(KEYRING).exists() {
        bail!("repository key {KEYRING} not found");
    }
    if let Ok(out) = Command::new("sqv")
        .arg("--keyring")
        .arg(KEYRING)
        .arg(sig)
        .arg(data)
        .output()
    {
        if out.status.success() {
            return Ok(());
        }
        bail!(
            "bad signature (sqv: {})",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let dearmored = sig.with_extension("keyring.gpg");
    let ok = Command::new("gpg")
        .args(["--batch", "--yes", "--dearmor", "-o"])
        .arg(&dearmored)
        .arg(KEYRING)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        bail!("neither sqv nor gpg is available to verify the signature");
    }
    let out = Command::new("gpgv")
        .arg("--keyring")
        .arg(&dearmored)
        .arg(sig)
        .arg(data)
        .output()
        .context("failed to launch gpgv")?;
    if !out.status.success() {
        bail!(
            "bad signature (gpgv: {})",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Check a downloaded file against its expected SHA-256 (hex). A missing hash
/// is an error when `required` (signed manifests), tolerated otherwise.
fn check_sha256(path: &Path, expected: Option<&str>, required: bool) -> Result<()> {
    let Some(expected) = expected.map(str::trim).filter(|e| !e.is_empty()) else {
        if required {
            bail!(
                "no sha256 for {} in upgrade.instruction — refusing to install an unpinned download \
                 (republish with sign-release.sh, or rerun with --allow-unsigned at your own risk)",
                path.display()
            );
        }
        return Ok(());
    };
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .context("failed to launch sha256sum")?;
    let got = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !out.status.success() || got != expected.to_ascii_lowercase() {
        bail!(
            "sha256 mismatch for {}: expected {expected}, got {got}",
            path.display()
        );
    }
    Ok(())
}

/// `release.md` is free-form prose, not structured data. Prefer a version
/// found on a line that reads like "latest: 1.2.3" / "current version ...",
/// and only fall back to the first digit-dot sequence found anywhere in the
/// file if no such labelled line exists.
fn parse_latest_version(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_lowercase();
        if lower.starts_with("latest")
            || lower.starts_with("version")
            || lower.starts_with("current")
            || lower.starts_with("stable")
        {
            if let Some(version) = extract_version(trimmed) {
                return Some(version);
            }
        }
    }
    text.lines().find_map(extract_version)
}

/// Private scratch directory, removed when dropped.
struct Workdir(PathBuf);

impl Workdir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Workdir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Create a fresh scratch directory for a release's manifest and assets.
///
/// `mkdtemp`: unique name, mode 0700, fails if the path already exists. The
/// previous `/tmp/virtuaos-upgrade-<version>-<pid>` was predictable: a local
/// user could pre-create it and swap the manifest or a script between the
/// signature/sha256 check and its use by root.
fn prepare_workdir(version: &str) -> Result<Workdir> {
    let template = CString::new(format!("/tmp/virtuaos-upgrade-{version}-XXXXXX"))
        .context("invalid work directory name")?;
    let raw = template.into_raw();
    // SAFETY: `raw` is a valid, writable, NUL-terminated buffer owned by us;
    // mkdtemp only rewrites the trailing XXXXXX in place.
    let created = unsafe { libc::mkdtemp(raw) };
    let err = std::io::Error::last_os_error();
    // SAFETY: `raw` came from CString::into_raw above and is reclaimed once.
    let path = unsafe { CString::from_raw(raw) };
    if created.is_null() {
        bail!("cannot create a work directory under /tmp: {err}");
    }
    Ok(Workdir(PathBuf::from(
        path.into_string().context("work directory path is not UTF-8")?,
    )))
}

/// Execute an [`UpgradeInstruction`] step by step, in a fixed order:
/// apt update -> full-upgrade -> install -> remove -> files/downloads ->
/// downloaded scripts -> commands -> reboot notice. Each step is a no-op if
/// its field is absent, so a manifest only pays for what it declares.
fn apply_instruction(
    base: &str,
    workdir: &Path,
    instruction: UpgradeInstruction,
    require_hashes: bool,
) -> Result<()> {
    if let Some(messages) = instruction.messages {
        for message in messages {
            println!("{} {}", "ℹ".blue(), message);
        }
    }

    if instruction.apt_update.unwrap_or(false) {
        println!("\n{}", "→ Refreshing apt indexes…".bold());
        run_apt(&["update"])?;
    }

    if instruction.apt_full_upgrade.unwrap_or(false) {
        println!("\n{}", "→ Applying apt full-upgrade…".bold());
        run_apt(&["full-upgrade", "-y"])?;
    }

    if let Some(pkgs) = instruction.apt_install {
        if !pkgs.is_empty() {
            println!("\n{}", "→ Installing required packages…".bold());
            let mut args = vec!["install", "-y"];
            args.extend(pkgs.iter().map(|s| s.as_str()));
            run_apt(&args)?;
        }
    }

    if let Some(pkgs) = instruction.apt_remove {
        if !pkgs.is_empty() {
            println!("\n{}", "→ Removing obsolete packages…".bold());
            let mut args = vec!["remove", "-y"];
            args.extend(pkgs.iter().map(|s| s.as_str()));
            run_apt(&args)?;
        }
    }

    for file in instruction
        .files
        .unwrap_or_default()
        .into_iter()
        .chain(instruction.downloads.unwrap_or_default())
    {
        apply_file(base, workdir, file, require_hashes)?;
    }

    if let Some(scripts) = instruction.downloaded_scripts {
        for script in scripts {
            apply_downloaded_script(workdir, script, require_hashes)?;
        }
    }

    if let Some(commands) = instruction.commands {
        for cmd in commands {
            if let Some(description) = &cmd.description {
                println!("\n{} {}", "→".cyan(), description.bold());
            } else {
                println!("\n{} {}", "→".cyan(), cmd.run.bold());
            }
            run_shell(&cmd.run)?;
        }
    }

    if instruction.reboot_required.unwrap_or(false) {
        println!(
            "\n{} Reboot required to finish this VirtuaOS upgrade: {}",
            "⚠".yellow(),
            "sudo reboot".bold()
        );
    }
    Ok(())
}

/// Download a helper script into the work dir (or a caller-specified path),
/// make it executable and run it once with the given args/cwd. Used for
/// upgrade steps too involved to express as a single shell `command`.
fn apply_downloaded_script(
    workdir: &Path,
    script: DownloadedScriptInstruction,
    require_hashes: bool,
) -> Result<()> {
    let local_path = match script.path.as_deref() {
        Some(path) => PathBuf::from(path),
        None => {
            let name = Path::new(&script.url)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("upgrade-script.sh");
            workdir.join(name)
        }
    };

    if let Some(parent) = local_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }

    if let Some(description) = &script.description {
        println!("\n{} {}", "→".cyan(), description.bold());
    }

    download(&script.url, &local_path)?;
    check_sha256(&local_path, script.sha256.as_deref(), require_hashes)?;

    let mode = script.mode.unwrap_or_else(|| "0755".to_string());
    run_inherit("chmod", &[mode, local_path.display().to_string()])?;

    let cwd = script.cwd.unwrap_or_else(|| workdir.display().to_string());
    let args = script.args.unwrap_or_default();

    println!(
        "{} {}{}",
        "→".cyan(),
        local_path.display(),
        if args.is_empty() {
            String::new()
        } else {
            format!(" {}", args.join(" "))
        }
    );

    let status = Command::new(&local_path)
        .current_dir(&cwd)
        .args(&args)
        .status()
        .with_context(|| {
            format!(
                "failed to launch downloaded script {}",
                local_path.display()
            )
        })?;
    if !status.success() {
        bail!(
            "downloaded script exited with {status}: {}",
            local_path.display()
        );
    }
    Ok(())
}

/// Download one [`FileInstruction`] to the work dir, verify it, then install
/// it at `dest` ATOMICALLY: staged next to the destination with its final
/// mode, then renamed over it. A failed/interrupted copy therefore never
/// leaves a truncated file in place (the old in-place `fs::copy` did — fatal
/// for a script that is running or a unit systemd is about to read).
fn apply_file(base: &str, workdir: &Path, file: FileInstruction, require_hashes: bool) -> Result<()> {
    let dest = file
        .path
        .or(file.dest)
        .context("file instruction requires `path` or `dest`")?;
    let url = file
        .url
        .unwrap_or_else(|| format!("{base}/{}", dest.trim_start_matches('/')));
    let filename = Path::new(&dest)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let tmp = workdir.join(filename);

    println!("{} {} -> {}", "→".cyan(), url, dest);
    download(&url, &tmp)?;
    check_sha256(&tmp, file.sha256.as_deref(), require_hashes)?;

    install_atomic(&tmp, &dest, file.mode.as_deref())
}

/// Install `src` at `dest` atomically (stage beside it with the final mode,
/// then rename). See [`apply_file`].
fn install_atomic(src: &Path, dest: &str, mode: Option<&str>) -> Result<()> {
    // A symlinked destination (/etc/os-release → /usr/lib/os-release) keeps its
    // link: write the file it points to, as the in-place copy used to.
    let dest_path = Path::new(dest);
    let target: PathBuf = if dest_path.is_symlink() {
        fs::canonicalize(dest_path).unwrap_or_else(|_| dest_path.to_path_buf())
    } else {
        dest_path.to_path_buf()
    };
    let parent = target.parent().unwrap_or_else(|| Path::new("/"));
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download");

    let staged = parent.join(format!(".{name}.virtuaos-new"));
    let install = || -> Result<()> {
        fs::copy(src, &staged).with_context(|| format!("cannot stage {dest}"))?;
        if let Some(mode) = mode {
            run_inherit("chmod", &[mode.to_string(), staged.display().to_string()])?;
        }
        fs::rename(&staged, &target).with_context(|| format!("cannot install {dest}"))
    };
    let result = install();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

/// Download a small text file (release pointer, its signature): short deadline.
fn download_small(url: &str, dest: &Path) -> Result<()> {
    let status = util::curl()
        .args(["--max-time", "60", "--max-filesize", "1048576", url, "-o"])
        .arg(dest)
        .status()
        .with_context(|| format!("failed to launch curl for {url}"))?;
    if !status.success() {
        bail!("failed to fetch {url}");
    }
    Ok(())
}

/// Download `url` to `dest` via `curl`, failing the whole upgrade on error.
fn download(url: &str, dest: &Path) -> Result<()> {
    let status = util::curl()
        .arg(url)
        .arg("-o")
        .arg(dest)
        .status()
        .with_context(|| format!("failed to launch curl for {url}"))?;
    if !status.success() {
        bail!("failed to download {url}");
    }
    Ok(())
}

/// Run apt-get non-interactively, keeping locally modified conffiles
/// (/etc/issue, /etc/issue.net… are base-files conffiles VirtuaOS rebrands).
fn run_apt(args: &[&str]) -> Result<()> {
    let mut full: Vec<String> = vec![
        "-o".into(),
        "Dpkg::Options::=--force-confdef".into(),
        "-o".into(),
        "Dpkg::Options::=--force-confold".into(),
    ];
    full.extend(args.iter().map(|s| s.to_string()));
    let status = Command::new("apt-get")
        .args(&full)
        .env("DEBIAN_FRONTEND", "noninteractive")
        .status()
        .context("failed to launch `apt-get`")?;
    if !status.success() {
        bail!("`apt-get {}` exited with {status}", args.join(" "));
    }
    Ok(())
}

/// Run `program` with its stdout/stderr inherited (so the user sees live
/// output, e.g. apt's progress bar), failing on a non-zero exit status.
fn run_inherit(program: &str, args: &[String]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("failed to launch `{program}`"))?;
    if !status.success() {
        bail!("`{program}` exited with {status}");
    }
    Ok(())
}

/// Run an arbitrary shell command string (from a manifest's `commands`
/// list) via `bash -lc`, so it can use pipes, globs, etc.
fn run_shell(command: &str) -> Result<()> {
    let status = Command::new("bash")
        .arg("-lc")
        .arg(command)
        .status()
        .with_context(|| format!("failed to launch shell command `{command}`"))?;
    if !status.success() {
        bail!("shell command exited with {status}: {command}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn workdir_is_private_unique_and_cleaned() {
        let a = prepare_workdir("9.9.9").unwrap();
        let b = prepare_workdir("9.9.9").unwrap();
        assert_ne!(a.path(), b.path());
        let mode = fs::metadata(a.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let kept = a.path().to_path_buf();
        fs::write(kept.join("x"), b"x").unwrap();
        drop(a);
        assert!(!kept.exists());
    }

    #[test]
    fn sha256_policy() {
        let dir = prepare_workdir("9.9.8").unwrap();
        let f = dir.path().join("f");
        fs::write(&f, b"abc").unwrap();
        let good = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(check_sha256(&f, Some(good), true).is_ok());
        assert!(check_sha256(&f, Some(&good.to_uppercase()), true).is_ok());
        assert!(check_sha256(&f, Some("00"), true).is_err());
        // Missing hash: refused for a signed manifest, tolerated with --allow-unsigned.
        assert!(check_sha256(&f, None, true).is_err());
        assert!(check_sha256(&f, Some("  "), true).is_err());
        assert!(check_sha256(&f, None, false).is_ok());
    }

    #[test]
    fn file_install_is_atomic_and_keeps_symlinks() {
        let dir = prepare_workdir("9.9.7").unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("usr/lib")).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("usr/lib/os-release"), b"old").unwrap();
        std::os::unix::fs::symlink("../usr/lib/os-release", root.join("etc/os-release")).unwrap();
        // Source served from a file:// URL is refused (https only)…
        let src = dir.path().join("src");
        fs::write(&src, b"new").unwrap();
        let file = FileInstruction {
            url: Some(format!("file://{}", src.display())),
            path: Some(root.join("etc/os-release").display().to_string()),
            dest: None,
            mode: Some("0640".into()),
            sha256: None,
        };
        assert!(apply_file("https://invalid.invalid", dir.path(), file, false).is_err());
        // …and a failed install leaves the destination untouched.
        assert_eq!(fs::read(root.join("usr/lib/os-release")).unwrap(), b"old");
        assert!(root.join("etc/os-release").is_symlink());

        // Successful install: content + mode replaced, symlink kept, nothing staged left.
        let link = root.join("etc/os-release").display().to_string();
        install_atomic(&src, &link, Some("0640")).unwrap();
        assert!(root.join("etc/os-release").is_symlink());
        assert_eq!(fs::read(root.join("usr/lib/os-release")).unwrap(), b"new");
        let mode = fs::metadata(root.join("usr/lib/os-release")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        // New file in a directory that does not exist yet.
        let fresh = root.join("etc/virtuaos/new.conf").display().to_string();
        install_atomic(&src, &fresh, None).unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"new");
        // A bad mode fails WITHOUT touching the destination or leaving a staged file.
        fs::write(&src, b"newer").unwrap();
        assert!(install_atomic(&src, &fresh, Some("not-a-mode")).is_err());
        assert_eq!(fs::read(&fresh).unwrap(), b"new");
        let leftovers: Vec<_> = fs::read_dir(root.join("etc/virtuaos"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("virtuaos-new"))
            .collect();
        assert!(leftovers.is_empty());
    }

    /// Every release folder from 1.0.4 on must be publishable as is: its
    /// manifest parses with the engine's own types, is bound to its folder's
    /// version, and pins every file with the sha256 of the local copy (what
    /// sign-release.sh writes) — catches an asset edited after signing.
    #[test]
    fn release_manifests_are_complete() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../releases");
        let mut checked = 0;
        for entry in fs::read_dir(&root).unwrap() {
            let dir = entry.unwrap().path();
            let folder = dir.file_name().unwrap().to_string_lossy().to_string();
            let manifest = dir.join("upgrade.instruction");
            if !manifest.is_file()
                || compare_versions(&folder, "1.0.4") == Some(Ordering::Less)
            {
                continue;
            }
            let text = fs::read_to_string(&manifest).unwrap();
            let ins: UpgradeInstruction = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("{}: {e}", manifest.display()));
            let v = ins.version.clone().unwrap_or_else(|| panic!("{folder}: no version"));
            assert_eq!(version::numeric(&v), folder, "{folder}: version {v}");
            for f in ins.files.iter().flatten().chain(ins.downloads.iter().flatten()) {
                let p = f.path.as_deref().or(f.dest.as_deref()).unwrap();
                let local = dir.join(p.trim_start_matches('/'));
                let want = f.sha256.as_deref().unwrap_or_else(|| panic!("{folder}{p}: no sha256"));
                assert!(check_sha256(&local, Some(want), true).is_ok(), "{folder}{p}: stale sha256");
            }
            for s in ins.downloaded_scripts.iter().flatten() {
                assert!(s.sha256.is_some(), "{folder}: script {} has no sha256", s.url);
            }
            checked += 1;
        }
        assert!(checked >= 2, "expected releases 1.0.4 and 1.0.5");
    }
}
