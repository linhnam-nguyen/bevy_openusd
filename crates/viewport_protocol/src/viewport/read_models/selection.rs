use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashSet;

use super::identity::SceneAnchor;
use crate::viewport::constants::MAX_SELECTION_TRANSFER_ID_BYTES;
use crate::{MAX_SELECTION_CHUNKS, MAX_SELECTION_TARGETS, ProtocolValidationError};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionReadModel {
    /// The complete authoritative selection set, in deterministic order.
    pub targets: Vec<SceneAnchor>,
    /// The active primary target, which must be a member of [`Self::targets`].
    pub primary: Option<SceneAnchor>,
}

impl SelectionReadModel {
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        Self::validate_parts(&self.targets, self.primary.as_ref())
    }

    pub fn validate_parts(
        targets: &[SceneAnchor],
        primary: Option<&SceneAnchor>,
    ) -> Result<(), ProtocolValidationError> {
        if targets.len() > MAX_SELECTION_TARGETS {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.targets",
            });
        }

        let mut seen = HashSet::with_capacity(targets.len());
        for target in targets {
            target.validate()?;
            if !seen.insert(target) {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "selection.targets",
                });
            }
        }

        if let Some(primary) = primary {
            primary.validate()?;
            if !targets.contains(primary) {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "selection.primary",
                });
            }
        }
        Ok(())
    }

    pub fn canonicalize(&mut self) -> Result<(), ProtocolValidationError> {
        self.validate()?;
        self.targets.sort_unstable();
        Ok(())
    }

    /// Applies one authoritative server-side selection transaction without
    /// requiring the complete selection set on the wire.
    pub fn apply_delta(
        &mut self,
        added: &[SceneAnchor],
        removed: &[SceneAnchor],
        primary: Option<SceneAnchor>,
        count: u32,
    ) -> Result<(), ProtocolValidationError> {
        validate_delta_targets(added)?;
        validate_delta_targets(removed)?;
        let added_set = added.iter().collect::<HashSet<_>>();
        if removed.iter().any(|target| added_set.contains(target)) {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.delta",
            });
        }

        let mut next = self.clone();
        for target in removed {
            if !next.targets.contains(target) {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "selection.removed",
                });
            }
        }
        for target in added {
            if next.targets.contains(target) {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "selection.added",
                });
            }
        }
        next.targets.retain(|target| !removed.contains(target));
        next.targets.extend(added.iter().cloned());
        next.primary = primary;
        next.canonicalize()?;
        if next.targets.len() != count as usize {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.count",
            });
        }
        *self = next;
        Ok(())
    }

    pub fn from_legacy_target(target: Option<SceneAnchor>) -> Self {
        let Some(target) = target else {
            return Self::default();
        };
        Self {
            targets: vec![target.clone()],
            primary: Some(target),
        }
    }
}

fn validate_delta_targets(targets: &[SceneAnchor]) -> Result<(), ProtocolValidationError> {
    if targets.len() > MAX_SELECTION_TARGETS {
        return Err(ProtocolValidationError::InvalidInput {
            field: "selection.delta",
        });
    }
    let mut seen = HashSet::with_capacity(targets.len());
    for target in targets {
        target.validate()?;
        if !seen.insert(target) {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.delta",
            });
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct SelectionReadModelWire<'a> {
    targets: &'a [SceneAnchor],
    primary: &'a Option<SceneAnchor>,
}

#[derive(Deserialize)]
struct SelectionReadModelInput {
    #[serde(default)]
    targets: Vec<SceneAnchor>,
    #[serde(default)]
    primary: Option<SceneAnchor>,
    #[serde(default)]
    target: Option<SceneAnchor>,
}

impl Serialize for SelectionReadModel {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.validate().map_err(serde::ser::Error::custom)?;
        SelectionReadModelWire {
            targets: &self.targets,
            primary: &self.primary,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SelectionReadModel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = SelectionReadModelInput::deserialize(deserializer)?;
        let has_new_fields = !input.targets.is_empty() || input.primary.is_some();
        if input.target.is_some() && has_new_fields {
            return Err(D::Error::custom(
                "selection cannot contain both legacy target and multi-selection fields",
            ));
        }

        let mut selection = if input.target.is_some() {
            Self::from_legacy_target(input.target)
        } else {
            Self {
                targets: input.targets,
                primary: input.primary,
            }
        };
        selection.canonicalize().map_err(D::Error::custom)?;
        Ok(selection)
    }
}

/// Operation carried by a chunked selection transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionChunkKind {
    /// Replaces the complete selection set (used for oversized replacements,
    /// detached snapshot selections, and compact full clears).
    Replace,
    /// Applies an incremental delta (`added` and `removed`) against the prior
    /// authoritative selection revision.
    Delta,
}

/// One bounded transport chunk of an oversized authoritative selection update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionChunk {
    /// Stable identifier grouping chunks that belong to one selection transfer.
    pub transfer_id: String,
    /// Whether the assembled payload replaces the selection or applies a delta.
    pub kind: SelectionChunkKind,
    /// Authoritative selection revision when known (`Some` for deltas, compact
    /// clears, and detached snapshot selections; `None` for unrevisioned
    /// `SelectionChanged`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Zero-based chunk index (`< chunk_count`).
    pub chunk_index: u32,
    /// Total number of chunks in this transfer (`1..=MAX_SELECTION_CHUNKS`).
    pub chunk_count: u32,
    /// Targets added (for `Delta`) or full replacement targets (for `Replace`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<SceneAnchor>,
    /// Targets removed (for `Delta`; must be empty for `Replace`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<SceneAnchor>,
    /// Final primary selection target, carried on chunk `0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<SceneAnchor>,
    /// Final total selection count once this transfer completes.
    pub count: u32,
}

impl SelectionChunk {
    /// Validates structural bounds, chunk indices, and anchor syntax.
    pub fn validate(&self) -> Result<(), ProtocolValidationError> {
        if self.transfer_id.trim().is_empty() {
            return Err(ProtocolValidationError::EmptyField {
                field: "selection.chunk.transfer_id",
            });
        }
        if self.transfer_id.len() > MAX_SELECTION_TRANSFER_ID_BYTES
            || self.transfer_id.contains('\0')
        {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.chunk.transfer_id",
            });
        }
        if self.chunk_count == 0 || self.chunk_count > MAX_SELECTION_CHUNKS {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.chunk.chunk_count",
            });
        }
        if self.chunk_index >= self.chunk_count {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.chunk.chunk_index",
            });
        }
        if (self.count as usize) > MAX_SELECTION_TARGETS {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.count",
            });
        }

        validate_delta_targets(&self.added)?;
        validate_delta_targets(&self.removed)?;

        match self.kind {
            SelectionChunkKind::Replace => {
                if !self.removed.is_empty() {
                    return Err(ProtocolValidationError::InvalidInput {
                        field: "selection.chunk.removed",
                    });
                }
                if self.added.len() > self.count as usize
                    || (self.chunk_count == 1 && self.added.len() != self.count as usize)
                {
                    return Err(ProtocolValidationError::InvalidInput {
                        field: "selection.count",
                    });
                }
            }
            SelectionChunkKind::Delta => {
                if self.revision.is_none() {
                    return Err(ProtocolValidationError::InvalidInput {
                        field: "selection.chunk.revision",
                    });
                }
                if !self.added.is_empty() && !self.removed.is_empty() {
                    let added_set = self.added.iter().collect::<HashSet<_>>();
                    if self.removed.iter().any(|target| added_set.contains(target)) {
                        return Err(ProtocolValidationError::InvalidInput {
                            field: "selection.delta",
                        });
                    }
                }
            }
        }

        if let Some(primary) = &self.primary {
            primary.validate()?;
            if self.chunk_index > 0 || self.count == 0 {
                return Err(ProtocolValidationError::InvalidInput {
                    field: "selection.primary",
                });
            }
        }

        if self.chunk_count > 1 && self.added.is_empty() && self.removed.is_empty() {
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.chunk",
            });
        }

        Ok(())
    }
}

/// Complete authoritative selection update produced once every chunk arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssembledSelection {
    Replace {
        revision: Option<u64>,
        selection: SelectionReadModel,
    },
    Delta {
        revision: u64,
        added: Vec<SceneAnchor>,
        removed: Vec<SceneAnchor>,
        primary: Option<SceneAnchor>,
        count: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChunkTargets {
    added: Vec<SceneAnchor>,
    removed: Vec<SceneAnchor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveSelectionTransfer {
    transfer_id: String,
    kind: SelectionChunkKind,
    revision: Option<u64>,
    chunk_count: u32,
    primary: Option<SceneAnchor>,
    count: u32,
    chunks: Vec<Option<ChunkTargets>>,
    received_count: u32,
    total_added: usize,
    total_removed: usize,
}

/// Bounded client-side buffer that reassembles chunked selection updates
/// atomically without exposing intermediate chunks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionChunkAssembler {
    active: Option<ActiveSelectionTransfer>,
}

impl SelectionChunkAssembler {
    /// Discards any buffered incomplete transfer.
    pub fn clear(&mut self) {
        self.active = None;
    }

    /// Accepts one validated selection chunk and returns `Ok(Some(_))` only
    /// when every chunk of the active transfer has arrived and passed
    /// completeness validation. Any invalid or conflicting chunk clears the
    /// incomplete buffer immediately.
    pub fn push(
        &mut self,
        chunk: SelectionChunk,
    ) -> Result<Option<AssembledSelection>, ProtocolValidationError> {
        if let Err(error) = chunk.validate() {
            self.clear();
            return Err(error);
        }

        let starts_new_transfer = match &self.active {
            None => {
                if chunk.chunk_index != 0 {
                    return Err(ProtocolValidationError::InvalidInput {
                        field: "selection.chunk.chunk_index",
                    });
                }
                true
            }
            Some(active) if active.transfer_id != chunk.transfer_id => {
                if chunk.chunk_index != 0 {
                    self.clear();
                    return Err(ProtocolValidationError::InvalidInput {
                        field: "selection.chunk.transfer_id",
                    });
                }
                true
            }
            Some(_) => false,
        };

        if starts_new_transfer {
            self.active = Some(ActiveSelectionTransfer {
                transfer_id: chunk.transfer_id,
                kind: chunk.kind,
                revision: chunk.revision,
                chunk_count: chunk.chunk_count,
                primary: chunk.primary,
                count: chunk.count,
                chunks: vec![None; chunk.chunk_count as usize],
                received_count: 0,
                total_added: 0,
                total_removed: 0,
            });
        }

        let active = self
            .active
            .as_mut()
            .expect("selection transfer is initialized before storing chunk");

        if !starts_new_transfer
            && (active.kind != chunk.kind
                || active.revision != chunk.revision
                || active.chunk_count != chunk.chunk_count
                || active.count != chunk.count)
        {
            self.clear();
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.chunk",
            });
        }

        let index = chunk.chunk_index as usize;
        if active.chunks[index].is_some() {
            self.clear();
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.chunk.chunk_index",
            });
        }

        let next_added = active.total_added.saturating_add(chunk.added.len());
        let next_removed = active.total_removed.saturating_add(chunk.removed.len());
        if next_added > MAX_SELECTION_TARGETS || next_removed > MAX_SELECTION_TARGETS {
            self.clear();
            return Err(ProtocolValidationError::InvalidInput {
                field: "selection.targets",
            });
        }

        active.total_added = next_added;
        active.total_removed = next_removed;
        active.chunks[index] = Some(ChunkTargets {
            added: chunk.added,
            removed: chunk.removed,
        });
        active.received_count = active.received_count.saturating_add(1);

        if active.received_count < active.chunk_count {
            return Ok(None);
        }

        let completed = self
            .active
            .take()
            .expect("completed selection transfer must be present");
        let mut added = Vec::with_capacity(completed.total_added);
        let mut removed = Vec::with_capacity(completed.total_removed);
        for chunk_targets in completed.chunks.into_iter().flatten() {
            added.extend(chunk_targets.added);
            removed.extend(chunk_targets.removed);
        }

        match completed.kind {
            SelectionChunkKind::Replace => {
                let mut selection = SelectionReadModel {
                    targets: added,
                    primary: completed.primary,
                };
                selection.canonicalize()?;
                if selection.targets.len() != completed.count as usize {
                    return Err(ProtocolValidationError::InvalidInput {
                        field: "selection.count",
                    });
                }
                Ok(Some(AssembledSelection::Replace {
                    revision: completed.revision,
                    selection,
                }))
            }
            SelectionChunkKind::Delta => {
                let revision = completed
                    .revision
                    .ok_or(ProtocolValidationError::InvalidInput {
                        field: "selection.chunk.revision",
                    })?;
                Ok(Some(AssembledSelection::Delta {
                    revision,
                    added,
                    removed,
                    primary: completed.primary,
                    count: completed.count,
                }))
            }
        }
    }
}
