"""Registers new passkeys in Rust, then checks that Python can verify sign-ins with what Rust would store.

.venv/bin/python tests/compat/verify_rust_passkeys.py   (needs cargo on PATH)
"""
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from tests.compat.make_passkeys import BE, BS, ORIGIN, RP_ID, UP, UV, Device, b64, python_registers, python_signs_in  # noqa: E402

CASES = [(alg, fmt, flags) for alg in ('EdDSA', 'ES256', 'RS256') for fmt, flags in
         (('none', UP | UV), ('none', UP | UV | BE | BS), ('packed', UP | UV))]
CASES.append(('ES256', 'fido-u2f', UP | UV))


def main():
    made = []
    for alg, fmt, flags in CASES:
        device, challenge = Device(alg), os.urandom(32)
        made.append((alg, fmt, flags, device, challenge, device.create(challenge, flags=flags, count=3, fmt=fmt)))
    with tempfile.TemporaryDirectory() as tmp:
        given, result = Path(tmp, 'in.json'), Path(tmp, 'out.json')
        given.write_text(json.dumps({'rpId': RP_ID, 'origin': ORIGIN, 'registrations': [
            {'challenge': b64(challenge), 'credential': credential} for *_, challenge, credential in made]}))
        subprocess.run(['cargo', 'test', '--quiet', 'register_for_python', '--', '--ignored'], cwd=ROOT, check=True,
                       env={**os.environ, 'PASSKEYS_IN': str(given), 'PASSKEYS_OUT': str(result)},
                       stdout=subprocess.DEVNULL)
        stored = json.loads(result.read_text())
    assert len(stored) == len(made)
    for (alg, fmt, flags, device, challenge, credential), passkey in zip(made, stored):
        assert passkey == python_registers(credential, challenge), f'{alg} {fmt}: stored fields differ from Python'
        login = os.urandom(32)
        assert python_signs_in(device.get(login, flags=flags, count=4), login, passkey) == 4
        print(f'ok  {alg:5} {fmt:8} flags={flags:#04x}')
    print(f'{len(made)} passkeys registered in Rust sign in with Python')


if __name__ == '__main__':
    main()
