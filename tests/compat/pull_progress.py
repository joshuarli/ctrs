"""Reads a pull's JSON progress stream on stdin and prints it as Docker 29's
containerd store orders it, one field per line joined by '|':

  each blob shown, its id as L, sorted:
      L: STATUS DETAIL>STATUS DETAIL>...
  then every line without a blob id, digests as D

A layer is pulled, then its download is done (Download complete, or Already
exists), then it is unpacked (Pull complete). Any other blob, such as an
attestation's statement, only has its download done. Downloading and
Extracting lines are left out of a blob's statuses, and checked instead:
Downloading only before the download is done, with its current and total
bytes; Extracting only between that and Pull complete, counting whole
seconds from 1. A line that breaks the order is printed as "out of order:
...", and a line without a blob id that comes before some blob's last line
as "early: ...".
"""

import json
import re
import sys

DONE = ("Download complete", "Already exists")


def main() -> None:
    blobs: dict[str, list[str]] = {}
    phase: dict[str, str | None] = {}
    layers: set[str] = set()
    rest: list[str] = []
    problems: list[str] = []

    def finished(blob: str) -> bool:
        return phase[blob] == "Pull complete" if blob in layers else phase[blob] in DONE

    for raw in sys.stdin:
        if not raw.strip():
            continue
        line = json.loads(raw)
        status = line.get("status") or "error: " + str(line.get("error"))
        blob = line.get("id")
        detail = line.get("progressDetail", {})
        shown = json.dumps(detail, sort_keys=True)
        if not blob or not re.fullmatch(r"[0-9a-f]{12}", blob):
            text = re.sub(r"sha256:[0-9a-f]{64}", "D", status)
            if blob:
                text = f"{blob}: {text}"
            if not all(finished(b) for b in phase):
                problems.append(f"early: {text}")
            rest.append(text)
            continue
        now = phase.setdefault(blob, None)
        counted = isinstance(detail.get("current"), int)
        if status == "Downloading":
            if now not in (None, "Pulling fs layer") or not counted or not isinstance(detail.get("total"), int):
                problems.append(f"out of order: {status} {shown} after {now}")
            continue
        if status == "Extracting":
            if blob not in layers or now not in DONE or not counted or detail["current"] < 1 or detail.get("units") != "s":
                problems.append(f"out of order: {status} {shown} after {now}")
            continue
        if status == "Pulling fs layer":
            ok = now is None
            layers.add(blob)
        elif status in DONE:
            ok = now == ("Pulling fs layer" if blob in layers else None)
        elif status == "Pull complete":
            ok = blob in layers and now in DONE
        else:
            ok = False
        if not ok:
            problems.append(f"out of order: {status} after {now}")
        phase[blob] = status
        blobs.setdefault(blob, []).append(f"{status} {shown}")
    listed = sorted("L: " + ">".join(statuses) for statuses in blobs.values())
    print("|".join(listed + rest + problems))


main()
