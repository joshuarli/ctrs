"""Prints the events on stdin (`docker events --format '{{json .}}'`) that
concern containers, networks or volumes named PREFIX..., one per line:
`TYPE [ACTION] NAME ATTRIBUTES`. A network or volume event names its
container by the container's last name, and an anonymous volume a
PREFIX container mounts is `<anonymous>`. Prune events, which name
nothing, are kept with their attributes' names alone, since what a prune
reclaims is the engine's own measure. The ACTIONs given after PREFIX are
left out.

    event_sequence.py PREFIX [ACTION...]
"""

import json
import re
import sys

CONTAINER_ATTRIBUTES = ("exitCode", "signal", "oldName")


def main(prefix: str, skipped: set[str]) -> None:
    events = [json.loads(line) for line in sys.stdin if line.strip()]
    names: dict[str, str] = {}
    for e in events:
        if e["Type"] == "container":
            names[e["Actor"]["ID"]] = e["Actor"]["Attributes"].get("name", "")
    anonymous = {e["Actor"]["ID"] for e in events if e["Type"] == "volume" and re.fullmatch("[0-9a-f]{64}", e["Actor"]["ID"]) and names.get(e["Actor"]["Attributes"].get("container", ""), "").startswith(prefix)}
    for e in events:
        kind, action, attrs = e["Type"], e["Action"], e["Actor"]["Attributes"]
        if action in skipped or kind not in ("container", "network", "volume"):
            continue
        if kind == "volume":
            volume = "<anonymous>" if e["Actor"]["ID"] in anonymous else e["Actor"]["ID"]
            container = names.get(attrs.get("container", ""), "")
            if not (volume.startswith(prefix) or container.startswith(prefix) or volume == "<anonymous>"):
                continue
            shown = [f"container={container}"] if container else []
            shown += [f"{k}={attrs[k]}" for k in sorted(attrs) if k != "container"]
            print(" ".join([kind, f"[{action}]", volume, *shown]))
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
