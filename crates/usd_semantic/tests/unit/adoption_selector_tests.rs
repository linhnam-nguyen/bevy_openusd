use super::*;

#[test]
fn bounded_selector_grammar_rejects_invalid_and_pathological_inputs() {
    assert!(compile_selectors(&[]).is_err(), "empty selectors rejected");

    let too_many: Vec<AdoptionSelectorInput> = (0..=MAX_SELECTORS)
        .map(|idx| AdoptionSelectorInput {
            subtree_root: "/World".to_owned(),
            prim_pattern: format!("/World/Item_{idx}"),
            prim_type_filter: None,
        })
        .collect();
    assert!(
        compile_selectors(&too_many).is_err(),
        "selector count above MAX_SELECTORS rejected"
    );

    let invalid_cases = [
        // Path traversal / dots / properties / variants
        AdoptionSelectorInput {
            subtree_root: "/World/../Other".to_owned(),
            prim_pattern: "/World/*".to_owned(),
            prim_type_filter: None,
        },
        AdoptionSelectorInput {
            subtree_root: "/World/Pump.attr".to_owned(),
            prim_pattern: "/World/Pump".to_owned(),
            prim_type_filter: None,
        },
        AdoptionSelectorInput {
            subtree_root: "/World/Pump{lod=high}".to_owned(),
            prim_pattern: "/World/Pump".to_owned(),
            prim_type_filter: None,
        },
        // Out-of-scope pattern relative to subtree_root
        AdoptionSelectorInput {
            subtree_root: "/World/Pumps".to_owned(),
            prim_pattern: "/World/Valves/*".to_owned(),
            prim_type_filter: None,
        },
        AdoptionSelectorInput {
            subtree_root: "/World/Pumps".to_owned(),
            prim_pattern: "/World/*".to_owned(),
            prim_type_filter: None,
        },
        // Multiple ** or inline **
        AdoptionSelectorInput {
            subtree_root: "/".to_owned(),
            prim_pattern: "/World/**/Sub/**".to_owned(),
            prim_type_filter: None,
        },
        AdoptionSelectorInput {
            subtree_root: "/World".to_owned(),
            prim_pattern: "/World/Pump_**".to_owned(),
            prim_type_filter: None,
        },
        // Too many wildcards (> 8)
        AdoptionSelectorInput {
            subtree_root: "/".to_owned(),
            prim_pattern: "/*/*/*/*/*/*/*/*/*".to_owned(),
            prim_type_filter: None,
        },
        // Too many segments (> MAX_PATH_SEGMENTS)
        AdoptionSelectorInput {
            subtree_root: "/".to_owned(),
            prim_pattern: format!("/{}", vec!["A"; MAX_PATH_SEGMENTS + 1].join("/")),
            prim_type_filter: None,
        },
        // Oversized pattern (> MAX_PATTERN_BYTES)
        AdoptionSelectorInput {
            subtree_root: "/".to_owned(),
            prim_pattern: format!("/{}", "A".repeat(MAX_PATTERN_BYTES + 1)),
            prim_type_filter: None,
        },
        // Invalid type filter
        AdoptionSelectorInput {
            subtree_root: "/World".to_owned(),
            prim_pattern: "/World/*".to_owned(),
            prim_type_filter: Some("Xform*".to_owned()),
        },
    ];

    for (idx, selector) in invalid_cases.iter().enumerate() {
        assert!(
            compile_selectors(std::slice::from_ref(selector)).is_err(),
            "invalid case {idx} should be rejected: {selector:?}"
        );
    }

    // Verify bounded non-backtracking wildcard matching finishes linearly on long non-matching input.
    let compiled = compile_selectors(&[AdoptionSelectorInput {
        subtree_root: "/World".to_owned(),
        prim_pattern: "/World/*a*a*a*a*b".to_owned(),
        prim_type_filter: None,
    }])
    .expect("valid wildcard pattern");
    let long_non_match = format!("/World/{}c", "a".repeat(5_000));
    assert!(!compiled[0].matches(&long_non_match, None));
    assert!(compiled[0].matches("/World/aaaab", None));
}
