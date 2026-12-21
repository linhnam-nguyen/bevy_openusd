use super::*;

#[test]
fn refuses_absolute_and_anchored_escape_before_opening() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("output");
    fs::create_dir(&root).unwrap();
    let inside = root.join("model.usda");
    let outside = temp.path().join("private.usda");
    fs::write(&inside, "#usda 1.0\n").unwrap();
    fs::write(&outside, "#usda 1.0\n").unwrap();
    let resolver = ConfinedResolver::new(&root).unwrap();
    let anchor = ResolvedPath::new(inside.canonicalize().unwrap());
    let escaped = resolver.create_identifier("../private.usda", Some(&anchor));
    assert!(resolver.resolve(&escaped).is_none());
    assert!(resolver.resolve(outside.to_str().unwrap()).is_none());
    assert!(
        resolver
            .open_asset(&ResolvedPath::new(outside.canonicalize().unwrap()))
            .is_err()
    );
    assert!(resolver.resolve("model.usda").is_some());
}
