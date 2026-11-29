"""deploy.sh with stand-ins for ssh, rsync, cargo and the checks, so it never connects to a server."""
import os
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
APP = '/srv/context-reader'
RUST_SERVICE = f'ExecStart={APP}/context-reader'
PYTHON_SERVICE = f'ExecStart={APP}/.venv/bin/python server.py'

# Each stand-in writes its command to $LOG, one line each. ssh also answers what deploy.sh asks the server.
SSH = r'''#!/usr/bin/env bash
host=$1; shift
input=""; [ "$*" = "bash -s" ] && input=$(cat)
printf 'ssh %s %s %s\n' "$host" "$*" "${input//$'\n'/ ; }" >> "$LOG"
case "$*" in
    "systemctl cat context-reader") echo "$FAKE_SERVICE" ;;
    "uname -m") echo "$FAKE_CPU" ;;
    "bash -s") exit "${FAKE_RESTART:-0}" ;;
esac
'''
OTHER = r'''#!/usr/bin/env bash
name=$(basename "$0")
printf '%s %s\n' "$name" "$*" >> "$LOG"
[ "$name" != "${FAKE_FAILURE:-}" ]
'''


class DeployTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo, self.bin = Path(tmp.name, 'repo'), Path(tmp.name, 'bin')
        self.log = Path(tmp.name, 'log')
        for folder in ('deploy', 'tests', 'public'):
            (self.repo / folder).mkdir(parents=True)
        self.bin.mkdir()
        shutil.copy(ROOT / 'deploy/deploy.sh', self.repo / 'deploy/deploy.sh')
        self.stand_in(self.repo / 'tests/run.sh', OTHER)
        self.stand_in(self.bin / 'ssh', SSH)
        for name in ('rsync', 'cargo', 'scp'):
            self.stand_in(self.bin / name, OTHER)

    @staticmethod
    def stand_in(path, text):
        path.write_text(text)
        path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def deploy(self, *args, service=RUST_SERVICE, cpu='x86_64', **env):
        self.log.write_text('')
        done = subprocess.run(['bash', str(self.repo / 'deploy/deploy.sh'), *args], capture_output=True, text=True, env={
            'PATH': f'{self.bin}:{os.environ["PATH"]}', 'HOME': str(self.repo), 'LOG': str(self.log),
            'FAKE_SERVICE': service, 'FAKE_CPU': cpu, **env})
        return done.returncode, done.stdout + done.stderr, self.log.read_text().splitlines()

    def changes(self, calls):
        """Calls that could change the server."""
        return [c for c in calls if c.startswith(('rsync', 'scp')) or (c.startswith('ssh') and 'bash -s' in c)]

    def test_deploys_the_binary_and_frontend(self):
        code, output, calls = self.deploy('my-host')
        self.assertEqual(code, 0, output)
        order = [next(i for i, c in enumerate(calls) if text in c) for text in (
            'systemctl cat', 'run.sh', 'cargo zigbuild', 'rsync', 'bash -s')]
        self.assertEqual(order, sorted(order), calls)
        self.assertTrue(all(c.split()[1] == 'my-host' for c in calls if c.startswith('ssh')), calls)

        uploads = [c for c in calls if c.startswith('rsync')]
        self.assertEqual({c.split()[-1] for c in uploads},
                         {f'my-host:{APP}/context-reader.new', f'my-host:{APP}/public/'})
        remote = self.changes(calls)[-1]
        steps = ('cp -p context-reader context-reader.previous', 'mv -f context-reader.new context-reader',
                 'systemctl restart context-reader', 'systemctl is-active', '/api/config')
        positions = [remote.index(step) for step in steps]
        self.assertEqual(positions, sorted(positions), remote)

    def test_the_default_host_is_vps(self):
        self.assertIn('ssh vps uname -m ', self.deploy()[2])

    def test_never_touches_data_or_rollback_files(self):
        for call in self.deploy()[2]:
            for path in ('/var/lib', 'context-reader-python', '/etc/', '.env', '.venv', 'server.py'):
                self.assertNotIn(path, call)
            if '--delete' in call:
                self.assertTrue(call.endswith(f' public/ vps:{APP}/public/'), f'deletes outside public/: {call}')
            self.assertNotIn('rm -', call)

    def test_refuses_the_first_switch(self):
        for service in (PYTHON_SERVICE, '', f'# {RUST_SERVICE}', RUST_SERVICE + '-old', f'{RUST_SERVICE} --x'):
            code, output, calls = self.deploy(service=service)
            self.assertEqual(code, 1, service)
            self.assertIn('CUTOVER.md', output)
            self.assertEqual(self.changes(calls), [])

    def test_builds_for_the_servers_cpu(self):
        for cpu, target in (('x86_64', 'x86_64-unknown-linux-gnu'), ('aarch64', 'aarch64-unknown-linux-gnu')):
            _, _, calls = self.deploy(cpu=cpu)
            build = next(c for c in calls if 'zigbuild' in c)
            self.assertIn('--release', build)
            self.assertIn('--locked', build)
            self.assertIn(f'--target {target}.2.35', build)
            self.assertTrue(any(f'target/{target}/release/context-reader' in c for c in calls if c.startswith('rsync')))
        code, output, calls = self.deploy(cpu='riscv64')
        self.assertEqual((code, self.changes(calls)), (1, []))
        self.assertIn('riscv64', output)

    def test_a_failed_check_or_build_changes_nothing(self):
        for failure in ('run.sh', 'cargo'):
            code, _, calls = self.deploy(FAKE_FAILURE=failure)
            self.assertNotEqual(code, 0, failure)
            self.assertEqual(self.changes(calls), [], failure)

    def test_a_failed_upload_does_not_restart(self):
        code, _, calls = self.deploy(FAKE_FAILURE='rsync')
        self.assertNotEqual(code, 0)
        self.assertFalse(any('bash -s' in c for c in calls))

    def test_a_failed_restart_says_how_to_go_back(self):
        code, output, _ = self.deploy(FAKE_RESTART='1')
        self.assertNotEqual(code, 0)
        self.assertIn('context-reader.previous', output)

    def test_services_differ_only_where_they_should(self):
        def settings(name):
            text = (ROOT / 'deploy' / name).read_text()
            return {line for line in text.splitlines() if line and not line.startswith('#')}
        rust, python = settings('context-reader.service'), settings('context-reader-python.service')
        self.assertEqual(rust - python, {
            'Description=Context Reader (e-book reader with in-context translation)', f'WorkingDirectory={APP}',
            f'Environment=READER_PUBLIC={APP}/public', RUST_SERVICE})
        self.assertEqual(python - rust, {
            'Description=Context Reader, previous Python version (rollback)', f'WorkingDirectory={APP}-python',
            f'ExecStart={APP}-python/.venv/bin/python server.py'})
        before = subprocess.run(['git', 'show', 'c5c0d83:deploy/context-reader.service'], cwd=ROOT, check=True,
                                capture_output=True, text=True).stdout
        before = {line for line in before.splitlines() if line and not line.startswith('#')}
        self.assertEqual(before - rust, {PYTHON_SERVICE}, 'every other setting is kept')
        self.assertEqual(rust - before, {RUST_SERVICE, f'Environment=READER_PUBLIC={APP}/public'})


if __name__ == '__main__':
    unittest.main()
