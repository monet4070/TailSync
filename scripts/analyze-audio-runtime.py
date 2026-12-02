#!/usr/bin/env python3
"""Summarize bounded metadata JSONL(.gz); never opens audio or network.

All counters use the declared effective tick interval. Missing/truncated records
make evidence insufficient. Queue bytes, PCM time and network waiting are never
summed into an acoustic latency. --seconds clips from first media event (or the
start record in summary mode), preserving the original file coverage checks.
"""
import argparse
import gzip
import json
import math
import pathlib


def read(path):
    path = pathlib.Path(path)
    issues = []
    try:
        contents = gzip.decompress(path.read_bytes()).decode() if path.suffix == '.gz' else path.read_text()
    except (OSError, EOFError, UnicodeError) as error:
        return [], [f'unreadable_or_truncated_file:{type(error).__name__}']
    rows = []
    for index, line in enumerate(contents.splitlines(), 1):
        try:
            value = json.loads(line)
            if not isinstance(value, dict) or not isinstance(value.get('event'), str):
                raise ValueError('record must have an event')
            rows.append(value)
        except (ValueError, TypeError):
            issues.append(f'invalid_record_line:{index}')
    if contents and not contents.endswith('\n'):
        issues.append('unterminated_final_line')
    return rows, issues


def distribution(values):
    values = sorted(v for v in values if isinstance(v, (int, float)) and math.isfinite(v))
    if not values:
        return None
    return {**{p: values[int((len(values) - 1) * q)] for p, q in [('p50', .5), ('p95', .95), ('p99', .99)]}, 'max': values[-1]}


def delta(ticks, key, nested=False):
    if len(ticks) < 2:
        return None
    values = [(t.get('stats') or {}).get(key) if nested else t.get(key) for t in ticks]
    if any(not isinstance(v, (int, float)) for v in values):
        return None
    if any(b < a for a, b in zip(values, values[1:])):
        return None
    return values[-1] - values[0]


def analyse(rows, parse_issues=(), seconds=None, rate=None, channels=None):
    starts = [v for v in rows if v['event'] == 'start']
    ends = [v for v in rows if v['event'] == 'diagnostics_end']
    start = starts[0] if starts else {}
    end = ends[-1] if ends else {}
    issues = list(parse_issues)
    if len(starts) != 1:
        issues.append('missing_or_multiple_start')
    if len(ends) != 1 or not rows or rows[-1]['event'] != 'diagnostics_end':
        issues.append('missing_or_nonterminal_end')
    if start.get('schema') != 2:
        issues.append('legacy_or_unknown_schema')
    if end.get('dropped', 0):
        issues.append('records_dropped')
    if end.get('limited'):
        issues.append('recording_limit_reached')
    if end.get('native_stopped') is not True:
        issues.append('native_stop_unconfirmed')
    if end.get('reason') in ('', None, 'recorder_dropped'):
        issues.append('missing_session_end_reason')
    data_rows = [v for v in rows if v['event'] != 'diagnostics_end']
    if end.get('written') != len(data_rows) or end.get('attempted') != end.get('written', 0) + end.get('dropped', 0):
        issues.append('record_count_mismatch')
    times = [v['us'] for v in rows if isinstance(v.get('us'), (int, float))]
    if any(b < a for a, b in zip(times, times[1:])):
        issues.append('nonmonotonic_record_time')
    file_start = start.get('us', min(times, default=0))
    file_end = end.get('us', max(times, default=file_start))
    begin, finish = file_start, file_end
    if seconds is not None:
        begin = next((v['us'] for v in rows if v['event'] in ('rx', 'tx')), file_start)
        finish = begin + seconds * 1e6
        if finish > file_end:
            issues.append('requested_window_not_covered')
    selected = [v for v in data_rows if begin <= v.get('us', -1) <= finish]
    ticks = [v for v in selected if v['event'] == 'tick']
    if len(ticks) < 2:
        issues.append('insufficient_tick_coverage')
    else:
        interval = start.get('tick_interval_us', 0)
        if ticks[0]['us'] - begin > interval + 5000 or min(finish, file_end) - ticks[-1]['us'] > interval + 5000:
            issues.append('window_edges_not_sampled')
        if any(b['us'] - a['us'] > interval + b.get('max_tick_gap_us', b.get('gap_us', 0)) + 5000 for a, b in zip(ticks, ticks[1:])):
            issues.append('unexplained_tick_coverage_gap')
    pcm = []
    for tick in ticks:
        pcm_rate = rate or tick.get('pcm_rate') or start.get('pcm_rate')
        count = channels or tick.get('channels') or start.get('channels')
        if not pcm_rate or not count or pcm_rate <= 0 or count <= 0:
            issues.append('unknown_pcm_units')
            continue
        pcm.append(tick['pcm_samples'] * 1000 / (pcm_rate * count))
    effective = {'start_us': ticks[0]['us'], 'end_us': ticks[-1]['us']} if ticks else None
    if effective:
        effective['seconds'] = max(0, effective['end_us'] - effective['start_us']) / 1e6
    # Semantic split: legacy `late` includes scheduler skips and is deliberately
    # never interpreted as network late arrivals.
    counters = {name: delta(ticks, key, True) for name, key in [
        ('deadline_missing_frames', 'lost'), ('late_arrival_packets', 'late_arrivals'),
        ('scheduler_skipped_frames', 'scheduler_skipped'), ('plc_frames', 'plc_frames'),
        ('scheduler_plc_frames', 'scheduler_plc_frames'), ('decoder_resets', 'decoder_resets'),
        ('buffer_resyncs', 'resyncs'), ('startup_discarded_packets', 'startup_discarded_packets')]}
    counters['native_underrun_callbacks'] = delta(ticks, 'native_underruns')
    counters['native_overflow_callbacks'] = delta(ticks, 'native_overflow')
    counter_issues = [name for name, value in counters.items() if value is None]
    required = ['native_overflow_callbacks']
    if start.get('role') == 'receive':
        required += [k for k in counters if k != 'native_overflow_callbacks']
    if start.get('schema') == 2 and any(counters[k] is None for k in required):
        issues.append('anomaly_counter_coverage_unavailable')
    tx = [v for v in selected if v['event'] == 'tx']
    rx = [v for v in selected if v['event'] == 'rx']
    play = [v for v in selected if v['event'] == 'play']
    last = ticks[-1] if ticks else {}
    gaps = lambda records: [(b['us'] - a['us']) / 1000 for a, b in zip(records, records[1:])]
    cpu_pairs = [(a, b) for a, b in zip(ticks, ticks[1:]) if a.get('thread_id') is not None and a.get('thread_id') == b.get('thread_id') and a.get('thread_cpu_us') is not None and b.get('thread_cpu_us') is not None and b['thread_cpu_us'] >= a['thread_cpu_us'] and b['us'] > a['us']]
    issues = list(dict.fromkeys(issues))
    return {
        'start': start or None, 'seconds': max(0, min(finish, file_end) - begin) / 1e6,
        'events': len(selected), 'window': {'requested_start_us': begin, 'requested_end_us': finish, 'effective_counters': effective},
        'coverage': {'sufficient': not issues, 'issues': issues, 'unavailable_counters': counter_issues,
                     'packet_detail_available': start.get('detail') is True, 'dropped': end.get('dropped'),
                     'interpretation': 'Metadata coverage only; does not establish acoustic continuity or root cause.'},
        'anomalies': counters, 'last_stats': last.get('stats'),
        'native': {k: last.get(k) for k in ['native_underruns', 'native_overflow', 'device_empty', 'device_buffer_frames', 'device_padding_frames', 'max_callback_gap_us', 'max_callback_samples', 'capture_discontinuities', 'synthetic_silence_samples']},
        'tick_gap_ms': distribution([v['gap_us'] / 1000 for v in ticks]), 'pcm_ms': distribution(pcm),
        'max_tick_gap_ms': distribution([v['max_tick_gap_us'] / 1000 for v in ticks if 'max_tick_gap_us' in v]),
        'media_thread_cpu_single_core_percent': None if start.get('origin') != 'live' else distribution([100 * (b['thread_cpu_us'] - a['thread_cpu_us']) / (b['us'] - a['us']) for a, b in cpu_pairs]),
        'cpu_valid_intervals': len(cpu_pairs), 'tx_gap_ms': distribution(gaps(tx)), 'rx_gap_ms': distribution(gaps(rx)),
        'send_buffer_space_bytes': distribution([v['transport']['send_buffer_space_bytes'] for v in ticks if 'send_buffer_space_bytes' in v.get('transport', {})]),
        'missing_plays': [v for v in play if v.get('seq') is None][:50],
        'all_missing_plays': sum(v.get('seq') is None for v in play),
        'skipped_plays': [v for v in play if v.get('skipped', 0)][:50], 'diagnostics_end': end or None,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('files', nargs='+')
    parser.add_argument('--seconds', type=float)
    parser.add_argument('--pcm-rate', type=float, help='Explicit legacy PCM ring sample rate; device rate alone is insufficient')
    parser.add_argument('--channels', type=int)
    parser.add_argument('--require-complete', action='store_true', help='Exit 2 when any file has insufficient coverage')
    args = parser.parse_args()
    for key in ('seconds', 'pcm_rate', 'channels'):
        value = getattr(args, key)
        if value is not None and (not math.isfinite(value) or value <= 0):
            parser.error(f'--{key.replace("_", "-")} must be positive and finite')
    loaded = [read(p) for p in args.files]
    output = {p: analyse(rows, issues, args.seconds, args.pcm_rate, args.channels) for p, (rows, issues) in zip(args.files, loaded)}
    # Pair only one sender and one receiver with detailed complete logs. Sequence
    # numbers alone do not identify a session: caller must supply the matching pair.
    if len(loaded) == 2 and all(v['coverage']['sufficient'] and v['coverage']['packet_detail_available'] for v in output.values()):
        by_role = {v['start']['role']: [r for r in rows if v['window']['requested_start_us'] <= r.get('us', -1) <= v['window']['requested_end_us']] for v, (rows, _) in zip(output.values(), loaded)}
        if set(by_role) == {'send', 'receive'}:
            tx = {v['seq']: v for v in by_role['send'] if v['event'] == 'tx'}
            rx = {v['seq']: v for v in by_role['receive'] if v['event'] == 'rx' and v.get('accepted')}
            differences = [rx[seq]['us'] - value['us'] for seq, value in tx.items() if seq in rx]
            if differences:
                offset = min(differences)
                output['relative_delivery_variation_ms'] = {'note': 'Caller-supplied matching session; minimum removes clock offset, includes clock drift and scheduling. Not one-way/acoustic latency.', 'matches': len(differences), **distribution([(d - offset) / 1000 for d in differences])}
    print(json.dumps(output, indent=2))
    return 2 if args.require_complete and any(not v['coverage']['sufficient'] for v in output.values() if 'coverage' in v) else 0


if __name__ == '__main__':
    raise SystemExit(main())
