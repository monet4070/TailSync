#!/usr/bin/env python3
"""Summarize reproducible offline closed-loop runs without acoustic claims."""
import argparse
import hashlib
import json
import pathlib


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--input', action='append', type=pathlib.Path, required=True)
    p.add_argument('--output', type=pathlib.Path, required=True)
    p.add_argument('--cases-output', type=pathlib.Path, required=True)
    a = p.parse_args()
    cases, sources = [], []
    for path in a.input:
        data = json.loads(path.read_text())
        if data.get('kind') != 'offline_closed_loop_not_acoustic_measurement':
            raise ValueError('wrong experiment kind')
        sources.append(dict(path=str(path), sha256=hashlib.sha256(path.read_bytes()).hexdigest(), cases=len(data['cases']), assumptions=data['assumptions']))
        for row in data['cases']:
            row = row.copy()
            trace = row.pop('traces')
            row['first_underrun_observed_second'] = next((v['second'] for v in trace if v['native_underruns']), None)
            cases.append(row)
    table = []
    for scenario in ['tail40', 'tail70', 'loss1', 'stall35']:
        for wait in [20, 30, 40, 60, 80]:
            r = next(v for v in cases if v['config']['label'] == 'independent_wait_capacity' and v['config']['scenario'] == scenario and v['config']['wait_ms'] == wait and v['config']['jitter_capacity_frames'] == 16)
            table.append(dict(scenario=scenario, wait_ms=wait, capacity_frames=16, deadline_missing=r['jitter']['lost'], scheduler_skipped=r['jitter']['scheduler_skipped'], native_underruns=r['counters']['steady_underrun_callbacks']))
    failures = [dict(config=r['config'], native_underruns=r['counters']['steady_underrun_callbacks'], first_underrun_second=r['first_underrun_observed_second']) for r in cases if r['config']['scenario'] == 'clean' and not r['healthy_clean_in_declared_window']]
    result = dict(schema=1, scope='offline model only; no acoustic or device support acceptance', cases=len(cases), sources=sources,
                  pcm_capacity_violations=sum(v['counters']['pcm_capacity_violations'] for v in cases),
                  sinc_bound_violations=sum(v['counters']['decoder_bound_violations'] for v in cases),
                  stale_device_pcm_frames=sum(v['counters']['stale_device_pcm_frames'] for v in cases),
                  independent_wait_capacity_table=table, clean_failures=failures,
                  long_clock_runs=[dict(config=r['config'], steady_underruns=r['counters']['steady_underrun_callbacks'], slope_ms_per_second=r['pcm_tail_slope_ms_per_second'], pcm_peak_frames=r['counters']['max_pcm_frames']) for r in cases if r['config']['label'] == 'long_clock_candidate'])
    a.cases_output.write_text(json.dumps(dict(schema=1, sources=sources, cases=cases), indent=2) + '\n')
    a.output.write_text(json.dumps(result, indent=2) + '\n')
    print(json.dumps({k: result[k] for k in ['cases', 'pcm_capacity_violations', 'sinc_bound_violations', 'stale_device_pcm_frames']}))


if __name__ == '__main__':
    main()
