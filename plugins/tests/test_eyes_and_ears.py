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


if __name__ == "__main__":
    unittest.main()
