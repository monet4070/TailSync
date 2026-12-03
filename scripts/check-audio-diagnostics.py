#!/usr/bin/env python3
"""Run the production Mac lifecycle against a fake adapter and blocked disk.

Uses an isolated copy of the Rust test executable. Opens no audio device or
network, never replaces a real dylib, and has an outer process watchdog.
"""
import argparse
import json
import os
import pathlib
import platform
import shutil
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=pathlib.Path)
    args = parser.parse_args()
    if platform.system() != 'Darwin':
        parser.error('Mac fixture only; does not certify Windows native stopping')
    build = subprocess.run(['cargo', 'test', '--locked', '--offline', '-p', 'tailsync-audio-worker', '--no-run', '--message-format=json'], cwd=ROOT, capture_output=True, text=True, check=True)
    artifacts = [json.loads(line) for line in build.stdout.splitlines()]
    executable = next(v['executable'] for v in artifacts if v.get('reason') == 'compiler-artifact' and v.get('executable') and v.get('profile', {}).get('test'))
    with tempfile.TemporaryDirectory(prefix='tailsync-diagnostics-stop-') as directory:
        directory = pathlib.Path(directory)
        target = directory / 'worker-tests'
        shutil.copy2(executable, target)
        subprocess.run(['clang', '-dynamiclib', str(ROOT / 'tools/audio-worker/tests/fake-native.c'), '-o', str(directory / 'libtailsync_audio.dylib')], check=True, timeout=30)
        environment = dict(os.environ, TAILSYNC_AUDIO_NATIVE_FIXTURE=str(directory / 'closed'))
        command = [str(target), 'diagnostics::tests::native_stop_precedes_blocked_diagnostic_drain', '--ignored', '--exact', '--nocapture']
        result = subprocess.run(command, env=environment, capture_output=True, text=True, timeout=5, check=True)
        proof = next(json.loads(line.removeprefix('STOP_PROOF ')) for line in result.stdout.splitlines() if line.startswith('STOP_PROOF '))
        proof.update(scope='production Rust native lifecycle with fake C adapter and blocked writer; no physical device', status='PASS', process_watchdog_ms=5000)
        if args.output:
            args.output.write_text(json.dumps(proof, indent=2) + '\n')
        print(json.dumps(proof, indent=2))


if __name__ == '__main__':
    main()
