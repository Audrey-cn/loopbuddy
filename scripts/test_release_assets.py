import io
import json
import plistlib
import struct
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from release_assets import (
    TARGETS, assemble, binary_arch, check_mac_archive, checksum, exact_files, platform_files,
    release_notes,
)

VERSION = "0.1.1"


def mach(cpu):
    return struct.pack("<IIIIIIII", 0xFEEDFACF, cpu, 0, 2, 0, 0, 0, 0) + bytes(32)


def elf():
    header = bytearray(64)
    header[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<HH", header, 16, 3, 62)
    return bytes(header)


def pe():
    header = bytearray(128)
    header[:2] = b"MZ"
    struct.pack_into("<I", header, 60, 64)
    header[64:68] = b"PE\0\0"
    struct.pack_into("<H", header, 68, 0x8664)
    struct.pack_into("<HH", header, 86, 2, 0x20B)
    return bytes(header)


def archive(path, cpu, version=VERSION):
    with tarfile.open(path, "w:gz") as tar:
        for name, data in {
            "LoopBuddy.app/Contents/Info.plist": plistlib.dumps({
                "CFBundleShortVersionString": version, "CFBundleExecutable": "loopbuddy",
            }),
            "LoopBuddy.app/Contents/MacOS/loopbuddy": mach(cpu),
        }.items():
            member = tarfile.TarInfo(name)
            member.size = len(data)
            tar.addfile(member, io.BytesIO(data))


class ReleaseTest(unittest.TestCase):
    def test_four_architectures_and_rejections(self):
        for data, expected in (
            (mach(0x0100000C), "mach-o-arm64"), (mach(0x01000007), "mach-o-x64"),
            (elf(), "elf-x64"), (pe(), "pe-x64"),
        ):
            self.assertEqual(binary_arch(io.BytesIO(data)), expected)
        bad_pe = bytearray(pe())
        struct.pack_into("<H", bad_pe, 68, 0x14C)
        for data in (bytes(64), b"PE", bad_pe):
            with self.assertRaises(ValueError):
                binary_arch(io.BytesIO(data))

    def test_asset_names_are_disjoint_and_exact(self):
        names = set()
        for platform in TARGETS:
            files, signed, updater, cli = platform_files(platform, VERSION)
            self.assertFalse(names.intersection(files))
            names.update(files)
            self.assertIn(platform, cli)
            self.assertIn(updater, signed)
            self.assertFalse(any(n.endswith(".d") or n == "loopbuddy.exe" for n in files))
        self.assertEqual(len(names), 18)

    def test_missing_extra_and_empty_assets_fail(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with self.assertRaises(ValueError):
                exact_files(root, ["a"])
            (root / "a").touch()
            with self.assertRaises(ValueError):
                exact_files(root, ["a"])
            (root / "a").write_bytes(b"one")
            exact_files(root, ["a"])
            (root / "unexpected.d").write_bytes(b"extra")
            with self.assertRaises(ValueError):
                exact_files(root, ["a"])

    def test_matching_name_must_be_a_regular_file(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / "stage"
            root.mkdir()
            asset = root / "installer"
            asset.mkdir()
            with self.assertRaises(ValueError):
                exact_files(root, ["installer"])
            asset.rmdir()
            target = Path(temp) / "other"
            target.write_bytes(b"fixture")
            try:
                asset.symlink_to(target)
            except OSError as e:
                if getattr(e, "winerror", None) != 1314:
                    raise
            else:
                with self.assertRaises(ValueError):
                    exact_files(root, ["installer"])
                asset.unlink()
            asset.write_bytes(b"fixture")
            exact_files(root, ["installer"])

    def test_mac_updater_archive_version_and_architecture(self):
        with tempfile.TemporaryDirectory() as temp:
            p = Path(temp) / "update.tar.gz"
            archive(p, 0x0100000C)
            check_mac_archive(p, "mach-o-arm64", VERSION)
            with self.assertRaises(ValueError):
                check_mac_archive(p, "mach-o-x64", VERSION)
            with self.assertRaises(ValueError):
                check_mac_archive(p, "mach-o-arm64", "0.1.2")

    def test_notes_only_include_the_matching_version_summary(self):
        repo = "Audrey-cn/loopbuddy"
        current = release_notes("0.1.2", repo)
        self.assertIn("CLI", current)
        self.assertIn("SHA256SUMS.txt", current)
        self.assertTrue(current.endswith(f"https://github.com/{repo}/releases/tag/v0.1.2"))
        other = release_notes("42.0.0", repo)
        self.assertEqual(other.splitlines(), [
            "LoopBuddy v42.0.0", f"https://github.com/{repo}/releases/tag/v42.0.0",
        ])

    def test_complete_manifest_and_failure_before_publication(self):
        # Synthetic files test the assembly contract. The actual cryptographic verifier
        # is exercised against real signed packages by the release workflow.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            artifacts = root / "artifacts"
            artifacts.mkdir()
            for platform, (_, _, arch, _) in TARGETS.items():
                d = artifacts / f"loopbuddy-platform-{platform}"
                d.mkdir()
                files, _, updater, cli = platform_files(platform, VERSION)
                for name in files:
                    if name.endswith(".sig"):
                        # Derive fixture values from filenames independently of the pairing logic.
                        (d / name).write_text(f"test-{name}\n", encoding="utf-8")
                    else:
                        (d / name).write_bytes(b"synthetic installer")
                if arch.startswith("mach-o"):
                    cpu = 0x0100000C if arch == "mach-o-arm64" else 0x01000007
                    (d / cli).write_bytes(mach(cpu))
                    archive(d / updater, cpu)
                elif arch == "elf-x64":
                    (d / cli).write_bytes(elf())
                    (d / updater).write_bytes(elf())
                else:
                    (d / cli).write_bytes(pe())
            bad = root / "bad"
            with patch("release_assets.subprocess.run", side_effect=subprocess.CalledProcessError(1, "verify")):
                with self.assertRaises(subprocess.CalledProcessError):
                    assemble(artifacts, bad, VERSION, "Audrey-cn/loopbuddy")
            self.assertFalse((bad / "latest.json").exists())
            self.assertFalse((bad / "SHA256SUMS.txt").exists())
            out = root / "out"
            with patch("release_assets.subprocess.run") as verifier:
                assemble(artifacts, out, VERSION, "Audrey-cn/loopbuddy")
                args = verifier.call_args.args[0]
                self.assertEqual(len(args[args.index("--") + 3:]), 6 * 3)
            manifest = json.loads((out / "latest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["version"], VERSION)
            self.assertIn(f"v{VERSION}", manifest["notes"])
            self.assertIn("https://github.com/Audrey-cn/loopbuddy/releases/", manifest["notes"])
            self.assertTrue(manifest["notes"].endswith(
                f"https://github.com/Audrey-cn/loopbuddy/releases/tag/v{VERSION}"
            ))
            assets = {
                "darwin-aarch64": ("macos-arm64-LoopBuddy.app.tar.gz", ""),
                "darwin-x86_64": ("macos-x64-LoopBuddy.app.tar.gz", ""),
                "linux-x86_64": (f"LoopBuddy_{VERSION}_amd64.AppImage", "linux-x64-"),
                "linux-x86_64-deb": (f"LoopBuddy_{VERSION}_amd64.deb", "linux-x64-"),
                "windows-x86_64": (f"LoopBuddy_{VERSION}_x64-setup.exe", "windows-x64-"),
                "windows-x86_64-msi": (f"LoopBuddy_{VERSION}_x64_en-US.msi", "windows-x64-"),
            }
            self.assertEqual(set(manifest["platforms"]), set(assets))
            for target, (asset, sig_prefix) in assets.items():
                with self.subTest(target=target):
                    self.assertEqual(manifest["platforms"][target], {
                        "url": f"https://github.com/Audrey-cn/loopbuddy/releases/download/v{VERSION}/{asset}",
                        "signature": f"test-{sig_prefix}{asset}.sig",
                    })
            for platform, (_, target, _, _) in TARGETS.items():
                _, signed, updater, _ = platform_files(platform, VERSION)
                sig, _ = signed[updater]
                self.assertTrue(manifest["platforms"][target]["url"].endswith(f"/v{VERSION}/{updater}"))
                self.assertEqual(manifest["platforms"][target]["signature"], (out / sig).read_text().strip())
            for line in (out / "SHA256SUMS.txt").read_text().splitlines():
                digest, name = line.split("  ", 1)
                self.assertEqual(digest, checksum(out / name))
            self.assertEqual(len(list(out.iterdir())), 20)


if __name__ == "__main__":
    unittest.main()
