#!/bin/bash
# Run on a native macOS host. Only the temporary Applications directory is modified.
# Usage: bash scripts/upgrade/macos.sh OLD.{dmg,app} NEW.{dmg,app} OLD_VERSION NEW_VERSION
set -euo pipefail
exec python3 -I - "$(dirname "$0")/../../LICENSE" "$@" <<'PY'
import http.client
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time

if sys.platform != "darwin" or len(sys.argv) != 6:
    sys.exit("macOS only. Expected OLD_DMG_OR_APP NEW_DMG_OR_APP OLD_VERSION NEW_VERSION")
license_path, old, new = (Path(v).resolve(strict=True) for v in sys.argv[1:4])
before, after = (v.removeprefix("v") for v in sys.argv[4:])
if not all(re.fullmatch(r"\d+\.\d+\.\d+", v) for v in (before, after)):
    sys.exit("Expected two semantic release versions")
if tuple(map(int, before.split("."))) >= tuple(map(int, after.split("."))):
    sys.exit("Upgrade target must be newer than the baseline")


def stage(source, destination, expected):
    """Install a read-only disk image or a preexisting bundle into a private staging path."""
    mount = destination.parent / "image"
    if source.suffix == ".dmg":
        mount.mkdir(exist_ok=True)
        # Tauri embeds our project's LICENSE. Only handle prompts for this exact text.
        resources = plistlib.loads(subprocess.check_output(
            ["hdiutil", "udifderez", "-xml", source], timeout=30))
        reply = b""
        if "LPic" in resources:
            texts = [entry["Data"] for entry in resources.get("TEXT", [])]
            if texts != [license_path.read_bytes()] or "RTF " in resources:
                raise RuntimeError("Unrecognized disk image license")
            reply = b"Y\n" * 16  # hdiutil may paginate before displaying the final prompt.
        subprocess.run(["hdiutil", "attach", "-readonly", "-nobrowse", "-noautoopen",
                        "-mountpoint", mount, source], input=reply, stdout=subprocess.DEVNULL,
                       check=True, timeout=90)
    try:
        bundle = mount / "LoopBuddy.app" if source.suffix == ".dmg" else source
        if bundle.suffix != ".app" or not bundle.is_dir() or bundle.is_symlink():
            raise RuntimeError("Missing LoopBuddy application bundle")
        subprocess.run(["ditto", bundle, destination], check=True, timeout=90)
    finally:
        if source.suffix == ".dmg":
            subprocess.run(["hdiutil", "detach", "-quiet", mount], check=True, timeout=45)
    info = plistlib.loads((destination / "Contents/Info.plist").read_bytes())
    assert info["CFBundleIdentifier"] == "io.github.loopbuddy.desktop"
    assert info["CFBundleExecutable"] == "loopbuddy"
    assert info["CFBundleShortVersionString"] == expected
    binary = destination / "Contents/MacOS/loopbuddy"
    arch = subprocess.check_output(["lipo", "-archs", binary], text=True).split()
    assert platform.machine() in arch, f"Unexpected architecture {arch}"
    if expected == after:
        subprocess.run(["codesign", "--verify", "--deep", "--strict", destination], check=True, timeout=45)
        print("PASS candidate app code and resource seal", flush=True)
    print(f"Staged {source.suffix} v{expected} on {platform.machine()}", flush=True)


def pids(*scope):
    result = subprocess.run(["/usr/sbin/lsof", "-nP", "-t", "-a", *scope],
                            capture_output=True, text=True, timeout=15)
    if result.returncode not in (0, 1):
        raise RuntimeError("Failed to check process ownership")
    return {int(n) for n in result.stdout.split()}


def get(port, path):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
    try:
        conn.request("GET", path)
        response = conn.getresponse()
        assert response.status == 200, (path, response.status)
        return json.loads(response.read())
    finally:
        conn.close()


def launch(label, version):
    process = subprocess.Popen([binary], env=env, cwd=home, stdin=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 35
        while True:
            if process.poll() is not None:
                raise RuntimeError(f"{label} exited during startup ({process.returncode})")
            try:
                health = get(port, "/health")
                break
            except OSError:
                if time.monotonic() >= deadline:
                    raise RuntimeError(f"{label} did not start its local HTTP service")
                time.sleep(0.2)
        assert health["ok"] and health["service"] == "loopbuddy" and health["version"] == version
        state = get(port, "/status")
        assert state["ok"] and state["port"] == port and state["variant"] == "global"
        assert state["metrics"]["chat_requests"] == 0
        # Before 0.2.0 the version and service were only reported by /health.
        if version not in ("0.1.1", "0.1.2"):
            assert state["version"] == version and state["service"] == "loopbuddy"
        assert pids(*listener) == {process.pid}, "Listener must belong only to this child"
        assert pids("-d", "txt", binary) == {process.pid}, "Expected one isolated app instance"
        assert config.read_bytes() == original, "Configuration changed during startup"
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise
    assert not pids(*listener) and not pids("-d", "txt", binary), "Stale listener or app"
    assert config.read_bytes() == original, "Configuration changed during shutdown"
    print(f"PASS {label} v{version}: HTTP, single process, unchanged config and clean exit", flush=True)


with tempfile.TemporaryDirectory(prefix="loopbuddy-upgrade-") as folder:
    root = Path(folder).resolve()
    home = root / "home"
    home.mkdir(mode=0o700)
    config = home / "config.json"
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    listener = ("-iTCP@127.0.0.1:" + str(port), "-sTCP:LISTEN")
    original = json.dumps(dict(port=port, auto_start=True, variant="global",
                               api_key="wb_" + secrets.token_hex(24))).encode()
    config.write_bytes(original)
    config.chmod(0o600)
    # Older panels check for updates at boot. No login or remote service is required here.
    proxy = "http://127.0.0.1:1"
    env = dict(PATH="/usr/bin:/bin:/usr/sbin:/sbin", HOME=str(home), CFFIXED_USER_HOME=str(home),
               TMPDIR=str(home), LOOPBUDDY_CONFIG_DIR=str(home), HTTP_PROXY=proxy, HTTPS_PROXY=proxy,
               NO_PROXY="127.0.0.1,localhost", WORKBUDDY_AUTH_FILE=str(home / "absent-cn"),
               WORKBUDDY_AI_AUTH_FILE=str(home / "absent-global"))
    app = root / "Applications/LoopBuddy.app"
    app.parent.mkdir()
    binary = app / "Contents/MacOS/loopbuddy"
    saved, candidate = root / "previous.app", root / "candidate.app"
    stage(old, app, before)
    launch("baseline", before)
    stage(new, candidate, after)
    app.rename(saved)
    candidate.rename(app)
    launch("upgrade", after)
    launch("restart", after)
    app.rename(candidate)
    saved.rename(app)
    launch("rollback", before)
PY
