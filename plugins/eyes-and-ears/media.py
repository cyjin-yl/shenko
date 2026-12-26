"""Opens a video, an animated picture or a sound, looks at it and listens to it."""

import base64
import contextlib
import hashlib
import http.client
import ipaddress
import json
import re
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import urljoin, urlsplit

from parts import Parts, Trouble

MAX_BYTES = 400 << 20
MAX_IMAGE_BYTES = 20 << 20
MAX_INLINE_IMAGE_BYTES = 2_600_000
MAX_INLINE_IMAGE_DIM = 1600
KEEP_SECONDS = 3600
NOTES_SECONDS = 60
LISTEN_SECONDS = 600
# Kinds of file ffmpeg may open here. A playlist can name other files and
# addresses, so none of those kinds is in the list.
KINDS = (
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,flv,live_flv,mpegts,mpeg,mpegvideo,asf,m4v,h264,hevc,av1,ivf,"
    "gif,webp_anim,webp_pipe,png_pipe,jpeg_pipe,bmp_pipe,apng,amr,amrnb,amrwb,mp3,wav,ogg,flac,aac,ape,aiff,caf,ac3"
)
# A frame of a film covers at most this many squares of 32 pixels, so that 16 of
# them, two to a step, fit into one video part of 1280 squares.
SQUARE = 32
FRAME_SQUARES = 160
_loading = threading.Lock()


def film_size(width, height):
    """The largest size within the limit that keeps the shape of the picture."""
    factor = min(1.0, (FRAME_SQUARES * SQUARE * SQUARE / (width * height)) ** 0.5)
    return [max(1, int(side * factor / SQUARE + 0.01)) * SQUARE for side in (width, height)]


def clock(seconds):
    whole = int(seconds)
    return f"{whole // 3600}:{whole // 60 % 60:02}:{whole % 60:02}" if whole >= 3600 else f"{whole // 60}:{whole % 60:02}"


def is_public(address):
    ip = ipaddress.ip_address(address)
    if ip.version == 6:
        inner = ip.ipv4_mapped or ip.sixtofour
        if ip in ipaddress.ip_network("64:ff9b::/96"):
            inner = ipaddress.IPv4Address(int(ip) & 0xFFFFFFFF)
        if inner:
            return is_public(str(inner))
    return ip.is_global and not ip.is_multicast


def public_address(host, port):
    try:
        found = [entry[4][0] for entry in socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)]
    except OSError as error:
        raise Trouble(f"{host} was not found: {error}") from error
    if not all(map(is_public, found)):
        raise Trouble(f"{host} is not a public address")
    return found[0]


def download(url, target):
    """Fetch one file. Every redirect is checked, and the connection goes to the checked address."""
    for _ in range(6):
        parts = urlsplit(url)
        if parts.scheme not in ("http", "https") or not parts.hostname:
            raise Trouble("only http and https addresses can be opened")
        port = parts.port or (443 if parts.scheme == "https" else 80)
        plain = socket.create_connection((public_address(parts.hostname, port), port), timeout=15)
        connection = http.client.HTTPConnection(parts.hostname, port, timeout=30)
        connection.sock = ssl.create_default_context().wrap_socket(plain, server_hostname=parts.hostname) if parts.scheme == "https" else plain
        try:
            path = (parts.path or "/") + (f"?{parts.query}" if parts.query else "")
            connection.request("GET", path, headers={"User-Agent": "Mozilla/5.0", "Accept": "*/*"})
            reply = connection.getresponse()
            if reply.status in (301, 302, 303, 307, 308) and reply.getheader("location"):
                url = urljoin(url, reply.getheader("location"))
                continue
            if reply.status != 200:
                raise Trouble(f"the site answered {reply.status}")
            if reply.getheader("content-type", "").startswith("text/html"):
                raise Trouble("this address is a web page, and no video was found on it")
            size = 0
            with open(target, "wb") as file:
                while part := reply.read(1 << 18):
                    size += len(part)
                    if size > MAX_BYTES:
                        raise Trouble(f"the file is larger than {MAX_BYTES >> 20} MB")
                    file.write(part)
            return
        finally:
            connection.close()
    raise Trouble("the site redirects too often")


class Media:
    def __init__(self, data: Path):
        self.parts = Parts(data)
        self.kept = data / "kept"
        self.kept.mkdir(exist_ok=True)

    # Opening -----------------------------------------------------------------

    def _open(self, source):
        """The file behind a source, and what its page says about it."""
        if not re.match(r"https?://", source):
            return Path(source), {}
        with _loading:
            for old in self.kept.iterdir():
                if time.time() - old.stat().st_mtime > KEEP_SECONDS:
                    shutil.rmtree(old, ignore_errors=True)
            home = self.kept / hashlib.sha256(source.encode()).hexdigest()[:24]
            if not home.is_dir():
                with tempfile.TemporaryDirectory(dir=self.kept) as work:
                    self._load(source, Path(work))
                    shutil.copytree(work, home)
        about = home / "about.json"
        return home / "file", json.loads(about.read_text()) if about.is_file() else {}

    def _load(self, url, work):
        direct = re.search(
            r"\.(mp4|webm|mkv|mov|gif|webp|png|jpe?g|bmp|avif|mp3|m4a|ogg|opus|wav|flac|amr|aac)$",
            urlsplit(url).path,
            re.I,
        )
        if not direct:
            parts = urlsplit(url)
            public_address(parts.hostname or "", parts.port or 443)
            problem = self._from_site(url, work)
            if problem is None:
                return
            if "Unsupported URL" not in problem:
                raise Trouble(f"the video could not be loaded: {problem}")
        download(url, work / "file")

    def _from_site(self, url, work):
        """Let yt-dlp load the video of a site it knows. None, or why it did not."""
        start = f"import sys; sys.path.insert(0, {str(self.parts.project('yt-dlp'))!r}); import yt_dlp; yt_dlp.main()"
        done = subprocess.run(
            [sys.executable, "-I", "-c", start, "--ignore-config", "--no-cache-dir", "--no-playlist", "--no-progress",
             # The generic reader would open any address, also one that a page points to.
             "--ies", "default,-generic", "--socket-timeout", "20", "--max-filesize", str(MAX_BYTES),
             "--ffmpeg-location", self.parts.ffmpeg(), "--write-info-json", "-o", "loaded.%(ext)s",
             "-f", "b[height<=480]/bv*[height<=480]+ba/w/wv*+ba/ba", "--", url],
            cwd=work, capture_output=True, text=True, timeout=480)
        about = {}
        for path in work.glob("loaded*.info.json"):
            told = json.loads(path.read_text())
            about = {key: told[key] if isinstance(told[key], (int, float)) else str(told[key])[:600]
                     for key in ("title", "uploader", "upload_date", "description", "view_count") if told.get(key)}
            path.unlink()
        files = sorted(work.glob("loaded.*"), key=lambda path: path.stat().st_size)
        if not files:
            lines = [line for line in done.stderr.splitlines() if line.startswith("ERROR")]
            return (lines or [done.stderr.strip() or f"no file; it may be larger than {MAX_BYTES >> 20} MB"])[-1][:400]
        files[-1].rename(work / "file")
        (work / "about.json").write_text(json.dumps(about, ensure_ascii=False))
        return None

    def _ffmpeg(self, before, file, after, **options):
        return subprocess.run(
            [self.parts.ffmpeg(), "-nostdin", "-hide_banner", *before, "-protocol_whitelist", "file,pipe",
             "-format_whitelist", KINDS, "-i", f"file:{file}", *after], capture_output=True, timeout=300, **options)

    def _facts(self, file):
        told = self._ffmpeg([], file, []).stderr.decode("utf-8", "replace")
        video, audio = re.search(r"Stream .*Video: .*?(\d{2,5})x(\d{2,5})", told), re.search(r"Stream .*Audio: ", told)
        if not video and not audio:
            raise Trouble("this is not a video, picture or sound that can be opened here")
        length = re.search(r"Duration: (\d+):(\d+):([\d.]+)", told)
        if not length:  # some short files do not say; then it is measured
            ends = re.findall(r"time=(\d+):(\d+):([\d.]+)", self._ffmpeg([], file, ["-f", "null", "-"]).stderr.decode("utf-8", "replace"))
            length = ends[-1:] and re.match(r"(\d+):(\d+):([\d.]+)", ":".join(ends[-1]))
        seconds = int(length[1]) * 3600 + int(length[2]) * 60 + float(length[3]) if length else 0.0
        return {"seconds": round(seconds, 1), "size": [int(video[1]), int(video[2])] if video else None, "has_sound": bool(audio)}

    # Looking -----------------------------------------------------------------

    def look(self, source, start=0.0, end=None, frames=16):
        file, about = self._open(source)
        facts = self._facts(file)
        if not facts["size"]:
            raise Trouble("this has sound but no picture; audio.listen can open it")
        last = facts["seconds"]
        end = min(end if end is not None else last, last)
        if last and start >= last:
            raise Trouble(f"it is only {last} seconds long")
        count = max(1, min(int(frames), 48)) if end > start else 1
        moments = [start + (end - start) * (index + 0.5) / count for index in range(count)] if count > 1 else [start]

        def frame(moment):
            fit = "scale='min(1280,iw)':'min(1280,ih)':force_original_aspect_ratio=decrease"
            if count > 1:
                fit = "scale={}:{}".format(*film_size(*facts["size"]))
            return self._ffmpeg(["-ss", f"{moment:.3f}"] if moment else [], file,
                                ["-frames:v", "1", "-vf", fit, "-f", "image2pipe", "-c:v", "mjpeg", "-q:v", "4", "-"]).stdout

        with ThreadPoolExecutor(3) as pool:
            pictures = list(pool.map(frame, moments))
        parts = []
        for moment, picture in zip(moments, pictures):
            if picture:
                image = {"type": "image", "mimeType": "image/jpeg", "data": base64.b64encode(picture).decode()}
                if count > 1:
                    image["_meta"] = {"shenko/seconds": round(moment, 2)}
                parts += [{"type": "text", "text": f"at {clock(moment)} ({moment:.1f} s):"}, image]
        if not parts:
            raise Trouble("no picture could be read from it")
        told = {**facts, "from": round(start, 1), "to": round(end, 1), **({"page_says": about} if about else {})}
        return [{"type": "text", "text": json.dumps(told, ensure_ascii=False)}, *parts]

    def look_image(self, source):
        file, about = self._open(source)
        if not file.is_file():
            raise Trouble("the image file could not be opened")
        raw_size = file.stat().st_size
        if raw_size == 0 or raw_size > MAX_IMAGE_BYTES:
            raise Trouble(f"image must be 1 byte to {MAX_IMAGE_BYTES >> 20} MB")
        data = file.read_bytes()
        head = data[:512].lstrip(b"\xef\xbb\xbf \t\r\n").lower()
        if head.startswith(b"<svg") or (head.startswith(b"<?xml") and b"<svg" in data[:4096].lower()):
            raise Trouble("this is an SVG vector file; render it to PNG with svg.render or svg2png first")
        direct = _direct_raster(data)
        if direct is not None:
            mime, width, height = direct
            if width <= MAX_INLINE_IMAGE_DIM and height <= MAX_INLINE_IMAGE_DIM and len(data) <= MAX_INLINE_IMAGE_BYTES:
                told = {"mime": mime, "size": [width, height], "bytes": len(data), **({"page_says": about} if about else {})}
                return [
                    {"type": "text", "text": json.dumps(told, ensure_ascii=False)},
                    {"type": "image", "mimeType": mime, "data": base64.b64encode(data).decode()},
                ]
        facts = self._facts(file)
        if not facts["size"]:
            raise Trouble("this file is not a recognizable picture")
        fit = "scale='min(1280,iw)':'min(1280,ih)':force_original_aspect_ratio=decrease"
        picture = self._ffmpeg([], file, ["-frames:v", "1", "-vf", fit, "-f", "image2pipe", "-c:v", "mjpeg", "-q:v", "4", "-"]).stdout
        if not picture:
            raise Trouble("no picture could be read from it")
        told = {"mime": "image/jpeg", "size": facts["size"], "bytes": len(picture), **({"page_says": about} if about else {})}
        return [
            {"type": "text", "text": json.dumps(told, ensure_ascii=False)},
            {"type": "image", "mimeType": "image/jpeg", "data": base64.b64encode(picture).decode()},
        ]

    # Listening ---------------------------------------------------------------

    @contextlib.contextmanager
    def _sound(self, source, start, end, most, rate):
        """A part of the sound as plain samples, and what is known about it."""
        file, about = self._open(source)
        with tempfile.TemporaryDirectory(dir=self.kept) as work:
            with open(file, "rb") as opened:
                silk = b"#!SILK_V3" in opened.read(10)
            if silk:
                file = self._voice_message(file, Path(work, "voice.wav"))
            facts = self._facts(file)
            if not facts["has_sound"]:
                raise Trouble("this has no sound")
            last = facts["seconds"]
            if last and start >= last:
                raise Trouble(f"it is only {last} seconds long")
            until = min(end if end is not None else last or most, start + most)
            sound = Path(work, "sound")
            self._ffmpeg(["-ss", str(start), "-t", str(max(until - start, 0.1))], file,
                         ["-vn", "-ac", "1", "-ar", str(rate), "-f", "s16le", str(sound)])
            if not sound.is_file() or not sound.stat().st_size:
                raise Trouble("no sound could be read from it")
            yield sound, {
                "seconds": last, "from": round(start, 1), "to": round(min(until, last or until), 1),
                "next_from": round(until, 1) if last and until < min(last, end or last) else None,
                **({"page_says": about} if about else {})}

    def listen(self, source, start=0.0, end=None):
        with self._sound(source, start, end, LISTEN_SECONDS, 16000) as (sound, told):
            # Singing and noise are no voices to the finder; then all of it is written down.
            lines = self._write_down(sound, "no") or self._write_down(sound, "yes")
        for line in lines:
            line["at"] = clock(line["at"] + start)
        return [{"type": "text", "text": json.dumps({**told, "heard": lines}, ensure_ascii=False)}]

    def notes(self, source, start=0.0, end=None):
        with self._sound(source, start, end, NOTES_SECONDS, 22050) as (sound, told):
            heard = json.loads(self._engine("notes.py", *self.parts.notes(), sound) or '[]')
        lines = [f"{chord['at'] + start:.2f} {'+'.join(chord['notes'])} {chord['for']:.2f}" for chord in heard]
        return [{"type": "text", "text": json.dumps({**told, "notes": lines}, ensure_ascii=False)}]

    def _voice_message(self, file, target):
        sys.path.insert(0, str(self.parts.project("pysilk-mod")))
        import pysilk

        target.write_bytes(pysilk.decode(file.read_bytes(), to_wav=True))
        return target

    def _write_down(self, sound, everything):
        engine, model, finder = self.parts.speech()
        told = self._engine("hear.py", engine, model, finder, sound, everything)
        return [json.loads(line) for line in told.splitlines() if line.startswith("{")]

    def _engine(self, program, *arguments):
        done = subprocess.run([sys.executable, "-I", str(Path(__file__).with_name(program)), *map(str, arguments)],
                              capture_output=True, text=True, timeout=480)
        if done.returncode:
            raise Trouble(f"the engine for sound stopped: {done.stderr.strip()[-300:] or done.returncode}")
        return done.stdout


def _direct_raster(data):
    """Return (mime, width, height) for PNG or JPEG without invoking ffmpeg."""
    if len(data) >= 24 and data[:8] == b"\x89PNG\r\n\x1a\n" and data[12:16] == b"IHDR":
        width, height = struct.unpack(">II", data[16:24])
        if width > 0 and height > 0:
            return "image/png", width, height
    if len(data) >= 4 and data[:3] == b"\xff\xd8\xff":
        pos = 2
        while pos + 1 < len(data):
            if data[pos] != 0xFF:
                break
            while pos < len(data) and data[pos] == 0xFF:
                pos += 1
            if pos >= len(data):
                break
            marker = data[pos]
            pos += 1
            if marker in (0xD9, 0xDA):
                break
            if marker == 0x01 or 0xD0 <= marker <= 0xD8:
                continue
            if pos + 2 > len(data):
                break
            seg_len = struct.unpack(">H", data[pos:pos + 2])[0]
            if seg_len < 2 or pos + seg_len > len(data):
                break
            if marker in (0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF) and seg_len >= 7:
                height, width = struct.unpack(">HH", data[pos + 3:pos + 7])
                if width > 0 and height > 0:
                    return "image/jpeg", width, height
            pos += seg_len
    return None
