#!/usr/bin/env python3
"""Two isolated local host processes: direct request/decline and optional network check.
Uses ephemeral test identities, real bundled workers and the refusing diagnostic
adapter. Native initialization is observed after acceptance and bidirectional
quality checks, but capture and playback can never open.
"""
import argparse
import json
import os
import pathlib
import queue
import subprocess
import threading
import time


def run_case(probe, output, mode):
    events = queue.Queue()
    processes = {}
    logs = []
    statuses = {}
    case_events = []

    def reader(role, process):
        for line in process.stdout:
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                event = {"event": "unparsed", "line": line.rstrip()}
            events.put((role, event))
        events.put((role, {"event": "process_exited", "code": process.wait()}))

    def wait(predicate, timeout=50):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                role, event = events.get(timeout=min(1, max(0.01, deadline - time.monotonic())))
            except queue.Empty:
                continue
            case_events.append({"role": role, **event})
            if event.get("event") == "status":
                statuses[role] = event["audio"]
                assert event["audio"]["phase"] != "active", "network-only test opened audio"
            if event.get("event") == "process_exited":
                raise RuntimeError(f"{role} exited early: {event}")
            if predicate(role, event):
                return role, event
        raise TimeoutError(f"Timed out in {mode}; latest statuses: {statuses}")

    def send(role, command):
        processes[role].stdin.write(json.dumps(command) + "\n")
        processes[role].stdin.flush()

    try:
        for role, option in [("receiver", "receive"), ("sender", mode)]:
            error_log = (output / f"{mode}-{role}.stderr.log").open("w")
            logs.append(error_log)
            attempt_log = output / f"{mode}-{role}-native.jsonl"
            attempt_log.unlink(missing_ok=True)
            environment = dict(os.environ, TAILSYNC_AUDIO_TEST_LOOPBACK='1', TAILSYNC_AUDIO_FLOW_TEST_LOG=str(attempt_log.resolve()))
            cli_option = "send" if option == "accepted" else option
            process = subprocess.Popen([str(probe), "127.0.0.1", "127.0.0.1", cli_option, "80", "iroh"],
                                       cwd=probe.parent, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                       stderr=error_log, text=True, bufsize=1, env=environment)
            processes[role] = process
            threading.Thread(target=reader, args=(role, process), daemon=True).start()
        identities = {}
        while len(identities) < 2:
            role, event = wait(lambda _, e: e.get("event") == "identity")
            identities[role] = event
        for role, peer in [("receiver", "sender"), ("sender", "receiver")]:
            identity = identities[peer]
            send(role, {"command": "pin", "hostname": identity["hostname"],
                        "public_key": identity["public_key"], "control_endpoint_id": identity["control_endpoint_id"]})
            if role == "receiver":
                wait(lambda r, e: r == "receiver" and e.get("event") == "listening")
        if mode in ["send", "accepted"]:
            wait(lambda r, e: r == "receiver" and e.get("audio", {}).get("phase") == "awaiting_acceptance")
            assert not statuses["receiver"].get("networks"), "unexpected prior manual check"
            for role in processes:
                assert not (output / f"{mode}-{role}-native.jsonl").exists(), "native opened before acceptance"
            send("receiver", {"command": "accept" if mode == "accepted" else "stop"})
            _, event = wait(lambda r, e: r == "sender" and e.get("audio", {}).get("phase") == "idle" and e["audio"].get("reason"))
            result = {"request_without_cached_check": True, "peer_confirmation_required": True, "audio_opened": False}
            if mode == "accepted":
                assert "native audio" in event["audio"]["reason"].lower(), event
                report = event["audio"]["networks"][0]
                assert report["report"] and report["reverse_report"] and not report["issues"], report
                assert any(e.get("audio", {}).get("phase") == "evaluating_network" for e in case_events)
                attempts = [json.loads(line) for role in processes for line in (output / f"{mode}-{role}-native.jsonl").read_text().splitlines()]
                assert attempts, "native initialization was never reached after both reports passed"
                assert all(not a["opened"] for a in attempts)
                result.update(accepted_request_checks_both_directions_automatically=True, native_attempt_only_after_approval_and_quality=True)
            else:
                result["decline_ends_session"] = True
        else:
            _, event = wait(lambda r, e: r == "sender" and e.get("event") == "network_ready")
            report = next(n for n in event["audio"]["networks"] if n["phase"] == "ready")
            assert report["report"] and report["reverse_report"], "missing one direction's measurement"
            assert all(e.get("audio", {}).get("phase") != "awaiting_acceptance" for e in case_events)
            result = {"single_check_measures_both_directions": True, "audio_opened": False}
        return {"mode": mode, **result}
    finally:
        for role, process in processes.items():
            if process.poll() is None:
                try:
                    send(role, {"command": "exit"})
                    process.wait(timeout=4)
                except (BrokenPipeError, subprocess.TimeoutExpired):
                    process.kill()
                    process.wait()
        for log in logs:
            log.close()
        (output / f"{mode}-events.json").write_text(json.dumps(case_events, indent=2) + "\n")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--probe", required=True, type=pathlib.Path)
    parser.add_argument("--output", required=True, type=pathlib.Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    results = [run_case(args.probe.resolve(), args.output, mode) for mode in ["send", "check", "accepted"]]
    (args.output / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    print(json.dumps(results))


if __name__ == "__main__":
    main()
