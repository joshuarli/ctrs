"""Opt-in Linux D2 case. The fixture and builder setup are in docs/roadmap.md."""

import hashlib
import os
from pathlib import Path
import subprocess
import tarfile
from typing import BinaryIO
import unittest
import uuid


SHA256 = "d1c8b2252c3e26ba9d5543d4ceb1936b6191937a109df1afe696d4176cb497f6"


def digest(stream: BinaryIO) -> str:
    result = hashlib.sha256()
    while chunk := stream.read(1024 * 1024):
        result.update(chunk)
    return result.hexdigest()


@unittest.skipUnless(os.environ.get("CTRS_LOAD_BUILDER"), "requires a disposable docker-container builder")
class BuildxLoad(unittest.TestCase):
    def test_four_gib(self) -> None:
        host = os.environ["DOCKER_HOST"]
        builder = os.environ["CTRS_LOAD_BUILDER"]
        context = Path(os.environ["CTRS_LOAD_CONTEXT"]).resolve(strict=True)
        self.assertTrue(host.startswith("unix:///"))
        self.assertFalse(os.environ.get("DOCKER_CONTEXT"))
        docker = ["docker", "--host", host]

        def output(*command: str) -> str:
            return subprocess.check_output([*docker, *command], text=True).strip()

        details = output("buildx", "inspect", builder).splitlines()
        endpoints = [line.split(":", 1)[1].strip() for line in details if line.startswith("Endpoint:")]
        self.assertEqual(endpoints, [host])
        self.assertIn(["Driver:", "docker-container"], [line.split() for line in details])
        payload = context / "payload"
        self.assertEqual(payload.stat().st_size, 2**32)
        with payload.open("rb") as stream:
            self.assertEqual(digest(stream), SHA256)
        tag = f"ctrs-load-test:{uuid.uuid4().hex}"
        self.addCleanup(subprocess.run, [*docker, "image", "rm", tag], check=False)
        subprocess.run([*docker, "buildx", "build", "--builder", builder,
                        "--platform", "linux/amd64", "--provenance=false", "--progress=rawjson",
                        "--load", "-t", tag, "-f", "-", context], check=True,
                       input=b"FROM scratch\nCOPY payload /ctrs248.bin\n")
        platform = output("image", "inspect", "--format", "{{.Os}}/{{.Architecture}}", tag)
        self.assertEqual(platform, "linux/amd64")
        container = output("create", "--network", "none", tag, "/unused")
        self.addCleanup(subprocess.run, [*docker, "rm", container], check=True)
        with subprocess.Popen([*docker, "cp", f"{container}:/ctrs248.bin", "-"],
                              stdout=subprocess.PIPE) as copy:
            with tarfile.open(fileobj=copy.stdout, mode="r|") as archive:
                member = archive.next()
                self.assertIsNotNone(member)
                self.assertTrue(member.isfile())
                self.assertEqual(member.size, 2**32)
                self.assertEqual(digest(archive.extractfile(member)), SHA256)
            while copy.stdout.read(65536):
                pass
            self.assertEqual(copy.wait(), 0)
