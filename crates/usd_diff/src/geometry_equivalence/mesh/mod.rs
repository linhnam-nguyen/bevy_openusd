//! Progressive physical equivalence for polygonal UsdGeomMesh geometry.

mod decode;
mod surface;
mod topology;

use usd_model::{GeometryEquivalenceMethod, GeometryEquivalenceOutcome};

use self::decode::{decode_mesh_faces, triangulate_faces};
use self::surface::evaluate_bidirectional_surface;
use super::normalize::{
    SliceView, UnitFactors, decode_bool, decode_token, meters_to_nanometers_clamped,
    opt_canonical_value_eq, quantize_point_meters,
};
use super::spatial::{Aabb3, Vec3, rotate_slice};

const SUBDIVISION_MODIFIER_ATTRS: [&str; 8] = [
    "creaseIndices",
    "creaseLengths",
    "creaseSharpnesses",
    "cornerIndices",
    "cornerSharpnesses",
    "interpolateBoundary",
    "faceVaryingLinearInterpolation",
    "triangleSubdivisionRule",
];

/// Evaluates progressive `Mesh` equivalence at one slice, returning the outcome
/// together with the normalized target AABB when available.
#[must_use]
pub(super) fn evaluate_mesh_slice(
    baseline: &SliceView<'_>,
    target: &SliceView<'_>,
    units: &UnitFactors,
    tolerance_nanometers: u64,
    tolerance_meters: f64,
) -> (GeometryEquivalenceOutcome, Option<Aabb3>) {
    let subdivision_scheme = match check_mesh_semantic_attributes(baseline, target) {
        Ok(scheme) => scheme,
        Err(outcome) => return (outcome, None),
    };

    // Active subdivision surfaces depend on control-cage vertex sharing, crease/corner
    // index bindings, and hole-face neighbor valence; fail closed before Stage 3.
    if let Some(scheme) = subdivision_scheme
        && scheme != "none"
    {
        return (
            GeometryEquivalenceOutcome::Uncertain {
                reason: format!(
                    "active subdivisionScheme '{scheme}' cannot be proved equivalent across differing control-cage representations"
                ),
            },
            None,
        );
    }

    let base_mesh = match decode_mesh_faces(baseline, units.baseline_meters_per_unit) {
        Ok(mesh) => mesh,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_mesh = match decode_mesh_faces(target, units.target_meters_per_unit) {
        Ok(mesh) => mesh,
        Err(reason) => return (GeometryEquivalenceOutcome::Uncertain { reason }, None),
    };
    let target_aabb = target_mesh.aabb;

    if base_mesh.faces.is_empty() && target_mesh.faces.is_empty() {
        return (
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method: GeometryEquivalenceMethod::CanonicalMeshFaceSignature,
                max_observed_deviation_nanometers: 0,
            },
            None,
        );
    }
    if base_mesh.faces.is_empty() || target_mesh.faces.is_empty() {
        return (
            GeometryEquivalenceOutcome::Changed {
                reason: "mesh changed between empty and non-empty face set".to_owned(),
                observed_deviation_nanometers: None,
            },
            target_aabb,
        );
    }

    // Stage 3: CanonicalMeshFaceSignature.
    if let Some(max_dev_m) = try_canonical_mesh_face_signature(
        &base_mesh.faces,
        &target_mesh.faces,
        tolerance_nanometers,
        tolerance_meters,
    ) {
        return (
            GeometryEquivalenceOutcome::ProvenEquivalent {
                method: GeometryEquivalenceMethod::CanonicalMeshFaceSignature,
                max_observed_deviation_nanometers: meters_to_nanometers_clamped(
                    max_dev_m,
                    tolerance_nanometers,
                ),
            },
            target_aabb,
        );
    }

    // Triangulation for Stage 4.
    let tris_a = match triangulate_faces(&base_mesh.faces, tolerance_meters) {
        Ok(tris) => tris,
        Err(reason) => {
            return (
                GeometryEquivalenceOutcome::Uncertain { reason },
                target_aabb,
            );
        }
    };
    let tris_b = match triangulate_faces(&target_mesh.faces, tolerance_meters) {
        Ok(tris) => tris,
        Err(reason) => {
            return (
                GeometryEquivalenceOutcome::Uncertain { reason },
                target_aabb,
            );
        }
    };

    // Stage 4: BidirectionalSurfaceEquivalence.
    let outcome = evaluate_bidirectional_surface(
        &tris_a,
        &tris_b,
        base_mesh.aabb,
        target_mesh.aabb,
        tolerance_nanometers,
        tolerance_meters,
    );
    (outcome, target_aabb)
}

fn check_mesh_semantic_attributes<'a>(
    baseline: &SliceView<'a>,
    target: &SliceView<'a>,
) -> Result<Option<&'a str>, GeometryEquivalenceOutcome> {
    let base_ds = match baseline.attr_value("doubleSided") {
        None => false,
        Some(v) => decode_bool(v).ok_or_else(|| GeometryEquivalenceOutcome::Uncertain {
            reason: "mesh doubleSided attribute is not a boolean".to_owned(),
        })?,
    };
    let target_ds = match target.attr_value("doubleSided") {
        None => false,
        Some(v) => decode_bool(v).ok_or_else(|| GeometryEquivalenceOutcome::Uncertain {
            reason: "mesh doubleSided attribute is not a boolean".to_owned(),
        })?,
    };
    if base_ds != target_ds {
        return Err(GeometryEquivalenceOutcome::Changed {
            reason: "mesh doubleSided attribute changed".to_owned(),
            observed_deviation_nanometers: None,
        });
    }

    let base_scheme = match baseline.attr_value("subdivisionScheme") {
        None => None,
        Some(v) => Some(
            decode_token(v).ok_or_else(|| GeometryEquivalenceOutcome::Uncertain {
                reason: "mesh subdivisionScheme attribute is not a token".to_owned(),
            })?,
        ),
    };
    let target_scheme = match target.attr_value("subdivisionScheme") {
        None => None,
        Some(v) => Some(
            decode_token(v).ok_or_else(|| GeometryEquivalenceOutcome::Uncertain {
                reason: "mesh subdivisionScheme attribute is not a token".to_owned(),
            })?,
        ),
    };
    if base_scheme != target_scheme {
        return Err(GeometryEquivalenceOutcome::Changed {
            reason: format!(
                "mesh subdivisionScheme changed from {:?} to {:?}",
                base_scheme, target_scheme
            ),
            observed_deviation_nanometers: None,
        });
    }

    for attr_name in SUBDIVISION_MODIFIER_ATTRS {
        if !opt_canonical_value_eq(baseline.attr_value(attr_name), target.attr_value(attr_name)) {
            return Err(GeometryEquivalenceOutcome::Changed {
                reason: format!("mesh subdivision attribute '{attr_name}' changed"),
                observed_deviation_nanometers: None,
            });
        }
    }

    Ok(target_scheme)
}

struct CanonicalFace {
    quantized: Vec<[u64; 3]>,
    exact: Vec<Vec3>,
}

fn try_canonical_mesh_face_signature(
    base_faces: &[Vec<Vec3>],
    target_faces: &[Vec<Vec3>],
    tolerance_nanometers: u64,
    tolerance_meters: f64,
) -> Option<f64> {
    if base_faces.len() != target_faces.len() {
        return None;
    }

    let mut base_canon = canonicalize_faces(base_faces, tolerance_nanometers)?;
    let mut target_canon = canonicalize_faces(target_faces, tolerance_nanometers)?;
    base_canon.sort_by(|a, b| a.quantized.cmp(&b.quantized));
    target_canon.sort_by(|a, b| a.quantized.cmp(&b.quantized));

    let mut max_dev_m: f64 = 0.0;
    for (fa, fb) in base_canon.iter().zip(target_canon.iter()) {
        if fa.quantized != fb.quantized {
            return None;
        }
        for (&pa, &pb) in fa.exact.iter().zip(fb.exact.iter()) {
            let d = pa.distance(pb);
            if d > tolerance_meters {
                return None;
            }
            max_dev_m = max_dev_m.max(d);
        }
    }
    Some(max_dev_m)
}

fn canonicalize_faces(
    faces: &[Vec<Vec3>],
    tolerance_nanometers: u64,
) -> Option<Vec<CanonicalFace>> {
    let mut out = Vec::with_capacity(faces.len());
    for ring in faces {
        let q_ring: Vec<[u64; 3]> = ring
            .iter()
            .map(|&v| quantize_point_meters(v, tolerance_nanometers))
            .collect::<Option<Vec<_>>>()?;

        let mut best_start = 0;
        let mut best_q = q_ring.clone();
        for start in 1..q_ring.len() {
            let rotated = rotate_slice(&q_ring, start);
            if rotated < best_q {
                best_q = rotated;
                best_start = start;
            }
        }
        let best_exact = rotate_slice(ring, best_start);
        out.push(CanonicalFace {
            quantized: best_q,
            exact: best_exact,
        });
    }
    Some(out)
}
