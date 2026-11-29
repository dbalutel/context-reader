"""Starts the real server, Python or Rust, so the tests only use it from outside: HTTP, commands and data files.

READER_SERVER=rust (the default; run `cargo build` first) or python chooses which. Nothing here imports server.py or uses the internet.
"""
import http.cookiejar
import json
import os
import shutil
import socket
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from .fakes import FakeServices, addresses

ROOT = Path(__file__).resolve().parents[2]
KIND = os.environ.get('READER_SERVER', 'rust')
assert KIND in ('python', 'rust'), f'READER_SERVER={KIND!r}'
PYTHON = ROOT / '.venv/bin/python'
RUST = ROOT / 'target/debug/context-reader'

# Python's server refuses connections once 5 are waiting, so tests open fewer than that at the same moment
AT_ONCE = 4

rust_only = unittest.skipUnless(KIND == 'rust', 'an intentional difference: see the design')


def free_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


class ServerProcess:
    """One server with its own data folder. `public` serves a different frontend folder.

    `env` adds settings; None removes one. Without fake services, outside requests fail at once.
    """

    def __init__(self, env=None, data=None, public=None, kind=KIND, script=ROOT / 'server.py'):
        self._tmp = Path(tempfile.mkdtemp(prefix='reader-test-'))
        self.kind, self.data = kind, Path(data or self._tmp / 'data')
        self.data.mkdir(parents=True, exist_ok=True)
        self.port = free_port()
        self.base = f'http://127.0.0.1:{self.port}'
        self.log = self._tmp / 'server.log'
        self._process = None
        settings = {
            'PATH': os.environ['PATH'], 'HOME': str(self._tmp), 'PYTHONDONTWRITEBYTECODE': '1',
            'READER_DATA': str(self.data), 'READER_HOST': '127.0.0.1', 'READER_PORT': str(self.port),
            'ANTHROPIC_API_KEY': 'test-key', **addresses('http://127.0.0.1:9'),
            # a safety net: anything still using a real (https) address goes to a closed port, not the internet
            'HTTPS_PROXY': 'http://127.0.0.1:9', 'NO_PROXY': '127.0.0.1,localhost', **(env or {}),
        }
        self.env = {k: v for k, v in settings.items() if v is not None}
        if kind == 'python':
            if public:  # server.py serves the `public` folder next to it, so put a copy there
                assert Path(public).name == 'public'
                script = shutil.copy(script, Path(public).parent / 'server.py')
            self.command = [str(PYTHON), str(script)]
        else:
            self.env['READER_PUBLIC'] = str(public or ROOT / 'public')
            self.command = [str(RUST)]

    def start(self):
        with open(self.log, 'ab') as log:
            self._process = subprocess.Popen(self.command, env=self.env, cwd=self._tmp, stdout=log, stderr=log,
                                             stdin=subprocess.DEVNULL)
        deadline = time.time() + 15
        while time.time() < deadline:
            if self._process.poll() is not None:
                raise RuntimeError(f'the server stopped:\n{self.log.read_text()}')
            try:
                socket.create_connection(('127.0.0.1', self.port), 1).close()
                return self
            except OSError:
                time.sleep(0.03)
        self.stop()
        raise RuntimeError(f'the server did not start:\n{self.log.read_text()}')

    def stop(self):
        if self._process:
            self._process.terminate()
            try:
                self._process.wait(5)
            except subprocess.TimeoutExpired:
                self._process.kill()
                self._process.wait()
            self._process = None

    def restart(self):
        self.stop()
        return self.start()

    def close(self):
        self.stop()
        shutil.rmtree(self._tmp, ignore_errors=True)

    def json(self, name):
        path = self.data / f'{name}.json'
        return json.loads(path.read_text()) if path.exists() else {}

    def write_json(self, name, value):
        (self.data / f'{name}.json').write_text(json.dumps(value, ensure_ascii=False))


class Client:
    """One browser: keeps its own session cookie."""

    def __init__(self, base):
        self.base = base
        self.cookies = http.cookiejar.CookieJar()
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                                  urllib.request.HTTPCookieProcessor(self.cookies))

    @property
    def cookie(self):
        return '; '.join(f'{c.name}={c.value}' for c in self.cookies)

    def req(self, method, path, body=None, headers=None, timeout=30):
        data = json.dumps(body).encode() if isinstance(body, (dict, list)) else body
        request = urllib.request.Request(self.base + path, data=data, method=method, headers=headers or {})
        try:
            with self.opener.open(request, timeout=timeout) as res:
                raw, status, got = res.read(), res.status, res.headers
        except urllib.error.HTTPError as e:
            raw, status, got = e.read(), e.code, e.headers
            e.close()
        is_json = got.get_content_type() == 'application/json' and raw
        return status, (json.loads(raw) if is_json else raw), got

    def register(self, name, password='secret1'):
        status, body, headers = self.req('POST', '/api/auth/register', {'name': name, 'password': password})
        assert status == 200, (status, body)
        return body['user'], headers

    def upload(self, name='My Book.epub', data=b'PK\x03\x04 fake epub'):
        return self.req('POST', '/api/books', data, {'X-Filename': urllib.parse.quote(name)})


class ApiTest(unittest.TestCase):
    """Each test class gets one server and one set of fakes; `fresh()` starts another server for one test."""

    env = {}

    @classmethod
    def setUpClass(cls):
        cls.fakes = FakeServices()
        cls.addClassCleanup(cls.fakes.close)
        cls.server = ServerProcess({**cls.fakes.env, **cls.env})
        cls.addClassCleanup(cls.server.close)
        cls.prepare(cls.server)
        cls.server.start()
        cls.base = cls.server.base

    @classmethod
    def prepare(cls, server):
        """Write data files before the server starts."""

    def fresh(self, env=None, **options):
        server = ServerProcess({**self.fakes.env, **self.env, **(env or {})}, **options)
        self.addCleanup(server.close)
        return server


def raw_request(base, head, body=b'', half_close=False):
    """Send exact bytes, for requests urllib can't make. Returns (status, body), or (None, b'') without a reply."""
    host, port = base.removeprefix('http://').split(':')
    with socket.create_connection((host, int(port)), 10) as s:
        s.sendall(head.replace('\n', '\r\n').encode() + b'\r\n' + body)
        if half_close:
            s.shutdown(socket.SHUT_WR)
        got = b''
        try:
            while chunk := s.recv(65536):
                got += chunk
                header, split, rest = got.partition(b'\r\n\r\n')
                lengths = [int(line.split(b':')[1]) for line in header.split(b'\r\n')
                           if line.lower().startswith(b'content-length:')]
                if split and lengths and len(rest) >= lengths[0]:
                    break
        except ConnectionResetError:
            pass
    header, _, rest = got.partition(b'\r\n\r\n')
    return (int(header.split()[1]), rest) if header else (None, b'')
