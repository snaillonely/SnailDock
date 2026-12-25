#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
CARGO_TOML="${ROOT_DIR}/Cargo.toml"
CARGO_LOCK="${ROOT_DIR}/Cargo.lock"

if [[ "${1:-}" == "--print" ]]; then
  SRC="${2:-${CARGO_TOML}}"
  python3 - "${SRC}" <<'PY'
import pathlib, re, sys

src = sys.argv[1]
text = sys.stdin.read() if src == "-" else pathlib.Path(src).read_text(encoding="utf-8")
in_ws_pkg = False
for line in text.splitlines():
    s = line.strip()
    if s.startswith("["):
        in_ws_pkg = s == "[workspace.package]"
        continue
    if in_ws_pkg:
        m = re.match(r'^version\s*=\s*"(\d+\.\d+\.\d+)"', s)
        if m:
            print(m.group(1))
            sys.exit(0)
print(f"Error: failed to parse [workspace.package].version from {src}", file=sys.stderr)
sys.exit(1)
PY
  exit 0
fi

python3 - "${CARGO_TOML}" "${CARGO_LOCK}" <<'PY'
import pathlib
import re
import sys

cargo_toml_path = pathlib.Path(sys.argv[1])
cargo_lock_path = pathlib.Path(sys.argv[2])

toml_text = cargo_toml_path.read_text(encoding="utf-8")
lines = toml_text.splitlines(keepends=True)

in_ws_pkg = False
old_ver = None
new_ver = None
updated = False

for i, line in enumerate(lines):
    stripped = line.strip()
    if stripped.startswith("["):
        in_ws_pkg = stripped == "[workspace.package]"
        continue
    if in_ws_pkg:
        m = re.match(r'^(\s*version\s*=\s*")(\d+)\.(\d+)\.(\d+)(".*)$', line)
        if m:
            major, minor, patch = int(m.group(2)), int(m.group(3)), int(m.group(4))
            old_ver = f"{major}.{minor}.{patch}"
            new_ver = f"{major}.{minor}.{patch + 1}"
            lines[i] = f"{m.group(1)}{new_ver}{m.group(5)}"
            if not lines[i].endswith("\n") and line.endswith("\n"):
                lines[i] += "\n"
            updated = True
            break

if not updated or old_ver is None or new_ver is None:
    print(f"Error: failed to find [workspace.package] version = \"x.y.z\" in {cargo_toml_path}", file=sys.stderr)
    sys.exit(1)

cargo_toml_path.write_text("".join(lines), encoding="utf-8")

# Discover workspace member crate names so Cargo.lock stays strictly in sync
member_names = set()
root_dir = cargo_toml_path.parent
in_ws = False
in_members = False
for raw in toml_text.splitlines():
    s = raw.strip()
    if s.startswith("["):
        in_ws = s == "[workspace]"
        in_members = False
        continue
    if in_ws and re.match(r"^members\s*=\s*\[", s):
        in_members = True
    if in_members:
        for rel in re.findall(r'"([^"]+)"', s):
            member_toml = root_dir / rel / "Cargo.toml"
            if member_toml.is_file():
                mt = member_toml.read_text(encoding="utf-8")
                in_pkg = False
                for ml in mt.splitlines():
                    ms = ml.strip()
                    if ms.startswith("["):
                        in_pkg = ms == "[package]"
                        continue
                    if in_pkg:
                        nm = re.match(r'^name\s*=\s*"([^"]+)"', ms)
                        if nm:
                            member_names.add(nm.group(1))
                            break
        if "]" in s:
            in_members = False

if cargo_lock_path.is_file() and member_names:
    lock_lines = cargo_lock_path.read_text(encoding="utf-8").splitlines(keepends=True)
    cur_pkg = None
    lock_changed = False
    for i, line in enumerate(lock_lines):
        s = line.strip()
        if s == "[[package]]":
            cur_pkg = None
            continue
        nm = re.match(r'^name\s*=\s*"([^"]+)"$', s)
        if nm:
            cur_pkg = nm.group(1)
            continue
        if cur_pkg in member_names:
            vm = re.match(r'^(\s*version\s*=\s*")[^"]+(".*)$', line)
            if vm:
                replacement = f"{vm.group(1)}{new_ver}{vm.group(2)}"
                if not replacement.endswith("\n") and line.endswith("\n"):
                    replacement += "\n"
                if replacement != line:
                    lock_lines[i] = replacement
                    lock_changed = True
                cur_pkg = None
    if lock_changed:
        cargo_lock_path.write_text("".join(lock_lines), encoding="utf-8")

print(f"{old_ver} -> {new_ver}")
PY
