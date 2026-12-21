#!/bin/sh
set -eu

log() {
    printf '[init-rootfs] %s\n' "$*" >&2
}

die() {
    log "ERROR: $*"
    exit 1
}

ROOTFS_DIR=${ROOTFS_DIR:-/rootfs}

if [ ! -d "$ROOTFS_DIR" ]; then
    die "rootfs directory '$ROOTFS_DIR' does not exist; mount the persistent volume first"
fi

# Canonicalize before using the path in exclusion rules or mount checks.
ROOTFS_DIR=$(CDPATH= cd "$ROOTFS_DIR" 2>/dev/null && pwd -P) \
    || die "cannot resolve rootfs directory '$ROOTFS_DIR'"

if [ "$ROOTFS_DIR" = "/" ]; then
    die "ROOTFS_DIR must not be '/'"
fi

READY_MARKER="${ROOTFS_DIR}/.sandbox-rootfs-ready"
if [ -e "$READY_MARKER" ]; then
    log "rootfs at '${ROOTFS_DIR}' is already initialized (${READY_MARKER}); nothing to do"
    exit 0
fi

is_mounted() {
    if [ -r /proc/mounts ]; then
        grep -F " $1 " /proc/mounts >/dev/null 2>&1
        return $?
    fi
    if command -v mountpoint >/dev/null 2>&1; then
        mountpoint -q "$1"
        return $?
    fi
    return 1
}

if ! is_mounted "$ROOTFS_DIR"; then
    die "'${ROOTFS_DIR}' is not a mount point; refusing to initialize an unmounted directory"
fi

if ! ls -A "$ROOTFS_DIR" >/dev/null 2>&1; then
    die "cannot inspect '${ROOTFS_DIR}'"
fi
if [ -n "$(ls -A "$ROOTFS_DIR")" ]; then
    die "refusing to initialize non-empty '${ROOTFS_DIR}' without '${READY_MARKER}'; remove stale data manually to avoid overwriting it"
fi

TMP_WORK=""
READY_TMP=""

cleanup() {
    if [ -n "${TMP_WORK:-}" ] && [ -d "$TMP_WORK" ]; then
        rm -rf "$TMP_WORK"
    fi
    if [ -n "${READY_TMP:-}" ]; then
        rm -f "$READY_TMP"
    fi
}

trap cleanup 0
trap 'exit 1' HUP INT TERM

tar_has_option() {
    tar "$1" -cf - /dev/null >/dev/null 2>&1
}

tar_supports_exclude_file() {
    tar -X /dev/null -cf - /dev/null >/dev/null 2>&1
}

write_tar_excludes() {
    # The archive is created with "." relative to "/", so top-level members are
    # stored as "./proc", "./sys", etc. Keep the "./" prefix in the exclusion
    # patterns so tar prunes exactly those top-level paths.
    {
        printf '%s\n' \
            './proc' \
            './sys' \
            './dev' \
            './run' \
            './tmp' \
            './mnt' \
            './rootfs'

        # Also exclude the configured rootfs path when it is a non-standard
        # location beneath the source root, preventing recursive self-copy.
        rootfs_rel=${ROOTFS_DIR#/}
        case "$rootfs_rel" in
            proc|proc/*|sys|sys/*|dev|dev/*|run|run/*|tmp|tmp/*|mnt|mnt/*|rootfs|rootfs/*)
                ;;
            *)
                printf './%s\n' "$rootfs_rel"
                ;;
        esac
    } > "$TMP_WORK/excludes"
}

copy_with_tar() {
    tar_one_file_system=0
    tar_numeric_owner=0

    if tar_has_option --one-file-system; then
        tar_one_file_system=1
    fi
    if tar_has_option --numeric-owner; then
        tar_numeric_owner=1
    fi

    write_tar_excludes

    (
        set -- -cf - -C / -X "$TMP_WORK/excludes"
        if [ "$tar_one_file_system" -eq 1 ]; then
            set -- --one-file-system "$@"
        fi
        if [ "$tar_numeric_owner" -eq 1 ]; then
            set -- --numeric-owner "$@"
        fi

        if tar "$@" .; then
            status=0
        else
            status=$?
        fi
        printf '%s\n' "$status" > "$TMP_WORK/create.status"
    ) | (
        set -- -xpf - -C "$ROOTFS_DIR"
        if [ "$tar_numeric_owner" -eq 1 ]; then
            set -- --numeric-owner "$@"
        fi

        if tar "$@"; then
            status=0
        else
            status=$?
        fi
        printf '%s\n' "$status" > "$TMP_WORK/extract.status"
    )

    create_status=$(cat "$TMP_WORK/create.status" 2>/dev/null || printf '1')
    extract_status=$(cat "$TMP_WORK/extract.status" 2>/dev/null || printf '1')

    if [ "$create_status" -ne 0 ]; then
        log "tar archive creation failed with status ${create_status}"
        return 1
    fi
    if [ "$extract_status" -ne 0 ]; then
        log "tar extraction failed with status ${extract_status}"
        return 1
    fi
    return 0
}

copy_with_cp() {
    # cp cannot express a portable exclusion list, so copy top-level entries
    # explicitly. The standard /rootfs location is excluded above; a non-standard
    # rootfs nested under a directory that must be copied cannot be handled
    # safely without tar.
    rootfs_rel=${ROOTFS_DIR#/}
    rootfs_top=${rootfs_rel%%/*}
    case "$rootfs_top" in
        proc|sys|dev|run|tmp|mnt|rootfs)
            ;;
        *)
            if [ "$rootfs_rel" != "$rootfs_top" ]; then
                die "cp fallback cannot safely copy '${ROOTFS_DIR}' because it is nested under '/${rootfs_top}'; use /rootfs, /mnt/rootfs, /tmp/rootfs, /run/rootfs, or install tar"
            fi
            ;;
    esac

    set --
    for entry in /* /.[!.]* /..?*; do
        if [ ! -e "$entry" ] && [ ! -L "$entry" ]; then
            continue
        fi

        base=${entry##*/}
        case "$base" in
            proc|sys|dev|run|tmp|mnt|rootfs)
                continue
                ;;
        esac

        if [ "$entry" = "$ROOTFS_DIR" ]; then
            continue
        fi

        set -- "$@" "$entry"
    done

    if [ "$#" -gt 0 ]; then
        cp -a "$@" "$ROOTFS_DIR/" \
            || die "cp -a failed while copying the root filesystem"
    fi
}

if command -v tar >/dev/null 2>&1 \
    && tar_supports_exclude_file \
    && TMP_WORK=$(mktemp -d "${TMPDIR:-/tmp}/sandbox-rootfs.XXXXXX"); then
    if ! copy_with_tar; then
        die "tar copy failed; refusing to continue with a partial rootfs"
    fi
    log "copied root filesystem into '${ROOTFS_DIR}' with tar"
else
    if [ -n "${TMP_WORK:-}" ]; then
        rm -rf "$TMP_WORK"
        TMP_WORK=""
    fi
    if ! command -v cp >/dev/null 2>&1; then
        die "neither a usable tar nor cp was found"
    fi
    copy_with_cp
    log "copied root filesystem into '${ROOTFS_DIR}' with cp -a"
fi

# Recreate the runtime mount points that were intentionally excluded above.
mkdir -p \
    "${ROOTFS_DIR}/proc" \
    "${ROOTFS_DIR}/sys" \
    "${ROOTFS_DIR}/dev/pts" \
    "${ROOTFS_DIR}/dev/shm" \
    "${ROOTFS_DIR}/run" \
    "${ROOTFS_DIR}/tmp" \
    "${ROOTFS_DIR}/etc"

chmod 1777 "${ROOTFS_DIR}/tmp"
chmod 1777 "${ROOTFS_DIR}/dev/shm"

SANDBOX_WORKDIR=${WORKDIR:-/workspace}
case "$SANDBOX_WORKDIR" in
    /*)
        ;;
    *)
        SANDBOX_WORKDIR="/${SANDBOX_WORKDIR}"
        ;;
esac
case "${SANDBOX_WORKDIR}/" in
    */../*|*/./*)
        die "WORKDIR must not contain '.' or '..' path components: ${SANDBOX_WORKDIR}"
        ;;
esac

if [ "$SANDBOX_WORKDIR" = "/" ]; then
    mkdir -p "$ROOTFS_DIR"
else
    mkdir -p "${ROOTFS_DIR}${SANDBOX_WORKDIR}"
fi

READY_TMP="${READY_MARKER}.tmp.$$"
{
    printf 'initialized_at_utc=%s\n' "$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
    printf 'template_image=%s\n' "${SANDBOX_TEMPLATE_IMAGE:-unknown}"
} > "$READY_TMP"
chmod 0644 "$READY_TMP"
mv "$READY_TMP" "$READY_MARKER"
READY_TMP=""

log "rootfs initialization complete; wrote '${READY_MARKER}'"
