//! Read-only engineering profile reconciliation over authored USD prims.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use openusd::sdf::{AbstractData, FieldKey, Path as SdfPath, SpecType, Specifier};
use openusd::vt::Value;
use usd_model::{
    EngineeringEntityKey, EngineeringRole, ExtractionDiagnostic, ProfileMigrationEntry,
    ProfileMigrationMappingStatus,
};

use crate::adoption::GENERIC_ADOPTION_SOURCE_SYSTEM;
use crate::derived::DerivedExtractionInput;
use crate::derived::authored::{IdentityTracker, register_identity};
use crate::profile::enrichment::plan::{
    collect_class_subtrees_from_data, collect_internal_prototype_prefixes_from_data,
    has_ancestor_in_set, is_excluded_prim, matches_boundary_from_data, matches_creator_selector,
    parse_nemeton_identity, read_identity_value_from_data, read_optional_derived_type_from_data,
    read_optional_display_name_from_data, read_prim_specifier_from_data,
};
use crate::profile::registry::read_layer_creator_from_data;
use crate::profile::{NEMETON_CUSTOM_DATA_KEY, ValidatedEngineeringProfile};

pub(super) struct AuthoredNemetonParsed {
    pub(super) key: EngineeringEntityKey,
    pub(super) display_name: Option<String>,
    pub(super) type_id: Option<String>,
    pub(super) type_key: Option<EngineeringEntityKey>,
}

enum PrimProfileOutcome {
    KeepAuthoredUntouched,
    OutsideBoundaryOrExcluded,
    ProfileMissingId,
    ProfileUnqualified {
        reason: String,
    },
    ProfileMatched {
        profile_key: EngineeringEntityKey,
        display_name: Option<String>,
        type_key: Option<EngineeringEntityKey>,
    },
}

struct PrimProfileEvaluation {
    prim_path: String,
    authored: Option<AuthoredNemetonParsed>,
    outcome: PrimProfileOutcome,
}

pub(super) fn read_authored_nemeton_for_prim(
    layer_id: &str,
    path: &SdfPath,
    data: &dyn AbstractData,
    input: &DerivedExtractionInput<'_>,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<Option<AuthoredNemetonParsed>> {
    let prim_path = path.as_str().to_owned();
    let Some(custom_data) = data
        .try_field(path, FieldKey::CustomData.as_str())
        .with_context(|| format!("reading customData at '{prim_path}'"))?
    else {
        return Ok(None);
    };
    let Value::Dictionary(dict) = custom_data.as_ref() else {
        return Ok(None);
    };
    let Some(nemeton_raw) = dict.get(NEMETON_CUSTOM_DATA_KEY) else {
        return Ok(None);
    };

    let layer_scope = input.scope_for_layer(layer_id);
    match parse_nemeton_identity(nemeton_raw, layer_scope) {
        Ok((key, display_name, type_id)) => {
            let type_key = type_id.as_deref().and_then(|raw_type| {
                EngineeringEntityKey::try_new(
                    layer_scope.clone(),
                    key.source_system(),
                    EngineeringRole::Type,
                    raw_type,
                )
                .ok()
            });
            Ok(Some(AuthoredNemetonParsed {
                key,
                display_name,
                type_id,
                type_key,
            }))
        }
        Err(reason) => {
            diagnostics.push(ExtractionDiagnostic::InvalidNemetonCustomData {
                layer_id: layer_id.to_owned(),
                prim_path,
                reason,
            });
            Ok(None)
        }
    }
}

pub(super) fn reconcile_layer_prims_with_profile(
    layer_id: &str,
    prim_paths: &[SdfPath],
    data: &dyn AbstractData,
    input: &DerivedExtractionInput<'_>,
    latest_profile: &ValidatedEngineeringProfile,
    tracker: &mut IdentityTracker,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
) -> Result<(bool, Vec<ProfileMigrationEntry>)> {
    let profile = latest_profile.profile();
    let layer_scope = input.scope_for_layer(layer_id);

    let class_subtrees =
        collect_class_subtrees_from_data(data, prim_paths).map_err(anyhow::Error::msg)?;
    let prototype_prefixes = if profile.exclusions.exclude_prototype_subtrees {
        collect_internal_prototype_prefixes_from_data(data, prim_paths)
            .map_err(anyhow::Error::msg)?
    } else {
        BTreeSet::new()
    };
    let layer_creator = read_layer_creator_from_data(data).map_err(anyhow::Error::msg)?;
    let layer_creator_matches = matches_creator_selector(profile, layer_creator.as_deref());
    let has_explicit_prior_upgrade = input
        .prior_profile_hash
        .is_some_and(|prior| prior != latest_profile.profile_hash());

    let mut identified_by_profile: BTreeSet<SdfPath> = BTreeSet::new();
    let mut evaluations: Vec<PrimProfileEvaluation> = Vec::with_capacity(prim_paths.len());

    for prim_path in prim_paths {
        let authored =
            read_authored_nemeton_for_prim(layer_id, prim_path, data, input, diagnostics)?;
        let preserve_untouched = authored.as_ref().is_some_and(|entry| {
            entry.key.source_system() == GENERIC_ADOPTION_SOURCE_SYSTEM
                || entry.key.role() == EngineeringRole::Type
        });
        if preserve_untouched {
            evaluations.push(PrimProfileEvaluation {
                prim_path: prim_path.as_str().to_owned(),
                authored,
                outcome: PrimProfileOutcome::KeepAuthoredUntouched,
            });
            continue;
        }

        let specifier =
            read_prim_specifier_from_data(data, prim_path).map_err(anyhow::Error::msg)?;
        let outside_boundary = specifier == Some(Specifier::Class)
            || has_ancestor_in_set(prim_path, &class_subtrees)
            || is_excluded_prim(prim_path, profile, &prototype_prefixes)
            || !matches_boundary_from_data(data, prim_path, specifier, profile)
                .map_err(anyhow::Error::msg)?
            || (!profile.boundary.allow_nested_identified_prims
                && has_ancestor_in_set(prim_path, &identified_by_profile));

        let outcome = if outside_boundary {
            PrimProfileOutcome::OutsideBoundaryOrExcluded
        } else {
            let id_attr = &profile.identity.instance_id_attribute;
            let id_attr_path = prim_path
                .append_property(id_attr.as_str())
                .with_context(|| {
                    format!(
                        "building identity attribute path '{id_attr}' on '{}'",
                        prim_path.as_str()
                    )
                })?;
            if data.spec_type(&id_attr_path) != Some(SpecType::Attribute) {
                PrimProfileOutcome::ProfileMissingId
            } else {
                match read_identity_value_from_data(
                    data,
                    &id_attr_path,
                    &profile.identity.allowed_value_types,
                )
                .map_err(anyhow::Error::msg)?
                {
                    Ok(raw_id) => match EngineeringEntityKey::try_new(
                        layer_scope.clone(),
                        profile.source_system.as_str(),
                        EngineeringRole::Instance,
                        raw_id.as_str(),
                    ) {
                        Ok(profile_key) => {
                            identified_by_profile.insert(prim_path.clone());
                            let display_name = read_optional_display_name_from_data(
                                data,
                                prim_path,
                                profile.identity.display_name_attribute.as_deref(),
                            )
                            .map_err(anyhow::Error::msg)?
                            .ok()
                            .flatten();
                            let type_key = read_optional_derived_type_from_data(
                                data,
                                prim_path,
                                profile,
                                layer_scope,
                            )
                            .map_err(anyhow::Error::msg)?
                            .map(|(key, _)| key);
                            PrimProfileOutcome::ProfileMatched {
                                profile_key,
                                display_name,
                                type_key,
                            }
                        }
                        Err(err) => PrimProfileOutcome::ProfileUnqualified {
                            reason: err.to_string(),
                        },
                    },
                    Err(reason) => PrimProfileOutcome::ProfileUnqualified { reason },
                }
            }
        };

        evaluations.push(PrimProfileEvaluation {
            prim_path: prim_path.as_str().to_owned(),
            authored,
            outcome,
        });
    }

    let layer_has_native_profile_match = evaluations.iter().any(|ev| {
        matches!(
            ev.outcome,
            PrimProfileOutcome::ProfileMatched { .. }
                | PrimProfileOutcome::ProfileUnqualified { .. }
        )
    });
    let layer_has_prior_non_generic = evaluations.iter().any(|ev| {
        !matches!(ev.outcome, PrimProfileOutcome::KeepAuthoredUntouched) && ev.authored.is_some()
    });
    let layer_migration_context = has_explicit_prior_upgrade
        || layer_has_native_profile_match
        || (layer_creator_matches && layer_has_prior_non_generic);

    let mut entries: Vec<ProfileMigrationEntry> = Vec::new();
    for ev in evaluations {
        match (ev.authored, ev.outcome) {
            (Some(authored), PrimProfileOutcome::KeepAuthoredUntouched) => {
                register_identity(
                    layer_id,
                    &ev.prim_path,
                    authored.key,
                    authored.display_name,
                    authored.type_id,
                    tracker,
                    diagnostics,
                );
            }
            (None, PrimProfileOutcome::KeepAuthoredUntouched) => {}
            (
                Some(authored),
                PrimProfileOutcome::ProfileMatched {
                    profile_key,
                    display_name,
                    type_key,
                },
            ) => {
                let key_changed = authored.key != profile_key;
                let effective_display = if profile.identity.display_name_attribute.is_some()
                    || key_changed
                    || has_explicit_prior_upgrade
                {
                    display_name
                } else {
                    authored.display_name.clone()
                };
                let display_changed =
                    authored.display_name.as_deref() != effective_display.as_deref();
                let effective_type_id = type_key.as_ref().map(|k| k.native_id().to_owned());
                register_identity(
                    layer_id,
                    &ev.prim_path,
                    profile_key.clone(),
                    effective_display,
                    effective_type_id,
                    tracker,
                    diagnostics,
                );
                let (status, reason) = if key_changed {
                    (
                        ProfileMigrationMappingStatus::Reconciled,
                        "reconciled authored identity to active profile selector".to_owned(),
                    )
                } else if display_changed {
                    (
                        ProfileMigrationMappingStatus::Reconciled,
                        "reconciled authored identity metadata to active profile".to_owned(),
                    )
                } else {
                    (
                        ProfileMigrationMappingStatus::Preserved,
                        "identity preserved under active profile".to_owned(),
                    )
                };
                entries.push(ProfileMigrationEntry {
                    layer_id: layer_id.to_owned(),
                    prim_path: ev.prim_path,
                    status,
                    prior_key: Some(authored.key),
                    current_key: Some(profile_key),
                    prior_type_key: authored.type_key,
                    current_type_key: type_key,
                    reason,
                });
            }
            (
                None,
                PrimProfileOutcome::ProfileMatched {
                    profile_key,
                    display_name,
                    type_key,
                },
            ) => {
                let effective_type_id = type_key.as_ref().map(|k| k.native_id().to_owned());
                register_identity(
                    layer_id,
                    &ev.prim_path,
                    profile_key.clone(),
                    display_name,
                    effective_type_id,
                    tracker,
                    diagnostics,
                );
                if has_explicit_prior_upgrade || layer_has_prior_non_generic {
                    entries.push(ProfileMigrationEntry {
                        layer_id: layer_id.to_owned(),
                        prim_path: ev.prim_path,
                        status: ProfileMigrationMappingStatus::BoundaryAdded,
                        prior_key: None,
                        current_key: Some(profile_key),
                        prior_type_key: None,
                        current_type_key: type_key,
                        reason: "prim newly qualified under active profile boundary".to_owned(),
                    });
                }
            }
            (Some(authored), PrimProfileOutcome::OutsideBoundaryOrExcluded) => {
                if layer_migration_context {
                    entries.push(ProfileMigrationEntry {
                        layer_id: layer_id.to_owned(),
                        prim_path: ev.prim_path,
                        status: ProfileMigrationMappingStatus::BoundaryRemoved,
                        prior_key: Some(authored.key),
                        current_key: None,
                        prior_type_key: authored.type_key,
                        current_type_key: None,
                        reason: "prim is outside or excluded by active profile boundary".to_owned(),
                    });
                } else {
                    register_identity(
                        layer_id,
                        &ev.prim_path,
                        authored.key,
                        authored.display_name,
                        authored.type_id,
                        tracker,
                        diagnostics,
                    );
                }
            }
            (Some(authored), PrimProfileOutcome::ProfileMissingId) => {
                if layer_migration_context {
                    entries.push(ProfileMigrationEntry {
                        layer_id: layer_id.to_owned(),
                        prim_path: ev.prim_path,
                        status: ProfileMigrationMappingStatus::Unresolved,
                        prior_key: Some(authored.key),
                        current_key: None,
                        prior_type_key: authored.type_key,
                        current_type_key: None,
                        reason: format!(
                            "missing native identity attribute '{}' under active profile",
                            profile.identity.instance_id_attribute
                        ),
                    });
                } else {
                    register_identity(
                        layer_id,
                        &ev.prim_path,
                        authored.key,
                        authored.display_name,
                        authored.type_id,
                        tracker,
                        diagnostics,
                    );
                }
            }
            (Some(authored), PrimProfileOutcome::ProfileUnqualified { reason }) => {
                if layer_migration_context {
                    entries.push(ProfileMigrationEntry {
                        layer_id: layer_id.to_owned(),
                        prim_path: ev.prim_path,
                        status: ProfileMigrationMappingStatus::Unresolved,
                        prior_key: Some(authored.key),
                        current_key: None,
                        prior_type_key: authored.type_key,
                        current_type_key: None,
                        reason,
                    });
                } else {
                    register_identity(
                        layer_id,
                        &ev.prim_path,
                        authored.key,
                        authored.display_name,
                        authored.type_id,
                        tracker,
                        diagnostics,
                    );
                }
            }
            (None, PrimProfileOutcome::ProfileUnqualified { reason }) => {
                if has_explicit_prior_upgrade || layer_has_prior_non_generic {
                    entries.push(ProfileMigrationEntry {
                        layer_id: layer_id.to_owned(),
                        prim_path: ev.prim_path,
                        status: ProfileMigrationMappingStatus::Unresolved,
                        prior_key: None,
                        current_key: None,
                        prior_type_key: None,
                        current_type_key: None,
                        reason,
                    });
                }
            }
            (
                None,
                PrimProfileOutcome::OutsideBoundaryOrExcluded
                | PrimProfileOutcome::ProfileMissingId,
            ) => {}
        }
    }

    Ok((has_explicit_prior_upgrade, entries))
}
