# Switching the VPS from Python to Rust

Do this once. Afterwards, use `./deploy/deploy.sh` for updates. This release also includes the new store features
(Gutenberg's mirror and Wikisource in every language) and their frontend. Rolling back restores the old server and
frontend together, so those features go away until the next release.

**Never run both servers on `/var/lib/context-reader` at once.** Their file locks don't protect against each other.
Run commands from the repo's top folder, in order. If one fails or shows something unexpected, stop there.

## 1. Check and build (on your computer)

```bash
tests/run.sh && tests/e2e/run.sh        # SKIP_STORE=1 tests/e2e/run.sh if gutenberg.org is down
cpu=$(ssh vps uname -m); echo "$cpu"    # x86_64 or aarch64
PATH="$PWD/.venv/bin:$PATH" cargo zigbuild --release --locked --target "$cpu-unknown-linux-gnu.2.35"
```

Check which Python version is live, because that's the one you'd roll back to:

```bash
ssh vps 'sha256sum /srv/context-reader/server.py'; git show c5c0d83:server.py | shasum -a 256
ssh vps 'systemctl cat context-reader; systemctl show context-reader -p FragmentPath -p DropInPaths; df -h /srv /var; command -v curl rsync'
```

If the checksums differ, test rolling back to the live version:

```bash
mkdir -p target/live && scp vps:/srv/context-reader/server.py target/live/
ROLLBACK_VERSIONS=target/live/server.py .venv/bin/python -m unittest tests.compat.test_round_trip
```

This guide expects `FragmentPath=/etc/systemd/system/context-reader.service`, no `DropInPaths`, and the settings in
`git show c5c0d83:deploy/context-reader.service`. If anything else is set, work out how to keep it before going on.

## 2. Rehearse (the live site keeps running)

Upload the new version to its own folder:

```bash
ssh vps 'sudo install -d -o "$(id -un)" -g "$(id -gn)" -m 755 /srv/context-reader-new'
rsync -az "target/$cpu-unknown-linux-gnu/release/context-reader" vps:/srv/context-reader-new/
rsync -az public/ vps:/srv/context-reader-new/public/
scp deploy/context-reader.service deploy/context-reader-python.service vps:/srv/context-reader-new/
```

Check the live data without changing it. It must end with "No problems found.":

```bash
ssh vps 'sudo -u reader env READER_DATA=/var/lib/context-reader /srv/context-reader-new/context-reader check-data'
```

If it reports a problem, including a passkey that can't be used, **don't switch**. Nobody should have to add a passkey
again because of this change without the owner deciding that first.

Start the new server for 20 seconds on another free port, with an empty temporary data folder and no API key. Other
apps on the VPS use some ports (8096 is taken), so the script picks the first free one from 8097 up:

```bash
ssh vps bash -s <<'REMOTE'
set -euo pipefail
port=8097
while ss -ltnH "sport = :$port" | grep -q .; do port=$((port + 1)); done
data=$(sudo -u reader mktemp -d /tmp/reader-rehearsal.XXXXXX)
sudo -u reader env READER_DATA="$data" READER_PUBLIC=/srv/context-reader-new/public READER_PORT=$port \
    READER_SIGNUPS=closed timeout 20 /srv/context-reader-new/context-reader &
sleep 2
curl -fsS http://127.0.0.1:$port/api/config; echo
curl -fsS -o /dev/null -w 'home page: %{http_code}\n' http://127.0.0.1:$port/
wait || true    # timeout stops it
echo "temporary data folder: $data"
REMOTE
```

**Stop here.** Show the owner the results of steps 1 and 2. Continue only after they approve the switch.

## 3. Save the Python version

This copies the old code, frontend and Python packages to a folder that deploys never touch:

```bash
ssh vps bash -s <<'REMOTE'
set -euo pipefail
test ! -e /srv/context-reader-python    # never replace an earlier copy
sudo cp -a /srv/context-reader /srv/context-reader-python
sudo cp -p /etc/systemd/system/context-reader.service /srv/context-reader-python/original.service
sudo cp /srv/context-reader-new/context-reader-python.service /srv/context-reader-python/rollback.service
cd /srv/context-reader-python
sudo -u reader .venv/bin/python -B -c 'import anthropic, sys, webauthn; print("rollback packages work:", sys.prefix)'
sudo -u reader test -r server.py -a -r public/index.html
sudo systemd-analyze verify /srv/context-reader-python/rollback.service
echo "rollback copy is ready"
REMOTE
```

It must show `/srv/context-reader-python/.venv` and end with "rollback copy is ready".

## 4. Switch (a short outage)

This stops Python, backs up the JSON files and checks the data again before changing anything. If the check finds a
problem, it starts Python again.

```bash
ssh vps bash -s <<'REMOTE'
main() {
set -eEuo pipefail
data=/var/lib/context-reader
backup=/var/backups/context-reader-$(date +%Y%m%d-%H%M%S)
sudo systemctl stop context-reader
trap 'echo "STOPPED EARLY: nothing was installed, so starting Python again"; sudo systemctl start context-reader' ERR
sudo install -d -m 700 "$backup"
for name in users sessions library; do
    if sudo test -e "$data/$name.json"; then sudo cp -p "$data/$name.json" "$backup/"; fi
done
sudo ls -l "$backup"
sudo -u reader env READER_DATA="$data" /srv/context-reader-new/context-reader check-data
trap 'echo "FAILED WHILE INSTALLING: follow Roll back in CUTOVER.md"' ERR
sudo rsync -a --delete /srv/context-reader-new/public/ /srv/context-reader/public/
sudo install -o "$(id -un)" -g "$(id -gn)" -m 755 /srv/context-reader-new/context-reader /srv/context-reader/context-reader
sudo install -m 644 /srv/context-reader-new/context-reader.service /etc/systemd/system/context-reader.service
sudo systemctl daemon-reload
sudo systemctl start context-reader
sleep 2
systemctl is-active context-reader
curl -fsS http://127.0.0.1:8095/api/config; echo
echo "switched; JSON backup: $backup"
}
main </dev/null
REMOTE
curl -fsS https://reader.balu.party/api/config
```

**If your connection drops**, the site may be down. The script never starts unless all of it has arrived, but it can
stop partway. Reconnect and see which service is installed and whether it's running:

```bash
ssh vps 'grep ^ExecStart= /etc/systemd/system/context-reader.service; systemctl is-active context-reader'
```

- **Python service, not running:** run `ssh vps 'sudo systemctl start context-reader'`. The old frontend may already have
  been replaced, so if the script printed "FAILED WHILE INSTALLING" or you aren't sure, use Roll back instead.
- **Rust service, not running, or you aren't sure:** use Roll back below. It's always safe, because it uses its own copy
  of the old code and frontend.
- **Rust service, running:** check it as in step 5.

`/api/config` must show `"ai":true`, `"signups":false` and `"passkeys":true`.

## 5. Check it as a reader

- [ ] A device that was already signed in still is.
- [ ] Signing in with a password works.
- [ ] Signing in with a passkey that was added before the switch works.
- [ ] A book opens where you left off, and a new position is still there after reloading.
- [ ] Looking up one word works (Google), and so does looking up a longer passage (Claude).
- [ ] `ssh vps 'sudo journalctl -u context-reader -n 30 --no-pager'` shows no unexpected errors.

If one of these fails because of the switch, roll back.

## Roll back

This keeps the current data, including everything saved since the switch:

```bash
ssh vps bash -s <<'REMOTE'
main() {
set -euo pipefail
sudo systemctl stop context-reader
sudo install -m 644 /srv/context-reader-python/rollback.service /etc/systemd/system/context-reader.service
sudo systemctl daemon-reload
sudo systemctl start context-reader
sleep 2
systemctl is-active context-reader
curl -fsS http://127.0.0.1:8095/api/config; echo
}
main </dev/null
REMOTE
```

If your connection drops, reconnect and run it again: every step is safe to repeat.

Then repeat step 5. While rolled back, manage accounts with the Python server. Passkeys added on Rust work too:

```bash
ssh -t vps 'sudo -u reader env READER_DATA=/var/lib/context-reader /srv/context-reader-python/.venv/bin/python /srv/context-reader-python/server.py add-user NAME'
```

The JSON backup is only for damaged data. Restoring it **loses everything saved since the switch**, so ask the owner
first. `deploy.sh` refuses to run while the server is rolled back. To try Rust again, repeat this guide, but skip
step 3 and keep the rollback copy.

## Two weeks later

Keep `/srv/context-reader-python`, `/srv/context-reader-new`, the JSON backup and the old Python files in
`/srv/context-reader` for at least two weeks. Then ask the owner before deleting any of them. Removing `server.py`
and its tests from the repo is a separate change. Keep the shared tests, the packages they need, and
`tests/fixtures/python`. `tests/compat` needs a decision then, because it compares against Python's `webauthn`.
