#!/usr/bin/env bash
# Every check that needs no internet and no browser (about 3 minutes). deploy.sh runs this before each deploy.
#   tests/run.sh
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
[ -x .venv/bin/python ] || python3 -m venv .venv
.venv/bin/pip install -q --disable-pip-version-check -r requirements-dev.txt

echo "== Rust: formatting, lints, unit tests"
cargo fmt --check
cargo clippy --quiet --locked --all-targets -- -D warnings
cargo test --quiet --locked
cargo build --quiet --locked
echo "== the server from outside"
READER_SERVER=rust .venv/bin/python -m unittest discover -s tests/api -t .
echo "== passkeys and data shared with the Python server, and deploy.sh"
.venv/bin/python tests/compat/verify_rust_passkeys.py
.venv/bin/python -m unittest tests.compat.test_round_trip tests.deploy.test_deploy
echo "== TXT/HTML book adapter"
node --test tests/*.test.mjs >/dev/null
echo "all checks passed"
