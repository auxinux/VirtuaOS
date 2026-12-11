#!/usr/bin/env bash
# =============================================================================
#  VirtuaOS 1.0.5 — in-place fixes for installed hosts
#  Run by `vos os upgrade` (commands, after the files of this release are in
#  place). Idempotent: safe to re-run (`vos os upgrade --reapply`).
#
#   1. Firewall: guest bridges (VMs / LXC / containers) only reach the host's
#      DHCP + DNS, not every host port (TRUSTED_IFACES → GUEST_IFACES)
#   2. Virtua API: unique session secret if the first-boot one is missing
#   3. /opt/auxinux-virtua owned by root (executed by root services)
# =============================================================================
set -euo pipefail

log() { echo "[migrate-1.0.5] $*"; }
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }

CONF=/etc/virtuaos/firewall.conf
LEGACY='TRUSTED_IFACES="virbr+ lxcbr+ docker0 br-+"'

# ── 1. firewall: guest bridges ───────────────────────────────────────────────
if [[ -f "${CONF}" ]] && ! grep -qs '^[[:space:]]*GUEST_IFACES=' "${CONF}"; then
    cp -p "${CONF}" "${CONF}.bak-1.0.5"
    if grep -qx "${LEGACY}" "${CONF}"; then
        tmp="$(mktemp "${CONF}.XXXXXX")"
        awk -v legacy="${LEGACY}" '
            $0 == "# Guest bridges (DHCP/DNS served by the host to VMs / LXC / Docker):" { next }
            $0 == legacy {
                print "# Guest bridges: VMs / LXC / containers only reach the host'"'"'s DHCP + DNS (and"
                print "# the public ports above), not every port of the hypervisor."
                print "GUEST_IFACES=\"virbr+ lxcbr+ docker0 br-+\""
                print "# Extra host ports reachable from the guests, e.g. GUEST_TCP=\"2049\" (NFS):"
                print "GUEST_TCP=\"\""
                print "GUEST_UDP=\"\""
                print "# Interfaces allowed on ALL ports (dedicated cluster / storage NIC), e.g. \"eth1\":"
                print "TRUSTED_IFACES=\"\""
                next
            }
            { print }' "${CONF}" > "${tmp}"
        chmod 0644 "${tmp}"
        mv -f "${tmp}" "${CONF}"
        log "firewall.conf: guest bridges now limited to DHCP/DNS (backup: ${CONF}.bak-1.0.5)"
    else
        log "firewall.conf: TRUSTED_IFACES was customised — kept as is (guest bridges from the default GUEST_IFACES)"
    fi
fi
if [[ -f "${CONF}" ]]; then
    /usr/local/sbin/virtuaos-firewall apply
else
    log "firewall.conf missing — firewall not applied (copy /etc/virtuaos/firewall.conf.dist, then virtuaos-firewall apply)"
fi

# ── 2. Virtua API session secret ─────────────────────────────────────────────
ENV_FILE=/opt/auxinux-virtua/apps/api/.env
systemctl daemon-reload
if [[ -f "${ENV_FILE}" ]] && grep -q '^AUXINUX_SESSION_SECRET=__REGENERATE_ON_FIRST_BOOT__' "${ENV_FILE}"; then
    secret="$(head -c 48 /dev/urandom | od -An -v -tx1 | tr -d ' \n')"
    [[ "${secret}" =~ ^[0-9a-f]{96}$ ]] || { log "FATAL: could not generate a session secret"; exit 1; }
    sed -i "s|^AUXINUX_SESSION_SECRET=__REGENERATE_ON_FIRST_BOOT__|AUXINUX_SESSION_SECRET=${secret}|" "${ENV_FILE}"
    chmod 0600 "${ENV_FILE}"
    systemctl try-restart auxinuxvirtual-api.service || true
    log "Virtua API: placeholder session secret replaced by a unique one (sessions reset)"
else
    log "Virtua API: session secret OK"
fi

# ── 3. /opt/auxinux-virtua ownership ─────────────────────────────────────────
VIRTUA_DIR=/opt/auxinux-virtua
if [[ -d "${VIRTUA_DIR}" && ! -L "${VIRTUA_DIR}" ]] \
   && [[ -n "$(find "${VIRTUA_DIR}" -xdev \( ! -uid 0 -o ! -gid 0 \) -print -quit 2>/dev/null)" ]]; then
    chown -R -h root:root "${VIRTUA_DIR}"
    log "${VIRTUA_DIR}: handed back to root:root (it is executed by root services)"
else
    log "${VIRTUA_DIR}: ownership OK"
fi

log "done"
