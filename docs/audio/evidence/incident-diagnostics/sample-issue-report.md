# TailSync audio diagnostic report

Report: `cff9fa055569de364652f7867593daf2-receive`
Correlation: `cff9fa055569de364652f7867593daf2`
Failure: `device_failure`

## Issue description / 问题描述

- What happened / 发生了什么：
- Expected behavior / 预期结果：
- Approximate time and timezone / 时间与时区：
- Reproduction steps / 复现步骤：
- Output device type (optional) / 输出设备类型（可选）：

Attach this file to your issue. Ask the other device to export the report with the same correlation ID when possible. No upload is performed automatically. / 请将此文件附到 issue；如可行，请对端导出相同关联编号的报告。

## Evidence boundaries

This is one device's observation, not proof of which peer failed first. Missing worker health means that component did not provide it. Samples are a bounded recent window; QUIC loss is not media loss and RTT is not acoustic latency. An unfinished record may mean an active session or a process interruption.

No PCM, clipboard content, hostnames, IP addresses, keys, device UIDs or raw logs are included. / 不包含声音、剪贴板、主机名、IP、密钥、设备 UID 或原始日志。

## Structured evidence

```json
{
  "schema": 1,
  "report_id": "cff9fa055569de364652f7867593daf2-receive",
  "correlation_id": "cff9fa055569de364652f7867593daf2",
  "role": "receive",
  "started_ms": 1794125202887,
  "ended_ms": 1794125211789,
  "host_version": "0.1.0",
  "build_id": "audio-cf851f7d7cfe6cff",
  "os": "macos",
  "arch": "aarch64",
  "purpose": "audio",
  "route": "iroh",
  "profile": {
    "version": 1,
    "mode": "latency",
    "network_wait_ms": 20,
    "jitter_capacity_frames": 8,
    "pcm_target_ms": 20,
    "max_callback_frames": 1440
  },
  "phase": "connecting",
  "worker_protocol": 3,
  "first_cause": {
    "at_ms": 1794125211788,
    "source": "worker",
    "code": "device_failure",
    "summary": "Audio device initialization or recovery failed",
    "fingerprint": "161e213763efb9f8",
    "peer_report_id": null
  },
  "final_cause": {
    "at_ms": 1794125211789,
    "source": "host",
    "code": "device_failure",
    "summary": "Audio device initialization or recovery failed",
    "fingerprint": "161e213763efb9f8",
    "peer_report_id": null
  },
  "samples": [],
  "samples_total": 0,
  "worker_exit_code": 1,
  "worker_forced_shutdown": false
}
```
