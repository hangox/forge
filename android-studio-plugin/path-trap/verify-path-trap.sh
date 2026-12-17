#!/bin/sh
set -eu

script_dir=$(CDPATH= cd "$(dirname "$0")" && pwd -P)
trap_script="$script_dir/forge"
trap_log=${FORGE_PATH_TRAP_LOG:-"${TMPDIR:-/tmp}/forge-path-trap.log"}
positive_marker=${FORGE_PATH_TRAP_MARKER:-"${TMPDIR:-/tmp}/forge-path-trap-positive.marker"}
lock_fingerprint=$(printf '%s\n%s\n' "$positive_marker" "$trap_log" | cksum)
lock_crc=${lock_fingerprint%% *}
lock_bytes=${lock_fingerprint#* }
lock_bytes=${lock_bytes%% *}
# 同一 (marker, log) 的锁路径只能由内容派生；不提供 override，避免调用方关闭互斥语义。
lock_dir="${TMPDIR:-/tmp}/forge-path-trap-lock.$lock_crc.$lock_bytes"
lock_held=false

usage() {
    printf '%s\n' \
        "用法：" \
        "  $0 positive" \
        "  $0 run -- <正式验证命令> [参数...]" >&2
    exit 64
}

ensure_parent_dirs() {
    mkdir -p "$(dirname "$trap_log")" "$(dirname "$positive_marker")" "$(dirname "$lock_dir")"
}

cleanup_lock() {
    if test "$lock_held" = true; then
        rmdir "$lock_dir" 2>/dev/null || true
        lock_held=false
    fi
}

trap 'cleanup_lock' 0
trap 'cleanup_lock; exit 130' 1 2 15

acquire_lock() {
    ensure_parent_dirs
    if ! mkdir "$lock_dir" 2>/dev/null; then
        printf 'PATH 陷阱验证拒绝启动：锁已存在（可能有另一轮 positive/run，也可能是 SIGKILL 残留）：%s；不自动删除以免引入竞态\n' \
            "$lock_dir" >&2
        exit 1
    fi
    lock_held=true
}

print_trap_facts() {
    grep -En -- '^--- FORGE_PATH_TRAP_TRIGGERED ---$|^timestamp=|^pid=|^cwd=|^argv\[' "$trap_log" >&2 || true
}

require_trap_file() {
    if ! test -f "$trap_script"; then
        printf 'PATH 陷阱不可用：脚本不存在：%s；请恢复后重新运行 positive\n' "$trap_script" >&2
        exit 1
    fi
    if ! test -x "$trap_script"; then
        printf 'PATH 陷阱不可用：脚本不可执行：%s；请修复权限后重新运行 positive\n' "$trap_script" >&2
        exit 1
    fi
}

current_trap_cksum() {
    cksum < "$trap_script"
}

run_positive_control() {
    acquire_lock
    require_trap_file
    : > "$trap_log"
    : > "$positive_marker"

    PATH="$script_dir:$PATH"
    export PATH FORGE_PATH_TRAP_LOG="$trap_log"

    resolved=$(command -v forge)
    if test "$resolved" != "$trap_script"; then
        printf '阳性对照失败：command -v forge=%s，期望 %s\n' "$resolved" "$trap_script" >&2
        exit 1
    fi

    checksum_before=$(current_trap_cksum)
    set +e
    positive_output=$(forge --version 2>&1)
    trap_exit=$?
    set -e
    require_trap_file
    checksum_after=$(current_trap_cksum)

    if test "$trap_exit" -ne 86 || ! test -s "$trap_log"; then
        printf '阳性对照失败：exit=%s，trap_log_bytes=%s，output=%s\n' \
            "$trap_exit" "$(wc -c < "$trap_log" | tr -d ' ')" "$positive_output" >&2
        exit 1
    fi
    if test "$checksum_before" != "$checksum_after"; then
        printf '%s\n' '阳性对照失败：陷阱脚本在对照期间发生变化，请重新运行' >&2
        exit 1
    fi
    grep -F -- 'FORGE_PATH_TRAP_TRIGGERED' "$trap_log" >/dev/null
    grep -F -- 'argv[1]=--version' "$trap_log" >/dev/null

    printf 'trap_script=%s\ntrap_log=%s\ntrap_cksum=%s\npositive_exit=86\n' \
        "$trap_script" "$trap_log" "$checksum_after" > "$positive_marker"
    printf '阳性对照通过：marker=%s，log=%s，cksum=%s\n' \
        "$positive_marker" "$trap_log" "$checksum_after"
}

require_matching_positive_control() {
    if ! test -s "$positive_marker"; then
        printf '正式验证拒绝启动：未执行阳性对照；先运行 %s positive\n' "$0" >&2
        exit 1
    fi
    require_trap_file
    current_checksum=$(current_trap_cksum)
    # cksum 足以防意外替换/损坏，不应表述为对恶意篡改的密码学保证。
    if ! grep -Fx -- "trap_script=$trap_script" "$positive_marker" >/dev/null ||
        ! grep -Fx -- "trap_log=$trap_log" "$positive_marker" >/dev/null ||
        ! grep -Fx -- "trap_cksum=$current_checksum" "$positive_marker" >/dev/null ||
        ! grep -Fx -- 'positive_exit=86' "$positive_marker" >/dev/null
    then
        printf '正式验证拒绝启动：阳性 marker 与当前 trap 内容/路径/log 不匹配；请重新运行 %s positive\n' "$0" >&2
        exit 1
    fi
}

run_formal_verification() {
    test "$#" -gt 0 || usage
    if test "${1:-}" = "--"; then shift; fi
    test "$#" -gt 0 || usage

    acquire_lock
    require_matching_positive_control
    : > "$trap_log"

    PATH="$script_dir:$PATH"
    export PATH FORGE_PATH_TRAP_LOG="$trap_log"

    set +e
    "$@"
    command_exit=$?
    set -e

    if test -s "$trap_log"; then
        printf '%s\n' '正式验证失败：仍有 forge 调用绕过统一 CLI 来源解析' >&2
        print_trap_facts
        exit 1
    fi
    if test "$command_exit" -ne 0; then
        printf '正式验证命令失败：exit=%s（PATH 陷阱日志为空）\n' "$command_exit" >&2
        exit "$command_exit"
    fi

    printf '%s\n' '正式验证通过：阳性 marker 有效，PATH 陷阱日志为空'
}

case "${1:-}" in
    positive)
        test "$#" -eq 1 || usage
        run_positive_control
        ;;
    run)
        shift
        run_formal_verification "$@"
        ;;
    *)
        usage
        ;;
esac
