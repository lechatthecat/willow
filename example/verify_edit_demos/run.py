#!/usr/bin/env python3
"""Reproduce a README verify-edit transcript in a disposable Git repository."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("demo", choices=("score", "chess"))
    parser.add_argument("--willow", default="willow", help="Willow executable (default: PATH)")
    args = parser.parse_args()
    executable = shutil.which(args.willow)
    if executable is None:
        parser.error(f"Willow executable not found: {args.willow}")
    executable = str(Path(executable).resolve())
    source = Path(__file__).resolve().parent / args.demo
    # Keep user Git configuration, hooks and compiler daemons out of the fixture.
    env = os.environ.copy()
    for key in list(env):
        if key.startswith("GIT_"):
            del env[key]
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               WILLOW_COMPILER_OWNER="0", WILLOW_QUERY_CACHE="0")
    with tempfile.TemporaryDirectory(prefix=f"willow-readme-{args.demo}-") as directory:
        root = Path(directory)
        # A Windows checkout may use CRLF. Git and the source span display get
        # the same LF input on all platforms, without changing the checkout.
        for name in ("main.wi", "edit.patch"):
            (root / name).write_bytes((source / name).read_text(encoding="utf-8").encode("utf-8"))
        git = ["git", "-c", "core.autocrlf=false", "-c", "commit.gpgsign=false",
               "-c", "user.name=README Demo", "-c", "user.email=demo@example.invalid"]
        for command in (["init", "--quiet"], ["add", "main.wi"],
                        ["commit", "--quiet", "-m", "Demo baseline"],
                        ["apply", "edit.patch"]):
            subprocess.run(git + command, cwd=root, env=env, check=True, capture_output=True, timeout=120)
        command = ["verify-edit", "--base", "HEAD", "--entry", "main.wi",
                   "--fail-on", "effect-growth"]
        print("$ willow " + " ".join(command), flush=True)
        result = subprocess.run([executable] + command, cwd=root, env=env, check=False, timeout=300)
        print(f"Exit status: {result.returncode}", flush=True)
        return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
