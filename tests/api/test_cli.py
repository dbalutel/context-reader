"""The account commands, typed into a real terminal (the passwords are never shown)."""
import os
import pty
import select
import time

from .support import ApiTest, Client


class CommandsTest(ApiTest):
    def run_command(self, server, *args, answers=()):
        """Run a command in a pseudo-terminal, answering each password prompt. Returns (exit code, output)."""
        pid, terminal = pty.fork()
        if pid == 0:
            os.chdir(server.data)
            os.execve(server.command[0], [*server.command, *args], server.env)
        output, answers, deadline = b'', list(answers), time.time() + 20
        seen = 0
        while time.time() < deadline:
            if not select.select([terminal], [], [], 0.1)[0]:
                # answer once the prompt is waiting, so nothing typed early is thrown away
                if answers and output[seen:].rstrip().endswith(b':'):
                    seen = len(output)
                    os.write(terminal, answers.pop(0).encode() + b'\n')
                continue
            try:
                data = os.read(terminal, 4096)
            except OSError:  # Linux reports the end of a terminal this way
                break
            if not data:
                break
            output += data
        os.close(terminal)
        return os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]), output.decode()

    def login(self, server, name, password):
        return Client(server.base).req('POST', '/api/auth/login', {'name': name, 'password': password})[0]

    def test_add_user(self):
        server = self.fresh({'READER_SIGNUPS': 'closed'}).start()
        code, output = self.run_command(server, 'add-user', 'Ольга', answers=['secret1', 'secret1'])
        self.assertEqual(code, 0, output)
        self.assertIn('Password for Ольга:', output)
        self.assertIn('Created Ольга.', output)
        self.assertNotIn('secret1', output, 'typed passwords are hidden')
        self.assertEqual(self.login(server, 'ольга', 'secret1'), 200, 'it works without a restart')

        for name, answers, message in (('Ivan', ['secret1', 'other12'], "The passwords don't match."),
                                       ('Ivan', ['short'], 'at least 6 characters'),
                                       ('ОЛЬГА', [], 'already exists'),
                                       ('<script>', [], 'Use up to 32 letters')):
            code, output = self.run_command(server, 'add-user', name, answers=answers)
            self.assertEqual(code, 1, output)
            self.assertIn(message, output)
        self.assertEqual(list(server.json('users')), ['ольга'])

    def test_add_user_does_not_adopt_old_books(self):
        server = self.fresh()
        server.write_json('library', {'0123456789abcdef': {'id': '0123456789abcdef', 'added': 1}})
        code, output = self.run_command(server, 'add-user', 'Ann', answers=['secret1', 'secret1'])
        self.assertEqual(code, 0, output)
        self.assertNotIn('owner', server.json('library')['0123456789abcdef'])

    def test_set_password_signs_out_everywhere(self):
        server = self.fresh().start()
        ann, bob = Client(server.base), Client(server.base)
        ann.register('Ann')
        bob.register('Bob')
        code, output = self.run_command(server, 'set-password', 'ann', answers=['new-secret'])
        self.assertEqual(code, 0, output)
        self.assertIn('New password for Ann:', output)
        self.assertIn('Password changed.', output)
        self.assertEqual(ann.req('GET', '/api/auth/me')[0], 401)
        self.assertEqual(bob.req('GET', '/api/auth/me')[0], 200, 'other accounts stay signed in')
        self.assertEqual((self.login(server, 'Ann', 'secret1'), self.login(server, 'Ann', 'new-secret')), (401, 200))

        code, output = self.run_command(server, 'set-password', 'Nobody')
        self.assertEqual(code, 1)
        self.assertIn('No account named', output)
        code, output = self.run_command(server, 'set-password', 'Ann', answers=['short'])
        self.assertEqual(code, 1)
        self.assertEqual(self.login(server, 'Ann', 'new-secret'), 200)
