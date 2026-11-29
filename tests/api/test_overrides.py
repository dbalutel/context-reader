"""Each outside address can be changed, which is what lets every other test stay offline."""
import time

from .fakes import Response, claude_answer
from .support import ApiTest, Client

EPUB = Response(200, [b'PK\x03\x04 epub'])


class OverridesTest(ApiTest):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.client = Client(cls.base)
        cls.client.register('Ann')

    def lookup(self, text):
        return self.client.req('POST', '/api/lookup', {'text': text, 'target': 'de'})

    def test_claude(self):
        self.fakes.script('claude', claude_answer({
            'detected_language': 'en', 'translation_lines': ['drei kleine Worte'], 'sentence_translation': '',
            'explanation': '', 'dictionary': {'lemma': '', 'part_of_speech': '', 'other_senses': []}}))
        status, body, _ = self.lookup('three little words')
        self.assertEqual((status, body.get('translation')), (200, 'drei kleine Worte'))
        self.assertEqual(self.fakes.sent('claude')[-1].path, '/v1/messages')

    def test_google(self):
        self.fakes.script('google', Response.json([['Hallo', 'en']]))
        status, body, _ = self.lookup('hello')
        self.assertEqual((status, body.get('translation')), (200, 'Hallo'))
        self.assertEqual(self.fakes.sent('google')[-1].path, '/translate_a/t')

    def test_gutenberg(self):
        self.fakes.script('gutenberg', EPUB)
        self.assertEqual(self.client.req('POST', '/api/store/11', {'title': 'Alice'})[0], 201)
        self.assertTrue(self.fakes.sent('gutenberg', '/cache/epub/11/pg11-images-3.epub'))

    def test_gutenberg_mirror(self):
        self.fakes.script('gutenberg', Response(503))
        self.fakes.script('mirror', EPUB)
        self.assertEqual(self.client.req('POST', '/api/store/12', {'title': 'Looking-Glass'})[0], 201)
        self.assertTrue(self.fakes.sent('mirror', '/cache/epub/12/pg12-images-3.epub'))

    def test_wikisource(self):
        self.fakes.script('gutenberg', Response(200, [b'<feed xmlns="http://www.w3.org/2005/Atom"/>']))
        self.fakes.script('wikisource', Response.json({'query': {'pages': [{'title': 'Hamlet', 'index': 1}]}}))
        started = time.time()
        status, body, _ = self.client.req('GET', '/api/store?q=hamlet&lang=ru')
        self.assertLess(time.time() - started, 5)
        self.assertEqual((status, [b['title'] for b in body.get('books', [])]), (200, ['Hamlet']))
        self.assertEqual(self.fakes.sent('wikisource')[-1].path, '/ru/w/api.php', '{lang} is filled in')

    def test_wikisource_export(self):
        self.fakes.script('wsexport', EPUB)
        status, _, _ = self.client.req('POST', '/api/store/wikisource', {'lang': 'ru', 'page': 'Hamlet'})
        self.assertEqual(status, 201)
        self.assertEqual(self.fakes.sent('wsexport')[-1].query, {'lang': ['ru'], 'page': ['Hamlet'], 'format': ['epub-3']})

    def test_archive(self):
        self.fakes.script('archive', Response.json({'response': {'numFound': 1, 'docs': [
            {'identifier': 'onegin', 'title': 'Onegin'}]}}))
        status, body, _ = self.client.req('GET', '/api/store/audio')
        self.assertEqual((status, [b['id'] for b in body.get('books', [])]), (200, ['onegin']))
        self.assertEqual(self.fakes.sent('archive')[-1].path, '/advancedsearch.php')
