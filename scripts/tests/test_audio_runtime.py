import copy
import importlib.util
import json
import pathlib
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('audio_runtime', ROOT / 'scripts/analyze-audio-runtime.py')
audio = importlib.util.module_from_spec(spec)
spec.loader.exec_module(audio)


def records(rate=48000, channels=2):
    stats = dict(lost=0, late=0, late_arrivals=0, scheduler_skipped=0, plc_frames=0,
                 scheduler_plc_frames=0, decoder_resets=0, resyncs=0, startup_discarded_packets=0)
    rows = [dict(event='start', schema=2, origin='live', us=100000, role='receive',
                 pcm_rate=rate, channels=channels, detail=True, tick_interval_us=5000)]
    for us in (100000, 105000, 110000):
        rows.append(dict(event='tick', us=us, gap_us=5000, max_tick_gap_us=5000,
                         pcm_samples=rate * channels // 50, stats=stats.copy(),
                         thread_cpu_us=None, native_underruns=0, native_overflow=0))
    rows[-1]['stats'].update(lost=2, late=9, late_arrivals=1, scheduler_skipped=8, plc_frames=2)
    rows[-1]['native_underruns'] = 3
    rows.append(dict(event='diagnostics_end', us=110000, reason='stop', native_stopped=True,
                     written=4, attempted=4, dropped=0, limited=False))
    return rows


class AudioRuntimeTests(unittest.TestCase):
    def test_nonzero_origin_and_mono_44100_units(self):
        result = audio.analyse(records(44100, 1))
        self.assertTrue(result['coverage']['sufficient'])
        self.assertEqual(result['seconds'], .01)
        self.assertEqual(result['pcm_ms']['max'], 20)
        self.assertEqual(result['anomalies']['late_arrival_packets'], 1)
        self.assertEqual(result['anomalies']['scheduler_skipped_frames'], 8)
        self.assertEqual(result['anomalies']['deadline_missing_frames'], 2)
        self.assertEqual(result['anomalies']['native_underrun_callbacks'], 3)
        self.assertIsNone(result['media_thread_cpu_single_core_percent'])

    def test_playback_pcm_rate_is_independent_of_device_rate(self):
        rows = records()
        rows[0]['native_rate'] = 44100
        self.assertEqual(audio.analyse(rows)['pcm_ms']['max'], 20)

    def test_missing_end_drops_and_missing_counter_cannot_pass(self):
        for modify, reason in [
            (lambda r: r.pop(), 'missing_or_nonterminal_end'),
            (lambda r: r[-1].update(dropped=2, attempted=6), 'records_dropped'),
            (lambda r: r[2]['stats'].pop('late_arrivals'), 'anomaly_counter_coverage_unavailable'),
            (lambda r: r[-1].update(limited=True), 'recording_limit_reached'),
            (lambda r: r[-1].update(native_stopped=False), 'native_stop_unconfirmed'),
        ]:
            rows = records()
            modify(rows)
            result = audio.analyse(rows)
            self.assertFalse(result['coverage']['sufficient'])
            self.assertIn(reason, result['coverage']['issues'])

    def test_clipped_window_retains_file_coverage_and_counter_baseline(self):
        rows = records()
        result = audio.analyse(rows, seconds=.005)
        self.assertEqual(result['anomalies']['deadline_missing_frames'], 0)
        self.assertEqual(result['window']['effective_counters']['seconds'], .005)
        rows[-1]['dropped'] = 1
        self.assertIn('records_dropped', audio.analyse(rows, seconds=.005)['coverage']['issues'])
        self.assertIn('requested_window_not_covered', audio.analyse(records(), seconds=1)['coverage']['issues'])

    def test_truncated_line_and_gzip_are_explicitly_insufficient(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / 'fixture.jsonl'
            path.write_text(''.join(json.dumps(v) + '\n' for v in records()) + '{"event":')
            rows, issues = audio.read(path)
            self.assertIn('invalid_record_line:6', issues)
            self.assertFalse(audio.analyse(rows, issues)['coverage']['sufficient'])
            path = pathlib.Path(directory) / 'fixture.jsonl.gz'
            path.write_bytes(b'\x1f\x8b\x08')
            self.assertTrue(audio.read(path)[1])

    def test_legacy_late_and_cpu_zero_do_not_become_valid_measurements(self):
        rows = records()
        rows[0].pop('schema')
        rows[0].pop('pcm_rate')
        rows[0].pop('channels')
        for row in rows[1:4]:
            row['stats'].pop('late_arrivals')
            row['thread_cpu_us'] = 0
        result = audio.analyse(rows)
        self.assertIsNone(result['anomalies']['late_arrival_packets'])
        self.assertIsNone(result['pcm_ms'])
        self.assertIsNone(result['media_thread_cpu_single_core_percent'])
        self.assertIn('unknown_pcm_units', result['coverage']['issues'])
        self.assertEqual(audio.analyse(rows, rate=48000, channels=2)['pcm_ms']['max'], 20)

    def test_counter_reset_and_thread_migration_invalidate_deltas(self):
        rows = records()
        rows[1]['stats']['lost'] = 5
        for row, cpu, tid in zip(rows[1:4], [100, 200, 300], [1, 2, 2]):
            row.update(thread_cpu_us=cpu, thread_id=tid)
        result = audio.analyse(rows)
        self.assertIsNone(result['anomalies']['deadline_missing_frames'])
        self.assertEqual(result['cpu_valid_intervals'], 1)

    def test_production_fault_fixture(self):
        path = ROOT / 'docs/audio/evidence/batch-a/fault-fixture.jsonl'
        rows, issues = audio.read(path)
        result = audio.analyse(rows, issues)
        self.assertTrue(result['coverage']['sufficient'], result['coverage'])
        for key, value in [('deadline_missing_frames', 2), ('late_arrival_packets', 1),
                           ('scheduler_skipped_frames', 7), ('native_underrun_callbacks', 1)]:
            self.assertEqual(result['anomalies'][key], value)


if __name__ == '__main__':
    unittest.main()
