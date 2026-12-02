import io
import json
import socket
import struct
import threading
import unittest
from unittest.mock import patch

from client import Daemon, MAX_JPEG, MAX_PACKET, VIDEO_HEADER


class ShortReads(io.BytesIO):
    def read(self, size):
        return super().read(min(2, size))


class PacketTests(unittest.TestCase):
    def test_reads_the_entire_header_and_body_across_short_reads(self):
        daemon = Daemon.__new__(Daemon)
        daemon._io = ShortReads(struct.pack("<I", 5) + b"\x03abcd")
        self.assertEqual(daemon._read(), (3, b"abcd"))

    def test_rejects_invalid_sizes_before_reading_the_body(self):
        for size in (0, MAX_PACKET + 1):
            with self.subTest(size=size):
                daemon = Daemon.__new__(Daemon)
                daemon._io = ShortReads(struct.pack("<I", size) + b"next packet")
                with self.assertRaises(ValueError):
                    daemon._read()
                self.assertEqual(daemon._io.tell(), 4)

    def test_rejects_large_video_before_reading_its_payload(self):
        daemon = Daemon.__new__(Daemon)
        daemon._io = ShortReads(struct.pack("<IB", 2 + VIDEO_HEADER + MAX_JPEG, 1) + b"payload")
        with self.assertRaises(ValueError):
            daemon._read()
        self.assertEqual(daemon._io.tell(), 5)

    def test_reads_video_with_header_and_jpeg(self):
        daemon = Daemon.__new__(Daemon)
        payload = bytes(VIDEO_HEADER) + b"jpeg"
        daemon._io = ShortReads(struct.pack("<IB", 1 + len(payload), 1) + payload)
        self.assertEqual(daemon._read(), (1, payload))


class FrameTests(unittest.TestCase):
    def test_frames_for_lost_phone_are_removed_and_late_frames_are_dropped(self):
        reader, server = socket.socketpair()
        with reader, server:
            def write_packet(kind, body):
                server.sendall(struct.pack("<IB", 1 + len(body), kind) + body)

            def json_packet(message):
                write_packet(0, json.dumps(message).encode())

            def video(seq):
                header = struct.pack("<IQ", 1, seq) + bytes(VIDEO_HEADER - 12)
                write_packet(1, header + b"jpeg")

            json_packet({"ev": "Hello", "protocol": 1})
            with patch("client._open", return_value=(reader.makefile("rwb", buffering=0), reader)):
                daemon = Daemon("test")
            try:
                def serve():
                    with server.makefile("rb") as requests:
                        for expected, answer in [
                            ("Watch", lambda: json_packet({"ev": "Watched", "id": 1})),
                            ("List", lambda: (video(2), json_packet({"ev": "Phones", "id": 2}))),
                            ("List", lambda: (
                                video(3), json_packet({"ev": "Lost", "phone": 1}), video(4),
                                json_packet({"ev": "Phones", "id": 3}),
                            )),
                        ]:
                            size, = struct.unpack("<I", requests.read(4))
                            message = json.loads(requests.read(size)[1:])
                            if message["op"] != expected:
                                return
                            answer()

                threading.Thread(target=serve, daemon=True).start()
                daemon.watch(1, fps=5)
                daemon.request("List", timeout=2)
                self.assertEqual(daemon.take_frame(1), (2, b"jpeg"))
                daemon.request("List", timeout=2)
                self.assertEqual(list(daemon.drain_events()), [{"ev": "Lost", "phone": 1}])
                self.assertIsNone(daemon.take_frame(1))
            finally:
                daemon.close()


if __name__ == "__main__":
    unittest.main()
