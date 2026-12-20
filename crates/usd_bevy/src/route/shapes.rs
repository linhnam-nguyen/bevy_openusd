//! Shapes route (SCHEMA_INTEGRATION Phase B): USD geom shape prims
//! (`Cube`/`Sphere`/`Cylinder`/`Capsule`/`Cone`/`Plane`) → Bevy primitive
//! meshes. Reads through openusd's `geom` shape schemas.
//!
//! USD's `Cylinder`/`Cone`/`Capsule`/`Plane` carry an `axis` (default `Z`);
//! Bevy primitives are `Y`-aligned, so the generated mesh is rotated to match.
//! Registered before the material route, which then binds a real material.

use bevy::prelude::*;
use std::f32::consts::FRAC_PI_2;

use openusd::vt::Value;
use openusd_schemas::geom::{
    Capsule, CapsuleSchema, Cone, ConeSchema, Cube, CubeSchema, Cylinder, CylinderSchema, Plane,
    PlaneSchema, Sphere, SphereSchema,
};

use crate::read::shade::read_material_binding;

use super::{PrimRoute, RouteCtx, track_mesh_projection};

/// Maps USD geometric shapes to Bevy primitive meshes.
pub struct ShapesRoute;

fn f32_attr(attr: openusd::usd::Attribute, default: f32) -> f32 {
    match attr.get::<Value>() {
        Ok(Some(Value::Double(d))) => d as f32,
        Ok(Some(Value::Float(f))) => f,
        _ => default,
    }
}

/// Rotation taking a `Y`-aligned Bevy primitive onto the USD `axis` token.
fn axis_rotation(attr: openusd::usd::Attribute) -> Quat {
    let axis = match attr.get::<Value>() {
        Ok(Some(Value::Token(t))) => t.as_str().to_string(),
        _ => "Z".to_string(), // USD default axis
    };
    match axis.as_str() {
        "X" => Quat::from_rotation_z(-FRAC_PI_2), // +Y → +X
        "Z" => Quat::from_rotation_x(FRAC_PI_2),  // +Y → +Z
        _ => Quat::IDENTITY,                      // "Y"
    }
}

fn shape_mesh(ctx: &RouteCtx) -> Option<Mesh> {
    let stage = ctx.stage;
    let p = ctx.path.clone();
    match ctx.type_name.as_deref()? {
        "Cube" => {
            let cube = Cube::get(stage, p).ok()??;
            let size = f32_attr(cube.size_attr(), 2.0);
            Some(Mesh::from(Cuboid::from_length(size)))
        }
        "Sphere" => {
            let sphere = Sphere::get(stage, p).ok()??;
            let r = f32_attr(sphere.radius_attr(), 1.0);
            Some(Mesh::from(bevy::prelude::Sphere::new(r)))
        }
        "Cylinder" => {
            let cyl = Cylinder::get(stage, p).ok()??;
            let r = f32_attr(cyl.radius_attr(), 1.0);
            let h = f32_attr(cyl.height_attr(), 2.0);
            let mesh = Mesh::from(bevy::prelude::Cylinder::new(r, h));
            Some(mesh.rotated_by(axis_rotation(cyl.axis_attr())))
        }
        "Capsule" => {
            let cap = Capsule::get(stage, p).ok()??;
            let r = f32_attr(cap.radius_attr(), 0.5);
            let h = f32_attr(cap.height_attr(), 1.0);
            let mesh = Mesh::from(Capsule3d::new(r, h));
            Some(mesh.rotated_by(axis_rotation(cap.axis_attr())))
        }
        "Cone" => {
            let cone = Cone::get(stage, p).ok()??;
            let r = f32_attr(cone.radius_attr(), 1.0);
            let h = f32_attr(cone.height_attr(), 2.0);
            let mesh = Mesh::from(bevy::prelude::Cone::new(r, h));
            Some(mesh.rotated_by(axis_rotation(cone.axis_attr())))
        }
        "Plane" => {
            let plane = Plane::get(stage, p).ok()??;
            let w = f32_attr(plane.width_attr(), 1.0);
            let l = f32_attr(plane.length_attr(), 1.0);
            let mesh = Mesh::from(Rectangle::new(w, l));
            // Rectangle lies in the XY plane (normal +Z); USD plane's normal is
            // its `axis`. Rotate XY→ the axis plane.
            Some(mesh.rotated_by(axis_rotation(plane.axis_attr())))
        }
        _ => None,
    }
}

/// Selection uses the same procedural geometry as the renderer, but rejects
/// invalid dimensions before asking Bevy to construct a mesh. No authored
/// USD state or render assets are changed by this read.
pub(crate) fn qualified_selection_shape_mesh(ctx: &RouteCtx) -> Option<Mesh> {
    let prim = ctx.stage.prim(ctx.path.clone()).ok()?;
    let dimensions: &[(&str, f32)] = match ctx.type_name.as_deref()? {
        "Cube" => &[("size", 2.0)],
        "Sphere" => &[("radius", 1.0)],
        "Cylinder" | "Cone" => &[("radius", 1.0), ("height", 2.0)],
        "Capsule" => &[("radius", 0.5), ("height", 1.0)],
        "Plane" => &[("width", 1.0), ("length", 1.0)],
        _ => return None,
    };
    if dimensions.iter().any(|&(name, default)| {
        let value = f32_attr(prim.attribute(name), default);
        !value.is_finite() || value <= 0.0
    }) {
        return None;
    }
    shape_mesh(ctx)
}

fn shape_patch_relevant(changed: &[&str]) -> bool {
    changed.is_empty()
        || changed.iter().any(|property| {
            matches!(
                *property,
                "size" | "radius" | "height" | "width" | "length" | "axis"
            )
        })
}

impl PrimRoute for ShapesRoute {
    fn matches(&self, ctx: &RouteCtx) -> bool {
        matches!(
            ctx.type_name.as_deref(),
            Some("Cube" | "Sphere" | "Cylinder" | "Capsule" | "Cone" | "Plane")
        )
    }

    fn project(&self, ctx: &RouteCtx, world: &mut World, entity: Entity) {
        if world.get_resource::<Assets<Mesh>>().is_none()
            || world.get_resource::<Assets<StandardMaterial>>().is_none()
        {
            return;
        }
        let Some(mesh) = shape_mesh(ctx) else {
            return;
        };
        let mesh_handle = super::cache::intern_mesh(world, mesh);
        let material = if super::material::needs_placeholder_material(world, entity)
            && read_material_binding(ctx.stage, ctx.path)
                .ok()
                .flatten()
                .is_none()
        {
            Some(super::fallback_material(world))
        } else {
            None
        };
        let projected = if let Ok(mut e) = world.get_entity_mut(entity) {
            e.insert(Mesh3d(mesh_handle));
            if let Some(material) = material {
                e.insert(MeshMaterial3d(material));
            }
            true
        } else {
            false
        };
        if projected {
            let mesh = world.get::<Mesh3d>(entity).map(|mesh| mesh.0.clone());
            if let Some(mesh) = mesh {
                track_mesh_projection(world, entity, &mesh);
            }
        }
    }

    fn patch(&self, ctx: &RouteCtx, world: &mut World, entity: Entity, changed: &[&str]) {
        if shape_patch_relevant(changed) {
            self.project(ctx, world, entity);
        }
    }
}
