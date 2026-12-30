"""Self-contained MicroVM plugin MCP server on stdio + read-only WebUI lens (#689).

Serves:
  - microvm_status  (read-only host/VM/image/acceleration status)
  - microvm_manage  (lifecycle, disk snapshots, versioned /work, self-managed images, virtual net/SSH)
  - microvm_exec    (isolated per-VM SSH command execution)
  - page            (read-only semantic document for Shenko WebUI `provides.lens`)
"""

from __future__ import annotations

import json
import os
import signal
import sys
import threading
import time
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from config import ConfigError
from images import ImageError
from manager import MicroVmError, MicroVmManager
from network import NetworkError
from pty_sessions import PtyError
from storage import StorageError
from workspace import WorkspaceError

WORDS = {
    "zh": {
        "host_section": "宿主机与虚拟化能力",
        "vms_section": "本地 MicroVM 实例",
        "snapshots_section": "系统盘快照",
        "images_section": "自管理镜像",
        "pty_section": "交互式后台 PTY 会话",
        "recent_section": "最近操作",
        "key": "项目",
        "value": "状态",
        "platform": "平台与架构",
        "accel": "加速模式",
        "hw_virt": "硬件虚拟化",
        "backend": "选中后端",
        "resources": "宿主机余量",
        "quota": "推荐低配额默认值",
        "subject_home": "统一主体家园 ($HOME)",
        "shared": "受限共享目录",
        "name": "名称",
        "state": "状态",
        "storage": "存储 / 回滚",
        "network": "网络 / SSH",
        "snapshot": "当前快照",
        "vm": "虚拟机",
        "snap_id": "快照 ID",
        "parent": "父节点",
        "label": "标签",
        "delta": "增量大小",
        "active": "当前头",
        "image_id": "镜像 ID",
        "version": "版本",
        "sha": "SHA-256",
        "rollback": "可回滚旧版",
        "time": "时间",
        "action": "动作",
        "result": "结果",
        "no_vms": "还没有创建本地 MicroVM。可用 `vm create <name>` 创建。",
        "no_snaps": "还没有系统盘快照。",
        "no_images": "尚未拉取自管理镜像。镜像由插件自行按 SHA-256 下载校验，不打入 Shenko 二进制。",
        "no_pty": "当前没有交互式后台 PTY 会话。",
        "pty_id": "会话 ID",
        "pty_cmd": "命令",
        "pty_bytes": "已缓冲字节",
        "no_recent": "本次启动后尚无 MicroVM 操作记录。",
        "work_saved": "有版本，运行时每 {} 秒存一次",
        "work_failed": "上次没存成",
        "yes": "是",
        "no": "否",
        "none": "无",
    },
    "en": {
        "host_section": "Host & Virtualization",
        "vms_section": "Local MicroVMs",
        "snapshots_section": "System disk snapshots",
        "images_section": "Self-Managed Images",
        "pty_section": "Interactive Background PTY Sessions",
        "recent_section": "Recent Activity",
        "key": "Field",
        "value": "Value",
        "platform": "Platform & Arch",
        "accel": "Acceleration Mode",
        "hw_virt": "Hardware Virtualization",
        "backend": "Selected Backend",
        "resources": "Host Headroom",
        "quota": "Recommended Low-Quota Default",
        "subject_home": "Unified Subject Home ($HOME)",
        "shared": "Bounded Shared Mount",
        "name": "Name",
        "state": "State",
        "storage": "Storage / Rollback",
        "network": "Network / SSH",
        "snapshot": "Active Snapshot",
        "vm": "VM",
        "snap_id": "Snapshot ID",
        "parent": "Parent",
        "label": "Label",
        "delta": "Delta",
        "active": "Active",
        "image_id": "Image",
        "version": "Version",
        "sha": "SHA-256",
        "rollback": "Previous Rollback",
        "time": "Time",
        "action": "Action",
        "result": "Result",
        "no_vms": "No local MicroVM yet. Create one with `vm create <name>`.",
        "no_snaps": "No system disk snapshots yet.",
        "no_images": "No self-managed guest image pulled yet. Images are downloaded and SHA-256 verified by the plugin, never bundled in Shenko.",
        "no_pty": "No interactive background PTY sessions.",
        "pty_id": "Session ID",
        "pty_cmd": "Command",
        "pty_bytes": "Buffered",
        "no_recent": "No MicroVM operations since this plugin started.",
        "work_saved": "versioned, saved every {} s while running",
        "work_failed": "last save failed",
        "yes": "yes",
        "no": "no",
        "none": "none",
    },
}


def _fmt_bytes(num: int) -> str:
    if num < 1024:
        return f"{num} B"
    if num < 1024 * 1024:
        return f"{num / 1024:.1f} KiB"
    return f"{num / (1024 * 1024):.1f} MiB"


def render_page(manager: MicroVmManager, arguments: dict[str, Any]) -> dict[str, Any]:
    """Read-only semantic document for Shenko's WebUI plugin lens (#689). Zero actions."""
    word = WORDS["en" if str(arguments.get("locale", "")).startswith("en") else "zh"]

    def node(node_id: str, kind: str, children=(), **props) -> dict[str, Any]:
        return {"node_id": node_id, "kind": kind, "props": props, "children": list(children)}

    def work_line(work: dict[str, Any]) -> str:
        if work["last_error"]:
            return f"{word['work_failed']}: {work['last_error']}"
        if not work["versioned"]:
            return word["none"]
        return word["work_saved"].format(work["commits_every_seconds"])

    snap = manager.status()
    host = snap["host"]
    res = host["resources"]
    quota = snap["recommended_quota"]
    subject_home = snap["subject_home"]
    shared = snap["shared_transfer_dir"]
    hw = host["hardware_virt"]

    plat = f"{host['os']} / {host['arch']}" + (" (Android)" if host.get("is_android") else "")
    accel_str = f"{host['acceleration']} ({'hardware' if host['hardware_accelerated'] else 'software/fallback'})"
    hw_str = f"{hw.get('kind')} — present={hw.get('present')}, accessible={hw.get('accessible')} ({hw.get('reason')})"
    backend_str = host["selected_backend"] or f"{word['none']} ({host['backend_reason']})"
    res_str = (
        f"{res['cpu_count']} vCPU, "
        f"{res['mem_available_mib']}/{res['mem_total_mib']} MiB RAM avail, "
        f"{res['disk_free_mib']} MiB disk free"
    )
    quota_str = f"{quota['vcpus']} vCPU, {quota['memory_mib']} MiB RAM, {quota['disk_mib']} MiB disk"
    db_stats = subject_home.get("db_stats") or {}
    home_str = (
        f"WASI {subject_home['wasm_guest_path']} <-> VM {subject_home['vm_guest_path']} "
        f"(tag={subject_home['mount_tag']}, cache={subject_home['cache_mode']}, "
        f"db_entries={db_stats.get('total_entries', 0)})"
    )
    shared_str = f"{shared['wasm_guest_path'] or shared['host_path']} <-> {shared['vm_guest_path']} (bounded)"

    host_table = node(
        "host-table",
        "table",
        columns=[word["key"], word["value"]],
        rows=[
            [word["platform"], plat],
            [word["accel"], accel_str],
            [word["hw_virt"], hw_str],
            [word["backend"], backend_str],
            [word["resources"], res_str],
            [word["quota"], quota_str],
            [word["subject_home"], home_str],
            [word["shared"], shared_str],
        ],
    )

    vms = snap["vms"]
    if vms:
        vm_rows = []
        for vm in vms:
            rb_scope = vm.get("rollback_scope", "none")
            rb = (
                f"{word['yes']} ({rb_scope})"
                if vm["rollback_supported"]
                else f"{word['no']} ({rb_scope})"
            )
            storage_desc = f"{vm['storage_mode']} ({vm['cow_mechanism']}), rollback={rb}"
            net_desc = f"{vm['network_mode']}" + (f" ({vm['bridge']})" if vm.get("bridge") else "")
            net_desc += f" [{vm.get('host_lan_enforcement', 'disabled')}] | {vm['ssh_endpoint']}"
            vm_rows.append([
                vm["name"],
                f"{vm['state']} ({vm['backend']}/{vm['acceleration']})",
                f"{vm['quota']['vcpus']}c / {vm['quota']['memory_mib']}M / {vm['quota']['disk_mib']}M",
                storage_desc,
                net_desc,
                vm.get("active_snapshot") or word["none"],
                work_line(vm["work"]),
            ])
        vms_node = node(
            "vm-table",
            "table",
            columns=[word["name"], word["state"], "Quota", word["storage"], word["network"], word["snapshot"], "/work"],
            rows=vm_rows,
        )
    else:
        vms_node = node("vm-empty", "text", text=word["no_vms"])

    snap_rows = []
    for vm in vms:
        if vm["storage_mode"] == "snapshot":
            dag = manager.snapshots(vm["name"])
            active = dag.get("active_head")
            for item in dag.get("snapshots", []):
                snap_rows.append([
                    vm["name"],
                    item["id"],
                    item.get("parent_id") or "-",
                    item.get("label") or "",
                    _fmt_bytes(int(item.get("delta_bytes", 0))),
                    word["yes"] if item["id"] == active else "",
                ])
    snaps_node = (
        node(
            "snap-table",
            "table",
            columns=[word["vm"], word["snap_id"], word["parent"], word["label"], word["delta"], word["active"]],
            rows=snap_rows,
        )
        if snap_rows
        else node("snap-empty", "text", text=word["no_snaps"])
    )

    installed_imgs = snap["images"].get("installed", [])
    if installed_imgs:
        img_rows = []
        for item in installed_imgs:
            cur = item.get("current") or {}
            prev = item.get("previous") or {}
            img_rows.append([
                item["id"],
                f"{cur.get('version', '?')} ({cur.get('arch', '?')})",
                (cur.get("sha256") or "")[:16],
                prev.get("version") or word["none"],
            ])
        imgs_node = node(
            "image-table",
            "table",
            columns=[word["image_id"], word["version"], word["sha"], word["rollback"]],
            rows=img_rows,
        )
    else:
        imgs_node = node("image-empty", "text", text=word["no_images"])

    pty_sessions = snap.get("pty_sessions", [])
    if pty_sessions:
        pty_rows = []
        for sess in pty_sessions:
            state_str = "running" if sess["running"] else f"exited ({sess['exit_code']})"
            pty_rows.append([
                sess["session_id"],
                sess["vm"],
                state_str,
                (sess.get("command") or "")[:80],
                _fmt_bytes(int(sess.get("total_bytes", 0))),
            ])
        pty_node = node(
            "pty-table",
            "table",
            columns=[word["pty_id"], word["vm"], word["state"], word["pty_cmd"], word["pty_bytes"]],
            rows=pty_rows,
        )
    else:
        pty_node = node("pty-empty", "text", text=word["no_pty"])

    recent_rows = []
    for at_ts, vm_name, action, outcome in list(manager.recent):
        at = time.localtime(at_ts)
        today = at[:3] == time.localtime()[:3]
        recent_rows.append([
            time.strftime("%H:%M" if today else "%m-%d %H:%M", at),
            vm_name,
            action[:120],
            outcome[:120],
        ])
    recent_node = (
        node(
            "recent-table",
            "table",
            columns=[word["time"], word["vm"], word["action"], word["result"]],
            rows=recent_rows,
        )
        if recent_rows
        else node("recent-empty", "text", text=word["no_recent"])
    )

    return {
        "nodes": [
            node("host", "section", [host_table], title=word["host_section"]),
            node("vms", "section", [vms_node], title=word["vms_section"]),
            node("snapshots", "section", [snaps_node], title=word["snapshots_section"]),
            node("images", "section", [imgs_node], title=word["images_section"]),
            node("pty", "section", [pty_node], title=word["pty_section"]),
            node("recent", "section", [recent_node], title=word["recent_section"]),
        ]
    }


def dispatch_tool(manager: MicroVmManager, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
    try:
        if name == "microvm_status":
            answer = manager.status(name=arguments.get("name"))
        elif name == "microvm_manage":
            answer = manager.manage(arguments)
        elif name == "microvm_exec":
            answer = manager.exec_ssh(arguments)
        elif name == "microvm_pty":
            answer = manager.pty_action(arguments)
        elif name == "microvm_pty_read":
            answer = manager.pty_read_only(arguments)
        elif name == "page":
            answer = render_page(manager, arguments)
        else:
            raise MicroVmError(f"unknown tool {name!r}")
        failed = False
    except (MicroVmError, PtyError, ConfigError, StorageError, WorkspaceError, NetworkError, ImageError, ValueError) as exc:
        answer, failed = {"error": (str(exc) or type(exc).__name__)[:900]}, True
    except Exception as exc:
        answer, failed = {"error": f"{type(exc).__name__}: {exc}"[:900]}, True

    result = {
        "content": [{"type": "text", "text": json.dumps(answer, ensure_ascii=False)}],
        "isError": failed,
    }
    if name == "page" and not failed:
        result["structuredContent"] = answer
    return result


SERVED_TOOLS = frozenset({"microvm_status", "microvm_manage", "microvm_exec", "microvm_pty", "microvm_pty_read", "page"})


def serve(package: Path, manager: MicroVmManager) -> None:
    manifest = json.loads((package / "plugin.json").read_text(encoding="utf-8"))
    tools = [
        {"name": tool["mcp_tool"], "description": tool["description"], "inputSchema": tool["input_schema"]}
        for tool in manifest["tools"]
    ]
    tools.append({"name": "page", "description": "Read-only MicroVM status and snapshot lens.", "inputSchema": {"type": "object"}})
    writing = threading.Lock()

    def reply(request: dict[str, Any], **payload: Any) -> None:
        line = json.dumps({"jsonrpc": "2.0", "id": request["id"], **payload}, ensure_ascii=False)
        with writing:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()

    def run_call(request: dict[str, Any]) -> None:
        params = request.get("params", {})
        reply(request, result=dispatch_tool(manager, params.get("name"), params.get("arguments") or {}))

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        request = json.loads(line)
        if "id" not in request or "method" not in request:
            continue
        method = request["method"]
        if method == "initialize":
            info = {"name": manifest["id"], "version": manifest["version"]}
            reply(request, result={"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": info})
        elif method == "ping":
            reply(request, result={})
        elif method == "tools/list":
            reply(request, result={"tools": tools})
        elif method == "tools/call" and request.get("params", {}).get("name") in SERVED_TOOLS:
            threading.Thread(target=run_call, args=(request,), daemon=True).start()
        else:
            reply(request, error={"code": -32601, "message": f"{method} is not served"})


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    data = Path(os.environ["SHENKO_PLUGIN_DATA"])
    mgr = MicroVmManager(data)

    def _handle_sigterm(*_):
        mgr.shutdown()
        sys.exit(0)

    signal.signal(signal.SIGTERM, _handle_sigterm)
    try:
        serve(Path(__file__).resolve().parent, mgr)
    finally:
        mgr.shutdown()
