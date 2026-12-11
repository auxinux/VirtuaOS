# VirtuaOS releases

latest: 1.0.5

## 1.0.0

Initial public VirtuaOS release marker. This version writes
`/etc/virtuaos-version` as `1.0.0` and keeps the base AuxiNux packages aligned
with the public repositories.

## 1.0.1

Maintenance release for the release channel. This one updates the release
marker to `1.0.1`, refreshes the branding files, and does not require a fresh
install.

## 1.0.3

Release aligning the displayed version everywhere (login banner, web panel and
`vos version` now read the same `/etc/virtuaos-version` marker), shipping the
AuxiNux kernel 7.1.10 and the Virtua panel 0.7.48, and adding a hardware
summary (CPU / RAM / disk / GPU / KVM) to `vos status`. The login banner and
`virtuaos-status` are now dynamic and follow upgrades automatically.

## 1.0.4

Final release of 1.0.4-BETA (validated on the DEV channel). Security and update-channel release.

- Removes the live-only passwordless sudo (`virtua`) left on installed hosts.
- Host firewall really enforced: INPUT policy DROP, open 22/80/443/8441 plus
  guest bridges; config in `/etc/virtuaos/firewall.conf` (`virtuaos-firewall apply`).
  Existing hosts trust their directly connected LAN(s) so cluster traffic keeps working.
- Restores normal permissions on files the installer wrote as 0600.
- Removes the initial admin password from the Virtua `.env` once the panel is initialised.
- PROD/DEV channels for VirtuaOS releases and the kernel (`vos channel`), shared
  with the Virtua panel through `/etc/virtuaos/channel`.
- `upgrade.instruction` is now signed (`upgrade.instruction.asc`) and verified.
- The version marker keeps its suffix (`1.0.4-BETA`) so the final 1.0.4 is offered.
- `/etc/os-release` is protected against base-files upgrades.

Upgrade with `vos os upgrade` (the release installs virtuaos-cli ≥ 0.1.12).

## 1.0.5

Final release of 1.0.5-BETA (validated on the DEV channel). Security release (audit).

- Firewall: guest bridges (VMs, LXC, containers) only reach the host's DHCP/DNS
  and the public ports, no longer every host port. Open more with `GUEST_TCP` /
  `GUEST_UDP` in `/etc/virtuaos/firewall.conf` (old file kept as
  `firewall.conf.bak-1.0.5`); `TRUSTED_IFACES` now means "all ports".
- Virtua API: refuses to start with the placeholder session secret; a host that
  still has it gets a unique one. `/opt/auxinux-virtua` is owned by root.
- virtuaos-cli 0.1.13: every file of a signed manifest must carry its sha256 and
  the manifest its version; `release.md.asc` is verified when published; atomic
  file installs, private work directory, upgrade lock; WiFi key no longer on the
  `nmcli` command line nor echoed; `vos docker exec` keeps argument quoting.
- New ISO: separate password for the `virtua` user (or the root one, by choice),
  explicit SSH policy (password logins for users, root by key), APT-verified
  Virtua and NodeSource packages at build time, no shared SSH host keys.

Upgrade with `vos os upgrade` (the release installs virtuaos-cli ≥ 0.1.13).
