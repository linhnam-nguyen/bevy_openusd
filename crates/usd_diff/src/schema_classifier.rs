//! Table-driven USD schema and field classification for the typed change engine.

use usd_model::{ChangeCategory, TechnicalSpecKind};

/// Result of classifying one authored USD field or spec into a [`ChangeCategory`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FieldClassification {
    pub category: ChangeCategory,
    pub is_unclassified: bool,
    pub reason: String,
}

/// Complete schema and ownership context required to classify an authored field.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClassificationContext<'a> {
    pub spec_kind: TechnicalSpecKind,
    pub prim_type_name: Option<&'a str>,
    pub prim_api_schemas: &'a [String],
    pub field_name: &'a str,
    pub usd_type_name: Option<&'a str>,
    pub is_custom: bool,
    pub has_ordered_targets: bool,
    pub connection_targets_changed: bool,
    pub is_unsupported_value: bool,
    pub is_type_record_owner: bool,
    pub verified_type_attribute: Option<&'a str>,
}

/// Returns `true` when `type_name` identifies a USD shading or material prim.
#[must_use]
pub(crate) fn is_shared_material_prim(type_name: Option<&str>) -> bool {
    matches!(type_name, Some("Material" | "Shader" | "NodeGraph"))
}

/// Classifies an authored USD field using spec kind, owning prim schema,
/// applied API schemas, and registered Sdf/USD field semantics.
#[must_use]
pub(crate) fn classify_field(ctx: &ClassificationContext<'_>) -> FieldClassification {
    if ctx.is_unsupported_value {
        return FieldClassification {
            category: ChangeCategory::Other,
            is_unclassified: true,
            reason: format!(
                "unsupported USD field value on '{}' preserved as unclassified",
                ctx.field_name
            ),
        };
    }

    if ctx.is_type_record_owner {
        return classified(
            ChangeCategory::Type,
            "authored spec owned by verified engineering type record",
        );
    }

    if ctx.spec_kind == TechnicalSpecKind::Attribute
        && ctx.verified_type_attribute == Some(ctx.field_name)
    {
        return classified(
            ChangeCategory::Type,
            "verified engineering type attribution attribute",
        );
    }

    if is_schema_and_kind_field(ctx.field_name) {
        return classified(
            ChangeCategory::SchemaAndKind,
            "USD prim schema, specifier, or kind metadata",
        );
    }

    if is_composition_field(ctx.field_name) {
        return classified(
            ChangeCategory::Composition,
            "USD composition arc or variant field",
        );
    }

    if is_hierarchy_field(ctx.field_name) {
        return classified(
            ChangeCategory::Hierarchy,
            "USD hierarchy ordering, relocates, or defaultPrim field",
        );
    }

    if is_visibility_and_state_field(ctx.field_name) {
        return classified(
            ChangeCategory::VisibilityAndState,
            "USD visibility, purpose, activation, or state field",
        );
    }

    if ctx.field_name == "instanceable"
        || is_point_instancer_field(ctx.prim_type_name, ctx.field_name)
    {
        return classified(
            ChangeCategory::Instancing,
            "USD instancing or PointInstancer schema field",
        );
    }

    if is_transform_field(ctx.field_name) {
        return classified(
            ChangeCategory::Transform,
            "UsdGeomXformable transform op or op order field",
        );
    }

    if is_appearance_field(ctx) {
        return classified(
            ChangeCategory::Appearance,
            "USD material, shading, color management, or surface appearance field",
        );
    }

    if is_behavior_field(ctx.prim_type_name, ctx.prim_api_schemas, ctx.field_name) {
        return classified(
            ChangeCategory::Behavior,
            "USD camera, light, physics, skeleton, audio, or render behavior field",
        );
    }

    if ctx.spec_kind == TechnicalSpecKind::Relationship {
        return classified(
            ChangeCategory::Relationships,
            "USD relationship target list outside material, instancing, and behavior schemas",
        );
    }

    if ctx.spec_kind == TechnicalSpecKind::Attribute
        && ctx.has_ordered_targets
        && ctx.connection_targets_changed
    {
        return classified(
            ChangeCategory::Relationships,
            "USD attribute connectionPaths outside material, instancing, and behavior schemas",
        );
    }

    if is_geometry_field(ctx.prim_type_name, ctx.field_name) {
        return classified(
            ChangeCategory::Geometry,
            "UsdGeom physical shape, topology, or dimension attribute",
        );
    }

    if is_properties_metadata_field(ctx.field_name) {
        return classified(
            ChangeCategory::Properties,
            "USD metadata, UI, unit, timing, or layer property field",
        );
    }

    if ctx.spec_kind == TechnicalSpecKind::Attribute && is_bim_property_namespace(ctx.field_name) {
        return classified(
            ChangeCategory::Properties,
            "known BIM property namespace attribute",
        );
    }

    if ctx.spec_kind == TechnicalSpecKind::Attribute && ctx.is_custom {
        return classified(
            ChangeCategory::Properties,
            "custom authored user or engineering attribute",
        );
    }

    let reason = match (ctx.prim_type_name, ctx.usd_type_name) {
        (Some(schema), Some(usd_type)) => format!(
            "unrecognized field '{}' (type '{usd_type}') on schema '{schema}'",
            ctx.field_name
        ),
        (Some(schema), None) => format!(
            "unrecognized field '{}' on schema '{schema}'",
            ctx.field_name
        ),
        (None, Some(usd_type)) => format!(
            "unrecognized field '{}' (type '{usd_type}') without recognized schema rule",
            ctx.field_name
        ),
        (None, None) => format!(
            "unrecognized {} field '{}' without registered USD classification rule",
            ctx.spec_kind.as_str(),
            ctx.field_name
        ),
    };

    FieldClassification {
        category: ChangeCategory::Other,
        is_unclassified: true,
        reason,
    }
}

/// Classifies the addition or removal of a non-property spec (`Prim`, `Variant`,
/// `VariantSet`, or `PseudoRoot`).
#[must_use]
pub(crate) fn classify_container_spec_presence(
    spec_kind: TechnicalSpecKind,
    prim_type_name: Option<&str>,
    is_type_record_owner: bool,
) -> FieldClassification {
    if is_type_record_owner {
        return classified(
            ChangeCategory::Type,
            "authored container spec owned by verified engineering type record",
        );
    }

    match spec_kind {
        TechnicalSpecKind::PseudoRoot => classified(
            ChangeCategory::Properties,
            "stage or layer pseudo-root spec",
        ),
        TechnicalSpecKind::Variant | TechnicalSpecKind::VariantSet => classified(
            ChangeCategory::Composition,
            "USD variant or variantSet composition spec",
        ),
        TechnicalSpecKind::Prim => {
            if is_shared_material_prim(prim_type_name) {
                classified(
                    ChangeCategory::Appearance,
                    "USD material, shader, or node graph prim spec",
                )
            } else if prim_type_name == Some("PointInstancer") {
                classified(ChangeCategory::Instancing, "USD PointInstancer prim spec")
            } else if is_behavior_prim_type(prim_type_name) {
                classified(
                    ChangeCategory::Behavior,
                    "USD camera, light, physics, skeleton, audio, or render prim spec",
                )
            } else if is_usd_geom_shape_prim(prim_type_name) {
                classified(ChangeCategory::Geometry, "UsdGeom shape prim spec")
            } else {
                classified(ChangeCategory::Hierarchy, "USD structural prim spec")
            }
        }
        TechnicalSpecKind::Attribute | TechnicalSpecKind::Relationship => classified(
            ChangeCategory::Other,
            "unexpected property spec passed to container presence classifier",
        ),
    }
}

fn classified(category: ChangeCategory, reason: &str) -> FieldClassification {
    FieldClassification {
        category,
        is_unclassified: false,
        reason: reason.to_owned(),
    }
}

fn is_schema_and_kind_field(name: &str) -> bool {
    matches!(
        name,
        "specifier" | "typeName" | "kind" | "apiSchemas" | "fallbackPrimTypes"
    )
}

fn is_composition_field(name: &str) -> bool {
    matches!(
        name,
        "references"
            | "payload"
            | "subLayers"
            | "subLayerOffsets"
            | "inheritPaths"
            | "specializes"
            | "variantSelection"
            | "variantSetNames"
            | "clips"
            | "clipSets"
            | "expressionVariables"
    )
}

fn is_hierarchy_field(name: &str) -> bool {
    matches!(
        name,
        "primOrder" | "relocates" | "layerRelocates" | "defaultPrim"
    )
}

fn is_visibility_and_state_field(name: &str) -> bool {
    matches!(
        name,
        "visibility"
            | "purpose"
            | "active"
            | "hidden"
            | "inactiveIds"
            | "noLoadHint"
            | "permission"
    )
}

fn is_transform_field(name: &str) -> bool {
    name == "xformOpOrder" || name == "!resetXformStack!" || is_valid_xform_op_name(name)
}

fn is_valid_xform_op_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("xformOp:") else {
        return false;
    };
    let mut segments = rest.split(':');
    let Some(op_kind) = segments.next() else {
        return false;
    };
    if !matches!(
        op_kind,
        "translate"
            | "translateX"
            | "translateY"
            | "translateZ"
            | "rotateX"
            | "rotateY"
            | "rotateZ"
            | "rotateXYZ"
            | "rotateXZY"
            | "rotateYXZ"
            | "rotateYZX"
            | "rotateZXY"
            | "rotateZYX"
            | "orient"
            | "scale"
            | "transform"
    ) {
        return false;
    }
    segments.all(|suffix| !suffix.is_empty())
}

fn is_point_instancer_field(prim_type_name: Option<&str>, field_name: &str) -> bool {
    if matches!(field_name, "prototypes" | "protoIndices" | "invisibleIds") {
        return true;
    }
    prim_type_name == Some("PointInstancer")
        && matches!(
            field_name,
            "ids"
                | "positions"
                | "orientations"
                | "scales"
                | "velocities"
                | "accelerations"
                | "angularVelocities"
        )
}

fn is_appearance_field(ctx: &ClassificationContext<'_>) -> bool {
    if ctx.field_name == "material:binding"
        || ctx.field_name.starts_with("material:binding:")
        || ctx.field_name == "bindMaterialAs"
    {
        return true;
    }

    if matches!(
        ctx.field_name,
        "colorSpace" | "colorConfiguration" | "colorManagementSystem"
    ) {
        return true;
    }

    if is_appearance_primvar(ctx.field_name) {
        return true;
    }

    is_shared_material_prim(ctx.prim_type_name)
        && (ctx.field_name.starts_with("inputs:")
            || ctx.field_name.starts_with("outputs:")
            || ctx.field_name.starts_with("info:")
            || ctx.field_name == "sdrMetadata"
            || ctx.spec_kind == TechnicalSpecKind::Relationship
            || (ctx.spec_kind == TechnicalSpecKind::Attribute
                && ctx.has_ordered_targets
                && ctx.connection_targets_changed))
}

fn is_appearance_primvar(name: &str) -> bool {
    matches!(
        name,
        "normals" | "primvars:normals" | "primvars:displayColor" | "primvars:displayOpacity"
    ) || is_uv_or_st_primvar(name, "primvars:st")
        || is_uv_or_st_primvar(name, "primvars:uv")
}

fn is_uv_or_st_primvar(name: &str, prefix: &str) -> bool {
    let Some(suffix) = name.strip_prefix(prefix) else {
        return false;
    };
    suffix.is_empty()
        || suffix
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_digit() || matches!(byte, b':' | b'_'))
}

fn is_behavior_prim_type(type_name: Option<&str>) -> bool {
    let Some(name) = type_name else {
        return false;
    };
    name == "Camera"
        || is_light_prim_type(name)
        || name.starts_with("Physics")
        || matches!(
            name,
            "SkelRoot" | "Skeleton" | "SkelAnimation" | "BlendShape"
        )
        || name == "SpatialAudio"
        || matches!(name, "RenderSettings" | "RenderProduct" | "RenderVar")
}

fn is_light_prim_type(name: &str) -> bool {
    name.ends_with("Light") || name == "LightPortal" || name == "LightFilter"
}

fn has_api_schema(api_schemas: &[String], expected: &str) -> bool {
    api_schemas
        .iter()
        .any(|schema| schema == expected || schema.starts_with(&format!("{expected}:")))
}

fn has_api_schema_prefix(api_schemas: &[String], prefix: &str) -> bool {
    api_schemas.iter().any(|schema| schema.starts_with(prefix))
}

fn is_behavior_field(
    prim_type_name: Option<&str>,
    api_schemas: &[String],
    field_name: &str,
) -> bool {
    if is_camera_field(prim_type_name, field_name) {
        return true;
    }
    if is_light_field(prim_type_name, api_schemas, field_name) {
        return true;
    }
    if is_physics_field(prim_type_name, api_schemas, field_name) {
        return true;
    }
    if is_skel_field(prim_type_name, api_schemas, field_name) {
        return true;
    }
    if is_audio_field(prim_type_name, field_name) {
        return true;
    }
    is_render_field(prim_type_name, field_name)
}

fn is_camera_field(prim_type_name: Option<&str>, field_name: &str) -> bool {
    prim_type_name == Some("Camera")
        && matches!(
            field_name,
            "projection"
                | "horizontalAperture"
                | "verticalAperture"
                | "horizontalApertureOffset"
                | "verticalApertureOffset"
                | "focalLength"
                | "clippingRange"
                | "clippingPlanes"
                | "fStop"
                | "focusDistance"
                | "stereoRole"
                | "shutter:open"
                | "shutter:close"
                | "exposure"
        )
}

fn is_light_field(prim_type_name: Option<&str>, api_schemas: &[String], field_name: &str) -> bool {
    if matches!(
        field_name,
        "lightLink" | "shadowLink" | "light:filters" | "light:shaderId"
    ) || field_name.starts_with("collection:lightLink:")
        || field_name.starts_with("collection:shadowLink:")
    {
        return true;
    }

    let is_light_prim = prim_type_name.is_some_and(is_light_prim_type)
        || has_api_schema(api_schemas, "LightAPI")
        || has_api_schema(api_schemas, "MeshLightAPI")
        || has_api_schema(api_schemas, "VolumeLightAPI")
        || has_api_schema(api_schemas, "PortalLightAPI")
        || has_api_schema(api_schemas, "ShapingAPI")
        || has_api_schema(api_schemas, "ShadowAPI");

    if !is_light_prim {
        return false;
    }

    if field_name.starts_with("inputs:")
        || field_name.starts_with("shaping:")
        || field_name.starts_with("shadow:")
        || field_name.starts_with("light:")
    {
        return true;
    }

    matches!(
        field_name,
        "intensity"
            | "exposure"
            | "color"
            | "colorTemperature"
            | "enableColorTemperature"
            | "diffuse"
            | "specular"
            | "normalize"
            | "angle"
            | "radius"
            | "width"
            | "height"
            | "length"
            | "treatAsPoint"
            | "treatAsLine"
    )
}

fn is_physics_field(
    prim_type_name: Option<&str>,
    api_schemas: &[String],
    field_name: &str,
) -> bool {
    if field_name.starts_with("physics:")
        || field_name.starts_with("drive:")
        || field_name.starts_with("limit:")
    {
        return true;
    }

    let is_physics_prim = prim_type_name.is_some_and(|name| name.starts_with("Physics"))
        || has_api_schema_prefix(api_schemas, "Physics")
        || has_api_schema(api_schemas, "DriveAPI")
        || has_api_schema(api_schemas, "LimitAPI");

    is_physics_prim
        && matches!(
            field_name,
            "gravityDirection" | "gravityMagnitude" | "filteredPairs" | "simulationOwner"
        )
}

fn is_skel_field(prim_type_name: Option<&str>, api_schemas: &[String], field_name: &str) -> bool {
    if field_name.starts_with("skel:") {
        return true;
    }

    let is_skel_prim = matches!(
        prim_type_name,
        Some("SkelRoot" | "Skeleton" | "SkelAnimation" | "BlendShape")
    ) || has_api_schema(api_schemas, "SkelBindingAPI");

    is_skel_prim
        && matches!(
            field_name,
            "joints"
                | "jointNames"
                | "bindTransforms"
                | "restTransforms"
                | "blendShapes"
                | "blendShapeWeights"
                | "offsets"
                | "normalOffsets"
                | "pointIndices"
                | "translations"
                | "rotations"
                | "scales"
        )
}

fn is_audio_field(prim_type_name: Option<&str>, field_name: &str) -> bool {
    prim_type_name == Some("SpatialAudio")
        && matches!(
            field_name,
            "filePath"
                | "auralMode"
                | "playbackMode"
                | "startTime"
                | "endTime"
                | "mediaOffset"
                | "gain"
        )
}

fn is_render_field(prim_type_name: Option<&str>, field_name: &str) -> bool {
    matches!(
        prim_type_name,
        Some("RenderSettings" | "RenderProduct" | "RenderVar")
    ) && matches!(
        field_name,
        "camera"
            | "resolution"
            | "pixelAspectRatio"
            | "aspectRatioConformPolicy"
            | "dataWindowNDC"
            | "instantaneousShutter"
            | "disableMotionBlur"
            | "disableDepthOfField"
            | "includedPurposes"
            | "materialBindingPurposes"
            | "renderingColorSpace"
            | "products"
            | "productType"
            | "productName"
            | "orderedVars"
            | "dataType"
            | "sourceName"
            | "sourceType"
            | "namespacedSettings"
    )
}

pub(crate) fn is_usd_geom_shape_prim(type_name: Option<&str>) -> bool {
    matches!(
        type_name,
        Some(
            "Mesh"
                | "Cube"
                | "Sphere"
                | "Cylinder"
                | "Cylinder_1"
                | "Cone"
                | "Capsule"
                | "Capsule_1"
                | "Plane"
                | "Points"
                | "BasisCurves"
                | "NurbsCurves"
                | "NurbsPatch"
                | "TetMesh"
                | "GeomSubset"
        )
    )
}

fn is_usd_geom_prim_or_unspecified(type_name: Option<&str>) -> bool {
    type_name.is_none()
        || is_usd_geom_shape_prim(type_name)
        || matches!(
            type_name,
            Some("Xform" | "Scope" | "Boundable" | "Gprim" | "PointBased" | "Curves" | "SkelRoot")
        )
}

pub(crate) fn is_geometry_field(prim_type_name: Option<&str>, field_name: &str) -> bool {
    if prim_type_name == Some("BasisCurves") && field_name == "type" {
        return true;
    }

    if prim_type_name == Some("GeomSubset")
        && matches!(field_name, "indices" | "elementType" | "familyName")
    {
        return true;
    }

    if !is_usd_geom_prim_or_unspecified(prim_type_name) {
        return false;
    }

    if matches!(
        field_name,
        "trimCurve:counts"
            | "trimCurve:orders"
            | "trimCurve:knots"
            | "trimCurve:ranges"
            | "trimCurve:points"
    ) || (prim_type_name == Some("NurbsPatch") && field_name.starts_with("trimCurve:"))
    {
        return true;
    }

    matches!(
        field_name,
        "points"
            | "faceVertexCounts"
            | "faceVertexIndices"
            | "extent"
            | "doubleSided"
            | "orientation"
            | "subdivisionScheme"
            | "interpolateBoundary"
            | "faceVaryingLinearInterpolation"
            | "triangleSubdivisionRule"
            | "creaseIndices"
            | "creaseLengths"
            | "creaseSharpnesses"
            | "cornerIndices"
            | "cornerSharpnesses"
            | "holeIndices"
            | "curveVertexCounts"
            | "widths"
            | "basis"
            | "wrap"
            | "order"
            | "knots"
            | "ranges"
            | "pointWeights"
            | "uVertexCount"
            | "vVertexCount"
            | "uOrder"
            | "vOrder"
            | "uKnots"
            | "vKnots"
            | "uRange"
            | "vRange"
            | "radius"
            | "radiusTop"
            | "radiusBottom"
            | "height"
            | "size"
            | "width"
            | "length"
            | "axis"
            | "tetVertexIndices"
            | "surfaceFaceVertexIndices"
    )
}

fn is_properties_metadata_field(name: &str) -> bool {
    matches!(
        name,
        "customData"
            | "assetInfo"
            | "displayName"
            | "displayGroup"
            | "displayGroupOrder"
            | "propertyOrder"
            | "documentation"
            | "comment"
            | "allowedTokens"
            | "displayUnit"
            | "uiHints"
            | "metersPerUnit"
            | "upAxis"
            | "kilogramsPerUnit"
            | "customLayerData"
            | "owner"
            | "sessionOwner"
            | "startTimeCode"
            | "endTimeCode"
            | "timeCodesPerSecond"
            | "framesPerSecond"
            | "startFrame"
            | "endFrame"
            | "framePrecision"
    )
}

fn is_bim_property_namespace(name: &str) -> bool {
    name.starts_with("BIM:")
        || name.starts_with("omni:hoops:metadata:")
        || name.starts_with("revit:")
        || name.starts_with("ifc:")
}
