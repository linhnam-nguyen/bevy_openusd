use std::str::FromStr;

use super::*;

#[test]
fn entity_key_is_value_based() {
    let left = EntityKey::new("asset-42");
    let right = EntityKey::from("asset-42");

    assert_eq!(left, right);
    assert_eq!(left.as_str(), "asset-42");
}

#[test]
fn identity_sources_are_distinct_values() {
    assert_ne!(IdentitySource::PrimPath, IdentitySource::Synthetic);
}

#[test]
fn engineering_role_round_trips_and_rejects_invalid_values() {
    for (role, expected) in [
        (EngineeringRole::Instance, "instance"),
        (EngineeringRole::Type, "type"),
    ] {
        assert_eq!(role.as_str(), expected);
        assert_eq!(role.to_string(), expected);
        assert_eq!(EngineeringRole::from_str(expected), Ok(role));

        let serialized = serde_json::to_string(&role).unwrap();
        assert_eq!(serialized, format!("\"{expected}\""));
        let deserialized: EngineeringRole = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, role);
    }

    for invalid in ["", "Instance", "TYPE", "family", " instance "] {
        assert_eq!(
            EngineeringRole::from_str(invalid),
            Err(IdentityScopeError::InvalidRole),
            "role {invalid:?} must be rejected"
        );
    }
}

#[test]
fn source_document_scope_validates_and_preserves_exact_tokens() {
    let exact = SourceDocumentScope::try_new(" model:a/b:1 ").unwrap();
    assert_eq!(exact.as_str(), " model:a/b:1 ");
    assert_eq!(exact.to_string(), " model:a/b:1 ");

    for empty in ["", " ", "   \t\n"] {
        assert_eq!(
            SourceDocumentScope::try_new(empty),
            Err(IdentityScopeError::EmptySourceScope),
            "empty scope {empty:?} must be rejected"
        );
    }

    for invalid in ["doc\n1", "doc\r1", "doc\t1", "doc\0id", "doc\u{007f}"] {
        assert_eq!(
            SourceDocumentScope::try_new(invalid),
            Err(IdentityScopeError::InvalidSourceScope),
            "control-character scope {invalid:?} must be rejected"
        );
    }
}

#[test]
fn engineering_entity_key_validates_source_system_and_native_id() {
    let scope = SourceDocumentScope::try_new("doc-alpha").unwrap();

    let max_system = "a".repeat(64);
    let valid = EngineeringEntityKey::try_new(
        scope.clone(),
        max_system.clone(),
        EngineeringRole::Instance,
        "  native:id/1-α  ",
    )
    .unwrap();
    assert_eq!(valid.source_scope(), &scope);
    assert_eq!(valid.source_system(), max_system);
    assert_eq!(valid.role(), EngineeringRole::Instance);
    assert_eq!(valid.native_id(), "  native:id/1-α  ");

    let overlong_system = "a".repeat(65);
    for invalid_system in [
        "",
        "Revit",
        "revit.bim",
        "revit/2025",
        "revit 2025",
        overlong_system.as_str(),
    ] {
        assert_eq!(
            EngineeringEntityKey::try_new(
                scope.clone(),
                invalid_system,
                EngineeringRole::Instance,
                "id-1",
            ),
            Err(IdentityScopeError::InvalidSourceSystem),
            "source_system {invalid_system:?} must be rejected"
        );
    }

    for empty_id in ["", "   ", "\t\n"] {
        assert_eq!(
            EngineeringEntityKey::try_new(
                scope.clone(),
                "revit_2025-a",
                EngineeringRole::Type,
                empty_id,
            ),
            Err(IdentityScopeError::EmptyNativeId),
            "empty native_id {empty_id:?} must be rejected"
        );
    }

    for invalid_id in ["id\n1", "id\t1", "id\0", "id\u{001b}"] {
        assert_eq!(
            EngineeringEntityKey::try_new(
                scope.clone(),
                "revit_2025-a",
                EngineeringRole::Type,
                invalid_id,
            ),
            Err(IdentityScopeError::InvalidNativeId),
            "control-character native_id {invalid_id:?} must be rejected"
        );
    }
}

#[test]
fn engineering_entity_key_separates_scope_system_and_role_dimensions() {
    let scope_a = SourceDocumentScope::try_new("model-a").unwrap();
    let scope_b = SourceDocumentScope::try_new("model-b").unwrap();

    let base = EngineeringEntityKey::try_new(
        scope_a.clone(),
        "revit",
        EngineeringRole::Instance,
        "42-unique",
    )
    .unwrap();
    let other_scope =
        EngineeringEntityKey::try_new(scope_b, "revit", EngineeringRole::Instance, "42-unique")
            .unwrap();
    let other_role =
        EngineeringEntityKey::try_new(scope_a.clone(), "revit", EngineeringRole::Type, "42-unique")
            .unwrap();
    let other_system =
        EngineeringEntityKey::try_new(scope_a, "ifc", EngineeringRole::Instance, "42-unique")
            .unwrap();

    let encoded_base = base.to_entity_key();
    assert_ne!(encoded_base, other_scope.to_entity_key());
    assert_ne!(encoded_base, other_role.to_entity_key());
    assert_ne!(encoded_base, other_system.to_entity_key());
}

#[test]
fn engineering_entity_key_round_trips_injectively_with_opaque_and_utf8_values() {
    let cases = [
        ("model-a", "revit", EngineeringRole::Instance, "123456"),
        (
            "scope:with:colons:5:revit",
            "revit_2025-export",
            EngineeringRole::Type,
            "fam:type/sub-1:αβγ",
        ),
        (
            "modèle/bâtiment:étage-1",
            "ifc-4x3",
            EngineeringRole::Instance,
            "2O2Fr$t4X7Zf8NOew3FNr2:part/α-β",
        ),
        (
            "doc",
            "a",
            EngineeringRole::Instance,
            "  spaced:id/with-hyphens  ",
        ),
    ];

    for (scope, system, role, native_id) in cases {
        let key = EngineeringEntityKey::try_new(
            SourceDocumentScope::try_new(scope).unwrap(),
            system,
            role,
            native_id,
        )
        .unwrap();
        let encoded = key.to_entity_key();
        let decoded = EngineeringEntityKey::parse_entity_key(&encoded)
            .expect("canonical encoded key must parse back");
        assert_eq!(decoded, key);
        assert_eq!(decoded.native_id(), native_id);
        assert_eq!(decoded.to_entity_key(), encoded);
    }

    // Length prefixes prevent delimiter-injection collisions between scope and system.
    let left = EngineeringEntityKey::try_new(
        SourceDocumentScope::try_new("a:1:b").unwrap(),
        "c",
        EngineeringRole::Instance,
        "id",
    )
    .unwrap();
    let right = EngineeringEntityKey::try_new(
        SourceDocumentScope::try_new("a").unwrap(),
        "b",
        EngineeringRole::Instance,
        "1:c:instance:id",
    )
    .unwrap();
    assert_ne!(left.to_entity_key(), right.to_entity_key());
    assert_eq!(
        EngineeringEntityKey::parse_entity_key(&left.to_entity_key()),
        Some(left)
    );
    assert_eq!(
        EngineeringEntityKey::parse_entity_key(&right.to_entity_key()),
        Some(right)
    );
}

#[test]
fn engineering_entity_key_parser_rejects_legacy_and_malformed_keys() {
    let invalid_keys = [
        "",
        "revit:12345",
        "ifc:2O2Fr$t4X7Zf8NOew3FNr2",
        "/World/Walls/Wall_01",
        "nemeton:v2:3:doc:5:revit:instance:id",
        "nemeton:v1:",
        "nemeton:v1:0::5:revit:instance:id",
        "nemeton:v1:03:doc:5:revit:instance:id",
        "nemeton:v1:+3:doc:5:revit:instance:id",
        "nemeton:v1:999999999999999999999999999999:doc:5:revit:instance:id",
        "nemeton:v1:10:short",
        "nemeton:v1:3:doc:5:revit:instance",
        "nemeton:v1:3:doc:5:revit:instance:",
        "nemeton:v1:3:doc:5:revit:instance:   ",
        "nemeton:v1:3:doc:5:revit:unknown:id",
        "nemeton:v1:3:doc:5:Revit:instance:id",
        "nemeton:v1:3:doc5:revit:instance:id",
        "nemeton:v1:3:doc:5:revitinstance:id",
        // Byte index 4 lands in the middle of the 2-byte UTF-8 character 'è'.
        "nemeton:v1:4:modèle:5:revit:instance:id",
        "nemeton:v1:4:do\nc:5:revit:instance:id",
        "nemeton:v1:3:doc:5:revit:instance:id\0bad",
    ];

    for raw in invalid_keys {
        assert_eq!(
            EngineeringEntityKey::parse_entity_key(&EntityKey::new(raw)),
            None,
            "malformed or legacy key {raw:?} must be rejected"
        );
    }
}

#[test]
fn source_document_scope_and_engineering_entity_key_json_round_trip_preserves_wire_format() {
    let scope = SourceDocumentScope::try_new(" model:a/b:1 ").unwrap();
    let encoded_scope = serde_json::to_string(&scope).unwrap();
    assert_eq!(encoded_scope, r#"" model:a/b:1 ""#);
    let decoded_scope: SourceDocumentScope = serde_json::from_str(&encoded_scope).unwrap();
    assert_eq!(decoded_scope, scope);

    let key = EngineeringEntityKey::try_new(
        scope,
        "revit_2025-export",
        EngineeringRole::Instance,
        "  native:id/1-α  ",
    )
    .unwrap();
    let encoded_key = serde_json::to_string(&key).unwrap();
    let encoded_value: serde_json::Value = serde_json::from_str(&encoded_key).unwrap();
    assert_eq!(
        encoded_value,
        serde_json::json!({
            "source_scope": " model:a/b:1 ",
            "source_system": "revit_2025-export",
            "role": "instance",
            "native_id": "  native:id/1-α  ",
        })
    );

    let decoded_key: EngineeringEntityKey = serde_json::from_str(&encoded_key).unwrap();
    assert_eq!(decoded_key, key);
    assert_eq!(
        EngineeringEntityKey::parse_entity_key(&decoded_key.to_entity_key()),
        Some(decoded_key)
    );
}

#[test]
fn deserializing_malformed_scope_or_engineering_entity_key_fails() {
    for invalid_scope_json in [
        r#""""#,
        r#""   ""#,
        r#""\t\n""#,
        r#""doc\n1""#,
        r#""doc\r1""#,
        r#""doc\t1""#,
        r#""doc\u0000id""#,
    ] {
        assert!(
            serde_json::from_str::<SourceDocumentScope>(invalid_scope_json).is_err(),
            "malformed SourceDocumentScope JSON {invalid_scope_json} must be rejected"
        );
    }

    let max_system = "a".repeat(64);
    let max_system_json = serde_json::to_string(&serde_json::json!({
        "source_scope": "doc-alpha",
        "source_system": max_system,
        "role": "type",
        "native_id": "id-64",
    }))
    .unwrap();
    let max_system_key: EngineeringEntityKey = serde_json::from_str(&max_system_json)
        .expect("64-byte source_system must deserialize cleanly");
    assert_eq!(max_system_key.source_system().len(), 64);
    assert_eq!(
        EngineeringEntityKey::parse_entity_key(&max_system_key.to_entity_key()),
        Some(max_system_key)
    );

    let overlong_system = "a".repeat(65);
    let invalid_payloads = [
        serde_json::json!({
            "source_scope": "",
            "source_system": "revit",
            "role": "instance",
            "native_id": "id-1",
        }),
        serde_json::json!({
            "source_scope": "   ",
            "source_system": "revit",
            "role": "instance",
            "native_id": "id-1",
        }),
        serde_json::json!({
            "source_scope": "doc\n1",
            "source_system": "revit",
            "role": "instance",
            "native_id": "id-1",
        }),
        serde_json::json!({
            "source_scope": "doc-alpha",
            "source_system": "",
            "role": "instance",
            "native_id": "id-1",
        }),
        serde_json::json!({
            "source_scope": "doc-alpha",
            "source_system": "Revit",
            "role": "instance",
            "native_id": "id-1",
        }),
        serde_json::json!({
            "source_scope": "doc-alpha",
            "source_system": overlong_system,
            "role": "instance",
            "native_id": "id-1",
        }),
        serde_json::json!({
            "source_scope": "doc-alpha",
            "source_system": "revit",
            "role": "instance",
            "native_id": "",
        }),
        serde_json::json!({
            "source_scope": "doc-alpha",
            "source_system": "revit",
            "role": "instance",
            "native_id": "   ",
        }),
        serde_json::json!({
            "source_scope": "doc-alpha",
            "source_system": "revit",
            "role": "instance",
            "native_id": "id\n1",
        }),
        serde_json::json!({
            "source_scope": "doc-alpha",
            "source_system": "revit",
            "role": "instance",
            "native_id": "id\u{0000}1",
        }),
    ];

    for payload in invalid_payloads {
        let json = serde_json::to_string(&payload).unwrap();
        assert!(
            serde_json::from_str::<EngineeringEntityKey>(&json).is_err(),
            "malformed EngineeringEntityKey JSON {json} must be rejected"
        );
    }
}
