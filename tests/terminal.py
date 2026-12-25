"""Fail the first terminal write after raw mode was enabled and check recovery."""

import fcntl
import os
import pty
import subprocess
import sys
import tempfile
import termios


def new_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


with tempfile.TemporaryDirectory() as home:
    env = dict(os.environ, HOME=home, XDG_CONFIG_HOME=home, XDG_DATA_HOME=home,
               XDG_CACHE_HOME=home, OMTALK_PASSWORD="test", LC_ALL="C")
    master, slave = pty.openpty()
    try:
        before = termios.tcgetattr(slave)
        with open("/dev/full", "wb") as out:
            result = subprocess.run(
                [sys.argv[1], "terminal@localhost", "--db", home + "/db"],
                stdin=slave, stdout=out, stderr=subprocess.PIPE, env=env,
                preexec_fn=new_terminal, timeout=10,
            )
        if (result.returncode != 1 or b"cannot take over the terminal" not in result.stderr
                or b"os error 28" not in result.stderr):
            raise RuntimeError(f"Unexpected startup result {result.returncode}: {result.stderr!r}")
        if termios.tcgetattr(slave) != before:
            raise RuntimeError("Terminal attributes changed after failed startup")
        print("Terminal attributes restored after simulated ENOSPC")
    finally:
        os.close(slave)
        os.close(master)
