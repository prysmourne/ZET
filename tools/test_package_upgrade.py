import plistlib
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "mac-client/scripts/preinstall"


@unittest.skipUnless(sys.platform == "darwin", "macOS package script")
class BundleUpgrade(unittest.TestCase):
    def test_moves_only_the_previous_product_and_preserves_other_apps(self):
        with tempfile.TemporaryDirectory() as tmp:
            apps = Path(tmp)
            def migrate():
                return subprocess.run([SCRIPT, "fixture.pkg", apps, "/"], capture_output=True)

            old = apps / "Nuvion Play.app"
            new = apps / "Zet.app"
            new.write_bytes(b"other file")
            self.assertNotEqual(migrate().returncode, 0)
            self.assertEqual(new.read_bytes(), b"other file")
            new.unlink()
            new.symlink_to(apps / "missing")
            self.assertNotEqual(migrate().returncode, 0)
            self.assertTrue(new.is_symlink())
            new.unlink()
            info = old / "Contents/Info.plist"
            info.parent.mkdir(parents=True)
            info.write_bytes(plistlib.dumps({"CFBundleIdentifier": "org.example.unrelated"}))
            self.assertEqual(migrate().returncode, 0)
            self.assertTrue(old.is_dir())
            info.write_bytes(plistlib.dumps({"CFBundleIdentifier": "io.nuvion.play"}))
            new.mkdir()
            self.assertNotEqual(migrate().returncode, 0)
            self.assertTrue(info.is_file())
            new.rmdir()
            self.assertEqual(migrate().returncode, 0)
            self.assertFalse(old.exists())
            self.assertTrue((new / "Contents/Info.plist").is_file())
            self.assertEqual(migrate().returncode, 0)


if __name__ == "__main__":
    unittest.main()
