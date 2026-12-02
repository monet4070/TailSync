#!/usr/bin/env python3
"""Generate deduplicated notices for dependencies reachable from the audio worker."""
import hashlib
import json
from pathlib import Path
import subprocess

root = Path(__file__).resolve().parent.parent
metadata = json.loads(subprocess.check_output(['cargo', 'metadata', '--format-version', '1', '--locked'], cwd=root, text=True))
packages = {p['id']: p for p in metadata['packages']}
nodes = {n['id']: n for n in metadata['resolve']['nodes']}
worker = next(p['id'] for p in packages.values() if p['name'] == 'tailsync-audio-worker')
seen, pending = set(), [worker]
while pending:
    identity = pending.pop()
    if identity in seen:
        continue
    seen.add(identity)
    pending.extend(nodes[identity]['dependencies'])
licenses, rows = {}, []
for identity in sorted(seen, key=lambda key: (packages[key]['name'], packages[key]['version'])):
    package = packages[identity]
    if package['source'] is None:
        if package['name'] == 'tailsync-opus':
            copying = Path(package['manifest_path']).parent / 'vendor/opus-1.6.1/COPYING'
            text = '\n'.join(line.rstrip() for line in copying.read_text(errors='replace').splitlines()).strip()
            digest = hashlib.sha256(text.encode()).hexdigest()[:16]
            licenses.setdefault(digest, text)
            rows.append(f'| libopus 1.6.1 (vendored in tailsync-opus) | BSD-3-Clause | [COPYING](#license-{digest}) | [source](https://downloads.xiph.org/releases/opus/opus-1.6.1.tar.gz) |')
        continue
    folder = Path(package['manifest_path']).parent
    files = [p for p in sorted(folder.iterdir()) if p.is_file() and p.name.upper().startswith(('LICENSE', 'COPYING', 'LICENCE'))]
    if package.get('license_file'):
        file = folder / package['license_file']
        if file.is_file() and file not in files:
            files.append(file)
    if package['name'] == 'audiopus_sys':
        files.append(folder / 'opus/COPYING')
    references = []
    for file in files:
        text = '\n'.join(line.rstrip() for line in file.read_text(errors='replace').splitlines()).strip()
        digest = hashlib.sha256(text.encode()).hexdigest()[:16]
        licenses.setdefault(digest, text)
        references.append(f'[{file.name}](#license-{digest})')
    # Some published crates contain SPDX declarations without a license file. Keep their full
    # attribution and published license declaration; the source distribution is linked explicitly.
    if not references:
        references = ['Published package metadata: ' + ', '.join(package.get('authors', []))]
    rows.append(f'| {package["name"]} {package["version"]} | {package.get("license", "")} | {"; ".join(references)} | [source](https://crates.io/crates/{package["name"]}/{package["version"]}) |')
parts = ['# TailSync audio worker — third-party notices\n\nGenerated from Cargo.lock by `scripts/generate-audio-notices.py`. Repeated license texts are included once. libopus is statically linked; its COPYING file is included.\n\n| Package | SPDX license | Notices | Source |\n|---|---|---|---|', *rows]
for digest, text in licenses.items():
    parts.append(f'\n<a id="license-{digest}"></a>\n\n## License {digest}\n\n```text\n{text}\n```')
(root / 'shared/tailsync-audio/THIRD-PARTY-NOTICES.md').write_text('\n'.join(parts) + '\n')
print(f'Generated notices for {len(rows)} dependencies, {len(licenses)} unique license files')
