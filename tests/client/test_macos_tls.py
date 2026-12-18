"""Compare native Apple chain rejection with the stock Docker CLI on loopback."""

import os
from pathlib import Path
import ssl
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import scratch
import testca


@unittest.skipUnless(sys.platform == "darwin" and os.environ.get("DOCKER_CLI") and os.environ.get("CTRS_BIN"),
                     "requires macOS, DOCKER_CLI and CTRS_BIN")
class PlatformTrust(unittest.TestCase):
    def test_missing_issuer(self) -> None:
        with tempfile.TemporaryDirectory(dir=scratch.root()) as directory:
            root = Path(directory)
            ca = testca.authority(root, "uninstalled CA")
            cert, key = testca.issue(root, ca, "registry", "localhost", "serverAuth", ["127.0.0.1"])
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(cert, key)
            with ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler) as server:
                server.socket = context.wrap_socket(server.socket, server_side=True)
                address = f"127.0.0.1:{server.server_port}"
                thread = threading.Thread(target=server.serve_forever)
                thread.start()
                try:
                    def failure(*command: str) -> str:
                        result = subprocess.run(
                            [*command, "-H", "unix:///nonexistent/engine.sock", "login",
                             "--username", "fixture", "--password-stdin", address],
                            input="fixture\n", text=True, capture_output=True, timeout=15,
                            env={"HOME": directory, "DOCKER_CONFIG": directory, "PATH": os.environ["PATH"]},
                        )
                        self.assertEqual(result.returncode, 1, result.stderr)
                        line = result.stderr.splitlines()[-1]
                        self.assertIn("tls: failed to verify certificate: x509:", line)
                        return line

                    expected = failure(os.environ["DOCKER_CLI"])
                    self.assertEqual(failure(os.environ["CTRS_BIN"], "client"), expected)
                finally:
                    server.shutdown()
                    thread.join()
