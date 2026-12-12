"""Generate an embedded shader output reuse map from two staged release trees."""
import argparse
import filecmp
import os
from pathlib import Path
import re
import shutil
import subprocess


def snapshot(root):
    entries = {}
    for shard in root.iterdir():
        if not re.fullmatch("[0-9a-f]{2}", shard.name) or not shard.is_dir():
            continue
        for entry in shard.iterdir():
            if re.fullmatch("[0-9a-f]{62}", entry.name):
                with entry.open("rb") as reader:
                    if reader.read(4) != b"VSH1":
                        raise ValueError(f"Invalid translation: {entry}")
                entries[shard.name + entry.name] = entry
    if not entries:
        raise ValueError(f"No runtime translations in {root}")
    return entries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("old_exe", "rc_exe", "shader_reuse", "recordings", "work"):
        parser.add_argument(name, type=lambda arg: Path(arg).resolve())
    parser.add_argument("--settings", type=lambda arg: Path(arg).resolve())
    parser.add_argument("--execute", action="store_true", help="default only prints the plan")
    args = parser.parse_args()
    files = ["created-pipelines.bin", "created-shaders.bin"]
    files.extend(name for name in ("quad-pipelines.txt", "drawn-pipelines.txt")
                 if (args.recordings / name).is_file())
    pairs = (("old", args.old_exe), ("rc", args.rc_exe))
    roots = [args.work / label / "shaders" for label, _ in pairs]
    output = args.work / "reuse.txt"
    generator = [args.shader_reuse, *roots, args.work / "candidate.txt"]
    for label, exe in pairs:
        print(f"{label}: copy {', '.join(files)} into {args.work / label / 'pipelines'}")
        print(subprocess.list2cmdline([exe, "preload", "--all", "--again"]))
    print(subprocess.list2cmdline(generator))
    print(f"After validation publish {output}")
    if not args.execute:
        return

    inputs = [args.old_exe, args.rc_exe, args.shader_reuse, *(args.recordings / f for f in files)]
    if args.settings:
        inputs.append(args.settings)
    for path in inputs:
        if not path.is_file():
            raise FileNotFoundError(path)
    if filecmp.cmp(args.old_exe, args.rc_exe, shallow=False):
        raise ValueError("Identical release executables")
    args.work.mkdir()  # Exclusive; never reuse old snapshots or partial output.
    settings = args.work / "victory-settings.txt"
    if args.settings:
        shutil.copyfile(args.settings, settings)
    else:
        settings.touch()
    env = {k: v for k, v in os.environ.items()
           if not k.upper().startswith(("XIAOHU_", "VICTORY_"))}
    for label, exe in pairs:
        cache = args.work / label
        pipelines = cache / "pipelines"
        pipelines.mkdir(parents=True)
        for name in files:
            shutil.copyfile(args.recordings / name, pipelines / name)
        replacements = exe.parent.parent / "shader-replace"
        if not replacements.is_dir():
            raise FileNotFoundError(replacements)
        child = env.copy()
        for prefix in ("VICTORY_", "XIAOHU_"):
            for key, value in dict(HOME=cache / "home", CACHE_DIR=cache,
                                   PIPELINE_CACHE_DIR=pipelines, SHADER_OUTPUT_REUSE="0",
                                   SETTINGS_FILE=settings, SHADER_REPLACE=replacements).items():
                child[prefix + key] = str(value)
        child["VICTORY_MENU_FILE"] = str(settings)
        log = cache / "preload.log"
        with log.open("wb") as stream:
            subprocess.run([exe, "preload", "--all", "--again"], cwd=exe.parent,
                           env=child, stdout=stream, stderr=subprocess.STDOUT, check=True)
        with log.open("rb") as stream:
            if not any(re.search(rb"Preload complete in .*: [1-9]\d* total \(\d+ cached, \d+ compiled, 0 failed\)\.", line)
                       for line in stream):
                raise ValueError(f"Incomplete preload; inspect {log}")
    old, rc = (snapshot(root) for root in roots)
    for key in old.keys() & rc.keys():
        if not filecmp.cmp(old[key], rc[key], shallow=False):
            raise ValueError(f"Conflicting payload at shared key {key}")
    subprocess.run(generator, check=True)
    generator[-1].rename(output)
    print(f"{len(old)} old keys, {len(rc)} RC keys, {output.stat().st_size} map bytes")


if __name__ == "__main__":
    main()
