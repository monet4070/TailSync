#!/usr/bin/env python3
"""Real host/worker/Noise/Iroh flow with synthetic native PCM, no audio device.

Private ephemeral identities and detailed events stay in the specified artifact
folder. The summary contains no keys, addresses, music or user data.
"""
import argparse
import json
import os
import pathlib
import queue
import shutil
import subprocess
import threading
import time


def run_case(probe, worker, adapter, directory, mode, old_peer=False, callback=None, volume=0., expected_error=None, old_worker=None, bad_adapter=None, incidents=False, capture_gap=False):
    directory.mkdir(parents=True, exist_ok=False)
    events, processes, files, statuses = queue.Queue(), {}, [], {}
    history = []
    def reader(role, process):
        for line in process.stdout:
            try:
                value = json.loads(line)
            except ValueError:
                value = dict(event='invalid_line', line=line.rstrip())
            events.put((role, value))
        events.put((role, dict(event='process_exit', code=process.wait())))
    def wait(predicate, timeout=55):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                role, event = events.get(timeout=min(1, max(.01, deadline - time.monotonic())))
            except queue.Empty:
                continue
            history.append(dict(role=role, **event))
            if event.get('event') == 'status':
                statuses[role] = event['audio']
            if event.get('event') == 'process_exit':
                raise RuntimeError(f'{role} exited before outcome: {event}')
            if predicate(role, event):
                return role, event
        raise TimeoutError(f'{mode} no outcome: {statuses}')
    def send(role, value):
        processes[role].stdin.write(json.dumps(value) + '\n')
        processes[role].stdin.flush()
    def check_reports(expect_failure):
        wait(lambda r,e:e.get('event')=='status' and all(statuses.get(x,{}).get('phase')=='idle' for x in processes))
        exported={}
        for role in processes:
            send(role,dict(command='reports'))
            _,event=wait(lambda r,e:r==role and e.get('event')=='reports')
            assert event['result']['reports'],event
            report_id=event['result']['reports'][0]['report_id']
            send(role,dict(command='export_report',report_id=report_id))
            _,event=wait(lambda r,e:r==role and e.get('event')=='report_export')
            markdown=event['result']['markdown']
            payload=json.loads(markdown.split('```json\n',1)[1].split('\n```',1)[0])
            assert payload['ended_ms'] is not None,payload
            assert payload['build_id'].startswith('audio-')
            if expect_failure:assert payload['first_cause'] is not None,payload
            else:assert payload['first_cause'] is None,payload
            for forbidden in ['127.0.0.1',str(directory),'PRIVATE KEY','TAILSYNC_API_TOKEN','public_key']:
                assert forbidden not in markdown,forbidden
            (directory/(role+'-issue-report.md')).write_text(markdown)
            exported[role]=payload
        assert exported['sender']['correlation_id']==exported['receiver']['correlation_id']
        send('sender',dict(command='start_again'))
        wait(lambda r,e:r=='receiver' and e.get('audio',{}).get('phase')=='awaiting_acceptance')
        send('sender',dict(command='export_report',report_id=exported['sender']['report_id']))
        _,again=wait(lambda r,e:r=='sender' and e.get('event')=='report_export')
        restored=json.loads(again['result']['markdown'].split('```json\n',1)[1].split('\n```',1)[0])
        assert restored['first_cause']==exported['sender']['first_cause']
        assert restored['ended_ms']==exported['sender']['ended_ms']
        send('receiver',dict(command='stop'))
        return dict(incident_export_both_sides=True,correlation_matches=True,first_cause_preserved=expect_failure,previous_report_survives_reconnect=True)
    try:
        for role, option in [('receiver', 'receive'), ('sender', 'send')]:
            folder = directory / role
            folder.mkdir()
            for original, name in [(probe, probe.name), (old_worker if role == 'receiver' and old_worker else worker, 'tailsync-audio-worker'), (bad_adapter if role == 'receiver' and bad_adapter else adapter, 'libtailsync_audio.dylib')]:
                shutil.copy2(original, folder / name)
            env = dict(os.environ, TAILSYNC_AUDIO_TEST_MODE=mode, TAILSYNC_AUDIO_TEST_LOOPBACK='1', TAILSYNC_AUDIO_TEST_REPORT_DIR=str(folder / 'reports'), TAILSYNC_AUDIO_FAKE_RENDER_LOG=str(folder / 'render.jsonl'))
            if role == 'receiver' and old_peer:
                env['TAILSYNC_DISABLE_AUDIO_PROFILES'] = '1'
            if role == 'receiver' and callback:
                env['TAILSYNC_AUDIO_FAKE_CALLBACK_SAMPLES'] = str(callback)
            if role == 'sender' and capture_gap:
                env['TAILSYNC_AUDIO_FAKE_CAPTURE_GAP'] = '1'
            log = (folder / 'stderr.log').open('w')
            files.append(log)
            p = subprocess.Popen([str(folder / probe.name), '127.0.0.1', '127.0.0.1', option, '80', 'iroh'], cwd=folder,
                                 env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, text=True, bufsize=1)
            processes[role] = p
            threading.Thread(target=reader, args=(role, p), daemon=True).start()
        identity = {}
        while len(identity) < 2:
            role, value = wait(lambda _, e: e.get('event') == 'identity')
            identity[role] = value
        for role, peer in [('receiver', 'sender'), ('sender', 'receiver')]:
            item = identity[peer]
            send(role, dict(command='pin', hostname=item['hostname'], public_key=item['public_key'], control_endpoint_id=item['control_endpoint_id']))
            if role == 'receiver':
                wait(lambda r, e: r == 'receiver' and e.get('event') == 'listening')
        if old_peer and mode != 'compatibility':
            _, event = wait(lambda r, e: r == 'sender' and e.get('audio', {}).get('phase') == 'idle' and e['audio'].get('reason'))
            assert 'updated' in event['audio']['reason'].lower(), event
            assert not (directory / 'receiver/render.jsonl').exists()
            return dict(mode=mode, old_peer=True, unsupported_mode_rejected_before_audio=True)
        wait(lambda r, e: r == 'receiver' and e.get('audio', {}).get('phase') == 'awaiting_acceptance')
        assert statuses['receiver']['requested_profile']['mode'] == mode
        assert not (directory / 'receiver/render.jsonl').exists()
        if mode=='latency' and not expected_error:
            send('sender',dict(command='start_again'))
            _,duplicate=wait(lambda r,e:r=='sender' and e.get('event')=='repeat_result')
            assert 'another audio session' in duplicate['error'],duplicate
        send('receiver', dict(command='accept', volume=volume))
        if expected_error:
            _, event = wait(lambda r, e: r == 'receiver' and e.get('audio', {}).get('phase') == 'idle' and e['audio'].get('reason'))
            assert expected_error in event['audio']['reason'].lower(), event
            return dict(mode=mode, rejection=expected_error, no_profile_fallback=True, **(check_reports(True) if incidents else {}))
        wait(lambda _, e: e.get('event') == 'status' and all(statuses.get(r, {}).get('phase') == 'active' for r in processes))
        for role in processes:
            assert statuses[role]['requested_profile'] == statuses[role]['active_profile']
            assert statuses[role]['active_profile']['mode'] == mode
        wait(lambda r, e: r == 'receiver' and e.get('audio', {}).get('stats', {}) and e['audio']['stats'].get('decoded_samples', 0) > 9600 and e['audio']['stats'].get('rendered_samples', 0) > 9600)
        assert statuses['receiver']['stats']['decoded_peak'] > .2
        if capture_gap:
            session = statuses['receiver']['session']
            wait(lambda role, event: role == 'receiver' and event.get('audio', {}).get('phase') == 'active'
                 and (event['audio'].get('live_health') or {}).get('elapsed_ms', 0) >= 6000, timeout=12)
            receiver = statuses['receiver']
            assert receiver['session'] == session
            assert receiver['stats']['lost'] >= 40 and receiver['stats']['resyncs'] >= 1
            assert receiver['live_health']['last_media_age_ms'] < 100
        time.sleep(.1)
        samples = [json.loads(line) for line in (directory / 'receiver/render.jsonl').read_text().splitlines()]
        peak = max(v['peak'] for v in samples)
        assert peak == 0 if volume == 0 else peak <= .6 * volume, peak
        if volume > 0:
            assert peak > .05 * volume, 'attenuated output remained silent'
        if capture_gap:
            assert max(sample['peak'] for sample in samples[-20:]) > .05 * volume, 'no audio after the gap'
        legacy = statuses['receiver']['profile_compatibility'] == 'legacy_baseline'
        assert legacy == old_peer
        send('sender', dict(command='stop'))
        wait(lambda r, e: r == 'sender' and e.get('audio', {}).get('phase') == 'idle')
        return dict(mode=mode, old_peer=old_peer, requested_equals_active_both_sides=True,
                    decoded_nonzero_source=True, initial_volume=volume, maximum_render_peak=peak,
                    rendered_callbacks=len(samples), stop_completed=True, **(check_reports(False) if incidents else {}))
    finally:
        for role, p in processes.items():
            if p.poll() is None:
                try:
                    send(role, dict(command='exit'))
                    p.wait(timeout=4)
                except (BrokenPipeError, subprocess.TimeoutExpired):
                    p.kill()
                    p.wait()
        for f in files:
            f.close()
        (directory / 'events.json').write_text(json.dumps(history, indent=2) + '\n')


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ['probe', 'worker', 'adapter', 'output']:
        p.add_argument('--' + name, type=pathlib.Path, required=True)
    p.add_argument('--old-worker', type=pathlib.Path)
    p.add_argument('--bad-adapter', type=pathlib.Path)
    p.add_argument('--incidents',action='store_true',help='Verify persisted correlated reports and first-cause export')
    p.add_argument('--only',help='Run one named case for a focused check')
    a = p.parse_args()
    a.output=a.output.resolve()
    a.output.mkdir(parents=True, exist_ok=True)
    cases = [dict(name=mode, mode=mode) for mode in ['compatibility', 'latency', 'continuity']]
    cases += [dict(name='legacy-baseline', mode='compatibility', old_peer=True),
              dict(name='capture-gap-recovery', mode='compatibility', volume=.25, capture_gap=True),
              dict(name='attenuated-first-frame', mode='latency', volume=.25),
              dict(name='legacy-new-mode-rejected', mode='latency', old_peer=True),
              dict(name='large-callback-rejected', mode='latency', callback=4096, expected_error='callback exceeds')]
    if a.old_worker:
        cases.append(dict(name='old-worker-rejected', mode='latency', old_worker=a.old_worker.resolve(), expected_error='worker protocol'))
    if a.bad_adapter:
        cases.append(dict(name='old-native-rejected', mode='latency', bad_adapter=a.bad_adapter.resolve(), expected_error='native audio component version'))
    if a.only:
        cases=[c for c in cases if c['name']==a.only]
        if not cases: p.error('unknown case')
    result = []
    for case in cases:
        name = case.pop('name')
        print(f'Checking {name}', flush=True)
        value = run_case(a.probe.resolve(), a.worker.resolve(), a.adapter.resolve(), a.output / name, incidents=a.incidents, **case)
        result.append(dict(case=name, **value))
        (a.output / 'results.json').write_text(json.dumps(dict(status='RUNNING', scope='synthetic native PCM, real isolated host/worker/control', results=result), indent=2) + '\n')
    (a.output/'results.json').write_text(json.dumps(dict(status='PASS',scope='synthetic native PCM, real isolated host/worker/control',results=result),indent=2)+'\n')
    print(json.dumps(result, indent=2))


if __name__ == '__main__':
    main()
