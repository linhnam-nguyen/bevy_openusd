//! UsdSkel → CPU skinning.
//!
//! For a live viewer, CPU skinning through openusd's resolvers is the robust
//! choice: openusd owns the (subtle) skinning math — joint order remap, geom
//! bind transform, influence counts — and we just push the deformed points
//! back into the Bevy mesh at the current time. This sidesteps reconstructing
//! Bevy GPU skinning (inverse bind poses, joint entities, geom-bind) by hand,
//! and plugs straight into the [`StageTime`](crate::route::StageTime) loop.
//!

use openusd::gf;
use openusd::sdf::Path;
use openusd::usd::{Attribute, SchemaBase, Stage, TimeCode};
use openusd_schemas::skel::skinning::{
    BlendShapeWeighted, InbetweenRef, apply_blend_shapes, joint_local_to_skel_space,
    resolve_blend_shape_offsets, skinning_transforms,
};
use openusd_schemas::skel::{
    AnimMapper, AnimQuery, Animation, BindingAPI as SkelBindingAPI, BindingProperties, BlendShape,
    BlendShapeSchema, Root, Skeleton, SkeletonQuery, SkinningQuery,
};

use super::util::{read_float_vec, read_rel_first_target};

/// Static blend-shape payload copied into Bevy morph targets during
/// projection. Playback changes only `MeshMorphWeights`.
#[derive(Debug, Clone)]
pub(crate) struct BlendShapeData {
    pub requires_cpu: bool,
    pub(crate) names: Vec<String>,
    pub(crate) offsets: Vec<Vec<[f32; 3]>>,
    pub(crate) normal_offsets: Vec<Vec<[f32; 3]>>,
    pub(crate) point_indices: Vec<Vec<i32>>,
}

/// Whether `prim` carries skinning influences (i.e. is a skinned mesh).
pub fn is_skinned(stage: &Stage, prim: &Path) -> bool {
    read_float_vec(stage, prim, "primvars:skel:jointWeights")
        .map(|w| !w.is_empty())
        .unwrap_or(false)
        || stage.prim(prim.clone()).is_ok_and(|prim| {
            prim.attribute("primvars:skel:jointWeights")
                .num_time_samples()
                .is_ok_and(|count| count != 0)
        })
}

/// Whether `prim` binds any blend shapes (`skel:blendShapes`).
pub fn has_blend_shapes(stage: &Stage, prim: &Path) -> bool {
    SkelBindingAPI::get(stage, prim.clone())
        .ok()
        .flatten()
        .and_then(|b| b.blend_shapes().ok().flatten())
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// Whether the mesh's bound blend-shape *weights* may vary over time (so the
/// mesh must be re-morphed when [`StageTime`](crate::route::StageTime) moves).
pub fn blend_is_time_varying(stage: &Stage, mesh_path: &Path) -> bool {
    mesh_animation_query(stage, mesh_path).is_some_and(|anim| {
        anim.blend_shape_weights_might_be_time_varying()
            .unwrap_or(false)
    })
}

pub(crate) fn deformation_is_time_varying(stage: &Stage, mesh_path: &Path) -> bool {
    mesh_animation_query(stage, mesh_path).is_some_and(|anim| {
        anim.joint_transforms_might_be_time_varying()
            .unwrap_or(false)
            || anim
                .blend_shape_weights_might_be_time_varying()
                .unwrap_or(false)
    })
}

fn mesh_animation_query(stage: &Stage, mesh_path: &Path) -> Option<AnimQuery> {
    let binding = binding_of(stage, mesh_path)?;
    let skeleton = binding.skeleton.as_ref()?;
    let source = animation_source(stage, skeleton, &binding)?;
    AnimQuery::new(Animation::get(stage, source).ok()??).ok()
}

/// Apply the mesh's bound blend shapes to `rest` at `time`, per the canonical
/// UsdSkel pipeline (morph *before* skinning). Returns `None` when the mesh has
/// no effective (non-zero-weight) blend shapes, so the caller keeps `rest`.
///
/// Weights come from the bound `SkelAnimation`, mapped to the mesh's blend
/// shapes *by name* (the animation's `blendShapes` order need not match the
/// mesh's). Inbetween shapes are resolved via [`resolve_blend_shape_offsets`].
fn blend_shape_deform(
    stage: &Stage,
    mesh_path: &Path,
    rest: &[[f32; 3]],
    time: Option<f64>,
) -> Option<Vec<[f32; 3]>> {
    let api = SkelBindingAPI::get(stage, mesh_path.clone()).ok()??;
    let names = api
        .blend_shapes_attr()
        .cast::<Vec<String>>()
        .ok()
        .flatten()?;
    let targets = api.blend_shape_targets().ok()?;
    if names.is_empty() {
        return None;
    }

    // Resolve the weight vector from the bound animation (by-name mapping).
    let binding = binding_of(stage, mesh_path)?;
    let skel_path = binding.skeleton.clone()?;
    let anim_path = animation_source(stage, &skel_path, &binding)?;
    let anim_prim = Animation::get(stage, anim_path).ok()??;
    let anim = AnimQuery::new(anim_prim).ok()?;
    let order = anim.blend_shape_order();
    let weights = anim
        .blend_shape_weights(TimeCode::new(time.unwrap_or(0.0)))
        .ok()??;
    let weight_of = |name: &str| -> f32 {
        order
            .iter()
            .position(|n| n == name)
            .and_then(|i| weights.get(i).copied())
            .unwrap_or(0.0)
    };

    // Collect owned per-shape offset/index data so the `BlendShapeWeighted`
    // slices below can borrow it.
    let mut owned: Vec<(f32, Vec<gf::Vec3f>, Vec<i32>)> = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let w = weight_of(name);
        if w == 0.0 {
            continue;
        }
        let Some(target) = targets.get(i) else {
            continue;
        };
        let Ok(Some(bs)) = BlendShape::get(stage, target.clone()) else {
            continue;
        };
        let primary = bs.offsets().ok().flatten().unwrap_or_default();
        let point_indices = bs.point_indices().ok().flatten().unwrap_or_default();
        let inbetweens = bs.inbetweens().unwrap_or_default();
        if inbetweens.is_empty() {
            owned.push((w, primary, point_indices));
        } else {
            // Resolve inbetweens → effective offsets at `w`; apply at weight 1.
            let ib: Vec<(f32, Vec<gf::Vec3f>)> = inbetweens
                .iter()
                .filter_map(|ib| Some((ib.weight().ok()??, ib.offsets().ok()?.unwrap_or_default())))
                .collect();
            let ib_refs: Vec<InbetweenRef> = ib.iter().map(|(w, o)| (*w, o.as_slice())).collect();
            let Some(resolved) = resolve_blend_shape_offsets(w, &ib_refs, &primary) else {
                continue;
            };
            owned.push((1.0, resolved, point_indices));
        }
    }
    if owned.is_empty() {
        return None;
    }

    let shapes: Vec<BlendShapeWeighted> = owned
        .iter()
        .map(|(w, offsets, point_indices)| BlendShapeWeighted {
            weight: *w,
            offsets,
            point_indices,
        })
        .collect();
    let pts: Vec<gf::Vec3f> = rest.iter().map(|p| gf::Vec3f::from(*p)).collect();
    let morphed = apply_blend_shapes(&pts, &shapes)?;
    Some(morphed.into_iter().map(|v| [v.x, v.y, v.z]).collect())
}

/// The blend-shape-morphed points for `mesh_path` at `time`, for a mesh that has
/// blend shapes but no skinning. `None` if there's nothing to morph.
pub fn blend_shaped_points_at(
    stage: &Stage,
    mesh_path: &Path,
    time: Option<f64>,
) -> anyhow::Result<Option<Vec<[f32; 3]>>> {
    let Some(mesh) = super::geom::read_mesh(stage, mesh_path)? else {
        return Ok(None);
    };
    Ok(blend_shape_deform(stage, mesh_path, &mesh.points, time))
}

/// Walk `prim` and its ancestors for the first authored first-target of `rel`.
fn inherited_rel(stage: &Stage, prim: &Path, rel: &str) -> Option<String> {
    let mut cur = Some(prim.clone());
    while let Some(p) = cur {
        if let Ok(Some(t)) = read_rel_first_target(stage, &p, rel) {
            return Some(t);
        }
        cur = p.parent();
    }
    None
}

/// A mesh's `SkelBindingAPI` with the skeleton and animation targets it inherits.
pub(crate) struct MeshBinding {
    binding: SkelBindingAPI,
    skeleton: Option<Path>,
    animation_source: Option<Path>,
}

/// Resolve `skel:animationSource` authored directly on `skel_path` or inherited
/// from an ancestor (for fixtures/assets that author `rel skel:animationSource`
/// on `SkelRoot` without `apiSchemas = ["SkelBindingAPI"]`).
pub(crate) fn inherited_animation_source(stage: &Stage, skel_path: &Path) -> Option<Path> {
    inherited_rel(stage, skel_path, "skel:animationSource")
        .and_then(|s| openusd::sdf::path(&s).ok())
}

/// Resolve the SkelAnimation bound to the mesh: `skel:animationSource` is
/// authored on the *skeleton* (or inherited to it), not necessarily in the
/// mesh's own namespace — so resolve from the skeleton first, then fall back to
/// the mesh's binding.
fn animation_source(stage: &Stage, skel_path: &Path, mesh_binding: &MeshBinding) -> Option<Path> {
    inherited_animation_source(stage, skel_path).or_else(|| mesh_binding.animation_source.clone())
}

/// Resolve a mesh's binding and inherited skeleton / animation targets; only a
/// mesh inside a `SkelRoot` is bound.
pub(crate) fn binding_of(stage: &Stage, mesh_path: &Path) -> Option<MeshBinding> {
    let binding = SkelBindingAPI::get(stage, mesh_path.clone()).ok()??;
    Root::find(binding.prim()).ok()??;
    let target = |name| {
        inherited_rel(stage, mesh_path, name).and_then(|path| openusd::sdf::path(&path).ok())
    };
    Some(MeshBinding {
        skeleton: target("skel:skeleton"),
        animation_source: target("skel:animationSource"),
        binding,
    })
}

/// Resolve the typed animation source for one skinned mesh without exposing
/// the binding-discovery implementation to application cache adapters.
pub fn animation_query_for_mesh(stage: &Stage, mesh_path: &Path) -> Option<AnimQuery> {
    let binding = binding_of(stage, mesh_path)?;
    let skel_path = binding.skeleton.clone()?;
    let anim_path = animation_source(stage, &skel_path, &binding)?;
    let anim_prim = Animation::get(stage, anim_path).ok()??;
    AnimQuery::new(anim_prim).ok()
}

/// Read primary blend-shape offsets once. Inbetween evaluation remains on the
/// CPU compatibility route; native playback uses these static primary targets.
pub(crate) fn blend_shape_data(stage: &Stage, mesh_path: &Path) -> Option<BlendShapeData> {
    let api = SkelBindingAPI::get(stage, mesh_path.clone()).ok()??;
    let names = api
        .blend_shapes_attr()
        .cast::<Vec<String>>()
        .ok()
        .flatten()?;
    let targets = api.blend_shape_targets().ok()?;
    let mut data = BlendShapeData {
        requires_cpu: false,
        names: Vec::new(),
        offsets: Vec::new(),
        normal_offsets: Vec::new(),
        point_indices: Vec::new(),
    };
    for (index, name) in names.iter().enumerate() {
        let Some(target) = targets.get(index) else {
            continue;
        };
        let Ok(Some(shape)) = BlendShape::get(stage, target.clone()) else {
            continue;
        };
        data.requires_cpu |= shape
            .authored_inbetweens()
            .map_or(true, |shapes| !shapes.is_empty());
        data.names.push(name.clone());
        data.offsets.push(
            shape
                .offsets()
                .ok()
                .flatten()
                .unwrap_or_default()
                .into_iter()
                .map(|v| [v.x, v.y, v.z])
                .collect(),
        );
        data.normal_offsets.push(
            shape
                .normal_offsets()
                .ok()
                .flatten()
                .unwrap_or_default()
                .into_iter()
                .map(|v| [v.x, v.y, v.z])
                .collect(),
        );
        data.point_indices
            .push(shape.point_indices().ok().flatten().unwrap_or_default());
    }
    (!data.names.is_empty()).then_some(data)
}

/// Whether the skinned mesh's bound SkelAnimation may vary over time (so the
/// mesh must be resampled when [`StageTime`](crate::route::StageTime) moves).
pub fn skin_is_time_varying(stage: &Stage, mesh_path: &Path) -> bool {
    mesh_animation_query(stage, mesh_path).is_some_and(|anim| {
        anim.joint_transforms_might_be_time_varying()
            .unwrap_or(false)
    })
}

/// The skinned mesh points for `mesh_path` at `time` (`None` = rest/default),
/// or `None` if the prim isn't a resolvable skinned mesh. The result is in the
/// mesh's local space — a drop-in replacement for its rest `points`.
pub fn skinned_points_at(
    stage: &Stage,
    mesh_path: &Path,
    time: Option<f64>,
) -> anyhow::Result<Option<Vec<[f32; 3]>>> {
    let Some(binding) = binding_of(stage, mesh_path) else {
        return Ok(None);
    };

    let Some(skel_path) = binding.skeleton.clone() else {
        return Ok(None);
    };
    let Some(skeleton) = Skeleton::get(stage, skel_path.clone())? else {
        return Ok(None);
    };
    let Some(resolver) = SkeletonQuery::new(&skeleton)? else {
        return Ok(None);
    };
    let authored = |attribute: Attribute| -> anyhow::Result<Option<Attribute>> {
        Ok(attribute.has_authored_value()?.then_some(attribute))
    };
    let api = &binding.binding;
    let properties = BindingProperties {
        joint_indices: authored(api.joint_indices_attr())?,
        joint_weights: authored(api.joint_weights_attr())?,
        skinning_method: authored(api.skinning_method_attr())?,
        geom_bind_transform: authored(api.geom_bind_transform_attr())?,
        joints: authored(api.joints_attr())?,
        ..BindingProperties::default()
    };
    let skinning = SkinningQuery::new(
        api.prim().clone(),
        properties,
        resolver.joint_order().to_vec(),
        Vec::<String>::new(),
    )?;
    if !skinning.has_joint_influences() {
        return Ok(None);
    }

    // Joint-local transforms at `time`: from the bound SkelAnimation, else the
    // skeleton's rest pose (which yields the undeformed mesh).
    let rest = || -> Vec<gf::Mat4d> {
        resolver
            .rest_local_transforms()
            .map(<[_]>::to_vec)
            .unwrap_or_default()
    };
    let anim_path = animation_source(stage, &skel_path, &binding);
    let locals: Vec<gf::Mat4d> = match anim_path {
        Some(anim_path) => match Animation::get(stage, anim_path)? {
            Some(anim_prim) => {
                let anim = AnimQuery::new(anim_prim)?;
                let tc = TimeCode::new(time.unwrap_or(0.0));
                match anim.joint_local_transforms(tc)? {
                    Some(l) if l.len() == anim.joint_order().len() => {
                        let mapper = AnimMapper::new(anim.joint_order(), resolver.joint_order());
                        if mapper.is_identity() {
                            l
                        } else {
                            let mut target = rest();
                            if target.len() == resolver.joint_order().len()
                                && mapper.remap_into(&l, &mut target)
                            {
                                target
                            } else {
                                mapper.remap(&l, gf::Mat4d::IDENTITY)
                            }
                        }
                    }
                    _ => rest(),
                }
            }
            None => rest(),
        },
        None => rest(),
    };
    let Some(skel) = joint_local_to_skel_space(&locals, resolver.topology(), None) else {
        return Ok(None);
    };
    let Some(inverse) = resolver.inverse_bind_transforms() else {
        return Ok(None);
    };
    let Some(skel_xforms) = skinning_transforms(&skel, inverse) else {
        return Ok(None);
    };
    let pose = openusd_schemas::skel::Pose::from(skel_xforms);

    let Some(mesh) = super::geom::read_mesh(stage, mesh_path)? else {
        return Ok(None);
    };
    // Canonical UsdSkel order: morph blend shapes first, then skin the result.
    let rest_pts = blend_shape_deform(stage, mesh_path, &mesh.points, time).unwrap_or(mesh.points);
    let pts: Vec<gf::Vec3f> = rest_pts.iter().map(|p| gf::Vec3f::from(*p)).collect();
    if let Some(skinned) =
        skinning.skinned_points(&pose, &pts, TimeCode::new(time.unwrap_or(0.0)))?
    {
        Ok(Some(skinned.into_iter().map(|v| [v.x, v.y, v.z]).collect()))
    } else {
        Ok(None)
    }
}

/// Selection uses an explicit evaluated pose, never a permissive rest-pose
/// fallback. Work is charged after decoding each source array and before
/// deformation. The application owns the stage/time revision fence.
fn charge_selection_work(remaining: &mut usize, amount: usize) -> Option<()> {
    *remaining = remaining.checked_sub(amount)?;
    Some(())
}

/// The renderer's native skinning route accepts one to sixteen normalized
/// influences. Reject ambiguous/malformed bindings instead of truncating.
/// This evaluates the canonical USD geometry; renderer-specific numerical
/// equivalence is a separate qualification obligation.
pub(crate) fn selection_deformed_points(
    stage: &Stage,
    mesh_path: &Path,
    rest_points: &[[f32; 3]],
    time: f64,
    remaining: &mut usize,
) -> Option<Vec<[f32; 3]>> {
    if !time.is_finite() || rest_points.is_empty() {
        return None;
    }
    let binding = binding_of(stage, mesh_path)?;
    let skeleton_path = binding.skeleton.as_ref()?;
    let skeleton = Skeleton::get(stage, skeleton_path.clone()).ok()??;
    let resolver = SkeletonQuery::new(&skeleton).ok()??;
    let joint_count = resolver.joint_order().len();
    if joint_count == 0 || joint_count > usize::from(u16::MAX) + 1 {
        return None;
    }
    charge_selection_work(remaining, joint_count.checked_mul(64)?)?;
    let api = &binding.binding;
    let authored = |attribute: Attribute| -> Option<Option<Attribute>> {
        Some(attribute.has_authored_value().ok()?.then_some(attribute))
    };
    let indices = authored(api.joint_indices_attr())?;
    let weights = authored(api.joint_weights_attr())?;
    if indices.is_some() != weights.is_some() {
        return None;
    }
    let skinned = indices.is_some();
    let animation = match animation_source(stage, skeleton_path, &binding) {
        Some(path) => Some(AnimQuery::new(Animation::get(stage, path).ok()??).ok()?),
        None => None,
    };
    let morphed =
        selection_morph_points(stage, api, animation.as_ref(), rest_points, time, remaining)?;
    if !skinned {
        return Some(morphed);
    }
    // Native and extended routes share the same validated joint influence
    // census. Time-varying influence arrays are not a supported native route.
    for attr in [indices.as_ref()?, weights.as_ref()?] {
        if attr.num_time_samples().ok()? != 0 {
            return None;
        }
    }
    let properties = BindingProperties {
        joint_indices: indices,
        joint_weights: weights,
        skinning_method: authored(api.skinning_method_attr())?,
        geom_bind_transform: authored(api.geom_bind_transform_attr())?,
        joints: authored(api.joints_attr())?,
        ..BindingProperties::default()
    };
    let skinning = SkinningQuery::new(
        api.prim().clone(),
        properties,
        resolver.joint_order().to_vec(),
        Vec::<String>::new(),
    )
    .ok()?;
    if !skinning.has_joint_influences()
        || skinning.skinning_method().ok()?
            != Some(openusd_schemas::skel::SkinningMethod::ClassicLinear)
        || skinning.geom_bind_transform(None).ok()? != gf::Mat4d::IDENTITY
        || skinning
            .geom_bind_transform_attr()
            .is_some_and(|attr| attr.num_time_samples().map_or(true, |count| count != 0))
    {
        return None;
    }
    let order = skinning.joint_order().unwrap_or(&[]);
    let selected_count = if order.is_empty() {
        joint_count
    } else {
        order.len()
    };
    if !order.is_empty() {
        let joint_names = resolver
            .joint_order()
            .iter()
            .collect::<std::collections::HashSet<_>>();
        let mut seen = std::collections::HashSet::new();
        if order
            .iter()
            .any(|name| !joint_names.contains(name) || !seen.insert(name))
        {
            return None;
        }
    }
    let width = skinning.influences_per_component().max(1);
    let input_count = if skinning.is_rigidly_deformed() {
        1
    } else {
        rest_points.len()
    };
    charge_selection_work(remaining, input_count.checked_mul(width)?.checked_mul(2)?)?;
    charge_selection_work(
        remaining,
        rest_points.len().checked_mul(width)?.checked_mul(16)?,
    )?;
    // This existing production validator distinguishes Standard4/Extended16
    // from malformed or truncated influence sets. No new approximation.
    crate::mesh::skin_fidelity(&skinning, rest_points.len(), selected_count).ok()?;
    let rest = resolver.rest_local_transforms()?;
    let inverse = resolver.inverse_bind_transforms()?;
    if rest.len() != joint_count
        || inverse.len() != joint_count
        || rest
            .iter()
            .chain(inverse)
            .any(|matrix| matrix.0.iter().any(|v| !v.is_finite()))
    {
        return None;
    }
    let locals = if let Some(anim) = animation.as_ref() {
        let order = anim.joint_order();
        charge_selection_work(remaining, order.len().checked_mul(64)?)?;
        let joint_names = resolver
            .joint_order()
            .iter()
            .collect::<std::collections::HashSet<_>>();
        let mut seen = std::collections::HashSet::new();
        if order
            .iter()
            .any(|name| !joint_names.contains(name) || !seen.insert(name))
        {
            return None;
        }
        if order.is_empty() {
            rest.to_vec()
        } else {
            let sampled = anim.joint_local_transforms(TimeCode::new(time)).ok()??;
            if sampled.len() != order.len() {
                return None;
            }
            let mapper = AnimMapper::new(order, resolver.joint_order());
            let mut mapped = rest.to_vec();
            if !mapper.remap_into(&sampled, &mut mapped) {
                return None;
            }
            mapped
        }
    } else {
        rest.to_vec()
    };
    if locals.len() != joint_count || locals.iter().any(|m| m.0.iter().any(|v| !v.is_finite())) {
        return None;
    }
    let skel = joint_local_to_skel_space(&locals, resolver.topology(), None)?;
    let transforms = skinning_transforms(&skel, inverse)?;
    if transforms.len() != joint_count
        || transforms
            .iter()
            .any(|m| m.0.iter().any(|v| !v.is_finite()))
    {
        return None;
    }
    let pose = openusd_schemas::skel::Pose::from(transforms);
    let points = morphed.into_iter().map(gf::Vec3f::from).collect::<Vec<_>>();
    let evaluated = skinning
        .skinned_points(&pose, &points, TimeCode::new(time))
        .ok()??;
    if evaluated.len() != rest_points.len() {
        return None;
    }
    let evaluated = evaluated
        .into_iter()
        .map(|p| [p.x, p.y, p.z])
        .collect::<Vec<_>>();
    evaluated
        .iter()
        .flatten()
        .all(|v| v.is_finite())
        .then_some(evaluated)
}

fn selection_morph_points(
    stage: &Stage,
    api: &SkelBindingAPI,
    animation: Option<&AnimQuery>,
    rest: &[[f32; 3]],
    time: f64,
    remaining: &mut usize,
) -> Option<Vec<[f32; 3]>> {
    let names = api
        .blend_shapes_attr()
        .cast::<Vec<String>>()
        .ok()?
        .unwrap_or_default();
    let targets = api.blend_shape_targets().ok()?;
    if names.len() != targets.len() {
        return None;
    }
    charge_selection_work(remaining, rest.len())?;
    if names.is_empty() {
        return Some(rest.to_vec());
    }
    if names.len() > bevy::mesh::morph::MAX_MORPH_WEIGHTS {
        return None;
    }
    let anim = animation?;
    let order = anim.blend_shape_order();
    let weights = anim.blend_shape_weights(TimeCode::new(time)).ok()??;
    if order.len() != weights.len() || weights.iter().any(|w| !w.is_finite()) {
        return None;
    }
    charge_selection_work(remaining, order.len().checked_add(names.len())?)?;
    let mut by_name = std::collections::HashMap::new();
    for (name, weight) in order.iter().zip(weights) {
        if by_name.insert(name.as_str(), weight).is_some() {
            return None;
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut owned: Vec<(f32, Vec<gf::Vec3f>, Vec<i32>)> = Vec::new();
    for (name, target) in names.iter().zip(targets) {
        if !seen.insert(name) {
            return None;
        }
        let weight = by_name.get(name.as_str()).copied().unwrap_or(0.0);
        let shape = BlendShape::get(stage, target).ok()??;
        let offsets = shape.offsets().ok()??;
        let indices = shape.point_indices().ok()?.unwrap_or_default();
        let count = if indices.is_empty() {
            rest.len()
        } else {
            indices.len()
        };
        charge_selection_work(remaining, offsets.len().checked_add(indices.len())?)?;
        if offsets.len() != count
            || offsets
                .iter()
                .any(|v| !v.x.is_finite() || !v.y.is_finite() || !v.z.is_finite())
        {
            return None;
        }
        let mut unique = std::collections::HashSet::new();
        if indices
            .iter()
            .any(|&i| usize::try_from(i).map_or(true, |i| i >= rest.len() || !unique.insert(i)))
        {
            return None;
        }
        // Inbetween interpolation uses the same canonical OpenUSD helper as
        // SkinRoute; every authored input is validated, never silently skipped.
        let inbetweens = shape.inbetweens().ok()?;
        let mut samples = Vec::new();
        let mut sample_weights = std::collections::HashSet::new();
        for entry in inbetweens {
            let w = entry.weight().ok()??;
            let o = entry.offsets().ok()??;
            charge_selection_work(remaining, o.len().checked_add(1)?)?;
            if !w.is_finite()
                || o.len() != count
                || o.iter()
                    .any(|v| !v.x.is_finite() || !v.y.is_finite() || !v.z.is_finite())
                || !sample_weights.insert(if w == 0.0 { 0 } else { w.to_bits() })
            {
                return None;
            }
            samples.push((w, o));
        }
        if weight == 0.0 {
            continue;
        }
        charge_selection_work(remaining, count.checked_mul(4)?)?;
        if samples.is_empty() {
            owned.push((weight, offsets, indices));
        } else {
            let refs: Vec<InbetweenRef> = samples.iter().map(|(w, o)| (*w, o.as_slice())).collect();
            let resolved = resolve_blend_shape_offsets(weight, &refs, &offsets)?;
            owned.push((1.0, resolved, indices));
        }
    }
    if owned.is_empty() {
        return Some(rest.to_vec());
    }
    let shapes: Vec<BlendShapeWeighted> = owned
        .iter()
        .map(|(weight, offsets, indices)| BlendShapeWeighted {
            weight: *weight,
            offsets,
            point_indices: indices,
        })
        .collect();
    let points = rest
        .iter()
        .copied()
        .map(gf::Vec3f::from)
        .collect::<Vec<_>>();
    let morphed = apply_blend_shapes(&points, &shapes)?;
    if morphed.len() != rest.len() {
        return None;
    }
    let morphed = morphed
        .into_iter()
        .map(|p| [p.x, p.y, p.z])
        .collect::<Vec<_>>();
    morphed
        .iter()
        .flatten()
        .all(|v| v.is_finite())
        .then_some(morphed)
}
