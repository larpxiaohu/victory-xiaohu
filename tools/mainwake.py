"""Decode one XIAOHU_DIAG_MAINWAKE process log into one CSV row per title Present."""
import argparse
import csv
import re
import sys

BATCH = re.compile(r"mainwake hz=(\d+) lost=(\d+) events=(.*)")
ANSI = re.compile(r"\x1b\[[0-9;]*m")


def read_events(lines):
    events = []
    frequency = None
    for line in lines:
        match = BATCH.search(ANSI.sub("", line))
        if not match:
            continue
        hz, lost = map(int, match.group(1, 2))
        if lost or not hz or frequency not in (None, hz):
            raise ValueError("lost events or inconsistent QPC frequency; capture is incomplete")
        frequency = hz
        for entry in match[3].split():
            tick, kind, tid, handle = entry.split(":")
            if kind == "X":
                raise ValueError("failed job-group signal; capture is incomplete")
            if kind not in {"S", "B", "W", "F", "P"}:
                raise ValueError(f"unrecognized event {entry}")
            events.append((int(tick), kind, int(tid), int(handle, 16)))
    if not frequency or not events:
        raise ValueError("no mainwake events in this log")
    return frequency, sorted(events, key=lambda e: e[0])


def frames(events, hz):
    wait = signal = latest = previous = None
    frame = count = 0
    for tick, kind, tid, handle in events:
        if kind == "B":
            wait = handle, tid, tick
            signal = None
        elif kind == "S" and wait and wait[0] == handle:
            # Refuse duplicate signals for this wait.
            signal = (tid, tick) if signal is None else ()
        elif kind in {"W", "F"}:
            if kind == "W":
                count += 1
                matched = (wait and wait[:2] == (handle, tid) and signal
                           and wait[2] < signal[1] < tick)
                latest = (tick, tid, signal if matched else None)
            wait = signal = None
        elif kind == "P":
            frame += 1
            wake, main, producer = latest or (None, None, None)
            worker, done = producer or (None, None)
            status = ("partial" if previous is None else "no_wait" if wake is None
                      else "unmatched" if done is None else "matched")
            def ms(start, end):
                return "" if start is None else f"{1000 * (end - start) / hz:.4f}"
            yield (frame, tick, status, count, main, worker, done, wake,
                   ms(done, wake), ms(wake, tick), ms(previous, tick))
            previous, latest, count = tick, None, 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log")
    args = parser.parse_args()
    try:
        with open(args.log, encoding="utf-8", errors="replace") as log:
            hz, events = read_events(log)
    except ValueError as err:
        parser.exit(2, f"{err}\n")
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(("frame", "present_qpc", "status", "successful_waits", "main_tid",
                     "producer_tid", "signal_entry_qpc", "wait_return_qpc", "signal_entry_to_wait_return_ms",
                     "wake_to_present_ms", "present_interval_ms"))
    writer.writerows(frames(events, hz))


if __name__ == "__main__":
    main()
