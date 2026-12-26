"""python3 -m unittest plugins/tests/test_eyes_and_ears.py (needs no network and no downloads)."""

import socket
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "eyes-and-ears"))
import media
from parts import Trouble


class Media(unittest.TestCase):
    def test_sixteen_frames_of_any_shape_fit_into_one_video_part(self):
        for size in ((1920, 1080), (1080, 1920), (640, 480), (4000, 300), (50, 30)):
            width, height = media.film_size(*size)
            self.assertTrue(width % 32 == height % 32 == 0 and width and height)
            # Two frames share one step.
            self.assertLessEqual(8 * width * height // 1024, 1280)
        self.assertEqual(media.film_size(1920, 1080), [512, 288])

    def test_no_address_and_no_redirect_leads_into_the_private_network(self):
        def answers(*found):
            return mock.patch.object(socket, "getaddrinfo", return_value=[(2, 1, 6, "", (one, 80)) for one in found])
        for found in (["127.0.0.1"], ["8.8.8.8", "10.0.0.1"], ["::ffff:192.168.0.1"], ["64:ff9b::a00:1"], ["169.254.169.254"]):
            with answers(*found), self.assertRaisesRegex(Trouble, "not a public address"):
                media.public_address("site.example", 80)
        with answers("8.8.8.8"):
            self.assertEqual(media.public_address("site.example", 80), "8.8.8.8")
        reply = mock.Mock(status=302, getheader=lambda name, default=None: "http://router/" if name == "location" else default)
        connection = mock.Mock(getresponse=lambda: reply)
        names = lambda host, *_, **__: [(2, 1, 6, "", ("192.168.0.1" if host == "router" else "8.8.8.8", 80))]
        with tempfile.TemporaryDirectory() as home, mock.patch.object(socket, "getaddrinfo", names), \
                mock.patch.object(socket, "create_connection") as connect, \
                mock.patch("http.client.HTTPConnection", return_value=connection), \
                self.assertRaisesRegex(Trouble, "router is not a public address"):
            media.download("http://site.example/a.mp4", Path(home, "a"))
        self.assertEqual(connect.call_count, 1)

    def test_look_image_reads_local_png_directly_and_rejects_svg(self):
        import base64
        import json
        import struct
        import zlib

        def chunk(kind, data):
            return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

        ihdr = struct.pack(">IIBBBBB", 2, 2, 8, 2, 0, 0, 0)
        idat = zlib.compress(b"\x00" + b"\xff\x00\x00" * 2 + b"\x00" + b"\x00\xff\x00" * 2)
        png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")

        with tempfile.TemporaryDirectory() as home:
            data_dir = Path(home) / "data"
            data_dir.mkdir()
            pic = Path(home) / "cat.png"
            pic.write_bytes(png)
            svg = Path(home) / "cat.svg"
            svg.write_text('<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>')

            runner = media.Media(data_dir)
            parts = runner.look_image(str(pic))
            meta = json.loads(parts[0]["text"])
            self.assertEqual(meta["mime"], "image/png")
            self.assertEqual(meta["size"], [2, 2])
            self.assertEqual(parts[1]["type"], "image")
            self.assertEqual(base64.b64decode(parts[1]["data"]), png)

            with self.assertRaisesRegex(Trouble, "svg2png"):
                runner.look_image(str(svg))


if __name__ == "__main__":
    unittest.main()
