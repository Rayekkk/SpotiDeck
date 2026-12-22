# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
# Copyright (c) 2026 Rayek

"""DeckyKit-RS's diff.py for SpotiDeck: each side runs in a network namespace of its own, where api.spotify.com,
accounts.spotify.com and soloist-builds.spotifycdn.com are the fake Spotify on 127.0.0.1:443 (fakeworld.py server,
its CA in SSL_CERT_FILE, which Python's ssl and the Rust backend both read), the handheld has a private LAN address
for the phone page (192.168.77.2) and /run/user/<uid> is an empty folder of the sandbox (no Flatpak app, no session
bus). A case with `small_disk` has its settings folder on a disk of 256 KB, which can be filled. Nothing leaves the
namespace; no sound can play.

    python3.14 tests/diff/run.py <case.json> --diff <DeckyKit-RS>/tools/compare/diff.py --python <dir> --rust <bin>
        [--masked]

With --masked, the files of both sandboxes are compared again whole with the case's `ignore` patterns (masked.py).
"""

import argparse
import hashlib
import importlib.util
import json
import os
import re
import shlex
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
PATTERNS = []


def load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def patch(diff, diff_path: Path):
    """diff.py, with the side runner, environment and namespace of SpotiDeck's cases."""
    diff.SIDE = HERE / "side.py"
    sandbox = diff.SANDBOX
    home = sandbox / "home"
    prepare = diff.prepare

    def prepared(case, base):
        env = prepare(case, base)
        env.update({"DRL_DIFF_SIDE": str(diff_path.parent / "diff_side.py"), "FAKEWORLD_HOME": str(home),
                    "SSL_CERT_FILE": str(home / ".fakeworld" / "tls" / "ca.pem"),
                    "PATH": f"{home / 'fakebin'}:{env['PATH']}"})
        return env

    def command(case, argv):
        uid, gid = os.getuid(), os.getgid()
        hosts = "\\n".join(["127.0.0.1 localhost", "127.0.0.1 api.spotify.com", "127.0.0.1 accounts.spotify.com",
                            "127.0.0.1 soloist-builds.spotifycdn.com", f"127.0.1.1 {os.uname().nodename}"])
        net = sandbox / "net"
        disk = home / "homebrew" / "settings" / case["name"]
        mount = umount = ""
        if case.get("small_disk"):
            mount = f"cp -a {disk} {net}/disk; mount -t tmpfs -o size=256k,mode=700 none {disk}; cp -a {net}/disk/. {disk}"
            umount = f"rm -r {net}/disk; cp -a {disk} {net}/disk; umount {disk}; cp -a {net}/disk/. {disk}"
        script = f"""set -e
plain=$PATH
export PATH=/usr/sbin:/sbin:$PATH
mkdir -p {net}/runuser
printf '{hosts}\\n' > {net}/hosts
ip link set lo up
ip addr add 192.168.77.2/24 dev lo
ip route add default dev lo src 192.168.77.2
mount --bind {net}/hosts /etc/hosts
if [ -d /run/user/{uid} ]; then mount --bind {net}/runuser /run/user/{uid}; fi
python3 {home / 'fakebin' / 'fakeworld.py'} server {home} 2>{net}/server.err &
server=$!
for i in $(seq 100); do [ -e {home}/.fakeworld/tls/ready ] && break; sleep 0.05; done
rm -f {home}/.fakeworld/tls/ready
{mount}
set +e
export PATH=$plain
unshare --user --map-user={uid} --map-group={gid} {shlex.join(argv)}
code=$?
kill $server 2>/dev/null; wait $server 2>/dev/null
{umount}
rm -rf {net}
exit $code
"""
        return ["unshare", "--user", "--map-root-user", "--net", "--mount", "bash", "-c", script]

    snapshot = diff.snapshot

    def masked_snapshot():
        """diff.py's snapshot, the SHA-256 of a shown file taken after the case's `ignore` patterns (the access
        token's expiry is the time of the run); longer files are compared masked by `--masked`."""
        out = snapshot()
        for entry in out.values():
            if "text" in entry:
                for p in PATTERNS:
                    entry["text"] = p.sub("<ignored>", entry["text"])
                entry["sha256"] = "masked:" + hashlib.sha256(entry["text"].encode()).hexdigest()
        return out

    diff.prepare = prepared
    diff.command = command
    diff.snapshot = masked_snapshot


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("case", type=Path)
    ap.add_argument("--diff", type=Path, required=True)
    ap.add_argument("--python", type=Path, required=True)
    ap.add_argument("--rust", type=Path, required=True)
    ap.add_argument("--masked", action="store_true")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--out", type=Path)
    args = ap.parse_args()
    diff = load(args.diff, "diff")
    patch(diff, args.diff.resolve())
    PATTERNS[:] = [re.compile(p) for p in json.loads(args.case.read_text()).get("ignore", [])]
    if args.masked:
        masked = load(HERE / "masked.py", "masked")
        return masked.compare(diff, args.case, args.python, args.rust)
    sys.argv = [str(args.diff), str(args.case), "--python", str(args.python), "--rust", str(args.rust)]
    if args.keep:
        sys.argv.append("--keep")
    if args.out:
        sys.argv += ["--out", str(args.out)]
    return diff.main()


if __name__ == "__main__":
    sys.exit(main())
