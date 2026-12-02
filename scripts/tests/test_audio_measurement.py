import copy
import importlib.util
import json
import pathlib
import struct
import tempfile
import unittest

import numpy as np

ROOT = pathlib.Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('audio_measurement', ROOT / 'scripts/audio-measurement.py')
audio = importlib.util.module_from_spec(spec)
spec.loader.exec_module(audio)


def metadata(origin='synthetic'):
    return dict(schema=1, origin=origin, capture_chain_id='synthetic-common-adc-v1',
                capture_device='generated two-channel samples, no hardware',
                reference_point='synthetic analog-output stand-in', wiring='two arrays in one interleaved WAV',
                clock_topology='single_device_shared_clock', common_clock_confirmed=True,
                dsp_disabled_confirmed=True, sample_rate=48000, channel_map=[1, 2],
                routing='same_output_split_to_two_inputs')


def capture(source, rate, path, delay_ms, bias_ms=1.25, drift_ppm=0., gap=None, gain=.65):
    length = len(source) + rate
    t = np.arange(length, dtype=np.float64)
    ref = np.interp(t - rate * .2, np.arange(len(source)), source, left=0, right=0)
    coordinates = t * (1 - drift_ppm / 1e6) - rate * (.2 + (delay_ms + bias_ms) / 1000)
    target = np.interp(coordinates, np.arange(len(source)), source, left=0, right=0) * gain
    if gap:
        target[round(gap[0] * rate):round(gap[1] * rate)] = 0
    audio.write_wav(path, rate, np.column_stack([ref, target]))


class MeasurementTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory()
        cls.root = pathlib.Path(cls.directory.name)
        cls.signal_dir = cls.root / 'signal'
        audio.generate(cls.signal_dir, duration=42, count=100, seed=17)
        cls.manifest = cls.signal_dir / 'signal.json'
        cls.rate, source = audio.read_wav(cls.signal_dir / 'known-signal.wav')
        cls.source = source[:, 0]
        cls.cal_file = cls.root / 'calibration.wav'
        capture(cls.source, cls.rate, cls.cal_file, 0)
        cls.cal_data = audio.paired_matches(cls.cal_file, cls.manifest, minimum_delay_ms=-20, maximum_delay_ms=20)
        cls.calibration = audio.calibration_result(cls.cal_data, metadata())

    @classmethod
    def tearDownClass(cls):
        cls.directory.cleanup()

    def test_calibration_recovers_fractional_channel_bias_without_hardware_claim(self):
        self.assertEqual(self.calibration['status'], 'SYNTHETIC_ONLY')
        self.assertGreaterEqual(self.calibration['valid_pairs'], 99)
        self.assertAlmostEqual(self.calibration['bias_ms'], 1.25, delta=.04)
        self.assertLess(self.calibration['uncertainty_budget_ms'], .1)

    def test_output_difference_and_drift_use_same_capture_clock(self):
        path = self.root / 'drift.wav'
        capture(self.source, self.rate, path, 67.35, drift_ppm=100)
        data = audio.paired_matches(path, self.manifest)
        result = audio.measurement_result(data, metadata(), self.calibration)
        self.assertEqual(result['status'], 'SYNTHETIC_ONLY', result['issues'])
        self.assertEqual(result['valid_pairs'], 100)
        for pair in result['pairs']:
            expected = (67.35 + 1.25 + pair['reference']['sample'] / self.rate * .1) / (1 - .0001) - 1.25
            self.assertAlmostEqual(pair['raw_delay_ms'] - self.calibration['bias_ms'], expected, delta=.12)
        self.assertEqual(result['interruptions']['silence']['interval_count'], 0)
        self.assertFalse(result['formal_1000_event_sample_target_met'])

    def test_silence_and_missing_markers_are_reported_separately(self):
        path = self.root / 'gap.wav'
        capture(self.source, self.rate, path, 80, gap=(12, 12.4), gain=.2)
        result = audio.measurement_result(audio.paired_matches(path, self.manifest), metadata(), self.calibration)
        self.assertLess(result['valid_pairs'], 100)
        self.assertGreaterEqual(result['interruptions']['silence']['interval_count'], 1)
        self.assertAlmostEqual(result['interruptions']['silence']['longest_ms'], 400, delta=40)
        self.assertIn('fewer_than_100_valid_delay_events', result['issues'])

    def test_separate_clock_claim_and_changed_chain_are_rejected(self):
        separate = metadata()
        separate['clock_topology'] = 'two_independent_usb_devices'
        self.assertIn('common_capture_clock_unconfirmed', audio.calibration_result(self.cal_data, separate)['issues'])
        changed = metadata()
        changed['capture_chain_id'] = 'another chain'
        result = audio.measurement_result(self.cal_data, changed, self.calibration)
        self.assertIn('calibration_capture_chain_id_mismatch', result['issues'])

    def test_ambiguous_periodic_or_replayed_markers_are_rejected(self):
        rate = 48000
        template = np.sin(np.arange(1920) * 2 * np.pi * 1000 / rate)
        periodic = np.sin(np.arange(15000) * 2 * np.pi * 1000 / rate)
        self.assertEqual(audio.match(periodic, template)['reason'], 'ambiguous_peak')
        rng = np.random.default_rng(4)
        template = rng.standard_normal(1920) * np.hanning(1920)
        repeated = np.zeros(15000)
        repeated[2000:3920] = template
        repeated[9000:10920] = template
        self.assertEqual(audio.match(repeated, template)['reason'], 'ambiguous_peak')
        self.assertEqual(audio.match(np.zeros(15000), template)['reason'], 'low_correlation')

    def test_unstable_calibration_and_clipping_cannot_be_used(self):
        path = self.root / 'bad-cal.wav'
        capture(self.source, self.rate, path, 0, drift_ppm=100)
        result = audio.calibration_result(audio.paired_matches(path, self.manifest, maximum_delay_ms=20), metadata())
        self.assertIn('calibration_drift_inconsistent_with_fixed_channel_bias', result['issues'])
        data = copy.copy(self.cal_data)
        data['clip_ratio'] = .01
        self.assertIn('recording_clipped', audio.calibration_result(data, metadata())['issues'])

    def test_wav_truncation_float_and_pcm24_are_explicit(self):
        broken = self.root / 'truncated.wav'
        broken.write_bytes(self.cal_file.read_bytes()[:-101])
        with self.assertRaisesRegex(ValueError, 'truncated'):
            audio.read_wav(broken)
        for bits, tag, payload in [(24, 1, b'\x00\x00\x80\xff\xff\x7f'),
                                   (32, 3, struct.pack('<ff', -.5, .25))]:
            path = self.root / f'format-{tag}-{bits}.wav'
            fmt = struct.pack('<HHIIHH', tag, 2, 48000, 48000 * bits // 4, bits // 4, bits)
            chunks = b'fmt ' + struct.pack('<I', 16) + fmt + b'data' + struct.pack('<I', len(payload)) + payload
            path.write_bytes(b'RIFF' + struct.pack('<I', len(chunks) + 4) + b'WAVE' + chunks)
            rate, data = audio.read_wav(path)
            self.assertEqual(rate, 48000)
            self.assertEqual(data.shape, (1, 2))
            self.assertAlmostEqual(float(data[0, 0]), -1 if bits == 24 else -.5, places=6)

    def test_distinct_channel_requirement_and_source_fingerprint(self):
        with self.assertRaisesRegex(ValueError, 'distinct'):
            audio.paired_matches(self.cal_file, self.manifest, 1, 1)
        manifest = json.loads(self.manifest.read_text())
        manifest['wav_sha256'] = 'wrong'
        changed = self.signal_dir / 'wrong-manifest.json'
        changed.write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, 'fingerprint'):
            audio.paired_matches(self.cal_file, changed)


if __name__ == '__main__':
    unittest.main()
