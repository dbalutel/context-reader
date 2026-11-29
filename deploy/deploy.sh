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

# Upload next to what's running. The server switches to the new program first. Only if it works does public/ change.
rsync -az "target/$TARGET/release/context-reader" "$HOST:$APP/context-reader.new"
rsync -az --delete public/ "$HOST:$APP/public.new/"
if ! ssh "$HOST" bash -s <<REMOTE
main() {
set -euo pipefail
cd $APP
healthy() {
    systemctl is-active --quiet context-reader && curl -fsS --max-time 5 http://127.0.0.1:8095/api/config
}
# only a program that works may become the backup
if healthy >/dev/null; then cp -p context-reader context-reader.previous; fi
mv -f context-reader.new context-reader
sudo systemctl restart context-reader || true
sleep 2
if healthy; then
    rsync -a --delete public.new/ public/
    return 0
fi
if [ -e context-reader.previous ]; then
    cp -p context-reader.previous context-reader.new
    mv -f context-reader.new context-reader
    sudo systemctl restart context-reader || true
    sleep 2
    if healthy >/dev/null; then echo "The new version doesn't work, so the server went back to the previous one." >&2; fi
fi
return 1
}
main </dev/null
REMOTE
then
    echo >&2
    echo "The deploy failed. Check that the site works, and see what happened:" >&2
    echo "  ssh $HOST 'systemctl is-active context-reader; sudo journalctl -u context-reader -n 30 --no-pager'" >&2
    exit 1
fi
echo
echo "deployed to $HOST"
