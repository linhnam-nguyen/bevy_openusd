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
