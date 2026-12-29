"""Run the scrollback Window test with a private daemon and a recording editor."""
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def run(test_binary, test_name):
    binaries = test_binary.parent.parent
    with tempfile.TemporaryDirectory(prefix="sp-editor-") as home:
        root = Path(home)
        private = root / "bin"
        private.mkdir(mode=0o700)
        # Only these absolute paths are used. The system PATH stays unchanged.
        for source, name in [
            (test_binary, "splinterm"),
            (binaries / "splinterd", "splinterd"),
            (binaries / "splinterm-pty-child", "splinterm-pty-child"),
        ]:
            shutil.copy2(source, private / name)
        socket = root / "test.sock"
        editor = root / "editor"
        editor.write_text(
            "#!/usr/bin/env python3\n"
            "from pathlib import Path\nimport sys\n"
            "Path.home().joinpath('seen').write_bytes(Path(sys.argv[1]).read_bytes())\n"
        )
        editor.chmod(0o700)
        env = dict(
            HOME=home, XDG_RUNTIME_DIR=home, XDG_STATE_HOME=str(root / "state"),
            XDG_CONFIG_HOME=str(root / "config"), PATH=os.environ["PATH"],
            SPLINTERM_SOCKET=str(socket), EDITOR=str(editor), SHELL="/bin/sh",
        )
        with subprocess.Popen(
            [private / "splinterd"], cwd=home, env=env, stdin=subprocess.DEVNULL
        ) as daemon:
            try:
                deadline = time.monotonic() + 15
                while not socket.is_socket():
                    assert daemon.poll() is None and time.monotonic() < deadline
                    time.sleep(0.02)
                subprocess.run(
                    [private / "splinterm", "--ignored", "--exact", test_name, "--nocapture"],
                    cwd=home, env=env, timeout=60, check=True,
                )
                assert (root / "seen").read_text() == "R"
            finally:
                if daemon.poll() is None:
                    daemon.terminate()
                    try:
                        daemon.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        daemon.kill()


if __name__ == "__main__":
    run(Path(sys.argv[1]), sys.argv[2])
