#!/usr/bin/env python3
"""Start/stop only this CI fixture's private loopback OpenSSH listener.

The real Rust tmux regression owns its separate UUID socket and retains its
Store/CAS/receipts below --evidence-root. Keys stay outside the uploaded evidence.
Provisioning includes a pinned-key authenticated round trip; failure is fatal.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import pwd
import select
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import uuid


def write_json(path, value):
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    temporary.replace(path)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def process_identity(pid):
    process = Path("/proc") / str(pid)
    fields = (process / "stat").read_text().rsplit(") ", 1)[1].split()
    return {
        "pid": pid,
        "start_ticks": int(fields[19]),
        "boot_id": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
        "executable": str((process / "exe").resolve(strict=True)),
    }


def exited(fd, milliseconds=0):
    poller = select.poll()
    poller.register(fd, select.POLLIN)
    return bool(poller.poll(milliseconds))


def retire(listener):
    report = {"pid": listener["pid"], "signals": []}
    try:
        fd = os.pidfd_open(listener["pid"])
    except ProcessLookupError:
        return {**report, "status": "already_exited"}
    try:
        if exited(fd):
            return {**report, "status": "already_exited"}
        current = process_identity(listener["pid"])
        command = (Path("/proc") / str(listener["pid"]) / "cmdline").read_bytes()
        config = Path(listener["config"])
        if (any(current[key] != listener[key] for key in current)
                or os.fsencode(config) not in command
                or digest(config) != listener["config_sha256"]):
            raise RuntimeError("REFUSED: listener PID/start/boot/executable/config changed; no signal sent")
        report["matched_identity"] = current
        # The pidfd continues to designate this exact process if its PID exits
        # or is reused between the identity check and either signal.
        for sig, wait_ms in ((signal.SIGTERM, 10000), (signal.SIGKILL, 5000)):
            try:
                signal.pidfd_send_signal(fd, sig)
                report["signals"].append(sig.name)
            except ProcessLookupError:
                pass
            if exited(fd, wait_ms):
                return {**report, "status": "retired"}
        raise RuntimeError("listener retirement was not observed within 15 seconds")
    except (FileNotFoundError, ProcessLookupError):
        if exited(fd):
            return {**report, "status": "already_exited"}
        raise
    finally:
        os.close(fd)


def remove_private(preparation):
    private = Path(preparation["private_directory"])
    if not private.exists():
        return
    marker = {"fixture_id": preparation["fixture_id"], "evidence_root": preparation["evidence_root"]}
    if (private.is_symlink() or not private.name.startswith("shenko-tmux-ssh-")
            or private.stat().st_uid != os.geteuid()
            or json.loads((private / "owner.json").read_text()) != marker):
        raise RuntimeError("REFUSED: private key directory no longer belongs to this fixture")
    shutil.rmtree(private)


def command(argv):
    result = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
    if result.returncode:
        raise RuntimeError(f"command failed ({result.returncode}): {argv!r}: {result.stderr.decode(errors='replace')}")
    return result.stdout.decode()


def config_path(path):
    return '"' + str(path).replace('\\', '\\\\').replace('"', '\\"') + '"'


def start(arguments):
    root = arguments.evidence_root.resolve()
    root.mkdir(parents=True, exist_ok=True)
    if (root / "preparation.json").exists():
        raise RuntimeError("fixture root was already used; retain it and select a fresh evidence root")
    private_parent = arguments.private_root.resolve(strict=True)
    excluded = [root]
    if os.environ.get("GITHUB_WORKSPACE"):
        excluded.append((Path(os.environ["GITHUB_WORKSPACE"]) / ".ci/evidence").resolve())
    if any(private_parent == path or private_parent.is_relative_to(path) for path in excluded):
        raise RuntimeError("private key directory must be outside uploaded evidence")
    for path in (root, private_parent):
        if "\n" in str(path) or "\r" in str(path):
            raise RuntimeError("fixture paths must be single-line values")
    private = Path(tempfile.mkdtemp(prefix="shenko-tmux-ssh-", dir=private_parent))
    os.chmod(private, 0o700)
    preparation = {"fixture_id": str(uuid.uuid4()), "evidence_root": str(root),
                   "private_directory": str(private), "source_revision": os.environ.get("GITHUB_SHA")}
    write_json(private / "owner.json", {key: preparation[key] for key in ("fixture_id", "evidence_root")})
    write_json(root / "preparation.json", preparation)
    child = None
    listener = None
    try:
        sshd = Path(shutil.which("sshd") or "/usr/sbin/sshd").resolve(strict=True)
        user = pwd.getpwuid(os.geteuid()).pw_name
        if any(character.isspace() for character in user) or not user:
            raise RuntimeError("invalid fixture account")
        for name in ("host_ed25519", "client_ed25519"):
            command(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(private / name)])
        shutil.copyfile(private / "client_ed25519.pub", private / "authorized_keys")
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        public = (private / "host_ed25519.pub").read_text().split()
        (private / "known_hosts").write_text(f"[127.0.0.1]:{port} {public[0]} {public[1]}\n")
        config = private / "sshd_config"
        # Same locked-account handling as tests/support/ssh_fixture.rs; public
        # keys are authorized only through this private config, never ~/.ssh.
        pam = "yes" if os.geteuid() == 0 else "no"
        config.write_text(
            f"ListenAddress 127.0.0.1\nPort {port}\n"
            f"HostKey {config_path(private / 'host_ed25519')}\n"
            f"PidFile {config_path(private / 'pid')}\n"
            f"AuthorizedKeysFile {config_path(private / 'authorized_keys')}\n"
            f"AllowUsers {user}\nUsePAM {pam}\nStrictModes no\n"
            "PubkeyAuthentication yes\nAuthenticationMethods publickey\n"
            "PasswordAuthentication no\nKbdInteractiveAuthentication no\n"
            "PermitRootLogin prohibit-password\nAllowTcpForwarding no\n"
            "AllowAgentForwarding no\nX11Forwarding no\nPermitTunnel no\nLogLevel VERBOSE\n"
        )
        command([str(sshd), "-t", "-f", str(config)])
        with (root / "sshd.log").open("xb") as log:
            child = subprocess.Popen([str(sshd), "-D", "-e", "-f", str(config)],
                                     stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                     start_new_session=True)
        listener = {**process_identity(child.pid), "config": str(config),
                    "config_sha256": digest(config), "fixture_id": preparation["fixture_id"]}
        write_json(root / "listener.json", listener)
        deadline = time.monotonic() + 30
        while True:
            if child.poll() is not None:
                raise RuntimeError(f"fixture sshd exited with {child.returncode}; see sshd.log")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    break
            except OSError:
                if time.monotonic() >= deadline:
                    raise RuntimeError("fixture sshd did not listen within 30 seconds")
                time.sleep(0.1)
        expected = "shenko-tmux-" + preparation["fixture_id"]
        started = time.monotonic()
        received = command([
            "ssh", "-F", "/dev/null", "-p", str(port), "-i", str(private / "client_ed25519"),
            "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none",
            "-o", "StrictHostKeyChecking=yes", "-o", f"UserKnownHostsFile={private / 'known_hosts'}",
            "-o", "GlobalKnownHostsFile=/dev/null", "-o", "ConnectionAttempts=1",
            "-o", "ConnectTimeout=10", f"{user}@127.0.0.1", f"printf '%s' '{expected}'",
        ])
        write_json(root / "authentication.json", {"stdout": received, "expected_nonce": expected,
                                                  "elapsed_seconds": time.monotonic() - started})
        observed = process_identity(child.pid)
        if received != expected or observed != {key: listener[key] for key in observed}:
            raise RuntimeError("authenticated probe or listener identity changed")
        bindings = {
            "SHENKO_TMUX_SSH_TARGET": f"{user}@127.0.0.1:{port}",
            "SHENKO_TMUX_SSH_KNOWN_HOSTS": str(private / "known_hosts"),
            "SHENKO_TMUX_SSH_KEY": str(private / "client_ed25519"),
            "SHENKO_TMUX_EVIDENCE_ROOT": str(root),
        }
        write_json(root / "provision.json", {"status": "authenticated", "bindings": bindings,
                                            "listener": listener})
        # Publish only after real authentication succeeds. No credential bytes
        # or fallback target enter GITHUB_ENV or any uploaded artifact.
        if arguments.github_env:
            with arguments.github_env.open("a") as output:
                for key, value in bindings.items():
                    output.write(f"{key}={value}\n")
        print(json.dumps({"status": "authenticated", "bindings": bindings}))
    except BaseException as error:
        cleanup = {"status": "not_started"}
        try:
            if listener:
                cleanup = retire(listener)
            elif child and child.poll() is None:
                # Do not invent a historical token if launch observation failed.
                raise RuntimeError("launch identity unavailable; no signal sent, inspect owned configuration")
            remove_private(preparation)
        except BaseException as cleanup_error:
            cleanup = {"status": "unresolved", "error": str(cleanup_error)}
        write_json(root / "provision.json", {"status": "failed", "error": str(error), "cleanup": cleanup})
        raise


def stop(arguments):
    root = arguments.evidence_root.resolve()
    root.mkdir(parents=True, exist_ok=True)
    report = {"requested_unix_ns": time.time_ns(), "scope": "owned OpenSSH listener and private keys"}
    try:
        preparation_path = root / "preparation.json"
        if not preparation_path.exists():
            report["status"] = "not_started"
        else:
            preparation = json.loads(preparation_path.read_text())
            listener_path = root / "listener.json"
            if listener_path.exists():
                listener = json.loads(listener_path.read_text())
                if listener["fixture_id"] != preparation["fixture_id"]:
                    raise RuntimeError("listener and private fixture owner differ")
                report.update(retire(listener))
            else:
                if (Path(preparation["private_directory"]) / "pid").exists():
                    raise RuntimeError("unrecorded listener pidfile; no signal sent")
                report["status"] = "not_started"
            remove_private(preparation)
            report["private_keys_removed"] = True
    except BaseException as error:
        report.update(status="unresolved", error=str(error))
    write_json(root / f"cleanup-{report['requested_unix_ns']}.json", report)
    print(json.dumps(report))
    if report["status"] == "unresolved":
        raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    launch = commands.add_parser("start", help="provision and authenticate one private loopback listener")
    launch.add_argument("--evidence-root", type=Path, required=True)
    launch.add_argument("--private-root", type=Path,
                        default=Path(os.environ.get("RUNNER_TEMP", tempfile.gettempdir())))
    launch.add_argument("--github-env", type=Path, default=os.environ.get("GITHUB_ENV"))
    retire_parser = commands.add_parser("stop", help="retire only the recorded process after identity checks")
    retire_parser.add_argument("--evidence-root", type=Path, required=True)
    arguments = parser.parse_args()
    (start if arguments.command == "start" else stop)(arguments)


if __name__ == "__main__":
    main()
