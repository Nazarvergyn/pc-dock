import io
import struct
import unittest

from client import Daemon, MAX_PACKET


class ShortReads(io.BytesIO):
    def read(self, size):
        return super().read(min(2, size))


class PacketTests(unittest.TestCase):
    def test_reads_the_entire_header_and_body_across_short_reads(self):
        daemon = Daemon.__new__(Daemon)
        daemon._io = ShortReads(struct.pack("<I", 5) + b"\x01abcd")
        self.assertEqual(daemon._read(), (1, b"abcd"))

    def test_rejects_invalid_sizes_before_reading_the_body(self):
        for size in (0, MAX_PACKET + 1):
            with self.subTest(size=size):
                daemon = Daemon.__new__(Daemon)
                daemon._io = ShortReads(struct.pack("<I", size) + b"next packet")
                with self.assertRaises(ValueError):
                    daemon._read()
                self.assertEqual(daemon._io.tell(), 4)


if __name__ == "__main__":
    unittest.main()
