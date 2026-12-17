#!/usr/bin/env bash
# forge 排障自检：检测当前终端复用工具（iTerm2 / tmux）的后台会话进程是否滞后于本体版本
# 背景：iTermServer / tmux server 是长寿命后台进程，App/命令行工具本体升级后不会自动重启，
#       可能导致 macOS 本地网络权限判定走了旧版本的责任进程（详见 references/troubleshooting.md）。
# 用法：bash check-stale-terminal-server.sh
# 只读检查，不改动任何东西；查 tmux 只连接已存在的 socket，不会新建 server。

set -uo pipefail

echo "=== forge 排障自检：终端后台进程版本是否滞后 ==="
echo

FOUND_SIGNAL=0
CHECKED_ANYTHING=0

# --- iTerm2 ---
if [ "${TERM_PROGRAM:-}" = "iTerm.app" ]; then
  CHECKED_ANYTHING=1
  APP_VERSION="${TERM_PROGRAM_VERSION:-}"
  echo "[iTerm2] 当前在 iTerm2 会话中，本体版本 (\$TERM_PROGRAM_VERSION): ${APP_VERSION:-未知}"

  # 不要用 pgrep -f 找这个进程：实测本机上真实存在的 iTermServer 进程，
  # pgrep -f/-x 均返回"未找到"，只有 ps -axo 全表扫描能看到（无 controlling terminal 的坑）。
  SERVER_LINE=$(ps -axo command 2>/dev/null | grep -o "iTermServer-[0-9][0-9.]*" | sort -u | head -1)

  if [ -n "$SERVER_LINE" ]; then
    SERVER_VERSION="${SERVER_LINE#iTermServer-}"
    echo "  后台进程 (iTermServer) 实际运行版本: ${SERVER_VERSION}"
    if [ -n "$APP_VERSION" ]; then
      if [ "$SERVER_VERSION" != "$APP_VERSION" ]; then
        echo "  发现信号：后台进程版本（${SERVER_VERSION}）与本体版本（${APP_VERSION}）不一致——它是升级前的旧进程，很可能就是这个问题"
        FOUND_SIGNAL=1
      else
        echo "  版本一致，未发现这类信号"
      fi
    else
      echo "  读不到 \$TERM_PROGRAM_VERSION，无法自动对比，请人工确认 iTerm2 菜单 -> About iTerm2 的版本号"
    fi
  else
    echo "  未找到 iTermServer-<版本号> 这种命名的后台进程（可能是更早的 iTerm2 版本没把版本号编进可执行文件名，或权限受限读不到其它 session 的命令行），无法用这个方法判定，不代表没问题"
  fi
  echo
fi

# --- tmux ---
if [ -n "${TMUX:-}" ]; then
  CHECKED_ANYTHING=1
  echo "[tmux] 当前在 tmux 会话中"
  SOCKET_PATH="${TMUX%%,*}"
  BIN_VERSION=$(tmux -V 2>/dev/null | awk '{print $2}')
  echo "  tmux 本体版本 (tmux -V): ${BIN_VERSION:-未知}"

  if [ -n "$SOCKET_PATH" ] && [ -S "$SOCKET_PATH" ]; then
    # 只查询已存在的 socket 对应的 server，不会触发新建 server
    SERVER_VERSION=$(tmux -S "$SOCKET_PATH" display-message -p '#{version}' 2>/dev/null)
    if [ -n "$SERVER_VERSION" ]; then
      echo "  当前连接的 tmux server 实际运行版本: ${SERVER_VERSION}"
      if [ -n "$BIN_VERSION" ] && [ "$SERVER_VERSION" != "$BIN_VERSION" ]; then
        echo "  发现信号：server 版本（${SERVER_VERSION}）与本体版本（${BIN_VERSION}）不一致——它是升级前的旧 server，很可能就是这个问题"
        FOUND_SIGNAL=1
      else
        echo "  版本一致，未发现这类信号"
      fi
    else
      echo "  查询 server 版本失败，无法自动判定"
    fi
  else
    echo "  无法定位 socket 路径 (\$TMUX=${TMUX})，无法自动判定"
  fi
  echo
fi

if [ "$CHECKED_ANYTHING" -eq 0 ]; then
  echo "当前既不在 iTerm2 也不在 tmux 会话中——这类问题大概率不适用（但原理上任何长寿命终端复用工具都可能有同样的坑）"
fi

echo "=== 自检结束 ==="
if [ "$FOUND_SIGNAL" -eq 1 ]; then
  echo "结论：发现明确信号，建议按 references/troubleshooting.md 的解决办法重启对应后台进程，再重试 forge 命令"
  exit 1
else
  echo "结论：未发现版本不一致的信号——如果问题依然存在，仍可换个全新终端窗口做最终确认"
  exit 0
fi
