"""Regenerate the optional city PSO list from archived cold-compile events."""
import argparse
import re
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EARLY = ROOT / "crates/xiaohu-game/src/early_pipelines"
OUTPUT = EARLY / "city-graphics.txt"
EVENT = "xiaohu_gpu::pipeline::make: pipeline: cold unknown graphics pipeline compiling in background;"
KEY = re.compile(r"\bkey=([0-9a-f]{32})(?=\s|$)")
# In this specific capture, original screenshot times at f6000 and f9000
# bracket a drive. Round inward to whole seconds. The RT-on run was on foot.
DRIVE_LOG = "vram12-base-drive-rtoff/logs/xiaohu-v3-20261208-034613-38792.log"
START = datetime(2026, 12, 8, 3, 50, 16, tzinfo=timezone.utc)
END = datetime(2026, 12, 8, 3, 52, 32, tzinfo=timezone.utc)


def observed(path, *, drive):
    keys = set()
    with path.open(encoding="utf-8", errors="replace") as log:
        for line in log:
            if EVENT not in line:
                continue
            if drive:
                timestamp = datetime.fromisoformat(line.split()[0].replace("Z", "+00:00"))
                if not START <= timestamp < END:
                    continue
            elif " shaders=mesh " not in line:
                continue
            match = KEY.search(line)
            if not match:
                raise ValueError(f"missing graphics key in {path.name}")
            keys.add(match[1])
    if not keys:
        raise ValueError(f"no matching cold graphics events in {path.name}")
    return keys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runs", type=Path, help="archived runs directory")
    parser.add_argument("tester_log", type=Path, help="original 3.2.0 city traversal log")
    parser.add_argument("--check", action="store_true", help="compare without writing")
    args = parser.parse_args()
    tester = observed(args.tester_log, drive=False)
    drive = observed(args.runs / DRIVE_LOG, drive=True)
    shipped = set()
    for path in (ROOT / "shaders/common-pipelines.txt", EARLY / "b99f876b74d4a77f.txt"):
        shipped.update(line.strip().lower() for line in path.read_text().splitlines())
    keys = sorted((tester | drive) - shipped)
    body = "# Sampled city graphics PSOs. Regenerate with scripts/city-pso-list.py.\n"
    body += "".join(key + "\n" for key in keys)
    print(f"Tester {len(tester)}, drive {len(drive)}, distinct after shipped exclusions {len(keys)}")
    if args.check:
        return int(OUTPUT.read_text() != body)
    OUTPUT.write_bytes(body.encode("ascii"))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
