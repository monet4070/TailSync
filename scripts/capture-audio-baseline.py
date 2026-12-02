#!/usr/bin/env python3
"""Capture audio source/component identity without opening devices or networking.

A package hash identifies files on disk, never the currently running remote app.
Library candidates remain candidates unless matched to the build's link output.
"""
import argparse
import datetime
import hashlib
import json
import pathlib
import plistlib
import subprocess

ROOT = pathlib.Path(__file__).resolve().parents[1]


def digest(path):
    value = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            value.update(chunk)
    return value.hexdigest()


def inventory(path, scope):
    if not path.exists():
        return dict(path=str(path), status='unavailable', scope=scope)
    files = {str(p.relative_to(path)): dict(sha256=digest(p), bytes=p.stat().st_size)
             for p in sorted(path.rglob('*')) if p.is_file() and not p.is_symlink()
             and 'evidence' not in p.relative_to(path).parts} if path.is_dir() else {path.name: dict(sha256=digest(path), bytes=path.stat().st_size)}
    result = dict(path=str(path), status='fingerprinted_on_local_disk', scope=scope, files=files,
                  tree_sha256=hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest())
    if path.suffix == '.app':
        info = plistlib.loads((path / 'Contents/Info.plist').read_bytes())
        result['version'] = {k: info.get(k) for k in ['CFBundleShortVersionString', 'CFBundleVersion', 'LSMinimumSystemVersion']}
        result['audio_worker_present'] = (path / 'Contents/MacOS/tailsync-audio-worker').exists()
        result['native_adapter_present'] = (path / 'Contents/MacOS/libtailsync_audio.dylib').exists()
    return result


def capture(before, worker=None):
    paths = set()
    for folder in ['tools/audio-worker', 'shared/tailsync-audio', 'macos/audio-native', 'macos/swift-ui/Sources/TailSync', 'windows/native-ui/TailSync.Wpf']:
        paths.update(p for p in (ROOT / folder).rglob('*') if p.is_file() and p.suffix in ['.rs', '.toml', '.swift', '.cs', '.xaml', '.csproj', '.c'] and not set(p.parts) & {'target', 'bin', 'obj', '.build'})
    paths.update(ROOT / p for p in ['Cargo.toml', 'Cargo.lock', 'shared/platform-audio.rs', 'scripts/analyze-audio-runtime.py', 'scripts/check-audio-diagnostics.py', 'scripts/capture-audio-baseline.py'])
    sources = {str(p.relative_to(ROOT)): digest(p) for p in sorted(paths)}
    artifacts = ROOT / 'artifacts/audio-mvp'
    packages = [inventory(path, scope) for path, scope in [
        (pathlib.Path('/Applications/TailSync.app'), 'installed Mac package on disk; running instance identity not asserted'),
        (artifacts / 'iroh-recovery-mac-20261107/TailSync.app', 'recent Mac full candidate; not rebuilt by batch A'),
        (artifacts / 'offline-known-fixes-20261106/TailSync.app', 'preserved complete Mac rollback candidate'),
        (artifacts / 'windows-wpf', 'local full Windows candidate; remote installed package unconfirmed'),
        (artifacts / 'TailSync-Audio-MVP-Windows-x64.zip', 'preserved full Windows rollback archive; older than current source'),
        (artifacts / 'TailSync-Audio-Offline-Fixes-macOS-arm64.zip', 'preserved full Mac rollback archive'),
    ]]
    archives = []
    for pattern in ('*/build/tailsync-opus-*/out/lib/libopus.a', '*/build/audiopus_sys-*/out/lib/libopus.a'):
        for path in sorted((ROOT / 'target').glob(pattern)):
            build = path.parents[2] / 'output'
            archives.append(dict(path=str(path), sha256=digest(path), bytes=path.stat().st_size,
                                 build_output_path=str(build), build_output_sha256=digest(build) if build.exists() else None))
    build_log = ROOT / 'artifacts/audio-mvp/batch-a-20261107/build.jsonl'
    selected_links = []
    if build_log.exists():
        for line in build_log.read_text().splitlines():
            value = json.loads(line)
            if value.get('reason') == 'build-script-executed' and ('tailsync-opus' in value.get('package_id', '') or 'audiopus_sys' in value.get('package_id', '')):
                selected_links.append(value)
    vendored = []
    local_opus = ROOT / 'shared/tailsync-opus/vendor/opus-1.6.1'
    if local_opus.is_dir():
        source_files = {str(p.relative_to(local_opus)): digest(p) for p in sorted(local_opus.rglob('*')) if p.is_file()}
        vendored.append(dict(path=str(local_opus), files=len(source_files), tree_sha256=hashlib.sha256(json.dumps(source_files, sort_keys=True).encode()).hexdigest(), build_script_sha256=digest(ROOT / 'shared/tailsync-opus/build.rs')))
    for opus in sorted((pathlib.Path.home() / '.cargo/registry/src').glob('*/audiopus_sys-0.2.2/opus')):
        source_files = {str(p.relative_to(opus)): digest(p) for p in sorted(opus.rglob('*')) if p.is_file()}
        vendored.append(dict(path=str(opus), files=len(source_files), tree_sha256=hashlib.sha256(json.dumps(source_files, sort_keys=True).encode()).hexdigest(), build_script_sha256=digest(opus.parent / 'build.rs')))
    runtime = None
    if worker:
        checked = subprocess.run([str(worker.resolve()), '--self-check'], capture_output=True, text=True, timeout=10)
        runtime = dict(path=str(worker.resolve()), sha256=digest(worker), exit=checked.returncode,
                       self_check=json.loads(checked.stdout) if checked.returncode == 0 else None,
                       error=checked.stderr if checked.returncode else None)
    before_data = json.loads(before.read_text()) if before else None
    if before_data and pathlib.Path(before_data['snapshot']).exists():
        before_data['snapshot_sha256'] = digest(pathlib.Path(before_data['snapshot']))
    win_evidence = artifacts / 'batch-a-20261107/windows/evidence'
    remote_windows = dict(status='not_inspected_in_batch_a')
    if (win_evidence / 'installed-before.json').exists():
        remote_windows = dict(status='inspected_current_running_package_and_native_verified',
            installed_package=json.loads((win_evidence / 'installed-before.json').read_text(encoding='utf-8-sig')),
            installed_after_check=json.loads((win_evidence / 'installed-after-check.json').read_text(encoding='utf-8-sig')),
            native_checks=json.loads((win_evidence / 'results.json').read_text(encoding='utf-8-sig')),
            new_worker=inventory(artifacts / 'batch-a-20261107/windows/tailsync-audio-worker.exe', 'new native diagnostic worker; not installed into daily package'),
            linked_opus=json.loads((win_evidence / 'linked-opus.json').read_text(encoding='utf-8-sig')))

    processes = subprocess.check_output(['ps', '-axo', 'pid=,comm='], text=True)
    observations = [line.strip() for line in processes.splitlines() if str(artifacts) in line and ('/MacOS/TailSync' in line or '/MacOS/tailsyncd' in line)]
    return dict(schema=1, running_mac_process_paths_observed=observations, date_client='2026-11-07', recorded_utc=datetime.datetime.now(datetime.timezone.utc).isoformat(),
                source_head=subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip(),
                source_tree_is_dirty=True, source_sha256=sources, before=before_data,
                packages=packages, library_archive_candidates=archives, selected_local_opus_link=selected_links, vendored_opus_sources=vendored, local_built_worker=runtime,
                toolchain=subprocess.check_output(['rustc', '-vV'], text=True).strip(),
                remote_windows=remote_windows,
                limitations=['No audio device or media session opened by this capture.', 'Do not equate HEAD with package source or crate version with linked libopus.', 'Actual local linked libopus selection is in batch-A build log; installed packages lack reproducible original link provenance.', 'Old full packages are rollback locations, not a guarantee of latest features or native acceptance.'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', required=True, type=pathlib.Path)
    parser.add_argument('--before', type=pathlib.Path)
    parser.add_argument('--worker', type=pathlib.Path)
    args = parser.parse_args()
    args.output.write_text(json.dumps(capture(args.before, args.worker), indent=2, ensure_ascii=False) + '\n')
    print(args.output)


if __name__ == '__main__':
    main()
