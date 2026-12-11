//! `virtuaos network` — inspect and (re)configure host networking.
//!
//! Backed by NetworkManager (`nmcli`), which uniformly handles wired and WiFi,
//! DHCP and static addressing. `status` is read-only; `config` is an interactive
//! wizard (pick NIC, scan/join WiFi, choose DHCP or a static IP) that mirrors the
//! installer's network step and both applies the change live AND persists it.

use anyhow::{anyhow, bail, Result};
use owo_colors::OwoColorize;
use std::io::{self, BufRead, Write};
use std::process::Command;

/// Entry point: `virtuaos network` (status) / `virtuaos network config`.
pub fn run(config: bool) -> Result<()> {
    if config {
        config_wizard()
    } else {
        status()
    }
}

/// Whether the `nmcli` binary is installed and runnable at all.
fn have_nmcli() -> bool {
    Command::new("nmcli")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Run nmcli, returning trimmed stdout (Err carries stderr on failure).
fn nmcli(args: &[&str]) -> Result<String> {
    let out = Command::new("nmcli")
        .args(args)
        .output()
        .map_err(|e| anyhow!("nmcli not available: {e}"))?;
    if !out.status.success() {
        bail!(
            "nmcli {} failed: {}",
            redact(args).join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Arguments safe to print: the value following `password` (WiFi key) is
/// masked so an nmcli failure never echoes the secret to the terminal/journal.
fn redact<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(args.len());
    let mut mask = false;
    for a in args {
        out.push(if mask { "********" } else { *a });
        mask = *a == "password";
    }
    out
}

/// `nmcli -t` terse output escapes ':' as '\:'. Split honoring the escaping.
fn nm_split(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for c in line.chars() {
        if esc {
            cur.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == ':' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

use crate::util::is_root;

// ── status ──────────────────────────────────────────────────────────────────

/// `virtuaos network` — list interfaces (skipping loopback) with their link
/// state and active connection, plus IPv4 address/gateway/DNS for any that
/// are currently connected.
pub fn status() -> Result<()> {
    if !have_nmcli() {
        bail!("NetworkManager (nmcli) is not available on this system.");
    }
    println!("{}", "── Network interfaces ────────────────────".dimmed());
    let devs = nmcli(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "device"])?;
    for line in devs.lines() {
        let f = nm_split(line);
        if f.len() < 3 {
            continue;
        }
        let (dev, ty, st) = (&f[0], &f[1], &f[2]);
        if ty == "loopback" || dev == "lo" {
            continue;
        }
        let conn = f.get(3).cloned().unwrap_or_default();
        let icon = match ty.as_str() {
            "wifi" => "📶",
            "ethernet" => "🔌",
            _ => "  ",
        };
        let dot = if st == "connected" {
            "●".green().to_string()
        } else {
            "○".red().to_string()
        };
        println!(
            "  {dot} {icon} {:<12} {:<10} {:<14} {}",
            dev,
            ty,
            st,
            if conn.is_empty() {
                "—".dimmed().to_string()
            } else {
                conn
            }
        );
        // Show IPv4 details for connected devices.
        if st == "connected" {
            if let Ok(info) = nmcli(&[
                "-t",
                "-f",
                "IP4.ADDRESS,IP4.GATEWAY,IP4.DNS",
                "device",
                "show",
                dev,
            ]) {
                for l in info.lines() {
                    let kv = nm_split(l);
                    if kv.len() < 2 || kv[1].is_empty() {
                        continue;
                    }
                    let key = kv[0].split('[').next().unwrap_or(&kv[0]);
                    let label = match key {
                        "IP4.ADDRESS" => "addr",
                        "IP4.GATEWAY" => "gw",
                        "IP4.DNS" => "dns",
                        _ => continue,
                    };
                    println!("      {:<5} {}", label.dimmed(), kv[1]);
                }
            }
        }
    }
    Ok(())
}

// ── config wizard ─────────────────────────────────────────────────────────────

fn stdin_line() -> Result<String> {
    let mut s = String::new();
    io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

fn prompt(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    stdin_line()
}

/// Numbered menu; returns the selected 0-based index.
fn choose(title: &str, items: &[String]) -> Result<usize> {
    println!("\n{}", title.bold());
    for (i, it) in items.iter().enumerate() {
        println!("  {:>2}) {}", i + 1, it);
    }
    loop {
        let raw = prompt(&format!("{} ", "›".cyan()))?;
        if let Ok(n) = raw.parse::<usize>() {
            if n >= 1 && n <= items.len() {
                return Ok(n - 1);
            }
        }
        println!("  {} 1..{}", "enter a number".red(), items.len());
    }
}

/// Loose IPv4 dotted-quad check (each octet fits in a `u8`).
fn ip_ok(s: &str) -> bool {
    let p: Vec<&str> = s.trim().split('.').collect();
    p.len() == 4 && p.iter().all(|x| !x.is_empty() && x.parse::<u8>().is_ok())
}
/// IPv4 CIDR check, e.g. `192.168.1.50/24`.
fn cidr_ok(s: &str) -> bool {
    match s.trim().split_once('/') {
        Some((ip, pfx)) => ip_ok(ip) && pfx.parse::<u8>().map(|n| n <= 32).unwrap_or(false),
        None => false,
    }
}

/// `virtuaos network config` — interactive wizard: pick a NIC, join WiFi
/// (scanning + optional password) if it's a wireless adapter, then choose
/// DHCP or a static IPv4/gateway/DNS, and apply + persist via [`apply`].
fn config_wizard() -> Result<()> {
    if !have_nmcli() {
        bail!("NetworkManager (nmcli) is not available on this system.");
    }
    if !is_root() {
        bail!("Run as root:  sudo virtuaos network config");
    }

    // 1. Pick an interface.
    let dev_raw = nmcli(&["-t", "-f", "DEVICE,TYPE,STATE", "device"])?;
    let ifaces: Vec<(String, String, String)> = dev_raw
        .lines()
        .filter_map(|l| {
            let f = nm_split(l);
            if f.len() < 3 {
                return None;
            }
            if f[1] == "ethernet" || f[1] == "wifi" {
                Some((f[0].clone(), f[1].clone(), f[2].clone()))
            } else {
                None
            }
        })
        .collect();
    if ifaces.is_empty() {
        bail!("No Ethernet/WiFi interface found.");
    }
    let labels: Vec<String> = ifaces
        .iter()
        .map(|(d, t, s)| format!("{:<12} {:<9} {}", d, t, s))
        .collect();
    let idx = choose("Network interface / Interface réseau:", &labels)?;
    let (dev, kind, _) = ifaces[idx].clone();

    // Safety: reconfiguring a bridge port or the NIC carrying our SSH session
    // cuts the host (and every guest on the bridge) off the network.
    let mut risks: Vec<String> = Vec::new();
    if let Some(master) = bridge_master(&dev) {
        risks.push(format!(
            "{dev} is a port of bridge `{master}` — configuring it directly breaks {master} (VMs/LXC on it lose network). Configure {master} instead."
        ));
    }
    if carries_ssh(&dev) {
        risks.push(format!(
            "an SSH session is connected through {dev} — this session will drop while the link is reconfigured."
        ));
    }
    if !risks.is_empty() {
        println!();
        for r in &risks {
            println!("{} {r}", "⚠".yellow());
        }
        let ans = prompt("Continue anyway? / Continuer quand même ? [y/N] ")?;
        if !crate::util::is_yes(&ans) {
            println!("Aborted.");
            return Ok(());
        }
    }

    let mut ssid = String::new();
    let mut wifi_pw = String::new();
    let mut key_mgmt = "wpa-psk";

    // 2. WiFi: scan + join.
    if kind == "wifi" {
        let _ = Command::new("rfkill").args(["unblock", "all"]).output();
        println!("{}", "Scanning WiFi… / Recherche WiFi…".dimmed());
        let _ = nmcli(&["device", "wifi", "rescan", "ifname", &dev]);
        let scan = nmcli(&[
            "-t",
            "-f",
            "SSID,SIGNAL,SECURITY",
            "device",
            "wifi",
            "list",
            "ifname",
            &dev,
        ])?;
        let mut seen = std::collections::HashSet::new();
        let mut nets: Vec<(String, String, bool, String)> = Vec::new();
        for l in scan.lines() {
            let f = nm_split(l);
            let s = f.first().map(|x| x.trim()).unwrap_or("");
            if s.is_empty() || !seen.insert(s.to_string()) {
                continue;
            }
            let sig = f.get(1).cloned().unwrap_or_default();
            let sec = f.get(2).map(|x| x.trim()).unwrap_or("");
            let secured = !(sec.is_empty() || sec == "--");
            nets.push((s.to_string(), sig, secured, sec.to_string()));
        }
        if nets.is_empty() {
            bail!("No WiFi network found on {dev}.");
        }
        let labels: Vec<String> = nets
            .iter()
            .map(|(s, sig, sec, _)| format!("{:<28} {:>3}% {}", s, sig, if *sec { "🔒" } else { "" }))
            .collect();
        let wi = choose("WiFi networks / Réseaux WiFi:", &labels)?;
        ssid = nets[wi].0.clone();
        key_mgmt = key_mgmt_for(&nets[wi].3);
        if nets[wi].2 {
            wifi_pw = crate::util::prompt_secret("WiFi password / Mot de passe WiFi: ")?;
            if !(8..=63).contains(&wifi_pw.chars().count()) {
                bail!("WiFi password must be 8 to 63 characters.");
            }
        }
    }

    // 3. DHCP or static.
    let method = choose(
        "Addressing / Attribution:",
        &[
            "Automatic (DHCP) / Automatique (DHCP)".to_string(),
            "Static IP / IP fixe".to_string(),
        ],
    )?;
    let (mut addr, mut gw, mut dns) = (String::new(), String::new(), String::new());
    if method == 1 {
        loop {
            addr = prompt("IP/prefix (e.g. 192.168.1.50/24): ")?;
            if cidr_ok(&addr) {
                break;
            }
            println!("  {}", "invalid — use IP/prefix".red());
        }
        gw = prompt("Gateway / Passerelle (optional): ")?;
        if !gw.is_empty() && !ip_ok(&gw) {
            bail!("Invalid gateway IP.");
        }
        dns = prompt("DNS (space-separated, optional) [1.1.1.1 8.8.8.8]: ")?;
        if dns.is_empty() {
            dns = "1.1.1.1 8.8.8.8".to_string();
        }
    }

    let wifi = Wifi { ssid: &ssid, psk: &wifi_pw, key_mgmt };
    apply(&dev, &kind, &wifi, method == 1, &addr, &gw, &dns)?;
    println!("\n{} {}", "✓".green(), "Network applied and saved.".bold());
    println!("{}", "Run `virtuaos network` to verify.".dimmed());
    Ok(())
}

/// Name of the bridge `dev` is enslaved to, if any (`/sys/class/net/<dev>/master`).
fn bridge_master(dev: &str) -> Option<String> {
    std::fs::read_link(format!("/sys/class/net/{dev}/master"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
}

/// Does an established SSH session use a local address of `dev`?
/// (`ss` instead of $SSH_CONNECTION, which sudo strips.)
fn carries_ssh(dev: &str) -> bool {
    let Ok(ss) = Command::new("ss")
        .args(["-Htn", "state", "established", "( sport = :22 )"])
        .output()
    else {
        return false;
    };
    let Ok(addrs) = Command::new("ip").args(["-o", "addr", "show", "dev", dev]).output() else {
        return false;
    };
    let addrs = String::from_utf8_lossy(&addrs.stdout).to_string();
    String::from_utf8_lossy(&ss.stdout).lines().any(|l| {
        let local = l.split_whitespace().nth(2).unwrap_or("");
        let ip = local
            .rsplit_once(':')
            .map(|(ip, _)| ip)
            .unwrap_or("")
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_start_matches("::ffff:");
        !ip.is_empty() && addrs.contains(&format!(" {ip}/"))
    })
}

/// Create (or recreate) a dedicated `virtuaos-<dev>` NetworkManager
/// connection profile for `dev` and bring it up. Any previous profile we
/// created for this device is deleted first so the result is deterministic
/// regardless of what was configured before.
///
/// If the new profile cannot be created or activated (wrong WiFi key, typo in
/// the address, link down…), the previous `virtuaos-<dev>` profile is put back
/// and re-activated: a failed reconfiguration must not leave a remote host
/// with no profile at all.
/// WiFi network to join (unused for ethernet).
struct Wifi<'a> {
    ssid: &'a str,
    psk: &'a str,
    /// NetworkManager key-mgmt: "wpa-psk" (WPA/WPA2, WPA2/WPA3 transition) or "sae".
    key_mgmt: &'a str,
}

/// key-mgmt for a scanned SECURITY field: SAE only for WPA3-only networks.
fn key_mgmt_for(security: &str) -> &'static str {
    if security.contains("WPA3") && !security.contains("WPA2") && !security.contains("WPA1") {
        "sae"
    } else {
        "wpa-psk"
    }
}

/// GKeyFile string value: `\` doubled, leading/trailing blank written as `\s`.
fn keyfile_string(v: &str) -> String {
    let mut out = v.replace('\\', "\\\\");
    if out.starts_with(' ') {
        out.replace_range(0..1, "\\s");
    }
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\s");
    }
    out
}

/// SSID for a keyfile: plain, or NetworkManager's byte list ("97;59;98;") when
/// it holds a character the format gives a meaning to.
fn keyfile_ssid(ssid: &str) -> String {
    if ssid.contains(['\\', ';']) || ssid.starts_with(' ') || ssid.ends_with(' ') {
        ssid.bytes().map(|b| format!("{b};")).collect()
    } else {
        ssid.to_string()
    }
}

/// NetworkManager keyfile of a WiFi profile. Written root-only (0600) and
/// loaded from disk, so the key never appears on a command line (`ps`,
/// /proc/<pid>/cmdline) as it did with `nmcli … password <key>`.
fn wifi_keyfile(con: &str, uuid: &str, dev: &str, wifi: &Wifi) -> String {
    let mut k = format!(
        "[connection]\nid={con}\nuuid={uuid}\ntype=wifi\ninterface-name={dev}\nautoconnect=true\n\n\
         [wifi]\nmode=infrastructure\nssid={}\n\n",
        keyfile_ssid(wifi.ssid)
    );
    if !wifi.psk.is_empty() {
        k.push_str(&format!(
            "[wifi-security]\nkey-mgmt={}\npsk={}\n\n",
            wifi.key_mgmt,
            keyfile_string(wifi.psk)
        ));
    }
    k.push_str("[ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n");
    k
}

fn apply(
    dev: &str,
    kind: &str,
    wifi: &Wifi,
    is_static: bool,
    addr: &str,
    gw: &str,
    dns: &str,
) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let con = format!("virtuaos-{dev}");
    let keyfile = format!("/etc/NetworkManager/system-connections/{con}.nmconnection");
    let previous = std::fs::read(&keyfile).ok();

    let result = configure(&con, &keyfile, dev, kind, wifi, is_static, addr, gw, dns);
    if let Err(e) = result {
        let _ = nmcli(&["connection", "delete", &con]);
        let Some(previous) = previous else {
            return Err(e);
        };
        // Keyfiles must be root-only or NetworkManager ignores them.
        let restored = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&keyfile)
            .and_then(|mut f| f.write_all(&previous));
        let _ = nmcli(&["connection", "reload"]);
        let _ = nmcli(&["connection", "up", &con]);
        return match restored {
            Ok(()) => Err(e.context(format!("previous profile `{con}` restored"))),
            Err(io) => Err(e.context(format!("could not restore previous profile `{con}`: {io}"))),
        };
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn configure(
    con: &str,
    keyfile: &str,
    dev: &str,
    kind: &str,
    wifi: &Wifi,
    is_static: bool,
    addr: &str,
    gw: &str,
    dns: &str,
) -> Result<()> {
    // Replace any previous profile we created so settings are deterministic.
    let _ = nmcli(&["connection", "delete", con]);

    if kind == "wifi" {
        use std::os::unix::fs::OpenOptionsExt;
        let uuid = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
            .map(|u| u.trim().to_string())
            .map_err(|e| anyhow!("cannot generate a connection UUID: {e}"))?;
        let _ = std::fs::remove_file(keyfile);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(keyfile)
            .and_then(|mut f| f.write_all(wifi_keyfile(con, &uuid, dev, wifi).as_bytes()))
            .map_err(|e| anyhow!("cannot write {keyfile}: {e}"))?;
        if nmcli(&["connection", "load", keyfile]).is_err() {
            nmcli(&["connection", "reload"])?;
        }
    } else {
        nmcli(&[
            "connection",
            "add",
            "type",
            "ethernet",
            "ifname",
            dev,
            "con-name",
            con,
            "autoconnect",
            "yes",
        ])?;
    }

    if is_static {
        let mut args = vec![
            "connection",
            "modify",
            con,
            "ipv4.method",
            "manual",
            "ipv4.addresses",
            addr,
        ];
        if !gw.is_empty() {
            args.push("ipv4.gateway");
            args.push(gw);
        }
        if !dns.is_empty() {
            args.push("ipv4.dns");
            args.push(dns);
        }
        nmcli(&args)?;
    } else {
        // DHCP: clear any leftover static fields.
        nmcli(&[
            "connection",
            "modify",
            con,
            "ipv4.method",
            "auto",
            "ipv4.addresses",
            "",
            "ipv4.gateway",
            "",
            "ipv4.dns",
            "",
        ])?;
    }

    nmcli(&["connection", "up", con])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_is_redacted() {
        let args = ["device", "wifi", "connect", "ssid", "password", "s3cret-key", "name", "c"];
        let shown = redact(&args).join(" ");
        assert!(!shown.contains("s3cret-key"));
        assert_eq!(shown, "device wifi connect ssid password ******** name c");
    }

    #[test]
    fn wifi_keyfile_escaping() {
        let w = Wifi { ssid: "Café;net", psk: " pa\\ss=word ", key_mgmt: "wpa-psk" };
        let k = wifi_keyfile("virtuaos-wlan0", "u-1", "wlan0", &w);
        assert!(k.contains("\nssid=67;97;102;195;169;59;110;101;116;\n"));
        assert!(k.contains("\npsk=\\spa\\\\ss=word\\s\n"));
        assert!(k.contains("\nkey-mgmt=wpa-psk\n"));
        let open = wifi_keyfile("c", "u", "wlan0", &Wifi { ssid: "Maison", psk: "", key_mgmt: "wpa-psk" });
        assert!(open.contains("\nssid=Maison\n") && !open.contains("wifi-security"));
        assert_eq!(key_mgmt_for("WPA3"), "sae");
        assert_eq!(key_mgmt_for("WPA2 WPA3"), "wpa-psk");
        assert_eq!(key_mgmt_for("WPA1 WPA2"), "wpa-psk");
    }

    #[test]
    fn terse_split_and_validation() {
        assert_eq!(nm_split(r"my\:net:80:WPA2"), vec!["my:net", "80", "WPA2"]);
        assert!(cidr_ok("192.168.1.50/24") && !cidr_ok("192.168.1.50") && !cidr_ok("1.2.3.4/33"));
        assert!(ip_ok("10.0.0.1") && !ip_ok("10.0.0.256") && !ip_ok("10.0.0"));
    }
}
