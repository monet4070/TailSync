#!/usr/bin/env python3
"""Validate and summarize the preregistered output-only Y1 experiment.

Per-run CPU and loop rates remain observations, never acoustic acceptance or
independent per-callback statistical samples. Device/cadence changes invalidate
comparisons, and missing runs cannot produce a positive decision.
"""
import argparse
import json
import pathlib
import statistics

ORDER = ('poll', 'event', 'event', 'poll', 'poll', 'event')
ENGINE = ('device_buffer_frames', 'device_mix_rate', 'device_default_period_100ns', 'device_minimum_period_100ns')


def summarize(records):
    if len(records) != len(ORDER):
        raise ValueError('all six preregistered runs are required')
    engine = None
    rows, reasons = [], []
    for index, (record, expected) in enumerate(zip(records, ORDER), 1):
        if record.get('schema') != 1 or record.get('wake') != expected or record.get('requested_seconds') != 30:
            raise ValueError('unexpected schema, run order or duration')
        profile = record.get('profile', {})
        if profile != dict(version=1, mode='compatibility', network_wait_ms=30, jitter_capacity_frames=8, pcm_target_ms=20, max_callback_frames=3840):
            raise ValueError('comparison profile changed')
        current = tuple(record.get(k) for k in ENGINE)
        if not all(type(v) is int and v > 0 for v in current) or (engine is not None and current != engine):
            raise ValueError('engine format, buffer or period changed; comparison invalid')
        engine = current
        names = ('wall_us', 'native_thread_wall_us', 'native_thread_cpu_us', 'process_cpu_us', 'io_iterations', 'event_signals', 'event_timeouts', 'stop_us', 'callbacks', 'rendered_samples', 'underruns', 'device_empty', 'max_callback_samples', 'max_callback_gap_us', 'unsupported_callback_samples')
        if any(type(record.get(k)) is not int or record[k] < 0 for k in names):
            raise ValueError('missing or invalid measured counters; unknown CPU is not zero')
        wall = record['wall_us'] / 1e6
        if not 29.9 <= wall <= 35 or record['native_thread_wall_us'] <= 0:
            raise ValueError('measured interval is incomplete')
        if not record.get('callbacks_stopped') or record['rendered_samples'] < 30 * 96000 * .95:
            raise ValueError('output/stop coverage is incomplete')
        timeline = record.get('timeline', [])
        if len(timeline) < 25 or timeline[0]['elapsed_ms'] > 1600 or timeline[-1]['elapsed_ms'] < 28000:
            raise ValueError('per-second timeline coverage is incomplete')
        for a, b in zip(timeline, timeline[1:]):
            if b['elapsed_ms'] <= a['elapsed_ms'] or b['elapsed_ms'] - a['elapsed_ms'] > 1800 or any(b[k] < a[k] for k in ('io_iterations', 'callbacks', 'rendered_samples', 'underruns', 'device_empty')):
                raise ValueError('timeline gap or counter rollback')
        if record['underruns'] or record['device_empty'] or record['unsupported_callback_samples'] or record['event_timeouts'] or record['stop_us'] > 250000 or record['max_callback_gap_us'] > 50000:
            reasons.append(f'run {index}: native continuity, wait or stop budget failed')
        if expected == 'event' and record['event_signals'] <= 0:
            raise ValueError('event build did not observe actual audio event signals')
        if expected == 'poll' and record['event_signals'] != 0:
            raise ValueError('poll baseline unexpectedly observed event signals')
        rows.append(dict(run=index, wake=expected, wall_seconds=wall,
                         io_iterations_per_second=record['io_iterations'] / wall,
                         audio_signals_per_second=record['event_signals'] / wall,
                         native_single_core_cpu_percent=100 * record['native_thread_cpu_us'] / record['native_thread_wall_us'],
                         worker_single_core_cpu_percent=100 * record['process_cpu_us'] / record['wall_us'],
                         stop_ms=record['stop_us'] / 1000, max_callback_gap_ms=record['max_callback_gap_us'] / 1000,
                         callbacks=record['callbacks'], rendered_samples=record['rendered_samples'],
                         underruns=record['underruns'], device_empty=record['device_empty']))
    groups = {}
    for wake in ('poll', 'event'):
        subset = [r for r in rows if r['wake'] == wake]
        groups[wake] = {key: dict(mean=statistics.mean(r[key] for r in subset), min=min(r[key] for r in subset), max=max(r[key] for r in subset))
                        for key in ('io_iterations_per_second', 'native_single_core_cpu_percent', 'worker_single_core_cpu_percent', 'stop_ms', 'max_callback_gap_ms')}
    reductions = []
    cpu_deltas = []
    for i, j in ((0, 1), (3, 2), (4, 5)):
        poll, event = rows[i], rows[j]
        reductions.append(100 * (1 - event['io_iterations_per_second'] / poll['io_iterations_per_second']))
        cpu_deltas.append(event['native_single_core_cpu_percent'] - poll['native_single_core_cpu_percent'])
    if min(reductions) < 50:
        reasons.append('native I/O loop reduction below 50% in a paired repetition')
    if max(cpu_deltas) > .5:
        reasons.append('native CPU increase above 0.5 percentage point in a paired repetition')
    return dict(status='VALID_COMPARISON', scope='silent output only; not production audio performance',
                engine=dict(zip(ENGINE, engine)), runs=rows, by_wake=groups,
                paired_loop_reduction_percent=reductions,
                paired_native_cpu_delta_percentage_points=cpu_deltas,
                decision='RETAIN_ISOLATED_OUTPUT_PROTOTYPE' if not reasons else 'DO_NOT_ADVANCE', reasons=reasons,
                diagnostic_limits=dict(paired_loop_reduction_min_percent=50, paired_native_cpu_increase_max_percentage_points=.5, stop_max_ms=250, callback_gap_max_ms=50,
                                       purpose='analysis guards for prototype triage; not preregistered product acceptance thresholds'),
                default_changed=False,
                not_accepted=['loopback capture', 'music/codec/network load', 'acoustic latency/listening', 'physical device lifecycle', 'long soak'],
                note='I/O loop iterations and actual event signals are counted; these are not OS context-switch or power measurements. CPU uses cumulative GetThreadTimes/GetProcessTimes; native thread includes initialization/teardown, worker interval excludes them. Coarse CPU timing and three repetitions cannot establish CPU or power savings.')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=pathlib.Path)
    parser.add_argument('--output', required=True, type=pathlib.Path)
    args = parser.parse_args()
    records = [json.loads((args.directory / f'trial-{i}-{wake}.out').read_text(encoding='utf-8-sig')) for i, wake in enumerate(ORDER, 1)]
    result = summarize(records)
    args.output.write_text(json.dumps(result, indent=2, allow_nan=False) + '\n')
    print(json.dumps(dict(status=result['status'], decision=result['decision'], reasons=result['reasons'])))


if __name__ == '__main__':
    main()
