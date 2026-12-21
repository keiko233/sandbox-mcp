#!/bin/sh
set -eu

log() {
    printf '[boot-rootfs] %s\n' "$*" >&2
}

die() {
    log "ERROR: $*"
    exit 1
}

ROOTFS_DIR=${ROOTFS_DIR:-/rootfs}

if [ ! -d "$ROOTFS_DIR" ]; then
    die "rootfs directory '$ROOTFS_DIR' does not exist; mount the persistent rootfs volume first"
fi

ROOTFS_DIR=$(CDPATH= cd "$ROOTFS_DIR" 2>/dev/null && pwd -P) \
    || die "cannot resolve rootfs directory '$ROOTFS_DIR'"

if [ "$ROOTFS_DIR" = "/" ]; then
    die "ROOTFS_DIR must not be '/'"
fi

READY_MARKER="${ROOTFS_DIR}/.sandbox-rootfs-ready"
if [ ! -e "$READY_MARKER" ]; then
    die "persistent rootfs at '${ROOTFS_DIR}' is not initialized (missing '${READY_MARKER}'); run the init container using docker/rootfs/init-rootfs.sh against this volume first"
fi

if [ "$(id -u)" -ne 0 ]; then
    die "boot-rootfs.sh must run as root in the container"
fi

for required_command in mount umount pivot_root; do
    if ! command -v "$required_command" >/dev/null 2>&1; then
        die "required command '${required_command}' is not available; use an init image that provides util-linux or BusyBox mount/pivot_root utilities"
    fi
done

trap 'log "interrupted during rootfs bootstrap"; exit 1' HUP INT TERM

# Make the existing mount tree private so mounts created for the persistent
# rootfs do not propagate back into the launcher's parent namespace.
if ! mount --make-rprivate / 2>/dev/null; then
    if ! mount --make-private / 2>/dev/null; then
        # Older BusyBox mount variants may not implement propagation flags.
        # The bind check below still gives a precise CAP_SYS_ADMIN error if
        # mounting itself is not permitted.
        log "warning: unable to mark / private; continuing with existing mount propagation"
    fi
fi

# pivot_root requires the new root to be a mount point. Stack a bind mount even
# when ROOTFS_DIR is already a Docker volume mount.
if ! mount --bind "$ROOTFS_DIR" "$ROOTFS_DIR"; then
    die "failed to bind-mount '${ROOTFS_DIR}' onto itself; CAP_SYS_ADMIN is required (run the container privileged or with --cap-add=SYS_ADMIN)"
fi

mkdir -p \
    "${ROOTFS_DIR}/proc" \
    "${ROOTFS_DIR}/sys" \
    "${ROOTFS_DIR}/dev/pts" \
    "${ROOTFS_DIR}/dev/shm" \
    "${ROOTFS_DIR}/etc"

if ! mount -t proc proc "${ROOTFS_DIR}/proc"; then
    die "failed to mount proc at '${ROOTFS_DIR}/proc'; CAP_SYS_ADMIN is required"
fi

if ! mount -t sysfs sysfs "${ROOTFS_DIR}/sys" 2>/dev/null; then
    # Unprivileged LXC masks /sys subpaths, so fresh sysfs fails with "Mount too revealing".
    log "warning: fresh sysfs mount refused; falling back to recursive bind of /sys"
    if ! mount --rbind /sys "${ROOTFS_DIR}/sys"; then
        die "failed to mount sysfs or bind-mount /sys at '${ROOTFS_DIR}/sys'; CAP_SYS_ADMIN is required"
    fi
    if ! mount --make-rslave "${ROOTFS_DIR}/sys" 2>/dev/null; then
        log "warning: could not mark '${ROOTFS_DIR}/sys' as a slave mount"
    fi
fi

mount_dev() {
    if mount --rbind /dev "${ROOTFS_DIR}/dev"; then
        if ! mount --make-rslave "${ROOTFS_DIR}/dev" 2>/dev/null; then
            log "warning: could not mark '${ROOTFS_DIR}/dev' as a slave mount"
        fi
        return 0
    fi

    # Fallback for mount implementations that do not support --rbind. A plain
    # bind of /dev preserves device nodes, then the important submounts are
    # attached separately. A permission failure will also fail this bind and
    # report the missing CAP_SYS_ADMIN capability clearly.
    if ! mount --bind /dev "${ROOTFS_DIR}/dev"; then
        die "failed to bind-mount /dev at '${ROOTFS_DIR}/dev'; CAP_SYS_ADMIN is required"
    fi

    if [ -d /dev/pts ]; then
        if ! mount --bind /dev/pts "${ROOTFS_DIR}/dev/pts" 2>/dev/null \
            && ! mount -t devpts devpts "${ROOTFS_DIR}/dev/pts" 2>/dev/null; then
            die "failed to mount devpts at '${ROOTFS_DIR}/dev/pts'"
        fi
    elif ! mount -t devpts devpts "${ROOTFS_DIR}/dev/pts" 2>/dev/null; then
        die "failed to mount a fresh devpts at '${ROOTFS_DIR}/dev/pts'"
    fi

    if [ -d /dev/shm ]; then
        if ! mount --bind /dev/shm "${ROOTFS_DIR}/dev/shm" 2>/dev/null \
            && ! mount -t tmpfs -o mode=1777,size=64m shm "${ROOTFS_DIR}/dev/shm" 2>/dev/null; then
            die "failed to mount shared memory at '${ROOTFS_DIR}/dev/shm'"
        fi
    elif ! mount -t tmpfs -o mode=1777,size=64m shm "${ROOTFS_DIR}/dev/shm" 2>/dev/null; then
        die "failed to mount a fresh shared-memory filesystem at '${ROOTFS_DIR}/dev/shm'"
    fi
}

mount_dev

bind_host_etc_file() {
    host_file="/etc/$1"
    rootfs_file="${ROOTFS_DIR}/etc/$1"

    if [ ! -e "$host_file" ] && [ ! -L "$host_file" ]; then
        return 0
    fi

    mkdir -p "${ROOTFS_DIR}/etc"

    # A target symlink would be followed outside the new root when bind-mounted,
    # so replace it with an empty regular file before mounting Docker's file.
    if [ -L "$rootfs_file" ] || [ ! -e "$rootfs_file" ]; then
        rm -f "$rootfs_file"
        : > "$rootfs_file"
    fi

    if [ ! -f "$rootfs_file" ]; then
        die "cannot bind-mount '${host_file}': '${rootfs_file}' exists and is not a regular file"
    fi

    if ! mount --bind "$host_file" "$rootfs_file"; then
        die "failed to bind-mount '${host_file}' at '${rootfs_file}'; CAP_SYS_ADMIN is required"
    fi
}

bind_host_etc_file resolv.conf
bind_host_etc_file hosts
bind_host_etc_file hostname

cd "$ROOTFS_DIR" || die "cannot enter '${ROOTFS_DIR}'"
mkdir -p .old_root || die "cannot create '.old_root' inside '${ROOTFS_DIR}'"

if ! pivot_root . .old_root; then
    die "pivot_root failed; CAP_SYS_ADMIN is required and the container security profile (seccomp/AppArmor) must permit pivot_root"
fi

# From here on, "/" is the persistent rootfs and the launcher's old root is at
# "/.old_root". Do not reference the pre-pivot ROOTFS_DIR path again.
if command -v umount >/dev/null 2>&1; then
    if ! umount -l /.old_root 2>/dev/null; then
        umount /.old_root 2>/dev/null || log "warning: could not unmount /.old_root"
    fi
fi
rmdir /.old_root 2>/dev/null || true

log "pivoted into persistent rootfs; starting requested process"

SANDBOX_WORKDIR=${SANDBOX_WORKDIR:-/workspace}
if [ -d "$SANDBOX_WORKDIR" ]; then
    cd "$SANDBOX_WORKDIR" || log "warning: unable to enter '${SANDBOX_WORKDIR}'"
fi

if [ "$#" -eq 0 ]; then
    set -- sleep infinity
fi

exec "$@"
