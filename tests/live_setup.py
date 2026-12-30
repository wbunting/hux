"""Run python3 tests/live_setup.py [path/to/hux] on Unix. No real agents or credentials."""
import os
from pathlib import Path
import pty
import re
import select
import subprocess
import sys
import tempfile
import termios
import time
import tomllib

HUX = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/hux').resolve()


def exercise(args, steps):
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (24, 80))
    proc = subprocess.Popen([HUX, *args], env=env, cwd=root, stdin=slave, stdout=slave, stderr=slave)
    try:
        for expected, keys in steps:
            buf = b''
            deadline = time.monotonic() + 8
            while expected.replace(b' ', b'') not in re.sub(rb'\x1b\[[0-9;?]*[a-zA-Z]| ', b'', buf):
                assert select.select([master], [], [], max(0, deadline-time.monotonic()))[0], (expected, buf[-1200:])
                buf += os.read(master, 65536)
            os.write(master, keys)
        assert proc.wait(timeout=5) == 0
        assert termios.tcgetattr(slave)[3] & termios.ICANON
    finally:
        proc.kill()
        proc.wait()
        os.close(master)
        os.close(slave)


with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    env = dict(PATH=directory, HOME=directory, XDG_CONFIG_HOME=directory, XDG_DATA_HOME=directory, TERM='xterm-256color')
    config = root / 'hux/config.toml'
    exercise([], [(b'Not installed', b'\r'), (b'claude.ai', b'n\t'), (b'Install an agent', b'q')])
    assert not config.exists()
    for name, script in [('claude', '''case "$*" in
    'auth status') if test -f logged; then echo '{"loggedIn":true}'; else echo '{"loggedIn":false}'; fi;;
    'auth login') : > logged;;
    *) exit 1;; esac'''), ('codex', 'echo "Logged in using ChatGPT" >&2')]:
        path = root / name
        path.write_text('#!/bin/sh\n' + script + '\n')
        path.chmod(0o700)
    exercise([], [(b'Needs sign-in', b'\r'), (b'auth login', b'y'), (b'Returned from', b'\t'),
                  (b'Standard', b'j jj '), (b'Conversational', b'\t'), (b'Save & exit', b's')])
    assert (root / 'logged').exists()
    saved = config.read_bytes()
    assert tomllib.loads(saved.decode())['conversation']['enabled'] is True
    assert tomllib.loads(saved.decode())['defaults'] == {'provider': 'codex', 'approval': 'plan'}
    exercise(['setup'], [(b'Signed in', b'\t'), (b'Conversational', b'\x03')])
    assert config.read_bytes() == saved
    assert b'installed' in subprocess.check_output([HUX, 'providers'], env=env, cwd=root)
    print('PASS: first run, install cancellation, native login, refresh, defaults, config protection, noninteractive providers')
