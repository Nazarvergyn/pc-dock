import tempfile
import unittest
from pathlib import Path

from build import prepare_output


class OutputTests(unittest.TestCase):
    def test_cannot_replace_non_build_directories(self):
        with tempfile.TemporaryDirectory() as tmp:
            parent = Path(tmp).resolve()
            root = parent / "repo"
            root.mkdir()
            important = root / "source"
            important.mkdir()
            keep = important / "keep"
            keep.write_text("contents")
            for path in (parent, root, important):
                with self.assertRaises(ValueError):
                    prepare_output(path, root)
            self.assertEqual(keep.read_text(), "contents")

    def test_rebuilds_an_owned_output_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            out = prepare_output(root / "out", root)
            stale = out / "docs" / "stale.html"
            stale.touch()
            prepare_output(out, root)
            self.assertFalse(stale.exists())


if __name__ == "__main__":
    unittest.main()
