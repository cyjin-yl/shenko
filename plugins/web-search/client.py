"""The HTTP client of this plugin and the rule that it only reaches public addresses.

Search engines and many sites refuse a client whose TLS handshake is not a
browser's, so pages are requested with primp, which copies a browser's. Its
wheel is one file without dependencies. It is not in this package: the first
use downloads the pinned file into the data directory and checks its digest.
"""

import hashlib
import ipaddress
import os
import platform
import random
import re
import shutil
import socket
import sys
import tempfile
import threading
import urllib.request
import zipfile
from pathlib import Path

HOST = "https://files.pythonhosted.org/packages/"
WHEELS = {
    "x86_64": (
        "d5/39/a41dc0f8ddfba37edfd3b1e4db7722030cbb607f9ff8e4b38ebce6d0ca3f/primp-2.0.2-cp310-abi3-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        "d75d6151f131ce33da6fc141a27f533796dfcbe93d3a2cb28e9a5c4b489cf9e2",
        6623375,
    ),
    "aarch64": (
        "21/17/ea984bffd783a54194b8a9e99b7266575f61ee6b71cc024367bd76f2ca75/primp-2.0.2-cp310-abi3-manylinux2014_aarch64.manylinux_2_17_aarch64.whl",
        "a1db5fdc53b8c99267e04e31aa8987e8c967dc0181fd84bbfffd280c42f6200c",
        6356675,
    ),
}
TIMEOUT = 12
MAX_BYTES = 8 << 20
_loading = threading.Lock()


class Refused(Exception):
    """A request this plugin does not make, or a page it cannot give as text."""


def load_primp(data: Path):
    """Import primp, downloading it when this data directory does not hold it yet."""
    with _loading:
        if "primp" in sys.modules:
            return sys.modules["primp"]
        machine = platform.machine()
        if machine not in WHEELS:
            raise Refused(f"no pinned HTTP client for {machine}")
        path, digest, size = WHEELS[machine]
        home = data / "client" / digest[:16]
        if not home.is_dir():
            try:
                with urllib.request.urlopen(HOST + path, timeout=30) as reply:
                    wheel = reply.read(size + 1)
            except OSError as error:
                raise Refused(f"the HTTP client could not be downloaded from files.pythonhosted.org: {error}") from error
            if hashlib.sha256(wheel).hexdigest() != digest:
                raise Refused("the downloaded HTTP client does not have the pinned digest")
            home.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(dir=home.parent) as work:
                archive = Path(work, "primp.whl")
                archive.write_bytes(wheel)
                unpacked = Path(work, "unpacked")
                zipfile.ZipFile(archive).extractall(unpacked)
                try:
                    os.rename(unpacked, home)
                except OSError:
                    if not home.is_dir():  # another process of this plugin was first
                        raise
            for old in home.parent.iterdir():
                if re.fullmatch("[0-9a-f]{16}", old.name) and old != home:
                    shutil.rmtree(old, ignore_errors=True)
        sys.path.insert(0, str(home))
        import primp

        return primp


def is_public(address: str) -> bool:
    """Whether an IP address, and any IPv4 address inside it, is on the public internet."""
    ip = ipaddress.ip_address(address)
    if ip.version == 6:
        inner = ip.ipv4_mapped or ip.sixtofour
        if ip in ipaddress.ip_network("64:ff9b::/96"):
            inner = ipaddress.IPv4Address(int(ip) & 0xFFFFFFFF)
        if inner:
            return is_public(str(inner))
    return ip.is_global and not ip.is_multicast


class Gate:
    """A SOCKS5 server on loopback that carries one request's connections.

    The HTTP client gives it host names. It looks each one up once, refuses it
    unless every address is public, and connects to the address it has just
    checked. So each redirect is checked, and a name cannot change its address
    between the check and the connection.
    """

    def __enter__(self):
        self.refusal = None
        self.sockets = []
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.url = f"socks5h://127.0.0.1:{self.listener.getsockname()[1]}"
        threading.Thread(target=self._accept, daemon=True).start()
        return self

    def __exit__(self, *_):
        for item in [self.listener, *self.sockets]:
            try:
                item.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            item.close()

    def _accept(self):
        while True:
            try:
                client, _ = self.listener.accept()
            except OSError:
                return
            self.sockets.append(client)
            threading.Thread(target=self._serve, args=(client,), daemon=True).start()

    def _serve(self, client):
        try:
            client.settimeout(TIMEOUT)
            words = client.makefile("rb")
            words.read(words.read(2)[1])
            client.sendall(b"\x05\x00")
            kind = words.read(4)[3]
            if kind == 3:
                host = words.read(words.read(1)[0]).decode("idna")
            else:
                host = str(ipaddress.ip_address(words.read(4 if kind == 1 else 16)))
            port = int.from_bytes(words.read(2))
            remote = self._connect(host, port)
        except (OSError, ValueError, IndexError, UnicodeError, Refused) as error:
            self.refusal = self.refusal or f"{error}"
            client.close()
            return
        self.sockets.append(remote)
        client.sendall(b"\x05\x00\x00\x01" + bytes(6))
        # The request has its own time limit, and leaving the gate closes both ends.
        client.settimeout(None)
        remote.settimeout(None)
        threading.Thread(target=self._copy, args=(client, remote), daemon=True).start()
        self._copy(remote, client)

    def _connect(self, host, port):
        try:
            found = [entry[4][0] for entry in socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)]
        except OSError as error:
            raise Refused(f"{host} was not found: {error}") from error
        for address in found:
            if not is_public(address):
                raise Refused(f"{host} is not a public address")
        for address in found:
            try:
                return socket.create_connection((address, port), timeout=TIMEOUT / 2)
            except OSError as error:
                last = error
        raise Refused(f"{host} did not accept a connection: {last}")

    def _copy(self, source, target):
        try:
            while part := source.recv(65536):
                target.sendall(part)
        except OSError:
            pass
        for item in (source, target):
            try:
                item.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


class Browser:
    """One request, or a few to one site that share cookies."""

    def __init__(self, data: Path):
        self.primp = load_primp(data)

    def __enter__(self):
        self.gate = Gate().__enter__()
        self.client = self.primp.Client(
            # Sites answer a phone with another page, which the readers here do not know.
            impersonate="random", impersonate_os=random.choice(("windows", "macos", "linux")),
            timeout=TIMEOUT, proxy=self.gate.url, max_redirects=5,
        )
        return self

    def __exit__(self, *_):
        self.gate.__exit__()

    def request(self, method: str, url: str, **options) -> "Reply":
        if not re.match(r"https?://[^/]", url):
            raise Refused("only http and https addresses can be read")
        body = bytearray()
        try:
            reply = self.client.request(method, url, stream=True, **options)
            for part in reply.iter_bytes():
                body += part
                if len(body) > MAX_BYTES:
                    raise Refused(f"the site sent more than {MAX_BYTES >> 20} MiB")
        except self.primp.PrimpError as error:
            raise Refused(self.gate.refusal or f"{type(error).__name__}: {error}"[:200]) from error
        return Reply(reply.url, reply.status_code, reply.headers.get("content-type", ""), bytes(body))


class Reply:
    def __init__(self, url: str, status: int, kind: str, body: bytes):
        self.url, self.status, self.kind = url, status, kind.lower()
        # The header names the encoding, or else the page does in its own head.
        named = re.search(r"charset=[\"']?([\w-]+)", self.kind) or re.search(
            r"<meta[^>]+charset=[\"']?([\w-]+)", body[:4096].decode("latin-1"), re.I
        )
        encoding = named[1].lower() if named else "utf-8"
        if encoding in ("gb2312", "gbk"):
            encoding = "gb18030"
        try:
            self.text = body.decode(encoding, "replace")
        except LookupError:
            self.text = body.decode("utf-8", "replace")
