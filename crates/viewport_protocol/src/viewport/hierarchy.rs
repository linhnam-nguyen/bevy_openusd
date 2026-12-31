//! Generic hierarchy contracts shared by prim and virtual BIM projections.
//!
//! A hierarchy node is a presentation row, not a USD namespace mutation. Real
//! scene rows carry a [`SceneAnchor`]; virtual provider rows intentionally do
//! not. The same DTO therefore serves the existing prim tree and future BIM
//! classification without creating a second hierarchy protocol.

use serde::{Deserialize, Serialize};

use super::read_models::{ColorRgb8, SceneAnchor};

/// Stable identity for one row in the active hierarchy provider.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct HierarchyNodeId(pub String);

impl HierarchyNodeId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn for_scene_anchor(anchor: &SceneAnchor) -> Self {
        let instance = anchor.instance_context.as_deref().unwrap_or("single");
        Self::new(format!("prim:{}:{instance}", anchor.prim_path))
    }
}

impl From<String> for HierarchyNodeId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Provider currently supplying the one hierarchy panel.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HierarchySource {
    #[default]
    Prim,
    BimClassification,
}

/// Aggregate presentation visibility for one provider-neutral hierarchy row.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HierarchyVisibilityState {
    #[default]
    Visible,
    Hidden,
    Mixed,
}

impl HierarchyVisibilityState {
    pub fn from_visible(visible: bool) -> Self {
        if visible { Self::Visible } else { Self::Hidden }
    }

    pub fn is_visible(self) -> bool {
        !matches!(self, Self::Hidden)
    }

    /// Mixed groups are restored by the next click, while visible rows hide.
    pub fn next_requested_visibility(self) -> bool {
        matches!(self, Self::Hidden | Self::Mixed)
    }
}

/// One ancestor aggregate included with an authoritative visibility event.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyNodeVisibility {
    pub node_id: HierarchyNodeId,
    pub visibility: HierarchyVisibilityState,
}

/// Provider-neutral hierarchy visibility intent emitted by the hierarchy UI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyVisibilityIntent {
    pub source: HierarchySource,
    pub node_id: HierarchyNodeId,
    pub visible: bool,
}

/// Availability of the current provider's logical hover target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HierarchyGroupHoverAvailability {
    Available,
    Unavailable,
}

/// A logical group focus has no synthetic SceneAnchor. Its revision and
/// controller scope are supplied by the enclosing InteractionReadModel.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyGroupHover {
    pub source: HierarchySource,
    pub node_id: HierarchyNodeId,
    pub availability: HierarchyGroupHoverAvailability,
}

/// Confirmed coverage of a logical group's complete physical membership.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HierarchyGroupCoverage {
    #[default]
    Unavailable,
    None,
    Partial,
    Full,
}

/// Sparse coverage of groups affected by confirmed selection. Omitted groups
/// are unselected only if complete is true; a failed/bounded projection never
/// fabricates a None or Full state from loaded UI pages.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyGroupCoverageSnapshot {
    pub source: HierarchySource,
    pub hierarchy_revision: u64,
    pub selection_revision: u64,
    pub complete: bool,
    pub groups: std::collections::BTreeMap<HierarchyNodeId, HierarchyGroupCoverage>,
}

impl HierarchyGroupCoverageSnapshot {
    pub fn coverage(&self, node: &HierarchyNodeId) -> HierarchyGroupCoverage {
        self.groups.get(node).copied().unwrap_or(if self.complete {
            HierarchyGroupCoverage::None
        } else {
            HierarchyGroupCoverage::Unavailable
        })
    }
}

/// Hierarchy membership filtering, independent of camera or GPU occlusion.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HierarchyGroupSelectionMode {
    #[default]
    All,
    Visible,
}

/// Select a logical group or selectable physical row from the displayed provider.
/// Membership is resolved by the backend, never by a paged client tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyGroupSelectionIntent {
    pub source: HierarchySource,
    pub node_id: HierarchyNodeId,
    pub hierarchy_revision: u64,
    pub selection_revision: u64,
    #[serde(default)]
    pub mode: HierarchyGroupSelectionMode,
    /// With a modifier, remove an entirely selected group, otherwise add it.
    pub additive: bool,
    /// Replace (or retain an already confirmed group), then frame its full
    /// bounds. Never reinterpret a modifier toggle as a focus operation.
    #[serde(default)]
    pub frame: bool,
}

/// Semantic kind of one row in the active hierarchy provider.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HierarchyNodeKind {
    #[default]
    Group,
    Object,
}

/// Provider-neutral hierarchy row.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyNodeReadModel {
    pub id: HierarchyNodeId,
    pub parent_id: Option<HierarchyNodeId>,
    pub kind: HierarchyNodeKind,
    pub selectable: bool,
    pub name: String,
    pub breadcrumb: String,
    pub anchor: Option<SceneAnchor>,
    pub parent_anchor: Option<SceneAnchor>,
    pub visible: bool,
    pub visibility: HierarchyVisibilityState,
    pub has_children: bool,
    #[serde(default)]
    pub movable_import_root: bool,
}

impl HierarchyNodeReadModel {
    #[allow(clippy::too_many_arguments)]
    pub fn scene(
        id: HierarchyNodeId,
        parent_id: Option<HierarchyNodeId>,
        name: String,
        breadcrumb: String,
        anchor: SceneAnchor,
        parent_anchor: Option<SceneAnchor>,
        visible: bool,
        has_children: bool,
    ) -> Self {
        Self {
            id,
            parent_id,
            kind: HierarchyNodeKind::Object,
            selectable: true,
            name,
            breadcrumb,
            anchor: Some(anchor),
            parent_anchor,
            visible,
            visibility: HierarchyVisibilityState::from_visible(visible),
            has_children,
            movable_import_root: false,
        }
    }

    pub fn virtual_node(
        id: HierarchyNodeId,
        parent_id: Option<HierarchyNodeId>,
        name: String,
        breadcrumb: String,
        has_children: bool,
    ) -> Self {
        Self {
            id,
            parent_id,
            kind: HierarchyNodeKind::Group,
            selectable: false,
            name,
            breadcrumb,
            anchor: None,
            parent_anchor: None,
            visible: true,
            visibility: HierarchyVisibilityState::Visible,
            has_children,
            movable_import_root: false,
        }
    }

    /// Creates a virtual row with an explicit provider-neutral kind and
    /// selection policy. The usual virtual-group constructor remains the
    /// concise path for non-selectable classification groups.
    pub fn virtual_node_with_kind(
        id: HierarchyNodeId,
        parent_id: Option<HierarchyNodeId>,
        name: String,
        breadcrumb: String,
        kind: HierarchyNodeKind,
        selectable: bool,
        has_children: bool,
    ) -> Self {
        Self {
            id,
            parent_id,
            kind,
            selectable,
            name,
            breadcrumb,
            anchor: None,
            parent_anchor: None,
            visible: true,
            visibility: HierarchyVisibilityState::Visible,
            has_children,
            movable_import_root: false,
        }
    }

    pub fn set_visibility(&mut self, visibility: HierarchyVisibilityState) {
        self.visibility = visibility;
        self.visible = visibility.is_visible();
    }
}

/// Immutable provider projection shared by hierarchy rendering and search.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyReadModel {
    pub source: HierarchySource,
    pub revision: u64,
    pub nodes: Vec<HierarchyNodeReadModel>,
}

/// One temporary classification presentation color assigned to a real scene
/// anchor. Virtual classification rows never cross this boundary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClassificationColorEntry {
    pub anchor: SceneAnchor,
    pub color: ColorRgb8,
}

/// Browser/application intent for the backend-owned classification color plan.
/// The browser selects a source and level; it never submits entries derived
/// from whatever lazy hierarchy pages happen to be loaded.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClassificationColorIntent {
    pub source: ClassificationColorSource,
    pub active_level: Option<String>,
    pub generation: u64,
}

/// Mutually exclusive classification color source requested by the UI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ClassificationColorSource {
    None,
    Profile(String),
    Auto,
}

/// One bounded page of direct provider children.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyChildrenPage {
    pub source: HierarchySource,
    #[serde(default)]
    pub revision: u64,
    pub parent_id: Option<HierarchyNodeId>,
    pub page: u32,
    pub page_size: u32,
    pub total: u32,
    pub nodes: Vec<HierarchyNodeReadModel>,
    pub has_more: bool,
}

/// One bounded page reference used to reveal a generic hierarchy result.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchyPageReference {
    pub parent_id: Option<HierarchyNodeId>,
    pub page: u32,
}

/// A search match over the same node name that the hierarchy displays.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HierarchySearchMatch {
    pub node_id: HierarchyNodeId,
    /// Eligibility is projected by the authoritative provider, not inferred
    /// from whichever hierarchy pages the client has loaded.
    #[serde(default)]
    pub selectable_group: bool,
    pub name: String,
    pub breadcrumb: String,
    pub anchor: Option<SceneAnchor>,
    pub parent_anchor: Option<SceneAnchor>,
    pub visible: bool,
    pub visibility: HierarchyVisibilityState,
    pub has_children: bool,
    #[serde(default)]
    pub movable_import_root: bool,
    pub reveal_pages: Vec<HierarchyPageReference>,
}
