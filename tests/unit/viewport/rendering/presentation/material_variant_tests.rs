use super::*;
use bevy::render::render_resource::Face;

#[test]
fn uniform_and_highlight_preserve_authored_face_and_alpha() {
    let mut assets = Assets::<StandardMaterial>::default();
    let source = assets.add(StandardMaterial {
        double_sided: true,
        cull_mode: None,
        alpha_mode: AlphaMode::Mask(0.4),
        base_color: Color::srgba(1.0, 0.0, 0.0, 0.7),
        ..default()
    });
    let uniform = assets.add(StandardMaterial::default());
    let mut variants = SurfaceVariants::default();
    let derived = variants.resolve(&mut assets, &source, &uniform);
    assert_ne!(derived, source);
    assert_ne!(derived, uniform);
    let material = assets.get(&derived).unwrap();
    assert!(material.double_sided);
    assert_eq!(material.cull_mode, None);
    assert_eq!(material.alpha_mode, AlphaMode::Mask(0.4));
    assert_eq!(material.base_color.to_srgba().alpha, 0.7);
    assert_eq!(assets.get(&uniform).unwrap().cull_mode, Some(Face::Back));
    assert_eq!(variants.resolve(&mut assets, &source, &uniform), derived);
    let changed = assets.add(StandardMaterial {
        alpha_mode: AlphaMode::Blend,
        ..default()
    });
    let new_derived = variants.resolve(&mut assets, &changed, &uniform);
    assert_ne!(new_derived, derived);
    assert_eq!(
        assets.get(&new_derived).unwrap().alpha_mode,
        AlphaMode::Blend
    );
}

#[test]
fn variant_ownership_index_tracks_replacement_and_retirement() {
    let mut assets = Assets::<StandardMaterial>::default();
    let source = assets.add(StandardMaterial {
        double_sided: true,
        cull_mode: None,
        ..default()
    });
    let template = assets.add(StandardMaterial::default());
    let mut variants = SurfaceVariants::default();
    let old = variants.resolve(&mut assets, &source, &template);
    assert!(variants.owns(&old));
    assert!(!variants.owns(&template));
    assets.remove(old.id());
    let replacement = variants.resolve(&mut assets, &source, &template);
    assert_ne!(replacement, old);
    assert!(!variants.owns(&old));
    assert!(variants.owns(&replacement));
    let id = replacement.id();
    drop(replacement);
    variants.prune();
    assert!(!variants.owned.contains(&id));
}

#[test]
fn uniform_variant_keeps_nonopaque_texture_alpha_sampling_inputs() {
    let mut assets = Assets::<StandardMaterial>::default();
    let mut images = Assets::<Image>::default();
    let texture = images.add(Image::default());
    let source = assets.add(StandardMaterial {
        alpha_mode: AlphaMode::Mask(0.25),
        base_color_texture: Some(texture.clone()),
        base_color: Color::srgba(0.3, 0.4, 0.5, 0.8),
        ..default()
    });
    let template = assets.add(StandardMaterial::default());
    let mut variants = SurfaceVariants::default();
    let derived = variants.resolve(&mut assets, &source, &template);
    let material = assets.get(&derived).unwrap();
    assert_eq!(material.base_color_texture.as_ref(), Some(&texture));
    assert_eq!(material.alpha_mode, AlphaMode::Mask(0.25));
    assert_eq!(material.base_color.to_srgba().alpha, 0.8);
    // The existing standard shader samples texture RGB too; this is not
    // evidence of exact flat RGB when alpha comes from a base color texture.
}

#[test]
fn read_only_variant_qualification_uses_live_effective_dependencies() {
    let mut assets = Assets::<StandardMaterial>::default();
    let source = assets.add(StandardMaterial {
        double_sided: true,
        cull_mode: None,
        alpha_mode: AlphaMode::Mask(0.2),
        ..default()
    });
    let template = assets.add(StandardMaterial::default());
    let mut variants = SurfaceVariants::default();
    let derived = variants.resolve(&mut assets, &source, &template);
    assert!(variants.binding_is_current(&assets, &source, &template, &derived));
    let before = assets.len();
    for _ in 0..512 {
        assert!(variants.binding_is_current(&assets, &source, &template, &derived));
    }
    assert_eq!(
        assets.len(),
        before,
        "qualification must not allocate assets"
    );
    assets.get_mut(&source).unwrap().alpha_mode = AlphaMode::Mask(0.6);
    assert!(!variants.binding_is_current(&assets, &source, &template, &derived));
    assert_eq!(
        assets.get(&derived).unwrap().alpha_mode,
        AlphaMode::Mask(0.2)
    );
    assert_eq!(variants.resolve(&mut assets, &source, &template), derived);
    assert!(variants.binding_is_current(&assets, &source, &template, &derived));
    assets.get_mut(&template).unwrap().base_color = Color::srgb(0.1, 0.2, 0.3);
    assert!(!variants.binding_is_current(&assets, &source, &template, &derived));
    assert_eq!(variants.resolve(&mut assets, &source, &template), derived);
    assert!(variants.binding_is_current(&assets, &source, &template, &derived));
}

#[test]
fn ordinary_variant_reconciles_non_color_material_corruption() {
    let mut assets = Assets::<StandardMaterial>::default();
    let source = assets.add(StandardMaterial {
        double_sided: true,
        cull_mode: None,
        ..default()
    });
    let template = assets.add(StandardMaterial {
        perceptual_roughness: 0.7,
        ..default()
    });
    let mut variants = SurfaceVariants::default();
    let derived = variants.resolve(&mut assets, &source, &template);
    assert_ne!(derived, template);
    assert!(matches_ordinary_variant(
        &assets, &source, &template, &derived
    ));
    assets.get_mut(&derived).unwrap().perceptual_roughness = 0.2;
    assert!(!matches_ordinary_variant(
        &assets, &source, &template, &derived
    ));
    assert!(!variants.binding_is_current(&assets, &source, &template, &derived));
    assert_eq!(variants.resolve(&mut assets, &source, &template), derived);
    assert!(matches_ordinary_variant(
        &assets, &source, &template, &derived
    ));
}

#[test]
fn ordinary_variant_reconciles_enabled_optional_texture_inputs() {
    use bevy::mesh::UvChannel;
    use bevy::reflect::structs::Struct;

    let mut assets = Assets::<StandardMaterial>::default();
    let mut images = Assets::<Image>::default();
    let texture = images.add(Image::default());
    let source = assets.add(StandardMaterial {
        double_sided: true,
        cull_mode: None,
        ..default()
    });
    let template = assets.add(StandardMaterial::default());
    let mut variants = SurfaceVariants::default();
    let derived = variants.resolve(&mut assets, &source, &template);
    assert_ne!(derived, source);
    assert_ne!(derived, template);
    let expected = assets.get(&derived).unwrap().clone();
    // Test the fields that exist in the actual dependency build, not a local
    // crate feature with a coincidentally matching name. Production comparison
    // remains explicit and compile-time gated in the material's own crate.
    for field in [
        "diffuse_transmission_channel",
        "diffuse_transmission_texture",
        "specular_transmission_channel",
        "specular_transmission_texture",
        "thickness_channel",
        "thickness_texture",
        "specular_channel",
        "specular_texture",
        "specular_tint_channel",
        "specular_tint_texture",
        "clearcoat_channel",
        "clearcoat_texture",
        "clearcoat_roughness_channel",
        "clearcoat_roughness_texture",
        "clearcoat_normal_channel",
        "clearcoat_normal_texture",
        "anisotropy_channel",
        "anisotropy_texture",
    ] {
        let mut corrupted = expected.clone();
        let Some(value) = corrupted.field_mut(field) else {
            continue;
        };
        if field.ends_with("_channel") {
            let channel = value
                .try_downcast_mut::<UvChannel>()
                .expect("UV channel field");
            *channel = if *channel == UvChannel::Uv0 {
                UvChannel::Uv1
            } else {
                UvChannel::Uv0
            };
        } else {
            let handle = value
                .try_downcast_mut::<Option<Handle<Image>>>()
                .expect("texture handle field");
            assert!(handle.is_none());
            *handle = Some(texture.clone());
        }
        assert!(same_material_content(&expected, &expected), "{field}");
        assert!(!same_material_content(&corrupted, &expected), "{field}");
        *assets.get_mut(&derived).unwrap() = corrupted;
        assert!(
            !matches_ordinary_variant(&assets, &source, &template, &derived),
            "{field}"
        );
        assert!(
            !variants.binding_is_current(&assets, &source, &template, &derived),
            "{field}"
        );
        assert_eq!(variants.resolve(&mut assets, &source, &template), derived);
        assert!(
            matches_ordinary_variant(&assets, &source, &template, &derived),
            "{field}"
        );
        assert!(
            same_material_content(assets.get(&derived).unwrap(), &expected),
            "{field}"
        );
    }
}
