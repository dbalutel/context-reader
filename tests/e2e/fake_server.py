"""The real server (READER_SERVER=python or rust) with local stand-ins for Claude and Google, for the browser
tests (no keys). The store still uses the real sites. Run by tests/e2e/run.sh.

Fake Claude streams a partial answer, waits FAKE_CLAUDE_DELAY seconds (so tests can see streaming and cancel
mid-answer), then answers. Fake Google answers at once.
"""
import json
import os
import signal
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from tests.api.fakes import (FakeServices, claude_block, claude_end, claude_fallback, claude_start,  # noqa: E402
                             claude_stream, google_answers)
from tests.api.support import KIND, PYTHON, RUST  # noqa: E402

DELAY = float(os.environ.get('FAKE_CLAUDE_DELAY', '0.8'))
TARGETS = {'English': 'en', 'Russian': 'ru', 'Romanian': 'ro', 'German': 'de'}


def fake_claude(request):
    body = request.json
    prompt = json.loads(body['messages'][0]['content'])
    lines, context, source = prompt['selection_lines'], prompt['sentence'], prompt['book_language']
    target = next(code for name, code in TARGETS.items() if f'understand it in {name}.' in body['system'])
    phrase = len(lines) == 1 and len(lines[0].split()) <= 3
    answer = json.dumps({
        'detected_language': source if source != 'unknown' else 'en',
        'translation_lines': [f'[{target}] {line}' if line else '' for line in lines],
        'sentence_translation': f'[{target}] {context}' if context else '',
        'explanation': f'[{target}] meaning of “{lines[0][:40]}” here.',
        'dictionary': {'lemma': lines[0].lower(), 'part_of_speech': 'phrase', 'other_senses': ['sense one', 'sense two']}
        if phrase else {'lemma': '', 'part_of_speech': '', 'other_senses': []},
    }, ensure_ascii=False)
    # streamed text only grows, so the "…" is replaced the way it really can be: another model takes over
    first = json.dumps({'detected_language': 'en', 'translation_lines': [f'[{target}] …']}, ensure_ascii=False)
    cut = answer.index(f'[{target}] ') + len(target) + 3 + 12
    return claude_stream(claude_start(), claude_block(0, first), DELAY, claude_fallback(1),
                         claude_block(2, answer[:cut], answer[cut:]), claude_end())


def main():
    fakes = FakeServices()
    fakes.script('claude', fake_claude)
    fakes.script('google', google_answers(lambda text, target: f'[{target}·g] {text}'))
    env = {**os.environ, 'ANTHROPIC_API_KEY': 'test-key', 'READER_PUBLIC': str(ROOT / 'public'),
           **{name: fakes.env[name] for name in ('ANTHROPIC_BASE_URL', 'READER_GOOGLE_URL')}}
    command = [str(RUST)] if KIND == 'rust' else [str(PYTHON), str(ROOT / 'server.py')]
    server = subprocess.Popen(command, env=env)
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: server.terminate())
    sys.exit(server.wait())


if __name__ == '__main__':
    main()
