"""deploy.sh with stand-ins for ssh, rsync, cargo and the checks, so it never connects to a server. Its
server-side script really runs, but on a pretend server in a temporary folder."""
import os
import re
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
    "bash -s") PATH="$SERVER_BIN:$PATH" bash -s <<< "${input//\/srv\/context-reader/${FAKE_APP:?}}" ;;
esac
'''
# The pretend server runs whichever program is installed. It's only healthy if that program says "good".
SERVER = {
    'sudo': 'exec "$@"',
    'sleep': 'true',
    'systemctl': 'if [ "$1" = is-active ]; then grep -q good "${FAKE_APP:?}/context-reader"; fi',
    'curl': 'grep -q good "${FAKE_APP:?}/context-reader" && echo "{}"',
}
RSYNC = r'''#!/usr/bin/env bash
printf 'rsync %s\n' "$*" >> "$LOG"
[ "${FAKE_FAILURE:-}" != rsync ] || exit 1
args=()
for arg in "$@"; do args+=("${arg/#*:\/srv\/context-reader/${FAKE_APP:?}}"); done
PATH=/usr/bin:/bin exec /usr/bin/rsync "${args[@]}"  # rsync starts a second copy of itself
'''
CARGO = r'''#!/usr/bin/env bash
printf 'cargo %s\n' "$*" >> "$LOG"
[ "${FAKE_FAILURE:-}" != cargo ] || exit 1
for cpu in x86_64 aarch64; do
    mkdir -p "target/$cpu-unknown-linux-gnu/release"
    echo "$FAKE_PROGRAM" > "target/$cpu-unknown-linux-gnu/release/context-reader"
done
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
        self.log, self.app, self.server_bin = Path(tmp.name, 'log'), Path(tmp.name, 'app'), Path(tmp.name, 'server-bin')
        for folder in (self.repo / 'deploy', self.repo / 'tests', self.repo / 'public', self.app / 'public',
                       self.bin, self.server_bin):
            folder.mkdir(parents=True)
        (self.repo / 'public/app.js').write_text('new frontend')
        (self.app / 'public/app.js').write_text('old frontend!')
        (self.app / 'public/gone.js').write_text('removed in the new version')
        (self.app / 'server.py').write_text('old Python server')
        (self.app / 'context-reader').write_text('good v1')
        for name, command in SERVER.items():
            self.stand_in(self.server_bin / name, f'#!/usr/bin/env bash\n{command}\n')
        shutil.copy(ROOT / 'deploy/deploy.sh', self.repo / 'deploy/deploy.sh')
        self.stand_in(self.repo / 'tests/run.sh', OTHER)
        self.stand_in(self.bin / 'ssh', SSH)
        self.stand_in(self.bin / 'rsync', RSYNC)
        self.stand_in(self.bin / 'cargo', CARGO)
        self.stand_in(self.bin / 'scp', OTHER)

    @staticmethod
    def stand_in(path, text):
        path.write_text(text)
        path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def deploy(self, *args, service=RUST_SERVICE, cpu='x86_64', program='good v2', **env):
        self.log.write_text('')
        done = subprocess.run(['bash', str(self.repo / 'deploy/deploy.sh'), *args], capture_output=True, text=True, env={
            'PATH': f'{self.bin}:{os.environ["PATH"]}', 'HOME': str(self.repo), 'LOG': str(self.log),
            'FAKE_SERVICE': service, 'FAKE_CPU': cpu, 'FAKE_PROGRAM': program, 'FAKE_APP': str(self.app),
            'SERVER_BIN': str(self.server_bin), **env})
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

        uploads = [c for c in calls if c.startswith('rsync') and 'my-host:' in c]
        self.assertEqual({c.split()[-1] for c in uploads},
                         {f'my-host:{APP}/context-reader.new', f'my-host:{APP}/public.new/'})
        self.assertEqual(self.installed(), ('good v2', 'good v1', {'app.js': 'new frontend'}))
        self.assertEqual((self.app / 'server.py').read_text(), 'old Python server')

    def installed(self):
        """The running program, the previous one, and the frontend."""
        def read(name):
            path = self.app / name
            return path.read_text().strip() if path.exists() else None
        return (read('context-reader'), read('context-reader.previous'),
                {p.name: p.read_text() for p in (self.app / 'public').iterdir()})

    def test_failed_deploys_go_back_to_the_last_working_version(self):
        before = self.installed()[2]
        for program in ('broken v2', 'broken v3'):
            code, output, _ = self.deploy(program=program)
            self.assertNotEqual(code, 0, output)
            self.assertIn('went back', output)
            self.assertEqual(self.installed(), ('good v1', 'good v1', before), program)
        self.assertEqual(self.deploy(program='good v4')[0], 0)
        self.assertEqual(self.installed(), ('good v4', 'good v1', {'app.js': 'new frontend'}))

    def test_a_broken_program_never_replaces_the_backup(self):
        (self.app / 'context-reader.previous').write_text('good v1')
        (self.app / 'context-reader').write_text('broken by hand')
        self.assertNotEqual(self.deploy(program='broken v3')[0], 0)
        self.assertEqual(self.installed()[:2], ('good v1', 'good v1'))

    def test_without_a_working_backup_it_says_so(self):
        (self.app / 'context-reader').write_text('broken v1')
        code, output, _ = self.deploy(program='broken v2')
        self.assertNotEqual(code, 0)
        self.assertNotIn('went back', output)
        self.assertIn('journalctl', output)

    def test_the_default_host_is_vps(self):
        self.assertIn('ssh vps uname -m ', self.deploy()[2])

    def test_never_touches_data_or_rollback_files(self):
        for call in self.deploy()[2]:
            for path in ('/var/lib', 'context-reader-python', '/etc/', '.env', '.venv', 'server.py'):
                self.assertNotIn(path, call)
            if '--delete' in call:
                deletes = re.findall(r'--delete (\S+ \S+)', call)
                allowed = {f'public/ vps:{APP}/public.new/', 'public.new/ public/'}
                self.assertEqual((len(deletes), set(deletes) - allowed), (call.count('--delete'), set()), call)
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

    def test_scripts_that_stop_the_site_survive_a_dropped_connection(self):
        """bash reads `bash -s` scripts bit by bit, so only a function is sure to have arrived before it starts."""
        guide = (ROOT / 'deploy/CUTOVER.md').read_text()
        scripts = re.findall(r"<<'?REMOTE'?\n(.*?)\nREMOTE\n", guide + (ROOT / 'deploy/deploy.sh').read_text(), re.S)
        stops = [s for s in scripts if re.search('systemctl (stop|restart) context-reader', s)]
        self.assertEqual(len(stops), 3, 'the switch, the rollback and deploy.sh')
        for script in stops:
            self.assertTrue(script.startswith('main() {\n'), script)
            self.assertRegex(script, r'\n}\nmain( |$)')
        switch, _, rest = guide.partition('## 4. Switch')[2].partition('## 5.')
        self.assertIn('If your connection drops', switch)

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
