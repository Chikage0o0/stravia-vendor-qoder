#!/usr/bin/env python3
"""Run Qoder plugin alignment through the shared harness of the pinned host commit."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib

repo = Path(__file__).resolve().parent.parent
HARNESS = 'tests/common/vendor_alignment.py'


def pinned_host() -> tuple[str, str]:
    """组件、共享 harness 与目录工具必须使用同一宿主提交。"""
    manifest = tomllib.loads((repo / 'Cargo.toml').read_text(encoding='utf-8'))
    url = 'https://github.com/Stravia-AI/StraviaPlatform'
    revs = {spec.get('rev', '')
            for table in ('dependencies', 'dev-dependencies')
            for spec in manifest.get(table, {}).values()
            if isinstance(spec, dict) and spec.get('git') == url}
    if len(revs) != 1 or not re.fullmatch('[a-f0-9]{40}', next(iter(revs))):
        sys.exit('Cargo.toml must pin all host dependencies to the same full commit SHA')
    return url, revs.pop()


def host_checkout(url: str, rev: str) -> Path:
    """只拉取固定提交的 harness，不跟随分支移动。"""
    checkout = repo / 'target' / f'host-{rev}'
    if (checkout / HARNESS).is_file():
        return checkout
    checkout.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=checkout.parent) as tmp:
        git = ['git', '-C', tmp]
        subprocess.run([*git, 'init', '--quiet'], check=True)
        subprocess.run([*git, 'remote', 'add', 'origin', url], check=True)
        subprocess.run([*git, 'fetch', '--quiet', '--depth=1', '--filter=blob:none', 'origin', rev], check=True)
        subprocess.run([*git, 'checkout', rev, '--', HARNESS], check=True)
        target = checkout / HARNESS
        target.parent.mkdir(parents=True, exist_ok=True)
        (Path(tmp) / HARNESS).replace(target)
    return checkout


parser = argparse.ArgumentParser(description=__doc__, add_help=False)
parser.add_argument('--component', default=str(repo / 'target/wasm32-wasip2/release/stravia_vendor_qoder.wasm'))
parser.add_argument('--print-platform-rev', action='store_true')
args, forwarded = parser.parse_known_args()
url, rev = pinned_host()
if args.print_platform_rev:
    print(rev)
    sys.exit(0)
harness = host_checkout(url, rev) / HARNESS
command = [sys.executable, str(harness), '--vendor', 'qoder', '--component', args.component, *forwarded,
           '--response-code-map', str(repo / 'tests/fixtures/response-code-map.json')]
os.execv(sys.executable, command)
