import importlib.util
import pathlib
import unittest

SPEC = importlib.util.spec_from_file_location('summary', pathlib.Path(__file__).parents[1] / 'summarize-wasapi-experiment.py')
summary = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(summary)


def records():
    values = []
    for wake in summary.ORDER:
        iterations = 15000 if wake == 'poll' else 3000
        values.append(dict(schema=1, wake=wake, requested_seconds=30, profile=dict(version=1, mode='compatibility', network_wait_ms=30, jitter_capacity_frames=8, pcm_target_ms=20, max_callback_frames=3840), device_buffer_frames=1056, device_mix_rate=48000, device_default_period_100ns=100000, device_minimum_period_100ns=30000, wall_us=30000000, native_thread_wall_us=30010000, native_thread_cpu_us=60000, process_cpu_us=100000, io_iterations=iterations, event_signals=3000 if wake == 'event' else 0, event_timeouts=0, stop_us=5000, callbacks=3000, rendered_samples=2880000, underruns=0, device_empty=0, max_callback_samples=2112, max_callback_gap_us=12000, unsupported_callback_samples=0, callbacks_stopped=True, timeline=[dict(elapsed_ms=i * 1000, io_iterations=iterations * i // 30, callbacks=i * 100, rendered_samples=i * 96000, underruns=0, device_empty=0) for i in range(1, 30)]))
    return values


class EvidenceValidation(unittest.TestCase):
    def test_valid_and_underrun_decisions(self):
        data = records()
        self.assertEqual(summary.summarize(data)['decision'], 'RETAIN_ISOLATED_OUTPUT_PROTOTYPE')
        data[1]['device_empty'] = 1
        self.assertEqual(summary.summarize(data)['decision'], 'DO_NOT_ADVANCE')

    def test_incomplete_and_noncomparable_runs_are_not_results(self):
        for mutate in [lambda d: d.pop(), lambda d: d[1].update(device_buffer_frames=960), lambda d: d[1].update(native_thread_cpu_us=None), lambda d: d[1].update(event_signals=0), lambda d: d[2].update(timeline=[]), lambda d: d[1].update(wake='poll')]:
            data = records(); mutate(data)
            with self.assertRaises(ValueError): summary.summarize(data)

    def test_counter_rollback_and_small_benefit(self):
        data = records(); data[1]['timeline'][10]['callbacks'] = 0
        with self.assertRaises(ValueError): summary.summarize(data)
        data = records(); data[1]['io_iterations'] = 14000
        self.assertEqual(summary.summarize(data)['decision'], 'DO_NOT_ADVANCE')


if __name__ == '__main__': unittest.main()
