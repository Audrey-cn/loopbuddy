#!/usr/bin/env bash
# Exercise actual packages on a disposable GitHub-hosted runner. The workflow
# verifies both downloads before this step. This does not drive the updater UI.
set -euo pipefail

if [[ $# != 5 ]]; then
  echo "Usage: bash $0 deb|appimage old-file new-file old-version new-version" >&2
  exit 2
fi
case "$1" in
  deb|DEB) kind=deb ;;
  appimage|AppImage) kind=appimage ;;
  *) exit 2 ;;
esac
if [[ ${GITHUB_ACTIONS:-} != true || ${RUNNER_OS:-} != Linux ||
      ${RUNNER_ENVIRONMENT:-${LOOPBUDDY_UPGRADE_RUNNER:-}} != github-hosted ]]; then
  echo "Requires a disposable GitHub-hosted Linux runner" >&2
  exit 2
fi

old=$(realpath -e -- "$2")
new=$(realpath -e -- "$3")
from=${4#v}
to=${5#v}
[[ -s "$old" && -s "$new" ]]
dpkg --compare-versions "$from" lt "$to"
work=$(mktemp -d "${RUNNER_TEMP:?}/loopbuddy-$kind.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
umask 077
mkdir "$work"/{config,home,runtime,tmp}
cd "$work"

if [[ $kind == deb ]]; then
  package=$(dpkg-deb -f "$old" Package)
  [[ $package == loopbuddy || $package == loop-buddy ]]
  [[ $(dpkg-deb -f "$new" Package) == "$package" ]]
  if dpkg-query -W "$package" >/dev/null 2>&1; then
    echo "Refusing to modify an existing installation of $package" >&2
    exit 1
  fi
fi

install_version() {
  local asset=$1 version=$2
  echo "Installing $kind $version"
  if [[ $kind == deb ]]; then
    [[ $(dpkg-deb -f "$asset" Architecture) == amd64 ]]
    [[ $(dpkg-deb -f "$asset" Version) == "$version" ]]
    sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "$asset"
    [[ $(dpkg-query -W -f='${Status} ${Version}' "$package") == "install ok installed $version" ]]
    binary=$(dpkg-query -L "$package" | grep -x /usr/bin/loopbuddy)
    [[ -x "$binary" ]]
    command_line=("$binary")
  else
    install -m 700 "$asset" LoopBuddy.next
    mv -f LoopBuddy.next LoopBuddy.AppImage
    cmp "$asset" LoopBuddy.AppImage
    # Let the actual AppImage runtime launch its AppRun without a FUSE mount.
    command_line=("$work/LoopBuddy.AppImage" --appimage-extract-and-run)
  fi
}

smoke() {
  local stage=$1 version=$2
  env -i PATH=/usr/bin:/bin LANG=C.UTF-8 HOME="$work/home" TMPDIR="$work/tmp" \
    LOOPBUDDY_CONFIG_DIR="$work/config" WORKBUDDY_AUTH_FILE="$work/absent-cn" \
    WORKBUDDY_AI_AUTH_FILE="$work/absent-global" XDG_RUNTIME_DIR="$work/runtime" \
    GDK_BACKEND=x11 LIBGL_ALWAYS_SOFTWARE=1 WEBKIT_DISABLE_DMABUF_RENDERER=1 \
    xvfb-run -a dbus-run-session -- python3 - "$kind" "$stage" "$version" "${command_line[@]}" <<'PY'
import errno
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time

kind, stage, version, *command = sys.argv[1:]
cfg = Path("config/config.json")
baseline = Path("before.json")
if stage == "old":
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        fixture = dict(port=sock.getsockname()[1], auto_start=True, variant="global",
                       api_key="synthetic-loopbuddy-upgrade-check")
    baseline.write_text(json.dumps(fixture))
    cfg.write_bytes(baseline.read_bytes())
assert cfg.read_bytes() == baseline.read_bytes()
port = json.loads(baseline.read_text())["port"]

def check_free():
    with socket.socket() as probe:
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        probe.bind(("127.0.0.1", port))
        probe.listen()

def get(path):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
    try:
        conn.request("GET", path)
        response = conn.getresponse()
        assert response.status == 200, (path, response.status)
        return json.loads(response.read())
    finally:
        conn.close()

check_free()
process = subprocess.Popen(command, stdin=subprocess.DEVNULL, start_new_session=True)
try:
    deadline = time.monotonic() + 60
    while True:
        assert process.poll() is None, f"desktop exited with {process.returncode}"
        try:
            health = get("/health")
            break
        except OSError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(.2)
    assert health["ok"] and health["service"] == "loopbuddy" and health["version"] == version, health
    time.sleep(1)
    status = get("/status")
    assert status["ok"] and status["port"] == port and status["variant"] == "global"
    assert status["metrics"]["chat_requests"] == 0
    if stage != "old":
        assert status["version"] == version and status["service"] == "loopbuddy"
    assert process.poll() is None
finally:
    if process.poll() is None:
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)
            raise
# The AppImage runtime and its payload may terminate in either order.
deadline = time.monotonic() + 5
while True:
    try:
        check_free()
        break
    except OSError as exc:
        if exc.errno != errno.EADDRINUSE or time.monotonic() >= deadline:
            raise
        time.sleep(.1)
assert cfg.read_bytes() == baseline.read_bytes()
print(f"PASS {kind} {stage} {version} port={port} region=global chats=0 config=unchanged exited port-released")
PY
}

install_version "$old" "$from"
smoke old "$from"
install_version "$new" "$to"
smoke upgraded "$to"
smoke restarted "$to"
echo "PASS Linux $kind upgrade $from -> $to"
