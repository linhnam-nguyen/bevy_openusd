"""Join actual render receipts to synchronized GPU timings; never authorize production.

Input 1: complete renderer logs or receipt-only JSONL (one process per run).
Input 2: CSV from the timing capture with exact run_id/frame correlation.
A receipt proves preparation and command encoding, not GPU completion. Timing
capture must independently verify execution and preserve the original trace.
"""
import argparse
import csv
import json
import math
import re
from collections import defaultdict
from statistics import median

MODES = ('baseline', 'depth', 'candidate')
MARKER = 'NEMETON_OCCLUSION_RECEIPT '
SHA256 = re.compile(r'[0-9a-f]{64}\Z')


def percentile(values, p):
    return sorted(values)[math.ceil(p * len(values)) - 1]


def receipts_from_lines(lines):
    for line in lines:
        if MARKER in line:
            yield json.loads(line.split(MARKER, 1)[1].strip())
        elif line.lstrip().startswith('{'):
            yield json.loads(line)


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def nonempty(value):
    return isinstance(value, str) and bool(value.strip())


def constant(rows, fields):
    first = tuple(rows[0][field] for field in fields)
    require(all(tuple(row[field] for field in fields) == first for row in rows),
            f'inconsistent run provenance: {fields}')
    return first


def valid_scene_revision(value):
    if not isinstance(value, dict):
        return False
    fields = ('session', 'stage', 'authoring', 'drained', 'index', 'resident_binding', 'stage_time_bits')
    return (set(value) == set(fields) | {'visual_context'}
            and all(type(value[name]) is int and 0 <= value[name] < 2**64 for name in fields)
            and value['session'] > 0 and nonempty(value['visual_context'])
            and (value['stage_time_bits'] & (0x7ff << 52)) != (0x7ff << 52))


def evaluate(receipts, timings, minimum=300):
    require(minimum >= 1, 'minimum must be positive')
    records = defaultdict(list)
    seen_receipts = set()
    for row in receipts:
        require(row.get('schema') == 3, 'unsupported receipt schema (scene revision proof required)')
        require(nonempty(row['run_id']) and nonempty(row['comparison_id']), 'missing run identity')
        require(type(row['frame']) is int and row['frame'] > 0, 'invalid receipt frame')
        key = (row['run_id'], row['frame'])
        require(key not in seen_receipts, f'duplicate render receipt {key}')
        seen_receipts.add(key)
        records[row['run_id']].append(row)
    captured = {}
    capture_frames = set()
    for row in timings:
        require(nonempty(row['run_id']) and nonempty(row['capture_id'])
                and nonempty(row['capture_frame']) and SHA256.fullmatch(row['trace_sha256']) is not None,
                'missing timing capture identity or trace digest')
        key = (row['run_id'], int(row['frame']))
        capture_key = (row['trace_sha256'], row['capture_frame'])
        require(key not in captured and capture_key not in capture_frames, 'duplicate timing/capture frame')
        require(key in seen_receipts, f'timing without renderer receipt {key}')
        capture_frames.add(capture_key)
        captured[key] = row
    groups = defaultdict(dict)
    used_capture_ids = set()
    used_trace_digests = set()
    run_fields = ('comparison_id', 'build_sha256', 'scene_sha256', 'camera_path_sha256',
                  'transport', 'motion', 'requested_mode', 'planned_warmup_frames', 'planned_measurement_frames')
    for run_id, rows in records.items():
        rows.sort(key=lambda row: row['frame'])
        require([row['frame'] for row in rows] == list(range(1, len(rows) + 1)),
                f'noncontiguous renderer receipt sequence in {run_id}')
        comparison, build, scene, camera_path, transport, motion, mode, planned_warmup, planned_measurement = constant(rows, run_fields)
        require(all(SHA256.fullmatch(digest) for digest in (build, scene, camera_path)),
                f'invalid provenance digest in {run_id}')
        require(nonempty(transport) and nonempty(motion) and mode in MODES, 'invalid run scope')
        # Reject re-entry to warmup; reject all fallback/invalid measurement frames.
        require(all(row['phase'] in ('warmup', 'measurement') for row in rows), 'invalid phase')
        measured = [row for row in rows if row['phase'] == 'measurement']
        warmup = len(rows) - len(measured)
        require(type(planned_warmup) is int and type(planned_measurement) is int
                and warmup == planned_warmup > 0 and len(measured) == planned_measurement >= minimum,
                f'incomplete or insufficient planned measurement interval in {run_id}')
        require(all(row['phase'] == 'warmup' for row in rows[:warmup])
                and all(row['phase'] == 'measurement' for row in rows[warmup:]), 'phase discontinuity')
        pipeline, device_epoch, stage_generation = constant(measured, ('effective_pipeline', 'device_epoch', 'stage_generation'))
        require(isinstance(pipeline, dict) and device_epoch > 0 and stage_generation is not None,
                'missing actual pipeline/device/stage proof')
        # These tokens are local to a process. Do not equate numeric revisions
        # between independently opened scenes: the verified content manifest
        # establishes cross-run input identity. All measured frames of a run
        # must retain exactly the same authoritative scene/projection token.
        scene_revision = measured[0].get('scene_revision')
        require(valid_scene_revision(scene_revision), f'missing or malformed scene revision in {run_id}')
        require(all(valid_scene_revision(row.get('scene_revision'))
                    and row['scene_revision'] == scene_revision for row in measured),
                f'scene content or projection revision changed during measurement in {run_id}')
        # Initialization may have no admitted scene yet. Once a warmup frame
        # does carry a scene token it must describe the same input as measurement.
        require(all(valid_scene_revision(row['scene_revision'])
                    and row['scene_revision'] == scene_revision
                    for row in rows[:warmup] if row.get('scene_revision') is not None),
                f'scene content changed after warmup admission in {run_id}')
        required_pipeline = ('recipe', 'device', 'extent', 'target_extent', 'orthographic', 'hdr',
                             'format', 'msaa', 'tonemapping', 'exposure', 'shadows_requested',
                             'camera_relative_prepared', 'standard_material_routes')
        require(all(field in pipeline and pipeline[field] is not None for field in required_pipeline),
                'incomplete effective pipeline fingerprint')
        require(nonempty(pipeline['device']) and nonempty(pipeline['recipe']) and pipeline['msaa'] == 1
                and pipeline['standard_material_routes'] is True,
                'invalid device or pipeline fingerprint')
        gpu, cpu, signatures, trace_ids = [], [], [], set()
        for row in measured:
            key = (run_id, row['frame'])
            require(row['valid'] is True and row['actual_mode'] == mode,
                    f'fallback or unqualified renderer frame {key}: {row.get("reason", "")}')
            require(row['late_opaque_dispatch_encoded'] is (mode == 'candidate'),
                    f'native opaque dispatch witness contradicts mode {key}')
            require(isinstance(row['camera_signature'], dict), f'camera signature missing {key}')
            require(key in captured, f'measurement receipt lacks synchronized timing {key}')
            time = captured[key]
            # This flag belongs to the independent trace/capture, never the
            # requested mode or the prepared-render receipt. Retain the trace
            # itself for reviewer verification.
            require(time['execution_verified'] == 'true' and time['executed_mode'] == mode,
                    f'GPU execution not verified for {key}')
            for name, result in [('gpu_ms', gpu), ('cpu_ms', cpu)]:
                value = float(time[name])
                require(math.isfinite(value) and value > 0, f'invalid {name} for {key}')
                result.append(value)
            trace_ids.add((time['capture_id'], time['trace_sha256']))
            signatures.append(row['camera_signature'])
        require(len(trace_ids) == 1, f'mixed GPU capture traces in {run_id}')
        capture_id, trace_digest = next(iter(trace_ids))
        require(capture_id not in used_capture_ids, f'reused capture identity in {run_id}')
        require(trace_digest not in used_trace_digests, f'reused underlying GPU trace in {run_id}')
        used_capture_ids.add(capture_id)
        used_trace_digests.add(trace_digest)
        # Compare independent runs only within one explicit comparison, and
        # require the same prepared pipeline except the deliberate trial mode.
        scope = (comparison, build, scene, camera_path, transport, motion)
        require(mode not in groups[scope], f'duplicate independent mode in comparison {scope}')
        stats = {'run_id': run_id, 'capture': list(trace_ids)[0], 'count': len(gpu),
                 'median_ms': median(gpu), 'p95_ms': percentile(gpu, .95),
                 'cpu_median_ms': median(cpu), 'cpu_p95_ms': percentile(cpu, .95)}
        groups[scope][mode] = (pipeline, warmup, signatures, stats, scene_revision['stage_time_bits'])
    results = []
    for scope, runs in sorted(groups.items()):
        require(set(runs) == set(MODES), f'unmatched independent runs for {scope}')
        baseline = runs['baseline']
        for mode in ('depth', 'candidate'):
            require(runs[mode][:3] == baseline[:3],
                    f'actual pipeline, warmup, frame count or camera path mismatch for {scope}/{mode}')
            require(runs[mode][4] == baseline[4], f'stage time mismatch for {scope}/{mode}')
        stats = {mode: runs[mode][3] for mode in MODES}
        results.append({'scope': scope, 'effective_pipeline': baseline[0], 'runs': stats,
                        'candidate_vs_baseline_p95_gain_pct': 100 * (1-stats['candidate']['p95_ms']/stats['baseline']['p95_ms']),
                        'candidate_vs_depth_p95_gain_pct': 100 * (1-stats['candidate']['p95_ms']/stats['depth']['p95_ms'])})
    require(bool(results), 'no measurements')
    return {'approved': False, 'reason': 'Independent trace, correctness and owner threshold review required', 'results': results}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('receipts', nargs='+', help='complete renderer logs/JSONL for each run')
    parser.add_argument('--timings', required=True, help='synchronized timing CSV')
    parser.add_argument('--minimum', type=int, default=300)
    args = parser.parse_args()
    receipts = []
    for path in args.receipts:
        with open(path, encoding='utf-8') as file:
            receipts.extend(receipts_from_lines(file))
    with open(args.timings, newline='', encoding='utf-8') as file:
        print(json.dumps(evaluate(receipts, csv.DictReader(file), args.minimum), indent=2))
