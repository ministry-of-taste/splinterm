"""Check the visible prompt and OSC markers with a private interactive PTY."""
import os
import pty
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def check_prompt(client, shell, root):
    executable = shutil.which(shell)
    if executable is None and shell == "zsh":
        print("Zsh unavailable, checked Bash only", file=sys.stderr)
        return
    assert executable
    init = root / "init"
    init.write_bytes(subprocess.check_output([client, "shell-init", shell]))
    flags = ["--noprofile", "--norc"] if shell == "bash" else ["-f"]
    pid, fd = pty.fork()
    if not pid:
        os.chdir(root)
        env = dict(HOME=str(root), PATH=os.environ["PATH"], TERM="xterm",
                   PS1="CHECK> ", PROMPT="CHECK> ", ZDOTDIR=str(root),
                   HISTFILE="/dev/null", LC_ALL="C")
        os.execve(executable, [executable, *flags], env)
    data = bytearray()
    deadline = time.monotonic() + 10

    def until(marker, count):
        while data.count(marker) < count:
            assert time.monotonic() < deadline, (shell, bytes(data))
            if select.select([fd], [], [], 0.1)[0]:
                data.extend(os.read(fd, 4096))

    try:
        until(b"CHECK> ", 1)
        os.write(fd, b"source ./init\n")
        end = b"\x1b]133;B\x1b\\"
        until(end, 1)
        for index, command in enumerate([b"true", b"false", b"true"], 2):
            os.write(fd, command + b"\n")
            until(end, index)
        os.write(fd, b"exit\n")
        until(b"\x1b]133;C\x1b\\", data.count(b"\x1b]133;C\x1b\\") + 1)
        output = bytes(data[data.index(b"\x1b]133;A"):])
        assert b"\\033]133;B" not in output and end + b"]" not in output, output
        assert output.count(b"CHECK> " + end) == 4, output
        marks = re.findall(rb"\x1b\]133;([ABCD](?:;\d+)?)\x1b\\", output)
        expected = [b"A", b"B"]
        for status in [b"0", b"1", b"0"]:
            expected.extend([b"C", b"D;" + status, b"A", b"B"])
        assert marks == expected + [b"C"], (shell, marks, output)
        print(shell, "four plain prompts, OSC 133 markers and statuses verified")
    finally:
        os.close(fd)
        if os.waitpid(pid, os.WNOHANG)[0] == 0:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)


for name in ["bash", "zsh"]:
    with tempfile.TemporaryDirectory() as tmp:
        check_prompt(sys.argv[1], name, Path(tmp))
