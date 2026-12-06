"""Exercise a packaged backend in an isolated temporary workspace."""
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

binary = str(Path(sys.argv[1]).resolve())
with tempfile.TemporaryDirectory(prefix="outpost-smoke-") as temporary:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    token = secrets.token_hex(32)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("WFY_", "OUTPOST_"))}
    env.update(WFY_ROOT=temporary, WFY_LISTEN=f"127.0.0.1:{port}", WFY_TOKEN=token)
    base = f"http://127.0.0.1:{port}"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def request(path, authenticated=True, method="GET"):
        headers = {"Authorization": f"Bearer {token}"} if authenticated else {}
        with opener.open(urllib.request.Request(base + path, headers=headers, method=method), timeout=3) as response:
            return json.load(response)

    with tempfile.TemporaryFile() as log:
        process = subprocess.Popen([binary], env=env, stdout=log, stderr=log)
        try:
            deadline = time.monotonic() + 20
            while True:
                try:
                    request("/api/health")
                    break
                except (OSError, urllib.error.URLError):
                    if process.poll() is not None or time.monotonic() >= deadline:
                        log.seek(0)
                        raise RuntimeError(log.read().decode(errors="replace"))
                    time.sleep(0.1)
            try:
                request("/api/health", authenticated=False)
                raise AssertionError("Unauthenticated request accepted")
            except urllib.error.HTTPError as error:
                assert error.code == 401, error.code
            subprocess.run([binary, "healthcheck"], env=env, check=True, timeout=8)
            request("/api/host/stop", method="POST")
            assert process.wait(timeout=20) == 0
            print("PASS: packaged backend startup, authentication, healthcheck, graceful stop")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
