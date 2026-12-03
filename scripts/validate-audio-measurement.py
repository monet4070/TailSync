#!/usr/bin/env python3
"""Reproducible synthetic end-to-end CLI validation, never a hardware result."""
import argparse
import importlib.util
import json
import pathlib
import subprocess
import sys
import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('audio_measurement', ROOT / 'scripts/audio-measurement.py')
audio = importlib.util.module_from_spec(spec)
spec.loader.exec_module(audio)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--directory', type=pathlib.Path, required=True)
    args = parser.parse_args()
    directory = args.directory.resolve()
    directory.mkdir(parents=True, exist_ok=False)
    commands = []
    def run(arguments, expected_exit=0):
        command = [sys.executable, str(ROOT / 'scripts/audio-measurement.py'), *map(str, arguments)]
        result = subprocess.run(command, capture_output=True, text=True, timeout=60)
        commands.append(dict(command=command, exit=result.returncode, expected_exit=expected_exit,
                             stdout=result.stdout, stderr=result.stderr))
        if result.returncode != expected_exit:
            raise RuntimeError(f'Unexpected CLI result: {result.stderr} {result.stdout}')
    def metadata():
        return dict(schema=1, origin='synthetic', capture_chain_id='synthetic-two-channel-v1',
                    capture_device='generated samples; no physical device', reference_point='synthetic output stand-in',
                    wiring='common-index two-channel arrays in one WAV', clock_topology='single_device_shared_clock',
                    common_clock_confirmed=True, dsp_disabled_confirmed=True, sample_rate=48000,
                    channel_map=[1, 2], routing='same_output_split_to_two_inputs')
    def capture(signal_dir, name, delay, ppm=0, gap=None):
        rate, samples = audio.read_wav(signal_dir / 'known-signal.wav')
        source = samples[:, 0]
        t = np.arange(len(source) + rate, dtype=np.float64)
        reference = np.interp(t - rate * .2, np.arange(len(source)), source, left=0, right=0)
        target = np.interp(t * (1 - ppm / 1e6) - rate * (.2 + (delay + 1.25) / 1000),
                           np.arange(len(source)), source, left=0, right=0) * .65
        if gap:
            target[round(gap[0] * rate):round(gap[1] * rate)] = 0
        audio.write_wav(directory / name, rate, np.column_stack([reference, target]))
    run(['generate', '--directory', directory / 'cal-signal', '--duration', 30, '--count', 40])
    run(['generate', '--directory', directory / 'run-signal', '--duration', 50, '--count', 120, '--seed', 71])
    audio.write_json(directory / 'metadata.json', metadata())
    capture(directory / 'cal-signal', 'calibration.wav', 0)
    run(['calibrate', '--recording', directory / 'calibration.wav', '--signal', directory / 'cal-signal/signal.json',
         '--metadata', directory / 'metadata.json', '--output', directory / 'calibration.json', '--min-delay-ms', -20, '--max-delay-ms', 20])
    for name, gap in [('healthy', None), ('gap', (19., 19.4))]:
        capture(directory / 'run-signal', f'{name}.wav', 67.35, 100, gap)
        run(['analyze', '--recording', directory / f'{name}.wav', '--signal', directory / 'run-signal/signal.json',
             '--metadata', directory / 'metadata.json', '--calibration', directory / 'calibration.json', '--output', directory / f'{name}.json'])
    wrong = metadata()
    wrong.update(clock_topology='two_independent_usb_devices', common_clock_confirmed=False)
    audio.write_json(directory / 'wrong-clock.json', wrong)
    run(['calibrate', '--recording', directory / 'calibration.wav', '--signal', directory / 'cal-signal/signal.json',
         '--metadata', directory / 'wrong-clock.json', '--output', directory / 'rejected-clock.json'], expected_exit=2)
    cal = json.loads((directory / 'calibration.json').read_text())
    healthy = json.loads((directory / 'healthy.json').read_text())
    gap = json.loads((directory / 'gap.json').read_text())
    errors = []
    for pair in healthy['pairs']:
        if pair['valid']:
            t = pair['reference']['sample'] / 48000
            expected = (67.35 + 1.25 + .1 * t) / (1 - .0001) - 1.25
            errors.append(abs(pair['raw_delay_ms'] - cal['bias_ms'] - expected))
    assert cal['status'] == healthy['status'] == gap['status'] == 'SYNTHETIC_ONLY'
    assert max(errors) < .15, max(errors)
    assert healthy['valid_pairs'] == 120
    assert healthy['interruptions']['silence']['interval_count'] == 0
    assert abs(gap['interruptions']['silence']['longest_ms'] - 400) <= 40
    report = dict(schema=1, status='SYNTHETIC_VALIDATION_PASS', hardware_measured=False,
                  truth=dict(channel_bias_ms=1.25, path_delay_ms=67.35, varying_path_delay_ppm=100, gap_seconds=[19, 19.4]),
                  recovered_bias_ms=cal['bias_ms'], maximum_delay_error_ms=max(errors),
                  healthy_valid_pairs=healthy['valid_pairs'], gap_valid_pairs=gap['valid_pairs'],
                  detected_gap_ms=gap['interruptions']['silence']['longest_ms'],
                  formal_1000_events_met=False, independent_clock_negative_control_exit=2, commands=commands)
    audio.write_json(directory / 'validation.json', report)
    print(json.dumps({k: v for k, v in report.items() if k != 'commands'}, indent=2))


if __name__ == '__main__':
    main()
