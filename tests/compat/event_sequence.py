"""Prints the events on stdin (`docker events --format '{{json .}}'`) that
concern containers or networks named PREFIX..., one per line:
`TYPE [ACTION] NAME ATTRIBUTES`. A network event names its container by
the container's last name. Prune events, which name nothing, are kept
with their attributes' names alone, since what a prune reclaims is the
engine's own measure. The ACTIONs given after PREFIX are left out.

    event_sequence.py PREFIX [ACTION...]
"""

import json
import sys

CONTAINER_ATTRIBUTES = ("exitCode", "signal", "oldName")


def main(prefix: str, skipped: set[str]) -> None:
    events = [json.loads(line) for line in sys.stdin if line.strip()]
    names: dict[str, str] = {}
    for e in events:
        if e["Type"] == "container":
            names[e["Actor"]["ID"]] = e["Actor"]["Attributes"].get("name", "")
    for e in events:
        kind, action, attrs = e["Type"], e["Action"], e["Actor"]["Attributes"]
        if action in skipped or kind not in ("container", "network"):
            continue
        name = attrs.get("name", "")
        shown: list[str] = []
        if action == "prune":
            shown = sorted(attrs)
        elif kind == "container":
            if not name.startswith(prefix):
                continue
            shown = [f"{k}={attrs[k]}" for k in CONTAINER_ATTRIBUTES if k in attrs]
            if "execDuration" in attrs:
                shown.append("execDuration")
        else:
            container = names.get(attrs.get("container", ""), "")
            if not (name.startswith(prefix) or container.startswith(prefix)):
                continue
            if container:
                shown.append(f"container={container}")
            shown.append(f"type={attrs.get('type', '')}")
        print(" ".join([kind, f"[{action}]", name, *shown]))


if __name__ == "__main__":
    main(sys.argv[1], set(sys.argv[2:]))
