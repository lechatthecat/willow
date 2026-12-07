#!/usr/bin/env python3
"""Prepare explicit C/C++ inputs. Native compilation is performed by Willow."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess


def tree_digest(directory):
    value = hashlib.sha256(b"willow-native-tree-v1")
    for path in sorted(directory.iterdir(), key=lambda p: p.name):
        name = path.name.encode()
        value.update(bytes([int(path.is_dir())]))
        value.update(len(name).to_bytes(8, "little"))
        value.update(name)
        child = tree_digest(path) if path.is_dir() else hashlib.sha256(path.read_bytes()).hexdigest()
        value.update(child.encode())
    return value.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("language", choices=["c", "cpp"])
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    target = next(line[6:] for line in subprocess.check_output(["rustc", "-vV"], text=True).splitlines() if line.startswith("host: "))
    windows = target.endswith("windows-msvc")
    apple = target.endswith("apple-darwin")
    compiler = os.environ.get("CC" if args.language == "c" else "CXX", "cl" if windows else "cc" if args.language == "c" else "c++")
    archiver = os.environ.get("AR", "lib" if windows else "ar")
    def tool(name):
        path = Path(shutil.which(name) or name).absolute()
        output = subprocess.run([str(path), "/?" if windows else "--version"], capture_output=True, check=False)
        version = (output.stdout + output.stderr).decode(errors="replace").splitlines()[0]
        return "{ path = " + json.dumps(str(path)) + ", version = " + json.dumps(version) + ", sha256 = " + json.dumps(hashlib.sha256(path.read_bytes()).hexdigest()) + " }"
    root = args.output.resolve()
    source = Path(__file__).resolve().parent / args.language
    root.mkdir(parents=True, exist_ok=True)
    for directory in ["src", "native"]:
        shutil.copytree(source / directory, root / directory, dirs_exist_ok=True)
    # Supply required SDK environment explicitly, never implicit compiler flags.
    environment = {key: os.environ[key] for key in ["PATH", "INCLUDE", "LIB", "LIBPATH", "SystemRoot", "TMP", "TEMP"] if key in os.environ}
    environment_toml = "{ " + ", ".join(json.dumps(k) + " = " + json.dumps(v) for k, v in environment.items()) + " }"
    family = "msvc" if windows else "clang" if apple else "gnu"
    abi = "c-msvc" if windows else "c-darwin" if apple else "c-sysv"
    extension = "c" if args.language == "c" else "cpp"
    dialect = "c11" if args.language == "c" else "c++17"
    manifest = f"""[project]
name = "native_adapter_demo"
version = "0.1.0"
[native]
roots = ["demo"]
reproducible = false
[native.libraries.demo]
name = "demo"
version = "1"
license = "Apache-2.0"
provenance = "local handwritten C ABI adapter"
[native.libraries.demo.targets."{target}"]
source = {{ kind = "local", path = "native" }}
digest = "{tree_digest(root / 'native')}"
architecture = "{target.split('-')[0]}"
abi = "{abi}"
abi-version = "1"
linkage = "static"
inputs = []
[native.libraries.demo.targets."{target}".build]
compiler = {tool(compiler)}
archiver = {tool(archiver)}
linker = {tool(compiler)}
family = "{family}"
language = "{args.language}"
dialect = "{dialect}"
target = "{target}"
sources = []
headers = []
adapter = "adapter.{extension}"
environment = {environment_toml}
"""
    (root / "project.toml").write_text(manifest)
    print(root)

if __name__ == "__main__":
    main()
