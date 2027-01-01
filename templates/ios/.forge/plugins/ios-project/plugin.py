#!/usr/bin/env python3
"""通用 iOS FPP v2 插件骨架（纯 Python 3 标准库，零第三方依赖）。

提供三个标准能力入口：
- route.guard      : 校验 Podfile.lock 与 Pods/Manifest.lock 一致性，阻断脏依赖提交
- sync.audit       : 0 字节敏感文件反向强审计，拦截证书/私钥/描述文件/钥匙串进入远端同步
- artifact.process : 拉回产物后的本机解包、校验与开发签名导出扩展点
"""

from __future__ import annotations

from pathlib import Path
import json
import re
import sys

MANIFEST = {
    "protocolVersion": 2,
    "name": "ios-project",
    "version": "0.1.0",
    "minClientVersion": "0.30.0",
    "capabilities": ["route.guard", "sync.audit", "artifact.process"],
    "actions": ["finalize-simulator", "verify-archive", "export-dev-ipa"],
    "capabilityLimits": {
        "route.guard": {"timeoutSecs": 20},
        "sync.audit": {"timeoutSecs": 30},
        "artifact.process": {"timeoutSecs": 1800},
    },
    "optionsSchema": {
        "type": "object",
        "additionalProperties": False,
        "required": ["bundleId", "teamId"],
        "properties": {
            "bundleId": {"type": "string"},
            "teamId": {"type": "string"},
            "podfileLock": {"type": "string"},
            "podsManifestLock": {"type": "string"},
        },
    },
    "tools": [],
}

FORBIDDEN_SYNC_PATTERNS = (
    ("forbidden-p12", re.compile(r"\.p12$", re.I), "禁止同步 PKCS#12 证书/私钥文件"),
    ("forbidden-p8", re.compile(r"\.p8$", re.I), "禁止同步 App Store Connect API 私钥文件"),
    (
        "forbidden-mobileprovision",
        re.compile(r"\.(mobileprovision|provisionprofile)$", re.I),
        "禁止同步 iOS 描述文件",
    ),
    ("forbidden-keychain", re.compile(r"\.keychain", re.I), "禁止同步钥匙串文件"),
)


def log(msg: str) -> None:
    print(f"[ios-project] {msg}", file=sys.stderr, flush=True)


def write_json(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def read_stdin_json() -> dict:
    raw = sys.stdin.read().strip()
    return json.loads(raw) if raw else {}


def handle_route_guard(req: dict) -> None:
    """检查工程依赖锁是否一致；失配时直接 abort，不静默降级。"""
    project_root = Path(req.get("projectRoot") or ".")
    opts = req.get("options") or {}
    podfile_lock = project_root / (opts.get("podfileLock") or "Podfile.lock")
    manifest_lock = project_root / (opts.get("podsManifestLock") or "Pods/Manifest.lock")
    if podfile_lock.is_file():
        if not manifest_lock.is_file() or podfile_lock.read_bytes() != manifest_lock.read_bytes():
            write_json(
                {
                    "decision": "abort",
                    "reason": "Podfile.lock 与 Pods/Manifest.lock 不一致或缺失，请先在本机执行 pod install。",
                }
            )
            return
    write_json({"decision": "allow"})


def handle_sync_audit(req: dict) -> None:
    """对即将同步的完整文件清单做 0 字节敏感文件拦截。"""
    manifest_file = Path(req.get("manifestFile") or "")
    violations: list[dict[str, str]] = []
    if manifest_file.is_file():
        for raw_line in manifest_file.read_text(encoding="utf-8", errors="replace").splitlines():
            if not raw_line.strip():
                continue
            parts = raw_line.split("\t", 2)
            rel_path = parts[2] if len(parts) == 3 else raw_line.strip()
            for rule_name, pattern, reason in FORBIDDEN_SYNC_PATTERNS:
                if pattern.search(rel_path):
                    violations.append({"path": rel_path, "rule": rule_name, "reason": reason})
                    break
    if violations:
        log(f"sync.audit 拦截到 {len(violations)} 个敏感文件，拒绝上传")
        write_json({"decision": "deny", "violations": violations})
    else:
        write_json({"decision": "allow", "violations": []})


def handle_artifact_process(req: dict) -> None:
    """产物后处理扩展点：按 action 实现模拟器解包、归档校验或本机开发签名导出。"""
    action = req.get("action") or ""
    raw_dir = Path(req.get("rawDir") or ".")
    result_dir = Path(req.get("resultDir") or ".")
    result_dir.mkdir(parents=True, exist_ok=True)
    log(f"收到 artifact.process action={action}，请按工程实际需求补充解包/签名逻辑（rawDir={raw_dir}）")
    write_json({"deliverables": [], "notes": [f"模板占位：已收到 {action}，请按项目实现具体导出逻辑"]})


def main() -> int:
    args = sys.argv[1:]
    if not args:
        log("用法: plugin.py <manifest|collect|invoke <capability>>")
        return 2
    cmd = args[0]
    try:
        if cmd == "manifest":
            write_json(MANIFEST)
            return 0
        if cmd == "collect":
            _ = sys.stdin.read()
            log("插件 ios-project 需要 forge >= 0.30.0（FPP v2），请先运行 `forge update` 升级。")
            return 1
        if cmd == "invoke":
            if len(args) < 2:
                log("缺少 capability 名称")
                return 2
            cap = args[1]
            req = read_stdin_json()
            if cap == "route.guard":
                handle_route_guard(req)
                return 0
            if cap == "sync.audit":
                handle_sync_audit(req)
                return 0
            if cap == "artifact.process":
                handle_artifact_process(req)
                return 0
            log(f"不支持的 capability: {cap}")
            return 2
        log(f"不支持的子命令: {cmd}")
        return 2
    except Exception as exc:
        log(f"插件执行失败: {exc}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
