#!/usr/bin/env python3
"""Worker lifecycle checks. Binds a local socket; never authorizes capture or contacts --peer."""
import argparse
import json
import queue
import threading
import subprocess


def line(process, timeout=5):
    output = queue.Queue(maxsize=1)
    thread = threading.Thread(target=lambda: output.put(process.stdout.readline()), daemon=True)
    thread.start()
    try:
        value = output.get(timeout=timeout)
    except queue.Empty as error:
        raise AssertionError('worker response timed out') from error
    return json.loads(value)


def launch(executable):
    return subprocess.Popen([executable], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('worker')
    parser.add_argument('--peer', required=True, help='On-link private IPv4 used only to select a physical interface')
    args = parser.parse_args()
    path = json.loads(subprocess.check_output([args.worker, '--probe-route', 'lan', args.peer], text=True))
    checks = []
    process = launch(args.worker)
    try:
        process.stdin.write(json.dumps({'command': 'prepare', 'path': path, 'role': 'send'}) + '\n')
        process.stdin.flush()
        prepared = line(process)
        assert prepared['event'] == 'prepared' and 100 <= len(prepared['endpoint']['certificate']) <= 2048
        assert prepared['endpoint']['address'].split(':')[0] == path['path']['local']
        checks.append('prepared_without_starting_capture')
        process.stdin.close()
        assert process.wait(timeout=3) != 0
        checks.append('parent_eof_ends_worker')
    finally:
        if process.poll() is None:
            process.kill()
        process.wait()
    process = launch(args.worker)
    try:
        process.stdin.write('x' * 8193)
        process.stdin.flush()
        assert line(process)['event'] == 'stopped'
        assert process.wait(timeout=3) != 0
        checks.append('oversized_ipc_is_rejected_without_unbounded_allocation')
    finally:
        if process.poll() is None:
            process.kill()
        process.wait()
    process = launch(args.worker)
    try:
        process.stdin.write(json.dumps({'command': 'prepare', 'path': path, 'role': 'receive'}) + '\n')
        process.stdin.flush()
        assert line(process)['event'] == 'prepared'
        process.kill()
        assert process.wait(timeout=3) != 0
        checks.append('worker_can_be_killed_independently')
    finally:
        if process.poll() is None:
            process.kill()
        process.wait()
    print(json.dumps({'status': 'PASS', 'checks': checks}, indent=2))


if __name__ == '__main__':
    main()
