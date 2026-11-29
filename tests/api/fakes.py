"""Local stand-ins for every outside service: Claude, Google, Gutenberg and its mirror, Wikisource, its EPUB
exporter and the Internet Archive. One server on one port, with each service under its own path."""
import json
import select
import socket
import threading
import time
import urllib.parse
from collections import defaultdict
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SERVICES = ('claude', 'google', 'gutenberg', 'mirror', 'wikisource', 'wsexport', 'archive')
DROP = object()  # in Response.chunks: cut the connection without ending the response
HANG = object()  # in Response.chunks: send nothing more until the client disconnects (or 30 s pass)


@dataclass
class Response:
    """What a fake sends back. Each chunk is bytes to send, a number of seconds to wait, DROP or HANG."""
    status: int = 200
    chunks: list = field(default_factory=list)
    headers: dict = field(default_factory=dict)
    wait: float = 0  # seconds before the status line

    @classmethod
    def json(cls, value, status=200, **headers):
        return cls(status, [json.dumps(value, ensure_ascii=False).encode()],
                   {'Content-Type': 'application/json', **headers})


@dataclass
class Request:
    service: str
    method: str
    path: str  # without the service's own prefix
    query: dict
    headers: dict
    body: bytes
    time: float = field(default_factory=time.time)
    closed: threading.Event = field(default_factory=threading.Event)  # the client hung up before the end

    @property
    def form(self):
        return urllib.parse.parse_qs(self.body.decode())

    @property
    def json(self):
        return json.loads(self.body)


class FakeServices:
    def __init__(self, host='127.0.0.1', port=0):
        self.requests = []
        self._scripts = {}
        self._lock = threading.Lock()
        fakes = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'

            def log_message(self, *args):
                pass

            def do_GET(self):
                fakes._handle(self)

            do_POST = do_GET

        class Server(ThreadingHTTPServer):
            daemon_threads = True

            def handle_error(self, request, client_address):
                pass  # clients hanging up is part of the tests

        self._httpd = Server((host, port), Handler)
        self.url = f'http://{host}:{self._httpd.server_address[1]}'
        threading.Thread(target=self._httpd.serve_forever, daemon=True).start()

    @property
    def env(self):
        return addresses(self.url)

    def close(self):
        self._httpd.shutdown()
        self._httpd.server_close()

    def script(self, service, responses):
        """Answer `service` with each response in turn, repeating the last one, or with `responses(request)`."""
        assert service in SERVICES, service
        if isinstance(responses, Response):
            responses = [responses]
        with self._lock:
            self._scripts[service] = responses if callable(responses) else list(responses)

    def reset(self):
        with self._lock:
            self._scripts.clear()
            self.requests.clear()

    def sent(self, service, path=''):
        """Requests this service received, optionally only those whose path contains `path`."""
        with self._lock:
            return [r for r in self.requests if r.service == service and path in r.path]

    def wait_for(self, service, count=1, timeout=5, path=''):
        deadline = time.time() + timeout
        while time.time() < deadline:
            found = self.sent(service, path)
            if len(found) >= count:
                return found
            time.sleep(0.01)
        raise AssertionError(f'{service} got {len(self.sent(service, path))} requests, expected {count}')

    def wait_closed(self, service, timeout):
        """Whether the client hung up on this service's latest response within `timeout` seconds."""
        return self.wait_for(service)[-1].closed.wait(timeout)

    def _respond(self, request):
        with self._lock:
            self.requests.append(request)
            script = self._scripts.get(request.service)
            if isinstance(script, list):
                return script.pop(0) if len(script) > 1 else script[0]
        return script(request) if script else Response(404, [b'not scripted'])

    def _handle(self, h):
        url = urllib.parse.urlsplit(h.path)
        _, service, *rest = url.path.split('/', 2)
        body = h.rfile.read(int(h.headers.get('Content-Length') or 0))
        request = Request(service, h.command, '/' + (rest[0] if rest else ''), urllib.parse.parse_qs(url.query),
                          {k.lower(): v for k, v in h.headers.items()}, body)
        response = self._respond(request)
        if self._hung_up(h.connection, response.wait):
            return self._stop(h, request)
        h.send_response(response.status)
        for name, value in response.headers.items():
            h.send_header(name, value)
        h.send_header('Transfer-Encoding', 'chunked')
        h.end_headers()
        try:
            for chunk in response.chunks:
                if chunk is DROP:
                    h.wfile.flush()
                    h.connection.shutdown(socket.SHUT_RDWR)
                    h.close_connection = True
                    return None
                if chunk is HANG or isinstance(chunk, (int, float)):
                    if self._hung_up(h.connection, 30 if chunk is HANG else chunk):
                        return self._stop(h, request)
                elif chunk:
                    h.wfile.write(b'%x\r\n%s\r\n' % (len(chunk), chunk))
                    h.wfile.flush()
            h.wfile.write(b'0\r\n\r\n')
        except OSError:
            self._stop(h, request)

    @staticmethod
    def _stop(h, request):
        request.closed.set()
        h.close_connection = True

    @staticmethod
    def _hung_up(connection, seconds):
        """Wait `seconds`, returning True as soon as the client closes its side."""
        deadline = time.time() + seconds
        while (left := deadline - time.time()) > 0:
            readable, _, _ = select.select([connection], [], [], left)
            if readable:
                try:
                    if not connection.recv(1, socket.MSG_PEEK):
                        return True
                except OSError:
                    return True
                time.sleep(0.01)
        return False


def addresses(base):
    """The server's settings for sending every outside request to `base`."""
    return {
        'ANTHROPIC_BASE_URL': f'{base}/claude',
        'READER_GOOGLE_URL': f'{base}/google/translate_a/t',
        'READER_GUTENBERG_URL': f'{base}/gutenberg',
        'READER_GUTENBERG_MIRROR_URL': f'{base}/mirror',
        'READER_WIKISOURCE_URL': f'{base}/wikisource/{{lang}}',
        'READER_WS_EXPORT_URL': f'{base}/wsexport/',
        'READER_ARCHIVE_URL': f'{base}/archive',
    }


# ---------- Claude's streaming answers ----------

def sse(event, **data):
    return f'event: {event}\ndata: {json.dumps({"type": event, **data}, ensure_ascii=False)}\n\n'.encode()


def claude_start(model='claude-sonnet-5-5'):
    return sse('message_start', message={
        'id': 'msg_fake', 'type': 'message', 'role': 'assistant', 'model': model, 'content': [], 'stop_reason': None,
        'stop_sequence': None, 'usage': {'input_tokens': 1, 'output_tokens': 1}})


def claude_fallback(index):
    """The block that marks a switch to another model after the first one declined."""
    return [sse('content_block_start', index=index, content_block={
                'type': 'fallback', 'from': {'model': 'claude-sonnet-5-5'}, 'to': {'model': 'claude-opus-5-5'},
                'trigger': {'type': 'refusal'}}),
            sse('content_block_stop', index=index)]


def claude_block(index, *texts):
    """A text block, sent in the given pieces."""
    block = {'type': 'text', 'text': ''}
    return [sse('content_block_start', index=index, content_block=block),
            *(sse('content_block_delta', index=index, delta={'type': 'text_delta', 'text': t}) for t in texts),
            sse('content_block_stop', index=index)]


def claude_end(stop_reason='end_turn'):
    return [sse('message_delta', delta={'stop_reason': stop_reason, 'stop_sequence': None}, usage={'output_tokens': 9}),
            sse('message_stop')]


def claude_stream(*events):
    """A Claude response that streams these events; nested lists are flattened."""
    chunks = []
    for e in events:
        chunks.extend(e if isinstance(e, list) else [e])
    return Response(200, chunks, {'Content-Type': 'text/event-stream', 'request-id': 'req_fake'})


def claude_answer(answer, stop_reason='end_turn', size=7):
    """A complete answer, with its JSON streamed `size` characters at a time."""
    text = answer if isinstance(answer, str) else json.dumps(answer, ensure_ascii=False)
    return claude_stream(claude_start(), claude_block(0, *(text[i:i + size] for i in range(0, len(text), size))),
                         claude_end(stop_reason))


def claude_error(status, message='boom', kind='api_error', **headers):
    return Response.json({'type': 'error', 'error': {'type': kind, 'message': message}}, status, **headers)


def google_answers(translate):
    """Google's reply to each text, in the shape it uses for that source language."""
    def respond(request):
        source, target = request.query['sl'][0], request.query['tl'][0]
        out = [translate(text, target) for text in request.form['q']]
        return Response.json([[t, 'en'] for t in out] if source == 'auto' else out)
    return respond
