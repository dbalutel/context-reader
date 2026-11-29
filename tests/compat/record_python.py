"""Records what Python does, for the Rust unit tests to match: .venv/bin/python tests/compat/record_python.py

Writes tests/fixtures/python/{lookup,claude_request}.json. Run it only when server.py's behavior changes.
"""
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / 'tests/fixtures/python'
sys.path.insert(0, str(ROOT))
os.environ['READER_DATA'] = tempfile.mkdtemp()
import jiter  # noqa: E402
import server  # noqa: E402
from tests.api.fakes import FakeServices, claude_answer  # noqa: E402
from tests.api.support import Client, ServerProcess  # noqa: E402

ANSWER = {'detected_language': 'en', 'translation_lines': ['Это "было" \\ лучшее', '', 'и é😀\n'],
          'sentence_translation': '', 'explanation': 'x ',
          'dictionary': {'lemma': 'be', 'part_of_speech': '', 'other_senses': ['a', 'b']}}
# headers that only describe the SDK or this computer
SKIPPED = ('host', 'accept-encoding', 'connection', 'user-agent', 'content-length', 'authorization')


def save(name, value):
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / f'{name}.json').write_text(json.dumps(value, ensure_ascii=False, indent=1) + '\n')


def partial(text):
    try:
        return {'value': jiter.from_json(text, partial_mode='trailing-strings')}
    except ValueError:
        return None


def lookup():
    texts = ['', '  a  b ', 'a\r\nb', 'a\rb', 'a\n\n\n\nb', '\n\n a \n\n', 'a\t\x0b\x0c\x1c\x85\xa0 　b', ' \n \n \n x',
             'a b​c', 'яя яя', 'x ' * 5, 'a \n b', ' a\n\x1f']
    lines = [['one'], ['one', '', 'three'], ['a', 'b']]
    answers = [
        {}, {'translation_lines': []}, {'translation_lines': ['eins']}, {'translation_lines': ['eins', 'x', 'drei']},
        {'translation_lines': ['a', 'b', 'c', 'd']}, {'translation_lines': None, 'dictionary': None},
        {'translation_lines': ['x'], 'sentence_translation': 's', 'explanation': 'e', 'detected_language': ' iw '},
        {'detected_language': 'zh', 'dictionary': {'lemma': 'run'}}, {'detected_language': 'jw', 'dictionary': {}},
        {'detected_language': ' ', 'dictionary': {'part_of_speech': 'verb', 'other_senses': ['a', 'b', 'c', 'd']}},
        {'dictionary': {'lemma': 'run', 'part_of_speech': 'verb', 'other_senses': None}},
        {'dictionary': {'lemma': '', 'part_of_speech': '', 'other_senses': ['only']}},
    ]
    # ASCII escapes and raw characters, cut after every byte
    whole = [json.dumps(ANSWER, ensure_ascii=escaped).encode() for escaped in (False, True)]
    save('lookup', {
        'clean_text': [[text, limit, server.clean_text(text, limit)] for text in texts for limit in (3, 1001)],
        'is_short': [[text, server.is_short(text)] for text in [*texts, 'one two', 'one two three', 'a\nb\nc', 'a\x1cb\x85c']],
        'shape': [[answer, ls, 'fr', final, server.shape(answer, ls, 'fr', final=final)]
                  for answer in answers for ls in lines for final in (True, False)],
        'partial': [{'json': text.decode(), 'results': [partial(text[:i]) for i in range(len(text) + 1)]}
                    for text in whole],
    })


def claude_request():
    fakes = FakeServices()
    fakes.script('claude', claude_answer(ANSWER))
    running = ServerProcess(fakes.env, kind='python').start()
    try:
        client = Client(running.base)
        client.register('Reader')
        status, body, _ = client.req('POST', '/api/lookup', {
            'text': 'one\n\nthree “é”', 'target': 'ru', 'source': 'en', 'title': 'A Title', 'author': 'An "Author"'})
        assert status == 200, body
        sent = fakes.sent('claude')[0]
    finally:
        running.close()
        fakes.close()
    save('claude_request', {
        'method': sent.method, 'path': sent.path, 'query': sent.query, 'body': sent.json,
        'headers': {k: v for k, v in sorted(sent.headers.items()) if k not in SKIPPED and not k.startswith('x-stainless')}})


if __name__ == '__main__':
    lookup()
    claude_request()
    for path in sorted(OUT.iterdir()):
        print(path.relative_to(ROOT), path.stat().st_size, 'bytes')
