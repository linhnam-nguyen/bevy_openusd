//! Deterministic overlay planning and filtering for read-only viewport
//! comparison presentation.

use std::collections::{BTreeMap, HashMap};

use usd_model::comparison::{
    ChangeCategory, ChangeCategorySet, ChangePresence, EngineeringEntityChange, FieldMetadataDelta,
    GenericTechnicalChange, ImpactCauseKind, ImpactedOccurrence, SemanticComparisonResult,
    TemporalQualifier,
};
use usd_model::identity::EngineeringEntityKey;
use usd_model::index::PhysicalOccurrenceKey;
use usd_model::value::CanonicalValue;
use viewport_protocol::{
    ColorRgb8, ComparisonLegendRole, ComparisonPresentationFilter, ComparisonPresentationIntent,
    ComparisonPresentationMode, ComparisonSide, HistoricalBimProperty, SceneAnchor,
};

use crate::viewport::rendering::scene::SceneAnchorIndex;

const DEFAULT_GHOST_OPACITY_PERCENT: u8 = 38;
const MAX_HISTORICAL_PROPERTIES: usize = 256;
const MAX_HISTORICAL_VALUE_BYTES: usize = 4096;

/// Live scene mesh styling and presentation-only visibility override for one
/// target prim path during active revision comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LiveOccurrencePresentation {
    pub(super) role: ComparisonLegendRole,
    pub(super) color: ColorRgb8,
    pub(super) visible: bool,
}

/// Request to hydrate historical baseline geometry for one deleted or
/// displaced/geometry-changed occurrence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BeforeGhostRequest {
    pub(super) occurrence_key: String,
    pub(super) prim_path: String,
    pub(super) legend_role: ComparisonLegendRole,
    pub(super) ghost_opacity_percent: u8,
    pub(super) source_revision_id: String,
}

/// Read-only occurrence metadata retained for historical selection and picking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlannedOccurrenceDetail {
    pub(super) occurrence_key: String,
    pub(super) default_side: ComparisonSide,
    pub(super) baseline_prim_path: Option<String>,
    pub(super) target_prim_path: Option<String>,
    pub(super) engineering_key: Option<String>,
    pub(super) display_name: String,
    pub(super) legend_role: ComparisonLegendRole,
    pub(super) categories: ChangeCategorySet,
    pub(super) metadata_properties: Vec<HistoricalBimProperty>,
}

/// Complete deterministic viewport overlay plan derived from one authoritative
/// [`SemanticComparisonResult`] and [`ComparisonPresentationIntent`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ComparisonOverlayPlan {
    pub(super) comparison_identity_key: String,
    pub(super) baseline_revision_id: String,
    pub(super) target_revision_id: String,
    pub(super) show_unchanged: bool,
    pub(super) live_overrides: BTreeMap<String, LiveOccurrencePresentation>,
    pub(super) before_ghosts: Vec<BeforeGhostRequest>,
    pub(super) occurrences_by_key: BTreeMap<String, PlannedOccurrenceDetail>,
}

#[derive(Clone, Debug)]
struct CandidateOccurrence {
    occurrence_key: String,
    role: ComparisonLegendRole,
    categories: ChangeCategorySet,
    temporal_qualifiers: Vec<TemporalQualifier>,
    engineering_key: Option<String>,
    display_name: String,
    baseline_prim_path: Option<String>,
    target_prim_path: Option<String>,
    needs_before_ghost: bool,
    metadata_properties: Vec<HistoricalBimProperty>,
}

/// Builds a deterministic presentation overlay plan from an authoritative
/// comparison result without recomputing or inventing any diffs.
///
/// Precedence follows presence-first ordering:
/// `Created > Deleted > Modified > IndirectImpact > Uncertain > Unchanged`
/// while preserving all [`ChangeCategorySet`] flags and [`TemporalQualifier`]s.
pub(super) fn build_comparison_overlay_plan(
    result: &SemanticComparisonResult,
    intent: &ComparisonPresentationIntent,
) -> ComparisonOverlayPlan {
    let mut impacted_by_eng: HashMap<&EngineeringEntityKey, Vec<&ImpactedOccurrence>> =
        HashMap::new();
    let mut impacted_by_path: HashMap<&str, Vec<&ImpactedOccurrence>> = HashMap::new();
    for impacted in &result.impacted_occurrences {
        if let Some(eng_key) = impacted.owning_engineering_key.as_ref() {
            impacted_by_eng.entry(eng_key).or_default().push(impacted);
        }
        impacted_by_path
            .entry(impacted.prim_path.as_str())
            .or_default()
            .push(impacted);
    }

    let mut candidates: BTreeMap<String, CandidateOccurrence> = BTreeMap::new();
    let mut path_to_key: HashMap<String, String> = HashMap::new();

    for change in &result.engineering_instances {
        ingest_engineering_change(
            change,
            &impacted_by_eng,
            &impacted_by_path,
            &mut candidates,
            &mut path_to_key,
        );
    }

    for change in &result.generic_technical_changes {
        ingest_generic_change(change, &impacted_by_path, &mut candidates, &mut path_to_key);
    }

    for impacted in &result.impacted_occurrences {
        ingest_impacted_occurrence(impacted, &mut candidates, &mut path_to_key);
    }

    for uncertain in &result.uncertain_impacts {
        let key = uncertain
            .occurrence_key
            .as_ref()
            .map(PhysicalOccurrenceKey::to_canonical_key)
            .or_else(|| path_to_key.get(&uncertain.prim_path).cloned())
            .unwrap_or_else(|| {
                canonical_occurrence_key(
                    &uncertain.prim_path,
                    uncertain.owning_engineering_key.as_ref(),
                )
            });
        let display_name = leaf_prim_name(&uncertain.prim_path);
        merge_candidate(
            &mut candidates,
            &mut path_to_key,
            CandidateOccurrence {
                occurrence_key: key,
                role: ComparisonLegendRole::Uncertain,
                categories: ChangeCategorySet::empty(),
                temporal_qualifiers: Vec::new(),
                engineering_key: uncertain
                    .owning_engineering_key
                    .as_ref()
                    .map(engineering_key_string),
                display_name,
                baseline_prim_path: Some(uncertain.prim_path.clone()),
                target_prim_path: Some(uncertain.prim_path.clone()),
                needs_before_ghost: false,
                metadata_properties: Vec::new(),
            },
        );
    }

    let mut live_overrides: BTreeMap<String, LiveOccurrencePresentation> = BTreeMap::new();
    let mut before_ghosts = Vec::new();
    let mut occurrences_by_key = BTreeMap::new();

    let show_ghosts = intent.mode == ComparisonPresentationMode::Before
        || (intent.mode == ComparisonPresentationMode::Overlay && intent.filter.show_before_ghosts);

    for candidate in candidates.into_values() {
        let baseline_prim_path = candidate
            .baseline_prim_path
            .clone()
            .filter(|path| path.starts_with('/'));
        let target_prim_path = candidate
            .target_prim_path
            .clone()
            .filter(|path| path.starts_with('/'));
        if baseline_prim_path.is_some() || target_prim_path.is_some() {
            let default_side = match candidate.role {
                ComparisonLegendRole::Deleted if baseline_prim_path.is_some() => {
                    ComparisonSide::Before
                }
                ComparisonLegendRole::Modified | ComparisonLegendRole::IndirectImpact
                    if candidate.needs_before_ghost && baseline_prim_path.is_some() =>
                {
                    ComparisonSide::Before
                }
                _ if target_prim_path.is_some() => ComparisonSide::After,
                _ => ComparisonSide::Before,
            };
            occurrences_by_key.insert(
                candidate.occurrence_key.clone(),
                PlannedOccurrenceDetail {
                    occurrence_key: candidate.occurrence_key.clone(),
                    default_side,
                    baseline_prim_path,
                    target_prim_path,
                    engineering_key: candidate.engineering_key.clone(),
                    display_name: candidate.display_name.clone(),
                    legend_role: candidate.role,
                    categories: candidate.categories,
                    metadata_properties: candidate.metadata_properties.clone(),
                },
            );
        }

        // In Before mode, live target-only additions and displaced/reshaped
        // target meshes did not exist at their target state in the baseline
        // revision and must be hidden regardless of filter toggles or baseline
        // acquisition outcomes.
        if intent.mode == ComparisonPresentationMode::Before {
            if candidate.role == ComparisonLegendRole::Created {
                if let Some(target_path) = candidate.target_prim_path.as_deref() {
                    upsert_live_override(
                        &mut live_overrides,
                        target_path,
                        ComparisonLegendRole::Created,
                        false,
                    );
                }
                continue;
            }
            if candidate.needs_before_ghost {
                if let Some(target_path) = candidate.target_prim_path.as_deref() {
                    upsert_live_override(&mut live_overrides, target_path, candidate.role, false);
                }
                if matches_filter(&candidate, &intent.filter)
                    && let Some(baseline_path) = candidate.baseline_prim_path.as_deref()
                    && baseline_path.starts_with('/')
                {
                    before_ghosts.push(BeforeGhostRequest {
                        occurrence_key: candidate.occurrence_key,
                        prim_path: baseline_path.to_owned(),
                        legend_role: candidate.role,
                        ghost_opacity_percent: DEFAULT_GHOST_OPACITY_PERCENT,
                        source_revision_id: result.identity.baseline_revision_id.clone(),
                    });
                }
                continue;
            }
        }

        if !matches_filter(&candidate, &intent.filter) {
            continue;
        }

        if let Some(target_path) = candidate.target_prim_path.as_deref() {
            upsert_live_override(&mut live_overrides, target_path, candidate.role, true);
        }

        if show_ghosts
            && candidate.needs_before_ghost
            && let Some(baseline_path) = candidate.baseline_prim_path.as_deref()
            && baseline_path.starts_with('/')
        {
            before_ghosts.push(BeforeGhostRequest {
                occurrence_key: candidate.occurrence_key,
                prim_path: baseline_path.to_owned(),
                legend_role: candidate.role,
                ghost_opacity_percent: DEFAULT_GHOST_OPACITY_PERCENT,
                source_revision_id: result.identity.baseline_revision_id.clone(),
            });
        }
    }

    ComparisonOverlayPlan {
        comparison_identity_key: result.identity.to_canonical_key(),
        baseline_revision_id: result.identity.baseline_revision_id.clone(),
        target_revision_id: result.identity.target_revision_id.clone(),
        show_unchanged: intent.filter.show_unchanged,
        live_overrides,
        before_ghosts,
        occurrences_by_key,
    }
}

fn ingest_engineering_change(
    change: &EngineeringEntityChange,
    impacted_by_eng: &HashMap<&EngineeringEntityKey, Vec<&ImpactedOccurrence>>,
    impacted_by_path: &HashMap<&str, Vec<&ImpactedOccurrence>>,
    candidates: &mut BTreeMap<String, CandidateOccurrence>,
    path_to_key: &mut HashMap<String, String>,
) {
    let base_role = role_from_presence(change.presence);
    let matching_impacted = impacted_by_eng
        .get(&change.key)
        .map(Vec::as_slice)
        .or_else(|| {
            change
                .new_prim_path
                .as_deref()
                .and_then(|path| impacted_by_path.get(path).map(Vec::as_slice))
        })
        .or_else(|| {
            change
                .old_prim_path
                .as_deref()
                .and_then(|path| impacted_by_path.get(path).map(Vec::as_slice))
        })
        .unwrap_or(&[]);

    let path_moved = change.old_prim_path.is_some()
        && change.new_prim_path.is_some()
        && change.old_prim_path != change.new_prim_path;
    let metadata_properties = metadata_deltas_to_properties(&change.metadata_changes);
    let engineering_key = engineering_key_string(&change.key);

    if !matching_impacted.is_empty() {
        let mut sorted_impacted: Vec<&ImpactedOccurrence> = matching_impacted.to_vec();
        sorted_impacted.sort_by(|left, right| {
            left.key
                .to_canonical_key()
                .cmp(&right.key.to_canonical_key())
        });
        for impacted in sorted_impacted {
            let mut role = base_role;
            if role == ComparisonLegendRole::Unchanged {
                if impacted.is_direct {
                    role = ComparisonLegendRole::Modified;
                } else if impacted.is_indirect {
                    role = ComparisonLegendRole::IndirectImpact;
                }
            }
            let categories =
                merge_categories(change.categories, categories_from_impacted(impacted));
            let baseline_prim_path = if change.presence == ChangePresence::Created {
                None
            } else if path_moved && matching_impacted.len() == 1 {
                change.old_prim_path.clone()
            } else {
                Some(impacted.prim_path.clone())
            };
            let target_prim_path = if change.presence == ChangePresence::Deleted {
                None
            } else {
                Some(impacted.prim_path.clone())
            };
            let display_name = change
                .new_display_name
                .as_deref()
                .or(change.old_display_name.as_deref())
                .filter(|name| !name.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| leaf_prim_name(&impacted.prim_path));
            let needs_before_ghost = match role {
                ComparisonLegendRole::Deleted => baseline_prim_path.is_some(),
                ComparisonLegendRole::Modified => {
                    baseline_prim_path.is_some()
                        && (categories.contains(ChangeCategory::Transform)
                            || categories.contains(ChangeCategory::Geometry)
                            || categories.contains(ChangeCategory::Hierarchy)
                            || impacted.effective_world_transform_changed
                            || path_moved)
                }
                ComparisonLegendRole::IndirectImpact => {
                    baseline_prim_path.is_some() && impacted.effective_world_transform_changed
                }
                _ => false,
            };
            merge_candidate(
                candidates,
                path_to_key,
                CandidateOccurrence {
                    occurrence_key: impacted.key.to_canonical_key(),
                    role,
                    categories,
                    temporal_qualifiers: change.temporal_qualifiers.clone(),
                    engineering_key: Some(engineering_key.clone()),
                    display_name,
                    baseline_prim_path,
                    target_prim_path,
                    needs_before_ghost,
                    metadata_properties: metadata_properties.clone(),
                },
            );
        }
        return;
    }

    let primary_path = match change.presence {
        ChangePresence::Deleted => change
            .old_prim_path
            .as_deref()
            .or(change.new_prim_path.as_deref()),
        _ => change
            .new_prim_path
            .as_deref()
            .or(change.old_prim_path.as_deref()),
    };
    let Some(primary_path) = primary_path else {
        return;
    };

    let occurrence_key = canonical_occurrence_key(primary_path, Some(&change.key));
    let display_name = change
        .new_display_name
        .as_deref()
        .or(change.old_display_name.as_deref())
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| leaf_prim_name(primary_path));
    let needs_before_ghost = match base_role {
        ComparisonLegendRole::Deleted => change.old_prim_path.is_some(),
        ComparisonLegendRole::Modified => {
            change.old_prim_path.is_some()
                && (change.categories.contains(ChangeCategory::Transform)
                    || change.categories.contains(ChangeCategory::Geometry)
                    || change.categories.contains(ChangeCategory::Hierarchy)
                    || path_moved)
        }
        _ => false,
    };

    merge_candidate(
        candidates,
        path_to_key,
        CandidateOccurrence {
            occurrence_key,
            role: base_role,
            categories: change.categories,
            temporal_qualifiers: change.temporal_qualifiers.clone(),
            engineering_key: Some(engineering_key),
            display_name,
            baseline_prim_path: change.old_prim_path.clone(),
            target_prim_path: change.new_prim_path.clone(),
            needs_before_ghost,
            metadata_properties,
        },
    );
}

fn ingest_generic_change(
    change: &GenericTechnicalChange,
    impacted_by_path: &HashMap<&str, Vec<&ImpactedOccurrence>>,
    candidates: &mut BTreeMap<String, CandidateOccurrence>,
    path_to_key: &mut HashMap<String, String>,
) {
    let role = role_from_presence(change.presence);
    let occurrence_key = impacted_by_path
        .get(change.prim_path.as_str())
        .and_then(|list| (list.len() == 1).then(|| list[0].key.to_canonical_key()))
        .or_else(|| path_to_key.get(&change.prim_path).cloned())
        .unwrap_or_else(|| canonical_occurrence_key(&change.prim_path, None));

    let baseline_prim_path =
        (change.presence != ChangePresence::Created).then(|| change.prim_path.clone());
    let target_prim_path =
        (change.presence != ChangePresence::Deleted).then(|| change.prim_path.clone());
    let needs_before_ghost = role == ComparisonLegendRole::Deleted
        || (role == ComparisonLegendRole::Modified
            && (change.categories.contains(ChangeCategory::Transform)
                || change.categories.contains(ChangeCategory::Geometry)
                || change.categories.contains(ChangeCategory::Hierarchy)));

    merge_candidate(
        candidates,
        path_to_key,
        CandidateOccurrence {
            occurrence_key,
            role,
            categories: change.categories,
            temporal_qualifiers: change.temporal_qualifiers.clone(),
            engineering_key: None,
            display_name: leaf_prim_name(&change.prim_path),
            baseline_prim_path,
            target_prim_path,
            needs_before_ghost,
            metadata_properties: Vec::new(),
        },
    );
}

fn ingest_impacted_occurrence(
    impacted: &ImpactedOccurrence,
    candidates: &mut BTreeMap<String, CandidateOccurrence>,
    path_to_key: &mut HashMap<String, String>,
) {
    let key = impacted.key.to_canonical_key();
    let role = if impacted.is_direct {
        ComparisonLegendRole::Modified
    } else if impacted.is_indirect {
        ComparisonLegendRole::IndirectImpact
    } else {
        ComparisonLegendRole::Unchanged
    };
    let categories = categories_from_impacted(impacted);
    let needs_before_ghost = (role == ComparisonLegendRole::Modified
        && (impacted.effective_world_transform_changed
            || categories.contains(ChangeCategory::Transform)
            || categories.contains(ChangeCategory::Geometry)))
        || (role == ComparisonLegendRole::IndirectImpact
            && impacted.effective_world_transform_changed);

    merge_candidate(
        candidates,
        path_to_key,
        CandidateOccurrence {
            occurrence_key: key,
            role,
            categories,
            temporal_qualifiers: Vec::new(),
            engineering_key: impacted
                .owning_engineering_key
                .as_ref()
                .map(engineering_key_string),
            display_name: leaf_prim_name(&impacted.prim_path),
            baseline_prim_path: Some(impacted.prim_path.clone()),
            target_prim_path: Some(impacted.prim_path.clone()),
            needs_before_ghost,
            metadata_properties: Vec::new(),
        },
    );
}

fn merge_candidate(
    candidates: &mut BTreeMap<String, CandidateOccurrence>,
    path_to_key: &mut HashMap<String, String>,
    incoming: CandidateOccurrence,
) {
    let key = incoming.occurrence_key.clone();
    if let Some(target_path) = incoming.target_prim_path.as_ref() {
        path_to_key
            .entry(target_path.clone())
            .or_insert_with(|| key.clone());
    }
    if let Some(baseline_path) = incoming.baseline_prim_path.as_ref() {
        path_to_key
            .entry(baseline_path.clone())
            .or_insert_with(|| key.clone());
    }

    if let Some(existing) = candidates.get_mut(&key) {
        existing.role = existing.role.min(incoming.role);
        existing.categories = merge_categories(existing.categories, incoming.categories);
        for qualifier in incoming.temporal_qualifiers {
            if !existing.temporal_qualifiers.contains(&qualifier) {
                existing.temporal_qualifiers.push(qualifier);
            }
        }
        if existing.engineering_key.is_none() {
            existing.engineering_key = incoming.engineering_key;
        }
        if existing.baseline_prim_path.is_none() {
            existing.baseline_prim_path = incoming.baseline_prim_path;
        }
        if existing.target_prim_path.is_none() {
            existing.target_prim_path = incoming.target_prim_path;
        }
        // Preserve presence-side invariants when auxiliary records (such as
        // uncertain impacts or impacted occurrences) merge into Created or
        // Deleted occurrences.
        match existing.role {
            ComparisonLegendRole::Created => existing.baseline_prim_path = None,
            ComparisonLegendRole::Deleted => existing.target_prim_path = None,
            _ => {}
        }
        existing.needs_before_ghost |= incoming.needs_before_ghost;
        if existing.metadata_properties.is_empty() && !incoming.metadata_properties.is_empty() {
            existing.metadata_properties = incoming.metadata_properties;
        }
    } else {
        candidates.insert(key, incoming);
    }
}

fn upsert_live_override(
    live_overrides: &mut BTreeMap<String, LiveOccurrencePresentation>,
    prim_path: &str,
    role: ComparisonLegendRole,
    visible: bool,
) {
    if let Some(existing) = live_overrides.get_mut(prim_path) {
        existing.role = existing.role.min(role);
        existing.color = existing.role.default_color();
        existing.visible &= visible;
    } else {
        live_overrides.insert(
            prim_path.to_owned(),
            LiveOccurrencePresentation {
                role,
                color: role.default_color(),
                visible,
            },
        );
    }
}

fn matches_filter(candidate: &CandidateOccurrence, filter: &ComparisonPresentationFilter) -> bool {
    match candidate.role {
        ComparisonLegendRole::IndirectImpact if !filter.include_indirect_impacts => return false,
        ComparisonLegendRole::Unchanged if !filter.show_unchanged => return false,
        _ => {}
    }
    if !filter.categories.is_empty()
        && !candidate
            .categories
            .iter()
            .any(|category| filter.categories.contains(category))
    {
        return false;
    }
    if !filter.temporal_qualifiers.is_empty()
        && !candidate
            .temporal_qualifiers
            .iter()
            .any(|qualifier| filter.temporal_qualifiers.contains(qualifier))
    {
        return false;
    }
    true
}

pub(super) fn resolve_linked_current_anchor(
    role: ComparisonLegendRole,
    target_prim_path: Option<&str>,
    scene_index: &SceneAnchorIndex,
) -> Option<SceneAnchor> {
    if role == ComparisonLegendRole::Deleted {
        return None;
    }
    let target_path = target_prim_path?;
    let anchor = SceneAnchor::active_session(target_path);
    scene_index
        .contains_logical_anchor(&anchor)
        .then_some(anchor)
}

fn role_from_presence(presence: ChangePresence) -> ComparisonLegendRole {
    match presence {
        ChangePresence::Created => ComparisonLegendRole::Created,
        ChangePresence::Deleted => ComparisonLegendRole::Deleted,
        ChangePresence::Modified => ComparisonLegendRole::Modified,
        ChangePresence::Unchanged => ComparisonLegendRole::Unchanged,
    }
}

fn categories_from_impacted(impacted: &ImpactedOccurrence) -> ChangeCategorySet {
    let mut set = ChangeCategorySet::empty();
    for cause in &impacted.causes {
        match &cause.kind {
            ImpactCauseKind::DirectInstanceChange { categories, .. }
            | ImpactCauseKind::SharedTypeChange { categories, .. }
            | ImpactCauseKind::SharedMaterialChange { categories, .. }
            | ImpactCauseKind::ParentGroupChange { categories, .. }
            | ImpactCauseKind::DirectGenericChange { categories, .. } => {
                set = merge_categories(set, *categories);
            }
            ImpactCauseKind::CompositionChange { .. } => {
                set.insert(ChangeCategory::Composition);
            }
            ImpactCauseKind::RelationshipChange { .. } => {
                set.insert(ChangeCategory::Relationships);
            }
            ImpactCauseKind::StageUnitContextChange { .. } => {
                set.insert(ChangeCategory::Transform);
            }
        }
    }
    if impacted.effective_world_transform_changed {
        set.insert(ChangeCategory::Transform);
    }
    if impacted.effective_material_changed {
        set.insert(ChangeCategory::Appearance);
    }
    set
}

fn merge_categories(mut left: ChangeCategorySet, right: ChangeCategorySet) -> ChangeCategorySet {
    for category in right.iter() {
        left.insert(category);
    }
    left
}

fn canonical_occurrence_key(
    prim_path: &str,
    engineering_key: Option<&EngineeringEntityKey>,
) -> String {
    if let Ok(key) = PhysicalOccurrenceKey::try_new(Vec::new(), prim_path, None) {
        return key.to_canonical_key();
    }
    if let Some(eng) = engineering_key {
        return engineering_key_string(eng);
    }
    prim_path.to_owned()
}

fn engineering_key_string(key: &EngineeringEntityKey) -> String {
    key.to_entity_key().as_str().to_owned()
}

fn leaf_prim_name(prim_path: &str) -> String {
    prim_path
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("Prim")
        .to_owned()
}

fn metadata_deltas_to_properties(deltas: &[FieldMetadataDelta]) -> Vec<HistoricalBimProperty> {
    let mut properties = Vec::new();
    for delta in deltas.iter().take(MAX_HISTORICAL_PROPERTIES) {
        let Some(value) = delta.old_value.as_ref().or(delta.new_value.as_ref()) else {
            continue;
        };
        let unit = delta
            .old_measurement
            .as_ref()
            .or(delta.new_measurement.as_ref())
            .map(|measurement| {
                measurement
                    .source_unit
                    .as_ref()
                    .unwrap_or(&measurement.canonical_unit)
                    .as_str()
                    .to_owned()
            });
        let name = delta.field_name.trim();
        if name.is_empty() || name.contains('\0') {
            continue;
        }
        properties.push(HistoricalBimProperty {
            name: name.to_owned(),
            value: truncate_utf8(&format_canonical_value(value), MAX_HISTORICAL_VALUE_BYTES),
            group: Some("Comparison".to_owned()),
            unit,
        });
    }
    properties
}

pub(super) fn format_canonical_value(value: &CanonicalValue) -> String {
    match value {
        CanonicalValue::Null => "null".to_owned(),
        CanonicalValue::Bool(flag) => flag.to_string(),
        CanonicalValue::Integer(number) => number.to_string(),
        CanonicalValue::Real(number) => {
            if number.fract() == 0.0 && number.is_finite() {
                format!("{number:.1}")
            } else {
                number.to_string()
            }
        }
        CanonicalValue::Text(text) => text.replace('\0', ""),
        CanonicalValue::TextArray(items) => items
            .iter()
            .map(|item| item.replace('\0', ""))
            .collect::<Vec<_>>()
            .join(", "),
        CanonicalValue::NumberArray(items) => items
            .iter()
            .map(f64::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        CanonicalValue::Json(raw) => raw.replace('\0', ""),
    }
}

pub(super) fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}
