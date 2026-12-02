#!/usr/bin/env python3
"""Known-signal, common-clock output-difference measurement. File I/O only.

Requires NumPy. Generates PCM WAV; reads PCM16/24/32 or IEEE float WAV.
Never opens a speaker, microphone, device, network, or user audio session.
"""
import argparse
import hashlib
import json
import math
import pathlib
import struct
import wave

try:
    import numpy as np
except ImportError as error:
    raise SystemExit('NumPy is required; see docs/audio/MEASUREMENT-PROTOCOL-2026-11-07.md') from error

SCHEMA = 1
RULES = dict(version=1, match_min_correlation=.65, ambiguity_min_ratio=1.35,
             peak_exclusion_ms=2., active_reference_rms=.0001, silence_ratio=.1,
             similarity_min_correlation=.30, analysis_window_ms=20., hop_ms=10.,
             minimum_calibration_matches=20, minimum_valid_ratio=.90,
             maximum_calibration_spread_ms=2., maximum_calibration_drift_ppm=10.)


def sha(path):
    value = hashlib.sha256()
    with pathlib.Path(path).open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            value.update(chunk)
    return value.hexdigest()


def write_json(path, data):
    pathlib.Path(path).parent.mkdir(parents=True, exist_ok=True)
    pathlib.Path(path).write_text(json.dumps(data, indent=2, allow_nan=False) + '\n')


def read_wav(path, max_bytes=512 * 1024 * 1024):
    path = pathlib.Path(path)
    if path.stat().st_size > max_bytes:
        raise ValueError('recording exceeds the 512 MiB analysis limit; split into independent runs')
    raw = path.read_bytes()
    if raw[:4] != b'RIFF' or raw[8:12] != b'WAVE':
        raise ValueError('expected little-endian RIFF WAVE; RF64/compressed audio is unsupported')
    if len(raw) < 12 or struct.unpack_from('<I', raw, 4)[0] + 8 > len(raw):
        raise ValueError('truncated RIFF recording')
    offset = 12
    fmt = data = None
    while offset + 8 <= len(raw):
        name, size = raw[offset:offset + 4], struct.unpack_from('<I', raw, offset + 4)[0]
        if offset + 8 + size > len(raw):
            raise ValueError('truncated WAV chunk')
        chunk = memoryview(raw)[offset + 8:offset + 8 + size]
        if name == b'fmt ':
            fmt = bytes(chunk)
        elif name == b'data':
            if data is not None:
                raise ValueError('multiple WAV data chunks unsupported')
            data = chunk
        offset += 8 + size + size % 2
    if fmt is None or data is None or len(fmt) < 16:
        raise ValueError('missing WAV format/data')
    tag, channels, rate, _, align, bits = struct.unpack_from('<HHIIHH', fmt)
    if tag == 65534:
        if len(fmt) < 40:
            raise ValueError('truncated extensible WAV format')
        tag = struct.unpack_from('<H', fmt, 24)[0]
    if channels < 1 or channels > 32 or rate < 8000 or rate > 192000:
        raise ValueError('unsupported channel count/rate')
    if bits % 8 or align != channels * bits // 8 or len(data) % align:
        raise ValueError('incomplete PCM frames')
    if tag == 1 and bits in (16, 32):
        values = np.frombuffer(data, dtype='<i2' if bits == 16 else '<i4').astype(np.float32) / (2 ** (bits - 1))
    elif tag == 1 and bits == 24:
        a = np.frombuffer(data, dtype=np.uint8).reshape(-1, 3).astype(np.int32)
        v = a[:, 0] | (a[:, 1] << 8) | (a[:, 2] << 16)
        values = ((v << 8) >> 8).astype(np.float32) / 8388608.
    elif tag == 3 and bits in (32, 64):
        values = np.frombuffer(data, dtype='<f4' if bits == 32 else '<f8').astype(np.float32)
    else:
        raise ValueError('use uncompressed PCM16/24/32 or IEEE float32/64 WAV')
    if not np.isfinite(values).all():
        raise ValueError('nonfinite recorded samples')
    return rate, values.reshape(-1, channels)


def write_wav(path, rate, values):
    values = np.asarray(values)
    if values.ndim == 1:
        values = values[:, None]
    if not np.isfinite(values).all() or np.max(np.abs(values), initial=0) > 1:
        raise ValueError('invalid output sample range')
    with wave.open(str(path), 'wb') as stream:
        stream.setnchannels(values.shape[1])
        stream.setsampwidth(2)
        stream.setframerate(rate)
        stream.writeframes(np.round(values * 32767).astype('<i2').tobytes())


def band_noise(rng, n, rate):
    spectrum = np.fft.rfft(rng.standard_normal(n))
    frequency = np.fft.rfftfreq(n, 1 / rate)
    spectrum[(frequency < 300) | (frequency > min(12000, rate * .40))] = 0
    return np.fft.irfft(spectrum, n=n)


def generate(directory, duration=30., count=40, rate=48000, seed=20261107):
    if not (4 <= duration <= 900 and 3 <= count <= 2000 and rate in (44100, 48000, 96000)):
        raise ValueError('signal bounds: duration 4..900s, count 3..2000, rate 44100/48000/96000')
    directory = pathlib.Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    wav_path, manifest_path = directory / 'known-signal.wav', directory / 'signal.json'
    if wav_path.exists() or manifest_path.exists():
        raise ValueError('signal outputs already exist; choose a fresh directory')
    n = round(duration * rate)
    marker_frames = round(.04 * rate)
    spacing = (duration - 2) / count
    if spacing < .30:
        raise ValueError('use at least 0.30s per unique event')
    rng = np.random.Generator(np.random.PCG64(seed))
    # Continuous background enables interruption analysis between unique markers.
    signal = np.zeros(n, dtype=np.float32)
    for start in range(0, n, rate):
        length = min(rate, n - start)
        noise = band_noise(rng, length, rate)
        signal[start:start + length] = noise * (.012 / max(np.std(noise), 1e-9))
    events = []
    for identifier in range(count):
        start = round((1 + spacing * identifier + float(rng.uniform(0, spacing * .12))) * rate)
        marker = band_noise(rng, marker_frames, rate) * np.hanning(marker_frames)
        marker *= .22 / max(np.max(np.abs(marker)), 1e-9)
        signal[start:start + marker_frames] += marker.astype(np.float32)
        events.append(dict(id=identifier, source_sample=start))
    write_wav(wav_path, rate, signal)
    result = dict(schema=SCHEMA, kind='continuous_noise_with_unique_broadband_markers', algorithm='numpy-pcg64-bandlimited-v1',
                  seed=seed, numpy_version=np.__version__, rate=rate, channels=1, duration_samples=n,
                  marker_frames=marker_frames, events=events, wav='known-signal.wav', wav_sha256=sha(wav_path),
                  warning='Synthetic test signal. Use conservative output levels; tool does not play or record audio.')
    write_json(manifest_path, result)
    return result


def resample_template(template, original_rate, rate):
    if rate == original_rate:
        return np.asarray(template, dtype=np.float64)
    size = round(len(template) * rate / original_rate)
    # Marker endpoints are windowed and bandlimited far below Nyquist.
    return np.fft.irfft(np.fft.rfft(template), n=size) * size / len(template)


def match(signal, template, low=0, high=None, rate=48000, rules=RULES):
    """Unique normalized FFT match, including polarity and sub-sample estimate."""
    low = max(0, int(math.floor(low)))
    high = min(len(signal) - len(template), int(math.ceil(high if high is not None else len(signal) - len(template))))
    if high < low:
        return dict(valid=False, reason='outside_recording')
    x = np.asarray(signal[low:high + len(template)], dtype=np.float64)
    t = np.asarray(template, dtype=np.float64)
    t = t - t.mean()
    energy = float(np.dot(t, t))
    if energy < 1e-12:
        return dict(valid=False, reason='invalid_template_energy')
    size = 1 << (len(x) + len(t) - 2).bit_length()
    convolution = np.fft.irfft(np.fft.rfft(x, n=size) * np.fft.rfft(t[::-1], n=size), n=size)
    dots = convolution[len(t) - 1:len(x)]
    sums = np.r_[0., np.cumsum(x)]
    squares = np.r_[0., np.cumsum(x * x)]
    local_energy = squares[len(t):] - squares[:-len(t)] - (sums[len(t):] - sums[:-len(t)]) ** 2 / len(t)
    signed = dots / np.sqrt(np.maximum(local_energy, 1e-20) * energy)
    scores = np.abs(signed)
    best = int(np.argmax(scores))
    score = float(scores[best])
    exclusion = max(1, round(rules['peak_exclusion_ms'] * rate / 1000))
    others = scores.copy()
    others[max(0, best - exclusion):best + exclusion + 1] = 0
    second = float(np.max(others, initial=0))
    ratio = score / max(second, 1e-12)
    reason = 'low_correlation' if score < rules['match_min_correlation'] else 'ambiguous_peak' if ratio < rules['ambiguity_min_ratio'] else None
    fraction = 0.
    if 0 < best < len(scores) - 1:
        left, center, right = scores[best - 1:best + 2]
        denominator = left - 2 * center + right
        if abs(denominator) > 1e-12:
            fraction = float(np.clip(.5 * (left - right) / denominator, -.5, .5))
    return dict(valid=reason is None, reason=reason, sample=low + best + fraction, correlation=score,
                ambiguity_ratio=ratio, polarity=1 if signed[best] >= 0 else -1)


def quantiles(values):
    if not values:
        return None
    a = np.asarray(values, dtype=np.float64)
    return dict(count=len(a), **{name: float(np.quantile(a, q)) for name, q in [('p50', .5), ('p95', .95), ('p99', .99)]}, maximum=float(np.max(a)), minimum=float(np.min(a)))


def paired_matches(recording, manifest_path, reference_channel=1, target_channel=2, minimum_delay_ms=-50., maximum_delay_ms=500.):
    manifest_path = pathlib.Path(manifest_path)
    manifest = json.loads(manifest_path.read_text())
    if manifest.get('schema') != SCHEMA or manifest.get('kind') != 'continuous_noise_with_unique_broadband_markers':
        raise ValueError('unsupported signal manifest')
    wav = manifest_path.parent / manifest['wav']
    if sha(wav) != manifest['wav_sha256']:
        raise ValueError('known-signal asset fingerprint mismatch')
    source_rate, source = read_wav(wav)
    rate, captured = read_wav(recording)
    if source_rate != manifest['rate'] or source.shape[1] != 1:
        raise ValueError('source manifest/audio mismatch')
    if reference_channel == target_channel or not (1 <= min(reference_channel, target_channel) and max(reference_channel, target_channel) <= captured.shape[1]):
        raise ValueError('two distinct recorded channels are required')
    if not -1000 <= minimum_delay_ms < maximum_delay_ms <= 2000:
        raise ValueError('delay search bounds must be ordered within -1000..2000ms')
    reference, target = captured[:, reference_channel - 1], captured[:, target_channel - 1]
    templates = [resample_template(source[e['source_sample']:e['source_sample'] + manifest['marker_frames'], 0], source_rate, rate) for e in manifest['events']]
    anchor = None
    # A bounded global anchor search prevents an FFT proportional to an entire long run.
    anchor_end = min(len(reference), rate * 30)
    for event, template in zip(manifest['events'][:8], templates[:8]):
        found = match(reference[:anchor_end], template, rate=rate)
        if found['valid']:
            anchor = found['sample'] - event['source_sample'] * rate / source_rate
            break
    pairs = []
    for event, template in zip(manifest['events'], templates):
        if anchor is None:
            pairs.append(dict(id=event['id'], valid=False, reason='no_unique_reference_anchor'))
            continue
        predicted = anchor + event['source_sample'] * rate / source_rate
        # Includes up to 1000ppm source-vs-capture drift; both recorded channels
        # still use one ADC clock. Long-capture source drift is not subtracted from target delay.
        radius = rate * .08 + event['source_sample'] * rate / source_rate * .001
        ref = match(reference, template, predicted - radius, predicted + radius, rate)
        if not ref['valid']:
            pairs.append(dict(id=event['id'], valid=False, reason='reference_' + ref['reason'], reference=ref))
            continue
        out = match(target, template, ref['sample'] + minimum_delay_ms * rate / 1000,
                    ref['sample'] + maximum_delay_ms * rate / 1000, rate)
        pairs.append(dict(id=event['id'], valid=out['valid'], reason=None if out['valid'] else 'target_' + out['reason'],
                          reference=ref, target=out, raw_delay_ms=(out['sample'] - ref['sample']) * 1000 / rate if out['valid'] else None))
    return dict(rate=rate, captured=captured, reference=reference, target=target, manifest=manifest, pairs=pairs,
                signal_manifest_sha256=sha(manifest_path), recording_sha256=sha(recording),
                clip_ratio=float(np.mean(np.abs(captured[:, [reference_channel - 1, target_channel - 1]]) >= .999)),
                channel_map=[reference_channel, target_channel])


def check_metadata(metadata, data, calibration=False):
    issues = []
    if metadata.get('schema') != 1:
        issues.append('metadata_schema_unknown')
    if metadata.get('origin') not in ('synthetic', 'hardware'):
        issues.append('metadata_origin_required')
    if metadata.get('clock_topology') != 'single_device_shared_clock' or metadata.get('common_clock_confirmed') is not True:
        issues.append('common_capture_clock_unconfirmed')
    for key in ['capture_chain_id', 'capture_device', 'reference_point', 'wiring']:
        if not metadata.get(key):
            issues.append('missing_' + key)
    if metadata.get('sample_rate') != data['rate'] or metadata.get('channel_map') != data['channel_map']:
        issues.append('capture_configuration_mismatch')
    if metadata.get('dsp_disabled_confirmed') is not True:
        issues.append('input_dsp_unconfirmed')
    if calibration and metadata.get('routing') != 'same_output_split_to_two_inputs':
        issues.append('calibration_requires_split_common_output')
    return issues


def calibration_result(data, metadata):
    pairs = [p for p in data['pairs'] if p['valid']]
    issues = check_metadata(metadata, data, True)
    ratio = len(pairs) / max(1, len(data['pairs']))
    if len(pairs) < RULES['minimum_calibration_matches']:
        issues.append('too_few_calibration_matches')
    if ratio < RULES['minimum_valid_ratio']:
        issues.append('insufficient_matching_coverage')
    delays = [p['raw_delay_ms'] for p in pairs]
    bias = float(np.median(delays)) if delays else None
    spread = float(np.quantile(np.abs(np.asarray(delays) - bias), .95)) if delays else None
    drift = None
    if len(pairs) >= 3:
        times = np.array([p['reference']['sample'] / data['rate'] for p in pairs])
        drift = float(np.polyfit(times - times[0], np.array(delays) / 1000, 1)[0] * 1e6)
    if spread is not None and spread > RULES['maximum_calibration_spread_ms']:
        issues.append('unstable_calibration_bias')
    if drift is not None and abs(drift) > RULES['maximum_calibration_drift_ppm']:
        issues.append('calibration_drift_inconsistent_with_fixed_channel_bias')
    if data['clip_ratio'] > .0001:
        issues.append('recording_clipped')
    return dict(schema=1, kind='channel_bias_calibration', status='INSUFFICIENT' if issues else 'SYNTHETIC_ONLY' if metadata['origin'] == 'synthetic' else 'HARDWARE_CALIBRATED',
                issues=issues, metadata=metadata, sample_rate=data['rate'], channel_map=data['channel_map'], rules=RULES,
                recording_sha256=data['recording_sha256'], signal_manifest_sha256=data['signal_manifest_sha256'],
                signal_family=data['manifest']['algorithm'], valid_pairs=len(pairs), expected_pairs=len(data['pairs']), valid_ratio=ratio, bias_ms=bias,
                spread_p95_ms=spread, bias_drift_ppm=drift,
                uncertainty_budget_ms=spread + 1000 / data['rate'] if spread is not None else None,
                uncertainty_note='Observed p95 channel-bias residual plus one capture sample; not a statistical confidence bound or DAC/ADC absolute latency.',
                raw_delay_ms=quantiles(delays), pairs=data['pairs'])


def interruptions(data):
    """20ms reference-vs-target windows; missing markers and silence stay separate."""
    rate = data['rate']
    good = [p for p in data['pairs'] if p['valid']]
    if len(good) < 2:
        return dict(status='INSUFFICIENT', reason='two matched markers needed for alignment')
    ref, target = data['reference'], data['target']
    marker_positions = np.array([p['reference']['sample'] for p in good])
    lags = np.array([p['target']['sample'] - p['reference']['sample'] for p in good])
    width = round(rate * RULES['analysis_window_ms'] / 1000)
    hop = round(rate * RULES['hop_ms'] / 1000)
    gains = []
    for pair in good:
        a = round(pair['reference']['sample'])
        b = round(pair['target']['sample'])
        if a >= 0 and b >= 0 and max(a, b) + width <= min(len(ref), len(target)):
            energy_a = float(np.mean(ref[a:a + width].astype(np.float64) ** 2))
            energy_b = float(np.mean(target[b:b + width].astype(np.float64) ** 2))
            if energy_a > 1e-12:
                gains.append(math.sqrt(energy_b / energy_a))
    gain = float(np.median(gains)) if gains else 1.
    silence, mismatch, windows, active = [], [], 0, 0
    runs = {'silence': [], 'mismatch': []}
    current = {'silence': None, 'mismatch': None}
    for start in range(math.ceil(marker_positions[0]), int(marker_positions[-1]) - width, hop):
        lag = float(np.interp(start, marker_positions, lags))
        target_start = round(start + lag)
        if target_start < 0 or target_start + width > len(target):
            continue
        a = np.asarray(ref[start:start + width], dtype=np.float64)
        b = np.asarray(target[target_start:target_start + width], dtype=np.float64)
        rms_a, rms_b = float(np.sqrt(np.mean(a * a))), float(np.sqrt(np.mean(b * b)))
        if rms_a < RULES['active_reference_rms']:
            continue
        active += 1
        # Use the local neighborhood so fractional delay and small resampling
        # differences do not turn one sample of alignment error into a dropout.
        neighborhood = target[max(0, target_start - round(rate * .002)):min(len(target), target_start + width + round(rate * .002))]
        found = match(neighborhood, a, rate=rate)
        silent = rms_b < max(RULES['active_reference_rms'] * .1, rms_a * gain * RULES['silence_ratio'])
        bad = found.get('correlation', 0) < RULES['similarity_min_correlation']
        windows += 1
        for kind, flag in [('silence', silent), ('mismatch', bad)]:
            if flag and current[kind] is None:
                current[kind] = start
            if not flag and current[kind] is not None:
                runs[kind].append((current[kind], start + width - hop))
                current[kind] = None
        if silent:
            silence.append(start)
        if bad:
            mismatch.append(start)
    for kind in current:
        if current[kind] is not None:
            runs[kind].append((current[kind], start + width))
    def summary(kind, count):
        intervals = [dict(start_ms=a * 1000 / rate, end_ms=b * 1000 / rate, duration_ms=(b - a) * 1000 / rate) for a, b in runs[kind]]
        return dict(windows=count, intervals=intervals[:100], interval_count=len(intervals), longest_ms=max((v['duration_ms'] for v in intervals), default=0))
    return dict(status='ANALYZED', analyzed_windows=windows, active_reference_windows=active,
                resolution_ms=RULES['hop_ms'], edge_uncertainty_ms=RULES['analysis_window_ms'], matched_marker_gain_ratio=gain,
                note='Windowed signal evidence with marker-interpolated alignment. Silence, low similarity and PLC are different; this is not an audibility label.',
                silence=summary('silence', len(silence)), low_similarity=summary('mismatch', len(mismatch)))


def measurement_result(data, metadata, calibration):
    issues = check_metadata(metadata, data)
    if calibration.get('kind') != 'channel_bias_calibration' or calibration.get('status') not in ('HARDWARE_CALIBRATED', 'SYNTHETIC_ONLY'):
        issues.append('usable_calibration_required')
    if calibration.get('sample_rate') != data['rate'] or calibration.get('channel_map') != data['channel_map']:
        issues.append('calibration_channel_or_rate_mismatch')
    for key in ['capture_chain_id', 'capture_device', 'origin', 'reference_point']:
        if calibration.get('metadata', {}).get(key) != metadata.get(key):
            issues.append('calibration_' + key + '_mismatch')
    if calibration.get('signal_family') != data['manifest']['algorithm'] or calibration.get('rules') != RULES:
        issues.append('calibration_signal_family_or_rule_mismatch')
    pairs = [p for p in data['pairs'] if p['valid']]
    ratio = len(pairs) / max(1, len(data['pairs']))
    if len(pairs) < 100:
        issues.append('fewer_than_100_valid_delay_events')
    if ratio < RULES['minimum_valid_ratio']:
        issues.append('insufficient_matching_coverage')
    if data['clip_ratio'] > .0001:
        issues.append('recording_clipped')
    bias = calibration.get('bias_ms')
    corrected = [p['raw_delay_ms'] - bias for p in pairs] if bias is not None else []
    synthetic = metadata.get('origin') == 'synthetic'
    return dict(schema=1, kind='common_clock_output_difference',
                status='INSUFFICIENT' if issues else 'SYNTHETIC_ONLY' if synthetic else 'HARDWARE_MEASURED',
                issues=issues, origin=metadata.get('origin'), metadata=metadata, rules=RULES,
                definition='Target recorded analog output minus reference recorded analog output, corrected for calibrated input-channel bias; not input-to-speaker absolute latency.',
                recording_sha256=data['recording_sha256'], signal_manifest_sha256=data['signal_manifest_sha256'],
                valid_pairs=len(pairs), expected_pairs=len(data['pairs']), valid_ratio=ratio,
                formal_1000_event_sample_target_met=len(pairs) >= 1000,
                corrected_output_difference_ms=quantiles(corrected), raw_output_difference_ms=quantiles([p['raw_delay_ms'] for p in pairs]),
                calibration_bias_ms=bias, calibration_uncertainty_ms=calibration.get('uncertainty_budget_ms'),
                interruptions=interruptions(data), pairs=data['pairs'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    gen = sub.add_parser('generate')
    gen.add_argument('--directory', type=pathlib.Path, required=True)
    gen.add_argument('--duration', type=float, default=30)
    gen.add_argument('--count', type=int, default=40)
    gen.add_argument('--rate', type=int, default=48000)
    gen.add_argument('--seed', type=int, default=20261107)
    for name in ['calibrate', 'analyze']:
        command = sub.add_parser(name)
        command.add_argument('--recording', type=pathlib.Path, required=True)
        command.add_argument('--signal', type=pathlib.Path, required=True)
        command.add_argument('--metadata', type=pathlib.Path, required=True)
        command.add_argument('--output', type=pathlib.Path, required=True)
        command.add_argument('--reference-channel', type=int, default=1)
        command.add_argument('--target-channel', type=int, default=2)
        command.add_argument('--min-delay-ms', type=float, default=-50)
        command.add_argument('--max-delay-ms', type=float, default=500)
        if name == 'analyze':
            command.add_argument('--calibration', type=pathlib.Path, required=True)
    args = parser.parse_args()
    if args.command == 'generate':
        result = generate(args.directory, args.duration, args.count, args.rate, args.seed)
        print(json.dumps(dict(signal=str(args.directory / 'signal.json'), events=len(result['events']), sha256=result['wav_sha256'])))
        return 0
    if args.output.exists():
        parser.error('result output already exists; keep prior runs and choose a fresh output path')
    try:
        data = paired_matches(args.recording, args.signal, args.reference_channel, args.target_channel, args.min_delay_ms, args.max_delay_ms)
        metadata = json.loads(args.metadata.read_text())
        result = calibration_result(data, metadata) if args.command == 'calibrate' else measurement_result(data, metadata, json.loads(args.calibration.read_text()))
    except (ValueError, OSError, KeyError, json.JSONDecodeError) as error:
        result = dict(schema=1, status='INSUFFICIENT', issues=[str(error)])
    write_json(args.output, result)
    print(json.dumps({k: v for k, v in result.items() if k not in ('pairs', 'metadata', 'rules', 'interruptions')}))
    return 2 if result['status'] == 'INSUFFICIENT' else 0


if __name__ == '__main__':
    raise SystemExit(main())
