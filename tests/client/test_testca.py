"""testca's certificates through a TLS handshake, offline.

    python3 -m unittest discover -s tests/client -p 'test_testca.py'
"""

import shutil
import socket
import ssl
import threading
import unittest
from pathlib import Path

import scratch
import testca


def handshake(server: ssl.SSLContext, client: ssl.SSLContext, name: str) -> None:
    """Connect client to server over loopback, checking server's certificate for name; raise what either side raises."""
    failures: list[BaseException] = []
    with socket.create_server(("127.0.0.1", 0)) as listener:
        def accept() -> None:
            try:
                conn, _ = listener.accept()
                with server.wrap_socket(conn, server_side=True) as tls:
                    tls.recv(1)
            except (OSError, ssl.SSLError) as e:
                failures.append(e)

        thread = threading.Thread(target=accept)
        thread.start()
        try:
            with socket.create_connection(listener.getsockname()) as raw, client.wrap_socket(raw, server_hostname=name) as tls:
                tls.sendall(b"x")
                tls.recv(1)
        finally:
            thread.join(10)
    if failures:
        raise failures[0]


class TestCA(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = scratch.make("testca-")
        self.addCleanup(shutil.rmtree, self.dir, True)
        self.ca = testca.authority(self.dir, "test CA")

    def server(self, cert: tuple[Path, Path]) -> ssl.SSLContext:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(*cert)
        return context

    def client(self) -> ssl.SSLContext:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(self.ca[0])
        return context

    def test_server_certificate_is_trusted_for_its_names_and_addresses(self) -> None:
        server = self.server(testca.issue(self.dir, self.ca, "server", "server", "serverAuth", ["localhost", "127.0.0.1"]))
        for name in ("localhost", "127.0.0.1"):
            with self.subTest(name=name):
                handshake(server, self.client(), name)

    def test_server_certificate_is_refused_for_other_names(self) -> None:
        server = self.server(testca.issue(self.dir, self.ca, "server", "localhost", "serverAuth", ["registry.other.test", "10.0.0.1"]))
        for name in ("localhost", "127.0.0.1"):
            with self.subTest(name=name), self.assertRaises(ssl.SSLCertVerificationError):
                handshake(server, self.client(), name)

    def test_certificate_outside_its_interval_is_refused(self) -> None:
        for stem, valid in (("expired", ("20200101000000Z", "20200102000000Z")), ("future", ("20990101000000Z", "20990102000000Z"))):
            server = self.server(testca.issue(self.dir, self.ca, stem, "localhost", "serverAuth", ["localhost"], valid))
            with self.subTest(stem=stem), self.assertRaises(ssl.SSLCertVerificationError):
                handshake(server, self.client(), "localhost")

    def test_certificate_from_another_authority_is_refused(self) -> None:
        other = testca.authority(self.dir, "other CA")
        server = self.server(testca.issue(self.dir, other, "server", "localhost", "serverAuth", ["localhost"]))
        with self.assertRaises(ssl.SSLCertVerificationError):
            handshake(server, self.client(), "localhost")

    def test_server_accepts_only_client_certificates_its_client_authority_signed(self) -> None:
        client_ca = testca.authority(self.dir, "client CA")
        server = self.server(testca.issue(self.dir, self.ca, "server", "localhost", "serverAuth", ["localhost"]))
        server.verify_mode = ssl.CERT_REQUIRED
        server.load_verify_locations(client_ca[0])
        client = self.client()
        client.load_cert_chain(*testca.issue(self.dir, client_ca, "client", "client", "clientAuth"))
        handshake(server, client, "localhost")
        stranger = self.client()
        stranger.load_cert_chain(*testca.issue(self.dir, self.ca, "stranger", "stranger", "clientAuth"))
        with self.assertRaises((ssl.SSLError, OSError)):
            handshake(server, stranger, "localhost")


if __name__ == "__main__":
    unittest.main()
