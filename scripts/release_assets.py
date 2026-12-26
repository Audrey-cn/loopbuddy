#!/usr/bin/env python3
"""Stage and verify the exact release artifacts from native target builds."""
import argparse
import datetime
import hashlib
import json
import plistlib
import re
import shutil
import struct
import subprocess
import tarfile
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parents[1]
CONFIG = ROOT / "src-tauri/tauri.conf.json"
TARGETS = {
    "macos-arm64": ("aarch64-apple-darwin", "darwin-aarch64", "mach-o-arm64", "aarch64"),
    "macos-x64": ("x86_64-apple-darwin", "darwin-x86_64", "mach-o-x64", "x64"),
    "linux-x64": ("x86_64-unknown-linux-gnu", "linux-x86_64", "elf-x64", "amd64"),
    "windows-x64": ("x86_64-pc-windows-msvc", "windows-x86_64", "pe-x64", "x64"),
}


def release_version():
    config = json.loads(CONFIG.read_text(encoding="utf-8"))
    version = config["version"]
    if not re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", version):
        raise ValueError(f"invalid release version: {version}")
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        cwd=ROOT, text=True,
    ))
    if any(pkg["version"] != version for pkg in metadata["packages"]):
        raise ValueError("Cargo and Tauri versions differ")
    return version


def release_notes(version, repo):
    """Use the optional plain-text summary for this exact tag, including on dry runs."""
    tag = f"v{version}"
    lines = [f"LoopBuddy {tag}"]
    summary = ROOT / "scripts" / "release-notes" / f"{tag}.txt"
    if summary.is_file():
        lines.append(summary.read_text(encoding="utf-8").strip())
    lines.append(f"https://github.com/{repo}/releases/tag/{tag}")
    return "\n".join(lines)


def platform_files(platform, version):
    """Map published names to exact paths relative to target/<triple>/release."""
    _, _, _, arch = TARGETS[platform]
    suffix = ".exe" if platform == "windows-x64" else ""
    cli = f"loopbuddy-cli-{version}-{platform}{suffix}"
    files = {cli: f"loopbuddy-cli{suffix}"}
    signed = {}

    def installer(directory, name, *, signed_file=False, update=False):
        saved_name = f"{platform}-{name}" if name.endswith(".app.tar.gz") else name
        files[saved_name] = f"bundle/{directory}/{name}"
        if signed_file:
            sig = f"{platform}-{name}.sig"
            files[sig] = f"bundle/{directory}/{name}.sig"
            signed[saved_name] = (sig, name)
        return saved_name if update else None

    if platform.startswith("macos"):
        installer("dmg", f"LoopBuddy_{version}_{arch}.dmg")
        updater = installer("macos", "LoopBuddy.app.tar.gz", signed_file=True, update=True)
    elif platform == "linux-x64":
        installer("deb", f"LoopBuddy_{version}_{arch}.deb", signed_file=True)
        updater = installer("appimage", f"LoopBuddy_{version}_{arch}.AppImage", signed_file=True, update=True)
    else:
        installer("msi", f"LoopBuddy_{version}_{arch}_en-US.msi", signed_file=True)
        updater = installer("nsis", f"LoopBuddy_{version}_{arch}-setup.exe", signed_file=True, update=True)
    if updater is None:
        raise ValueError(f"missing updater for {platform}")
    return files, signed, updater, cli


def binary_arch(stream):
    """Recognize thin 64-bit native executables by their binary headers."""
    header = stream.read(64)
    if len(header) < 32:
        raise ValueError("truncated executable header")
    if header.startswith(b"\x7fELF"):
        if header[4:6] == b"\x02\x01" and struct.unpack_from("<HH", header, 16) in ((2, 62), (3, 62)):
            return "elf-x64"
    elif header.startswith(b"\xcf\xfa\xed\xfe"):
        cpu, _, kind = struct.unpack_from("<III", header, 4)
        if kind == 2:
            return {0x0100000C: "mach-o-arm64", 0x01000007: "mach-o-x64"}.get(cpu, "unsupported")
    elif header.startswith(b"MZ") and len(header) >= 64:
        offset = struct.unpack_from("<I", header, 60)[0]
        if offset < 64 or offset > 1024 * 1024:
            raise ValueError("invalid PE header offset")
        stream.seek(offset)
        pe = stream.read(26)
        if len(pe) == 26 and pe[:4] == b"PE\0\0":
            machine = struct.unpack_from("<H", pe, 4)[0]
            flags, optional_magic = struct.unpack_from("<HH", pe, 22)
            if machine == 0x8664 and flags & 2 and optional_magic == 0x20B:
                return "pe-x64"
    raise ValueError("unsupported executable format or architecture")


def check_binary(path, expected):
    with path.open("rb") as stream:
        actual = binary_arch(stream)
    if actual != expected:
        raise ValueError(f"{path.name}: expected {expected}, got {actual}")


def require_file(path):
    if path.is_symlink() or not path.is_file() or path.stat().st_size == 0:
        raise ValueError(f"missing or invalid release file: {path}")


def stage(platform, version, release_dir, output):
    files, _, _, cli_name = platform_files(platform, version)
    expected_arch = TARGETS[platform][2]
    cli = release_dir / files[cli_name]
    gui = release_dir / ("loopbuddy.exe" if platform == "windows-x64" else "loopbuddy")
    for executable in (cli, gui):
        require_file(executable)
        check_binary(executable, expected_arch)
    result = subprocess.run([str(cli.resolve()), "--version"], check=True,
                            capture_output=True, text=True, timeout=15)
    if result.stdout.strip() != f"loopbuddy-cli {version}":
        raise ValueError("CLI reports unexpected version")
    for relative in files.values():
        require_file(release_dir / relative)
    if platform == "linux-x64":
        deb = release_dir / f"bundle/deb/LoopBuddy_{version}_amd64.deb"
        for field, expected in (("Architecture", "amd64"), ("Version", version)):
            actual = subprocess.check_output(["dpkg-deb", "-f", str(deb), field], text=True).strip()
            if actual != expected:
                raise ValueError(f"DEB {field}: expected {expected}, got {actual}")
    output.mkdir(parents=True)
    for name, relative in files.items():
        shutil.copy2(release_dir / relative, output / name)
    print(f"PASS {platform}: {expected_arch}, CLI version {version}, {len(files)} staged assets")


def check_mac_archive(path, expected_arch, version):
    """Inspect the exact executable in the signed update archive without extraction."""
    with tarfile.open(path, "r:gz") as archive:
        members = {}
        for member in archive.getmembers():
            if member.isfile():
                name = str(PurePosixPath(member.name))
                if name in members:
                    raise ValueError(f"duplicate archive file: {name}")
                members[name] = member
        app = "LoopBuddy.app/Contents/"
        info_member = members.get(app + "Info.plist")
        if info_member is None:
            raise ValueError("Mac updater archive missing Info.plist")
        with archive.extractfile(info_member) as stream:
            info = plistlib.load(stream)
        if info.get("CFBundleShortVersionString") != version:
            raise ValueError("Mac updater archive has wrong app version")
        executable = info.get("CFBundleExecutable")
        if not executable or PurePosixPath(executable).name != executable:
            raise ValueError("Mac updater archive has invalid app executable")
        member = members.get(app + "MacOS/" + executable)
        if member is None:
            raise ValueError("Mac updater archive missing executable")
        with archive.extractfile(member) as stream:
            actual = binary_arch(stream)
        if actual != expected_arch:
            raise ValueError(f"Mac updater archive: expected {expected_arch}, got {actual}")


def exact_files(directory, expected):
    entries = {item.name for item in directory.iterdir()}
    if entries != set(expected):
        raise ValueError(f"{directory.name}: missing {sorted(set(expected) - entries)}, unexpected {sorted(entries - set(expected))}")
    for name in expected:
        require_file(directory / name)


def checksum(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def assemble(artifacts, output, version, repo):
    endpoint = f"https://github.com/{repo}/releases/latest/download/latest.json"
    updater_config = json.loads(CONFIG.read_text(encoding="utf-8"))["plugins"]["updater"]
    if endpoint not in updater_config["endpoints"]:
        raise ValueError("configured updater endpoint does not match the release repository")
    if set(item.name for item in artifacts.iterdir()) != {f"loopbuddy-platform-{p}" for p in TARGETS}:
        raise ValueError("release requires exactly one artifact directory for each of the four targets")
    entries = {}
    signature_args = []
    platforms = {}
    updater_checks = []
    output.mkdir(parents=True)
    for platform, (_, updater_target, arch, _) in TARGETS.items():
        files, signed, updater, cli = platform_files(platform, version)
        directory = artifacts / f"loopbuddy-platform-{platform}"
        exact_files(directory, files)
        for name in files:
            if name in entries:
                raise ValueError(f"duplicate asset: {name}")
            dest = output / name
            shutil.copy2(directory / name, dest)
            entries[name] = dest
        check_binary(entries[cli], arch)
        updater_checks.append((platform, entries[updater], arch))
        for name, (sig, original) in signed.items():
            signature_args.extend([str(entries[name]), str(entries[sig]), original])
            # tauri-plugin-updater 2.14.1 tries OS-ARCH-BUNDLE before OS-ARCH.
            # Preserve the four defaults and pair each DEB/MSI with its own signature.
            bundle = PurePosixPath(files[name]).parent.name
            target = updater_target if name == updater else f"{updater_target}-{bundle}"
            platforms[target] = {
                "signature": entries[sig].read_text(encoding="utf-8").strip(),
                "url": f"https://github.com/{repo}/releases/download/v{version}/{name}",
            }

    # Authenticity and signed-version checks use the exact library shipped by the updater.
    subprocess.run(
        ["cargo", "run", "--locked", "-p", "loopbuddy-core", "--example", "verify_update",
         "--", str(CONFIG), version, *signature_args],
        cwd=ROOT, check=True,
    )
    for platform, asset, arch in updater_checks:
        if platform.startswith("macos"):
            check_mac_archive(asset, arch, version)
        elif platform == "linux-x64":
            check_binary(asset, arch)
    manifest = {
        "version": version,
        "notes": release_notes(version, repo),
        "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": platforms,
    }
    manifest_path = output / "latest.json"
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    entries[manifest_path.name] = manifest_path
    checksums = output / "SHA256SUMS.txt"
    checksums.write_text("".join(f"{checksum(entries[name])}  {name}\n" for name in sorted(entries)), encoding="ascii")
    exact_files(output, {*entries, checksums.name})
    print(f"PASS four CLI targets, {len(signature_args) // 3} signatures, "
          f"{len(platforms)} updater entries and {len(entries)} checksums")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    staging = sub.add_parser("stage")
    staging.add_argument("--platform", required=True, choices=TARGETS)
    staging.add_argument("--output", required=True, type=Path)
    assembling = sub.add_parser("assemble")
    assembling.add_argument("--artifacts", required=True, type=Path)
    assembling.add_argument("--output", required=True, type=Path)
    assembling.add_argument("--repo", required=True)
    assembling.add_argument("--tag")
    args = parser.parse_args()
    version = release_version()
    if args.command == "stage":
        target = TARGETS[args.platform][0]
        stage(args.platform, version, ROOT / "target" / target / "release", args.output.resolve())
    else:
        if args.tag and args.tag != f"v{version}":
            raise ValueError("release tag does not match workspace version")
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", args.repo):
            raise ValueError("invalid release repository")
        assemble(args.artifacts.resolve(), args.output.resolve(), version, args.repo)


if __name__ == "__main__":
    main()
