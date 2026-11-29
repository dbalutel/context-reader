#!/usr/bin/env bash
# Test, build and ship the Rust server, then restart it (./deploy/deploy.sh [HOST], default vps). It only changes
# the program and public/. The first switch from Python has its own steps: see CUTOVER.md.
set -euo pipefail
HOST=${1:-vps}
APP=/srv/context-reader
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"

if ! ssh "$HOST" systemctl cat context-reader | grep -qxF "ExecStart=$APP/context-reader"; then
    echo "$HOST isn't running the Rust server yet. Follow deploy/CUTOVER.md for the first switch." >&2
    exit 1
fi
CPU=$(ssh "$HOST" uname -m)
case "$CPU" in
    x86_64 | aarch64) TARGET=$CPU-unknown-linux-gnu ;;
    *) echo "There's no build for $HOST's CPU ($CPU)." >&2; exit 1 ;;
esac

tests/run.sh
# cargo-zigbuild runs Zig through .venv's Python. glibc 2.35 is older than Ubuntu 24.04's, so it runs there.
PATH="$PWD/.venv/bin:$PATH" cargo zigbuild --release --locked --target "$TARGET.2.35"

# upload next to the running program, then swap them in one step
rsync -az "target/$TARGET/release/context-reader" "$HOST:$APP/context-reader.new"
rsync -az --delete public/ "$HOST:$APP/public/"
if ! ssh "$HOST" bash -s <<REMOTE
set -euo pipefail
cd $APP
cp -p context-reader context-reader.previous
mv -f context-reader.new context-reader
sudo systemctl restart context-reader
sleep 2
systemctl is-active context-reader
curl -fsS --max-time 5 http://127.0.0.1:8095/api/config
REMOTE
then
    echo >&2
    echo "The new version may not be running. See what happened:" >&2
    echo "  ssh $HOST 'sudo journalctl -u context-reader -n 30 --no-pager'" >&2
    echo "If the swap happened, go back to the previous program (public/ stays new):" >&2
    echo "  ssh $HOST 'cd $APP && cp -p context-reader.previous context-reader.new && mv -f context-reader.new context-reader && sudo systemctl restart context-reader'" >&2
    exit 1
fi
echo
echo "deployed to $HOST"
