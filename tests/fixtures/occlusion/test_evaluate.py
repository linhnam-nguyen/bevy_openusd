"""Synthetic integrity tests only; no real GPU timings or approval evidence."""
import copy
import unittest
from evaluate import evaluate, MODES


def fixture():
    receipts, timings = [], []
    for run_number, mode in enumerate(MODES, 1):
        for frame in range(1, 5):
            receipts.append(dict(schema=3, run_id=mode, comparison_id='comparison',
                build_sha256='a'*64, scene_sha256='b'*64, camera_path_sha256='c'*64,
                transport='native', motion='orbit', frame=frame,
                phase='warmup' if frame == 1 else 'measurement', planned_warmup_frames=1,
                planned_measurement_frames=3, requested_mode=mode,
                actual_mode=mode, valid=True, reason='', effective_pipeline=dict(
                    recipe='test', device='test-device', extent=[1920,1080], target_extent=[1920,1080],
                    orthographic=False, hdr=True, format='test', msaa=1, tonemapping='test',
                    exposure=1.0, shadows_requested=True, camera_relative_prepared=False, standard_material_routes=True),
                camera_signature={'frame': frame}, stage_generation=1, device_epoch=1,
                scene_revision=dict(session=run_number, stage=1, authoring=0, drained=0,
                    index=4, resident_binding=3, stage_time_bits=0, visual_context=f'visual-{run_number}'),
                late_opaque_dispatch_encoded=mode == 'candidate'))
            if frame != 1:
                timings.append(dict(run_id=mode, frame=str(frame), capture_id='capture-'+mode,
                    capture_frame=str(frame), trace_sha256=f'{run_number:064x}', execution_verified='true', executed_mode=mode,
                    gpu_ms={'baseline': '20', 'depth': '22', 'candidate': '15'}[mode], cpu_ms='3'))
    return receipts, timings


class EvaluationTests(unittest.TestCase):
    def test_matched_comparison_never_authorizes(self):
        receipts, timings = fixture()
        result = evaluate(receipts, timings, 3)
        self.assertFalse(result['approved'])
        self.assertAlmostEqual(result['results'][0]['candidate_vs_baseline_p95_gain_pct'], 25.0)

    def reject(self, edit):
        receipts, timings = fixture()
        edit(receipts, timings)
        with self.assertRaises(ValueError):
            evaluate(receipts, timings, 3)

    def test_fallback_is_not_silently_discarded(self):
        self.reject(lambda r,t: r[-1].update(actual_mode='depth', valid=False))

    def test_requested_label_does_not_authorize(self):
        self.reject(lambda r,t: r[-1].update(actual_mode='baseline'))

    def test_missing_native_dispatch(self):
        self.reject(lambda r,t: r[-1].update(late_opaque_dispatch_encoded=False))

    def test_actual_custom_material_route_rejected(self):
        self.reject(lambda r,t: [x['effective_pipeline'].update(standard_material_routes=False) for x in r if x['run_id']=='candidate'])

    def test_pipeline_changed(self):
        self.reject(lambda r,t: r[-1]['effective_pipeline'].update(camera_relative_prepared=True))

    def test_pipeline_differs_between_runs(self):
        self.reject(lambda r,t: [x['effective_pipeline'].update(hdr=False) for x in r if x['run_id']=='candidate'])

    def test_missing_timing(self):
        self.reject(lambda r,t: t.pop())

    def test_duplicate_receipt(self):
        self.reject(lambda r,t: r.append(copy.deepcopy(r[-1])))

    def test_missing_frame(self):
        self.reject(lambda r,t: r.pop(-2))

    def test_execution_unverified(self):
        self.reject(lambda r,t: t[-1].update(execution_verified='false'))

    def test_wrong_execution_mode(self):
        self.reject(lambda r,t: t[-1].update(executed_mode='depth'))

    def test_warmup_cannot_resume(self):
        self.reject(lambda r,t: r[-1].update(phase='warmup'))

    def test_camera_path_mismatch(self):
        self.reject(lambda r,t: r[-1].update(camera_signature={'frame': 999}))

    def test_device_recovery_midrun(self):
        self.reject(lambda r,t: r[-1].update(device_epoch=2))

    def test_reused_capture_frame(self):
        self.reject(lambda r,t: t[-1].update(capture_frame=t[-2]['capture_frame']))

    def test_reused_underlying_trace_with_distinct_capture_ids(self):
        # Distinct labels AND disjoint original frame IDs cannot make two
        # captures of one trace independent under the one-process policy.
        def reuse(receipts, timings):
            digest = next(row['trace_sha256'] for row in timings if row['run_id'] == 'baseline')
            for row in timings:
                if row['run_id'] == 'candidate':
                    row.update(trace_sha256=digest, capture_frame='other-' + row['capture_frame'])
        self.reject(reuse)

    def test_reused_underlying_trace_frame_with_distinct_capture_ids(self):
        self.reject(lambda r,t: [x.update(trace_sha256=t[0]['trace_sha256'])
                                 for x in t if x['run_id'] == 'candidate'])

    def test_missing_scene_revision(self):
        self.reject(lambda r,t: r[-1].pop('scene_revision'))

    def test_old_schema_does_not_authorize_measurement(self):
        self.reject(lambda r,t: [x.update(schema=2) for x in r])

    def test_same_stage_authoring_edit_is_rejected(self):
        self.reject(lambda r,t: r[-1]['scene_revision'].update(authoring=1))

    def test_same_stage_projection_change_is_rejected(self):
        self.reject(lambda r,t: r[-1]['scene_revision'].update(resident_binding=4))

    def test_same_stage_composition_change_is_rejected(self):
        self.reject(lambda r,t: r[-1]['scene_revision'].update(drained=1, visual_context='changed'))

    def test_stage_time_change_is_rejected(self):
        self.reject(lambda r,t: r[-1]['scene_revision'].update(stage_time_bits=1))

    def test_cross_run_stage_time_mismatch_is_rejected(self):
        self.reject(lambda r,t: [x['scene_revision'].update(stage_time_bits=1)
                                 for x in r if x['run_id'] == 'candidate'])

    def test_malformed_scene_revision_is_rejected(self):
        self.reject(lambda r,t: [x['scene_revision'].update(authoring=True)
                                 for x in r if x['run_id'] == 'candidate'])

    def test_later_scene_revision_numeric_boolean_is_rejected(self):
        self.reject(lambda r,t: r[-1]['scene_revision'].update(stage=True))

    def test_nonfinite_stage_time_is_rejected(self):
        self.reject(lambda r,t: [x['scene_revision'].update(stage_time_bits=0x7ff0000000000000)
                                 for x in r if x['run_id'] == 'candidate'])

    def test_admitted_warmup_scene_must_match_measurement(self):
        self.reject(lambda r,t: next(x for x in r if x['run_id']=='candidate'
                    and x['phase']=='warmup')['scene_revision'].update(authoring=1))

    def test_unadmitted_initial_warmup_is_still_allowed(self):
        receipts, timings = fixture()
        for row in receipts:
            if row['phase'] == 'warmup':
                row.update(scene_revision=None, valid=False, actual_mode=None)
        self.assertFalse(evaluate(receipts, timings, 3)['approved'])

    def test_truncated_measurement_tail(self):
        self.reject(lambda r,t: (r.pop(), t.pop()))

    def test_timing_without_receipt(self):
        self.reject(lambda r,t: t[-1].update(frame='999'))

    def test_unavailable_witness_invalidates_baseline_measurement(self):
        self.reject(
            lambda r, t: next(
                x for x in r if x['run_id'] == 'baseline' and x['phase'] == 'measurement'
            ).update(
                actual_mode=None,
                valid=False,
                reason='late occlusion dispatch witness unavailable',
                late_opaque_dispatch_encoded=False,
            )
        )

    def test_unavailable_witness_invalidates_depth_measurement(self):
        self.reject(
            lambda r, t: next(
                x for x in r if x['run_id'] == 'depth' and x['phase'] == 'measurement'
            ).update(
                actual_mode=None,
                valid=False,
                reason='late occlusion dispatch witness unavailable',
                late_opaque_dispatch_encoded=False,
            )
        )

    def test_unavailable_witness_invalidates_candidate_measurement(self):
        self.reject(
            lambda r, t: next(
                x for x in r if x['run_id'] == 'candidate' and x['phase'] == 'measurement'
            ).update(
                actual_mode=None,
                valid=False,
                reason='late occlusion dispatch witness unavailable',
                late_opaque_dispatch_encoded=False,
            )
        )


if __name__ == '__main__':
    unittest.main()
