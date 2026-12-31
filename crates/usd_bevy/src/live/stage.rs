use anyhow::Context;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use openusd::usd::{CommittedChange, Resynced, Stage, StageSink, StageSinkId};

use super::change::{LiveRevision, PersistedChangeSnapshot, StageChange, StageChangeBatch};
use super::visual_stage::VisualStage;

static NEXT_LIVE_SESSION_ID: AtomicU64 = AtomicU64::new(1);
const MAX_PERSISTED_STAGE_CHANGES: usize = 4096;

#[derive(Default)]
struct PersistedChangeAccumulator {
    changes: Vec<StageChange>,
    truncated: bool,
    // Canonical root bytes at the start of this notice interval. The visual
    // resolver remains sealed to the original opening; do not relabel it.
    source_root: Option<openusd::ar::SharedBuffer>,
}

impl PersistedChangeAccumulator {
    fn push(&mut self, change: StageChange) {
        if self.truncated {
            return;
        }
        if self.changes.len() >= MAX_PERSISTED_STAGE_CHANGES {
            self.changes.clear();
            self.truncated = true;
            return;
        }
        self.changes.push(change);
    }

    fn reset_truncated(&mut self) {
        self.changes.clear();
        self.truncated = true;
        self.source_root = None;
    }

    fn clear(&mut self) {
        self.changes.clear();
        self.truncated = false;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CanonicalRootBaseline {
    path: std::path::PathBuf,
    digest: [u8; 32],
}

fn canonical_baseline_from_visual(visual: &VisualStage) -> Option<CanonicalRootBaseline> {
    let root_bytes = visual.opened_root_bytes()?;
    let path = visual.opened_source_path().to_path_buf();
    let digest = *blake3::hash(root_bytes.as_ref()).as_bytes();
    Some(CanonicalRootBaseline { path, digest })
}

/// Identity of a published visual document context, including its projection epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VisualContextId {
    session: u64,
    stage_generation: u64,
    authoring_revision: LiveRevision,
    projection_revision: LiveRevision,
}

/// The live, editable USD stage and its change queue. **Non-send** — insert
/// via `world.insert_non_send(LiveStage::new(stage))`.
///
/// Authoring goes through `live.stage` (every method is `&self`); each commit
/// fires the installed sink, which records a [`StageChange`] onto the queue.
/// A reprojection system drains the queue once per frame.
pub struct LiveStage {
    pub stage: Stage,
    visual: RefCell<Option<VisualStage>>,
    canonical_root_baseline: RefCell<Option<CanonicalRootBaseline>>,
    session_id: u64,
    stage_generation: u64,
    queue: Rc<RefCell<Vec<StageChange>>>,
    persisted_changes: Rc<RefCell<PersistedChangeAccumulator>>,
    revision: Cell<LiveRevision>,
    visual_queue: RefCell<Vec<StageChange>>,
    visual_revision: Cell<LiveRevision>,
    manual_visual_payloads: RefCell<HashSet<String>>,
    failed_visual_authoring: Cell<Option<LiveRevision>>,
    authoring_generation: Rc<Cell<LiveRevision>>,
    authoring_frozen: Cell<bool>,
    // Prim paths whose *next* change was caused by our own author-back and
    // should be swallowed once (the echo guard, PLAN P2). Author-back writes
    // the value the component already holds, so a re-project would be a no-op
    // — but skipping it avoids redundant work and any mid-edit churn.
    suppressed: Rc<RefCell<HashSet<String>>>,
    // Kept so the sink lives as long as the stage; removed on drop.
    sink: Option<StageSinkId>,
}

/// Failure-safe reservation for one self-authored prim echo.
///
/// The reservation is retained only when the caller commits the authoring
/// operation. Dropping an uncommitted guard removes the suppression entry so
/// a failed write cannot hide a later real stage change.
pub struct AuthoredSuppressionGuard {
    suppressed: Rc<RefCell<HashSet<String>>>,
    prim: String,
    committed: bool,
}

impl AuthoredSuppressionGuard {
    /// Retain the suppression entry because the guarded authoring succeeded.
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for AuthoredSuppressionGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.suppressed.borrow_mut().remove(&self.prim);
        }
    }
}

fn push_committed_change(
    queue: &RefCell<Vec<StageChange>>,
    persisted: &RefCell<PersistedChangeAccumulator>,
    generation: &Cell<LiveRevision>,
    change: &CommittedChange<'_>,
) {
    let next = generation
        .get()
        .0
        .checked_add(1)
        .expect("live stage authoring generation exhausted");
    generation.set(LiveRevision(next));

    let mut resynced = Vec::new();
    let mut changed_info = Vec::new();
    for path in change.resynced {
        if path.is_property() {
            // OpenUSD 0.8 reports newly created/removed property specs in
            // `CommittedChange::resynced`; the owning prim composes unchanged,
            // so route them as property info changes rather than subtree resyncs.
            changed_info.push(path.as_str().to_string());
        } else {
            resynced.push(path.as_str().to_string());
        }
    }
    for path in change.recomposed {
        resynced.push(path.as_str().to_string());
    }
    for path in change.asset_paths_resynced {
        resynced.push(path.as_str().to_string());
    }
    for path in change.changed_info_only {
        changed_info.push(path.as_str().to_string());
    }
    let stage_change = StageChange {
        resynced,
        changed_info,
    };
    persisted.borrow_mut().push(stage_change.clone());
    queue.borrow_mut().push(stage_change);
}

fn push_resynced_notice(
    queue: &RefCell<Vec<StageChange>>,
    persisted: &RefCell<PersistedChangeAccumulator>,
    resynced_notice: Resynced<'_>,
) {
    // Resolver/load/muting changes are not a complete canonical authored delta.
    persisted.borrow_mut().reset_truncated();
    let mut resynced =
        Vec::with_capacity(resynced_notice.subtrees.len() + resynced_notice.prims.len());
    for path in resynced_notice.subtrees {
        resynced.push(path.as_str().to_string());
    }
    for path in resynced_notice.prims {
        resynced.push(path.as_str().to_string());
    }
    if !resynced.is_empty() {
        let stage_change = StageChange {
            resynced,
            changed_info: Vec::new(),
        };
        queue.borrow_mut().push(stage_change);
    }
}

struct LiveStageSink {
    queue: Rc<RefCell<Vec<StageChange>>>,
    persisted: Rc<RefCell<PersistedChangeAccumulator>>,
    generation: Rc<Cell<LiveRevision>>,
}

impl StageSink for LiveStageSink {
    fn after_commit(&self, _stage: &Stage, change: &CommittedChange<'_>) {
        push_committed_change(&self.queue, &self.persisted, &self.generation, change);
    }

    fn layer_muting_changed(
        &self,
        _stage: &Stage,
        _layer: &str,
        _muted: bool,
        resynced: Resynced<'_>,
    ) {
        push_resynced_notice(&self.queue, &self.persisted, resynced);
    }

    fn load_rules_changed(&self, _stage: &Stage, resynced: Resynced<'_>) {
        push_resynced_notice(&self.queue, &self.persisted, resynced);
    }

    fn loads_retried(&self, _stage: &Stage, resynced: Resynced<'_>) {
        push_resynced_notice(&self.queue, &self.persisted, resynced);
    }

    fn recomposed(&self, _stage: &Stage, resynced: Resynced<'_>) {
        push_resynced_notice(&self.queue, &self.persisted, resynced);
    }
}

impl LiveStage {
    /// Compose and validate both file-backed contexts before publication.
    pub fn open_document(path: &std::path::Path) -> anyhow::Result<Self> {
        Self::from_document_pair(VisualStage::open_pair(path)?)
    }

    /// Open a Project using private immutable backing for eligible captured
    /// crate-format dependencies. The source path remains the save identity.
    pub fn open_project_document(
        path: &std::path::Path,
        project_root: &std::path::Path,
    ) -> anyhow::Result<Self> {
        Self::from_document_pair(VisualStage::open_project_pair(path, project_root)?)
    }

    /// Consume detached source buffers on the current Stage owner. The caller
    /// may fall back to an ordinary open if current source validation fails.
    pub fn open_prepared_document(
        path: &std::path::Path,
        source: super::PreparedDocumentSource,
        project_root: Option<&std::path::Path>,
    ) -> anyhow::Result<Self> {
        Self::from_document_pair(VisualStage::open_prepared_pair(
            path,
            source,
            project_root,
            None,
        )?)
    }

    /// Consume detached source buffers with digest-verified binary crate
    /// backing for eligible canonical `.usda` layers.
    pub fn open_prepared_document_with_binary_backing(
        path: &std::path::Path,
        source: super::PreparedDocumentSource,
        project_root: Option<&std::path::Path>,
        binary_backing: super::QualifiedBinaryBacking,
    ) -> anyhow::Result<Self> {
        Self::from_document_pair(VisualStage::open_prepared_pair(
            path,
            source,
            project_root,
            Some(binary_backing),
        )?)
    }

    /// Current live report of which canonical `.usda` layers were admitted
    /// through binary crate backing versus fell back to canonical `.usda` text
    /// in the canonical and visual registries, including layers composed after
    /// initial open (such as late-loaded payloads and LOD variants).
    pub fn binary_backing_admission(&self) -> Option<super::BinaryBackingAdmission> {
        self.visual.borrow().as_ref()?.binary_backing_admission()
    }

    fn from_document_pair(
        (stage, visual): (openusd::usd::Stage, VisualStage),
    ) -> anyhow::Result<Self> {
        let live = Self::new(stage);
        live.persisted_changes.borrow_mut().source_root = visual.opened_root_bytes();
        live.canonical_root_baseline
            .replace(canonical_baseline_from_visual(&visual));
        live.visual.replace(Some(visual));
        Ok(live)
    }

    /// Cache-independent canonical root path and BLAKE3 digest last opened or
    /// verified-saved by this live stage. Never cleared by incremental cache
    /// baseline resets or notice truncation.
    pub fn canonical_root_baseline(&self) -> Option<(std::path::PathBuf, [u8; 32])> {
        self.canonical_root_baseline
            .borrow()
            .as_ref()
            .map(|baseline| (baseline.path.clone(), baseline.digest))
    }

    /// Update the canonical root baseline after a verified canonical write
    /// succeeds.
    pub fn record_canonical_root_baseline(&self, path: std::path::PathBuf, digest: [u8; 32]) {
        self.canonical_root_baseline
            .replace(Some(CanonicalRootBaseline { path, digest }));
    }

    /// Immutable root file bytes captured when the authoritative document opened.
    pub fn opened_root_bytes(&self) -> Option<openusd::ar::SharedBuffer> {
        let visual = self.visual.borrow();
        visual.as_ref()?.opened_root_bytes()
    }

    /// Original resolved entry of the sealed document source, if file-backed.
    pub fn opened_source_path(&self) -> Option<std::path::PathBuf> {
        Some(
            self.visual
                .borrow()
                .as_ref()?
                .opened_source_path()
                .to_path_buf(),
        )
    }

    /// Immutable source buffers used by both composition and visual texture reads.
    /// Cloning the shared buffers does not reopen or copy the source files.
    pub fn opened_source_files(
        &self,
    ) -> Option<std::collections::BTreeMap<std::path::PathBuf, openusd::ar::SharedBuffer>> {
        Some(self.visual.borrow().as_ref()?.opened_source_files())
    }

    /// Cached BLAKE3 hex digests of the immutable sealed source files captured
    /// when this document opened. Computed once lazily (or seeded off-thread)
    /// and reused across edits.
    pub fn sealed_file_digests(
        &self,
    ) -> Option<std::collections::BTreeMap<std::path::PathBuf, String>> {
        Some(self.visual.borrow().as_ref()?.sealed_file_digests())
    }

    /// Returns `true` when the immutable sealed source digests are already
    /// cached in memory for this file-backed stage.
    pub fn has_sealed_file_digests(&self) -> bool {
        self.visual
            .borrow()
            .as_ref()
            .is_some_and(VisualStage::has_sealed_file_digests)
    }

    /// Installs pre-computed BLAKE3 hex digests for the sealed source files
    /// when computed off-thread, ignoring mismatched or already-populated maps.
    pub fn seed_sealed_file_digests(
        &self,
        digests: std::collections::BTreeMap<std::path::PathBuf, String>,
    ) {
        if let Some(visual) = self.visual.borrow().as_ref() {
            visual.seed_sealed_file_digests(digests);
        }
    }

    /// Deterministic framed identifier bindings of the sealed source. Returns
    /// an error if required snapshot inputs could not be qualified or read.
    pub fn opened_resolver_bindings(&self) -> anyhow::Result<Option<Vec<u8>>> {
        self.visual
            .borrow()
            .as_ref()
            .map(|visual| visual.opened_resolver_bindings())
            .transpose()
    }

    /// Detaches immutable source evidence from a file-backed stage.
    ///
    /// # Errors
    ///
    /// Returns an error when any required source or resolver decision is unknown.
    pub fn opened_source_proof(&self) -> anyhow::Result<super::OpenedSourceProof> {
        self.visual
            .borrow()
            .as_ref()
            .context("USD stage has no sealed file source")?
            .source_proof()
    }

    /// Open just the authoritative context for an exact read of a file snapshot,
    /// such as a materialized Git revision.
    pub fn open_authoritative(path: &std::path::Path) -> anyhow::Result<Stage> {
        super::visual_stage::open_read_only(path)
    }

    /// Open an isolated read-only authoritative snapshot (such as a
    /// materialized Git revision) from prepared source buffers with optional
    /// digest-verified owned binary crate backing.
    ///
    /// Revalidates current disk files and resolver bindings before opening,
    /// preserves the snapshot's own relative resolver anchors, and never maps
    /// mutable files.
    pub fn open_prepared_authoritative(
        path: &std::path::Path,
        source: super::PreparedDocumentSource,
        binary_backing: Option<super::QualifiedBinaryBacking>,
    ) -> anyhow::Result<Stage> {
        super::visual_stage::open_prepared_read_only(path, source, binary_backing)
    }

    /// Compose retained source bytes while preserving their resolved USD
    /// locations for relative paths. Composition cannot read other file bytes.
    pub fn open_authoritative_from_source_closure(
        path: &std::path::Path,
        source: impl IntoIterator<Item = (std::path::PathBuf, Vec<u8>)>,
    ) -> anyhow::Result<Stage> {
        super::visual_stage::open_retained(path, source)
    }

    /// The only raw visual-stage access is for engine projection and sampling.
    pub(super) fn projection_stage(&self) -> Stage {
        self.visual
            .borrow()
            .as_ref()
            .map_or_else(|| self.stage.clone(), |visual| visual.stage.clone())
    }

    pub(super) fn install_texture_snapshot(&self, world: &mut bevy::prelude::World) {
        use super::visual_stage::SnapshotTextures;
        let visual = self.visual.borrow();
        let identity = self.stage_identity();
        let current = world
            .get_non_send::<SnapshotTextures>()
            .map(|source| source.stage_identity);
        if current == visual.as_ref().map(|_| identity) {
            return;
        }
        if let Some(mut cache) = world.get_resource_mut::<crate::route::material::UsdTextureCache>()
        {
            cache.invalidate_textures();
        }
        if let Some(visual) = visual.as_ref() {
            world.insert_non_send(visual.texture_source(identity));
        } else {
            world.remove_non_send::<SnapshotTextures>();
        }
    }

    fn synchronize_visual(&self) -> anyhow::Result<()> {
        let queued: Vec<StageChange> = {
            let visual_queue = self.visual_queue.borrow();
            let canonical_queue = self.queue.borrow();
            visual_queue
                .iter()
                .chain(canonical_queue.iter())
                .cloned()
                .collect()
        };
        self.synchronize_visual_with_changes(&queued)
    }

    fn synchronize_visual_with_changes(&self, changes: &[StageChange]) -> anyhow::Result<()> {
        if let Some(visual) = self.visual.borrow_mut().as_mut() {
            let authoring = self.authoring_generation();
            if !changes.is_empty()
                && visual.try_synchronize_fast_root_properties(&self.stage, authoring, changes)?
            {
                return Ok(());
            }
            visual.synchronize(&self.stage, authoring)?;
        }
        Ok(())
    }

    /// Wrap a stage and install the change sink.
    pub fn new(stage: Stage) -> Self {
        let queue: Rc<RefCell<Vec<StageChange>>> = Rc::new(RefCell::new(Vec::new()));
        let persisted_changes: Rc<RefCell<PersistedChangeAccumulator>> =
            Rc::new(RefCell::new(PersistedChangeAccumulator::default()));
        let authoring_generation = Rc::new(Cell::new(LiveRevision::default()));
        let sink = stage
            .add_sink(LiveStageSink {
                queue: queue.clone(),
                persisted: persisted_changes.clone(),
                generation: authoring_generation.clone(),
            })
            .expect("stage sink registration failed");
        Self {
            stage,
            visual: RefCell::default(),
            canonical_root_baseline: RefCell::default(),
            session_id: NEXT_LIVE_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            stage_generation: 0,
            queue,
            persisted_changes,
            revision: Cell::new(LiveRevision::default()),
            visual_queue: RefCell::default(),
            visual_revision: Cell::default(),
            manual_visual_payloads: RefCell::default(),
            failed_visual_authoring: Cell::default(),
            authoring_generation,
            authoring_frozen: Cell::new(false),
            suppressed: Rc::new(RefCell::new(HashSet::new())),
            sink: Some(sink),
        }
    }

    /// Replace the owned USD stage with a freshly synchronized canonical
    /// snapshot. The LiveStage session remains the same service lifetime, but
    /// the stage generation changes so stage-scoped consumers can invalidate
    /// derived state before the root resync is projected.
    pub fn replace_stage(&mut self, stage: Stage) {
        self.replace_stage_and_visual(stage, None);
    }

    /// Recompose the same document session from a new validated file snapshot.
    pub fn replace_document(&mut self, path: &std::path::Path) -> anyhow::Result<()> {
        let (stage, visual) = VisualStage::open_pair(path)?;
        self.replace_stage_and_visual(stage, Some(visual));
        Ok(())
    }

    fn replace_stage_and_visual(&mut self, stage: Stage, mut visual: Option<VisualStage>) {
        if let Some(id) = self.sink.take() {
            let _ = self.stage.remove_sink(id);
        }
        let queue: Rc<RefCell<Vec<StageChange>>> = Rc::new(RefCell::new(Vec::new()));
        let persisted_changes: Rc<RefCell<PersistedChangeAccumulator>> =
            Rc::new(RefCell::new(PersistedChangeAccumulator::default()));
        {
            let mut persisted = persisted_changes.borrow_mut();
            persisted.reset_truncated();
            persisted.source_root = visual.as_ref().and_then(VisualStage::opened_root_bytes);
        }
        let authoring_generation = Rc::new(Cell::new(LiveRevision(
            self.authoring_generation
                .get()
                .0
                .checked_add(1)
                .expect("live stage authoring generation exhausted"),
        )));
        if let Some(visual) = visual.as_mut() {
            visual.authoring_revision = authoring_generation.get();
        }
        let sink = stage
            .add_sink(LiveStageSink {
                queue: queue.clone(),
                persisted: persisted_changes.clone(),
                generation: authoring_generation.clone(),
            })
            .expect("stage sink registration failed");
        let next_baseline = visual.as_ref().and_then(canonical_baseline_from_visual);
        self.stage = stage;
        self.visual.replace(visual);
        self.canonical_root_baseline.replace(next_baseline);
        self.stage_generation = self
            .stage_generation
            .checked_add(1)
            .expect("live stage generation exhausted");
        self.queue = queue;
        self.persisted_changes = persisted_changes;
        self.visual_queue.get_mut().clear();
        self.manual_visual_payloads.get_mut().clear();
        self.failed_visual_authoring.set(None);
        self.authoring_generation = authoring_generation;
        self.suppressed = Rc::new(RefCell::new(HashSet::new()));
        self.sink = Some(sink);
        self.enqueue_resync("/");
    }

    /// Take and clear all changes recorded since the last drain.
    ///
    /// A non-empty drain advances the live revision exactly once. Callers
    /// should pass the returned batch to every consumer for the frame rather
    /// than draining the stage again.
    pub fn drain_change_batch(&self) -> Option<StageChangeBatch> {
        let changes = std::mem::take(&mut *self.queue.borrow_mut());
        if changes.is_empty() {
            return None;
        }
        let revision = LiveRevision(
            self.revision
                .get()
                .0
                .checked_add(1)
                .expect("live stage revision exhausted"),
        );
        self.revision.set(revision);
        if self.visual.borrow().is_some() {
            self.visual_queue
                .borrow_mut()
                .extend(changes.iter().cloned());
        }
        Some(StageChangeBatch { revision, changes })
    }

    pub(super) fn drain_batches(&self) -> (Option<StageChangeBatch>, Option<StageChangeBatch>) {
        let canonical = self.drain_change_batch();
        if self.visual.borrow().is_none() {
            return (canonical.clone(), canonical);
        }
        let authoring = self.authoring_generation();
        let queued: Vec<StageChange> = self.visual_queue.borrow().clone();
        if queued.is_empty() || self.failed_visual_authoring.get() == Some(authoring) {
            return (canonical, None);
        }
        if let Err(error) = self.synchronize_visual_with_changes(&queued) {
            self.failed_visual_authoring.set(Some(authoring));
            bevy::log::error!("could not synchronize the visual USD revision: {error:#}");
            return (canonical, None);
        }
        let revision = LiveRevision(
            self.visual_revision
                .get()
                .0
                .checked_add(1)
                .expect("visual stage revision exhausted"),
        );
        self.visual_revision.set(revision);
        let changes = std::mem::take(&mut *self.visual_queue.borrow_mut());
        (canonical, Some(StageChangeBatch { revision, changes }))
    }

    /// The most recently drained live revision.
    pub fn current_revision(&self) -> LiveRevision {
        self.revision.get()
    }

    /// Synchronous authoring token. Unlike [`current_revision`], this changes
    /// in the OpenUSD commit callback before the next frame drains notices.
    pub fn authoring_generation(&self) -> LiveRevision {
        self.authoring_generation.get()
    }

    /// Snapshot authored changes accumulated since the last successful save
    /// without clearing them. Call [`Self::complete_persisted_save`] only after
    /// canonical persistence succeeds so a failed save preserves the chain.
    pub fn snapshot_persisted_changes(&self) -> PersistedChangeSnapshot {
        let log = self.persisted_changes.borrow();
        PersistedChangeSnapshot {
            authoring_revision: self.authoring_generation(),
            changes: log.changes.clone(),
            truncated: log.truncated,
        }
    }

    /// Canonical root bytes at the start of the pending notice interval.
    /// Missing bytes mean the interval cannot authorize incremental reuse.
    pub fn persisted_source_root_bytes(&self) -> Option<openusd::ar::SharedBuffer> {
        self.persisted_changes.borrow().source_root.clone()
    }

    /// Complete a successful canonical save. Only supply root bytes when the
    /// saved source was independently qualified against the live stage and its
    /// unchanged dependency closure. Otherwise invalidate the next interval.
    pub fn complete_persisted_save(&self, source_root: Option<openusd::ar::SharedBuffer>) {
        let mut persisted = self.persisted_changes.borrow_mut();
        persisted.clear();
        persisted.source_root = source_root;
    }

    /// Acquire the exclusive authoring lease used by Project Commit/Export.
    pub fn try_freeze_authoring(&self) -> bool {
        if self.authoring_frozen.replace(true) {
            return false;
        }
        true
    }

    /// Release the exclusive authoring lease.
    pub fn unfreeze_authoring(&self) {
        self.authoring_frozen.set(false);
    }

    pub fn is_authoring_frozen(&self) -> bool {
        self.authoring_frozen.get()
    }

    /// Stable identity for this live-stage lifetime, distinct across reloads.
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Identity of the current authoritative composed Stage.
    pub fn stage_identity(&self) -> (u64, u64) {
        (self.session_id, self.stage_generation)
    }

    pub fn has_manual_visual_payloads(&self) -> bool {
        !self.manual_visual_payloads.borrow().is_empty()
    }

    pub fn has_manual_visual_payload_overlap(&self, path: &str) -> bool {
        let descendant = |ancestor: &str, child: &str| {
            child
                .strip_prefix(ancestor)
                .is_some_and(|suffix| suffix.starts_with('/'))
        };
        self.manual_visual_payloads
            .borrow()
            .iter()
            .any(|manual| manual == path || descendant(manual, path) || descendant(path, manual))
    }

    pub fn visual_context_id(&self) -> VisualContextId {
        let visual = self.visual.borrow();
        let (authoring_revision, projection_revision) = visual.as_ref().map_or_else(
            || (self.authoring_generation(), self.current_revision()),
            |visual| (visual.authoring_revision, self.visual_revision.get()),
        );
        VisualContextId {
            session: self.session_id,
            stage_generation: self.stage_generation,
            authoring_revision,
            projection_revision,
        }
    }

    /// Whether any change is pending (cheap check before doing work).
    pub fn has_changes(&self) -> bool {
        !self.queue.borrow().is_empty() || !self.visual_queue.borrow().is_empty()
    }

    /// Mark `prim` as self-authored: the next change mentioning it (fired by
    /// our own author-back) is swallowed by [`super::reconcile::apply_changes`] rather than
    /// re-projected. Call immediately before authoring.
    pub fn mark_authored(&self, prim: impl Into<String>) {
        self.suppressed.borrow_mut().insert(prim.into());
    }

    /// Reserve a self-authored suppression entry with failure-safe cleanup.
    pub fn mark_authored_guard(&self, prim: impl Into<String>) -> AuthoredSuppressionGuard {
        let prim = prim.into();
        self.mark_authored(prim.clone());
        AuthoredSuppressionGuard {
            suppressed: Rc::clone(&self.suppressed),
            prim,
            committed: false,
        }
    }

    /// Run one authoring operation with failure-safe self-authored tracking.
    pub fn with_authored<T, E>(
        &self,
        prim: impl Into<String>,
        author: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let suppression = self.mark_authored_guard(prim);
        let result = author();
        if result.is_ok() {
            suppression.commit();
        }
        result
    }

    /// Take and clear the set of self-authored prim paths.
    pub(super) fn take_suppressed(&self) -> HashSet<String> {
        std::mem::take(&mut *self.suppressed.borrow_mut())
    }

    /// Discover visual payload owners without confusing a documentless Stage
    /// with a failed file-backed visual Stage. `None` only means that no
    /// independent visual context exists. An operational discovery error must
    /// reach callers so they cannot acknowledge a focus on incomplete geometry.
    pub fn visual_loadable_paths_if_backed(&self) -> anyhow::Result<Option<Vec<String>>> {
        if self.visual.borrow().is_none() {
            return Ok(None);
        }
        self.visual_loadable_paths().map(Some)
    }

    /// Discover payload composition ownership in the separate visual context.
    /// The canonical `self.stage` and exact-query index are not consulted or
    /// changed. OpenUSD provides nested payload discovery natively.
    pub fn visual_loadable_paths(&self) -> anyhow::Result<Vec<String>> {
        self.synchronize_visual()?;
        let visual = self.visual.borrow();
        let visual = visual
            .as_ref()
            .context("visual composition requires a file-backed document")?;
        Ok(visual
            .stage
            .find_loadable(openusd::sdf::Path::abs_root())?
            .into_iter()
            .map(|path| path.to_string())
            .collect())
    }

    /// A finite authored model extent in stage coordinates, for visual admission.
    pub fn visual_payload_hint(&self, path: &str) -> anyhow::Result<Option<([f64; 3], [f64; 3])>> {
        use openusd_schemas::geom::{BBoxCache, Purpose};
        self.synchronize_visual()?;
        let visual = self.visual.borrow();
        let stage = &visual
            .as_ref()
            .context("no independent visual context")?
            .stage;
        let prim = stage.prim(path)?;
        if !prim.is_model()?
            || prim
                .attribute("extentsHint")
                .get::<Vec<openusd::gf::Vec3f>>()?
                .is_none_or(|values| values.len() < 2)
        {
            return Ok(None);
        }
        let range = BBoxCache::new(None, Purpose::ORDERED)
            .with_extents_hint(true)
            .with_ignore_visibility(true)
            .world_bound(&prim)?
            .aligned_range();
        let min: [f64; 3] = range.min().into();
        let max: [f64; 3] = range.max().into();
        Ok(
            (!range.is_empty() && min.into_iter().chain(max).all(f64::is_finite))
                .then_some((min, max)),
        )
    }

    pub fn stage_root_transform(&self) -> bevy::prelude::Transform {
        super::projection::stage_root_transform(&self.stage)
    }

    /// Read the currently composed visual load set, not the authoring layer.
    pub fn visual_loaded_paths(&self) -> anyhow::Result<Vec<String>> {
        self.synchronize_visual()?;
        let visual = self.visual.borrow();
        let visual = visual
            .as_ref()
            .context("visual composition requires a file-backed document")?;
        Ok(visual
            .stage
            .load_set()?
            .into_iter()
            .map(|path| path.to_string())
            .collect())
    }

    /// Native batch load/unload with all-path prevalidation and best-effort
    /// rollback on unexpected composition failure. No canonical load rules are
    /// edited. The stage queue invalidates stale rendering and picking on the
    /// following live projection pass.
    pub fn apply_visual_load_batch(
        &self,
        load: &[String],
        unload: &[String],
    ) -> anyhow::Result<()> {
        use openusd::usd::LoadPolicy;
        if load.is_empty() && unload.is_empty() {
            return Ok(());
        }
        self.synchronize_visual()?;
        // Validate every path before the first native load-rule operation.
        let to_load = load
            .iter()
            .map(|path| openusd::sdf::path(path))
            .collect::<Result<Vec<_>, _>>()?;
        let to_unload = unload
            .iter()
            .map(|path| openusd::sdf::path(path))
            .collect::<Result<Vec<_>, _>>()?;
        let visual = self.visual.borrow();
        let stage = &visual
            .as_ref()
            .context("no independent visual context")?
            .stage;
        let previous = stage.load_rules();
        stage.load_and_unload(
            to_load
                .iter()
                .cloned()
                .map(|path| (path, LoadPolicy::WithoutDescendants)),
            to_unload.iter().cloned(),
        )?;
        if let Err(error) = stage.load_set() {
            stage.set_load_rules(previous);
            return Err(error.into());
        }
        let errors = stage.composition_errors();
        if !errors.is_empty() {
            stage.set_load_rules(previous);
            anyhow::bail!("visual payload composition failed; restored prior rules: {errors:?}");
        }
        drop(visual);
        // Queue the affected roots once, even when different ancestor/child
        // rules take effect in the same native batch.
        let changed = load
            .iter()
            .chain(unload)
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        for prim in changed {
            self.enqueue_visual_resync(&prim);
        }
        Ok(())
    }

    /// Discover supported authored variant sets without changing either Stage.
    pub fn authored_lod_options(&self, path: &str) -> anyhow::Result<Vec<(String, Vec<String>)>> {
        let prim = self.stage.prim(path)?;
        prim.variant_sets()
            .names()?
            .into_iter()
            .filter(|name| is_lod_set(name))
            .map(|name| Ok((name.clone(), prim.variant_set(name).names()?)))
            .collect()
    }

    /// Apply a camera selection in the ephemeral visual session. Passing None
    /// restores the canonical composition choice for editing and exact use.
    pub fn select_visual_authored_lod(
        &self,
        path: &str,
        set_name: &str,
        choice: Option<&str>,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(
            is_lod_set(set_name),
            "unsupported authored LOD set {set_name}"
        );
        self.synchronize_visual()?;
        let canonical = self.stage.prim(path)?;
        let visual = self.visual.borrow();
        let stage = &visual.as_ref().context("no visual session stage")?.stage;
        let prim = stage.prim(path)?;
        let session = stage
            .session_layer()
            .context("missing visual session layer")?;
        let prior_opinion = session
            .try_borrow()?
            .prim(path)?
            .and_then(|spec| spec.variant_selections().remove(set_name));
        let Some(choice) = choice else {
            if prior_opinion.is_none() {
                return Ok(false);
            }
            // A payload can be unloaded while its stronger session opinion
            // persists. Clear the session spec even when no prim currently composes.
            session.edit(|edit| {
                if let Some(mut spec) = edit.prim_mut(path)? {
                    spec.clear_variant_selection(set_name)?;
                }
                Ok(())
            })?;
            anyhow::ensure!(
                session
                    .try_borrow()?
                    .prim(path)?
                    .is_none_or(|spec| { !spec.variant_selections().contains_key(set_name) }),
                "visual session still authors {set_name} at {path}"
            );
            drop(visual);
            self.enqueue_visual_resync(path);
            return Ok(true);
        };
        let variant = prim.variant_set(set_name);
        if !prim.is_loaded()? || variant.selection()?.as_deref() == Some(choice) {
            return Ok(false);
        }
        anyhow::ensure!(
            variant.names()?.iter().any(|name| name == choice),
            "missing authored variant {choice}"
        );
        let original_target = stage.edit_target();
        let session_target = stage
            .edit_target_session()
            .context("missing visual session layer")?;
        stage.set_edit_target(session_target)?;
        let result = (|| -> anyhow::Result<()> {
            variant.set_selection(choice)?;
            validate_lod_correspondence(&canonical, &prim)?;
            let errors = stage.composition_errors();
            anyhow::ensure!(
                errors.is_empty(),
                "visual LOD composition failed: {errors:?}"
            );
            Ok(())
        })();
        let rollback = if result.is_err() {
            match prior_opinion.as_deref() {
                Some(previous) => variant.set_selection(previous),
                None => variant.clear_selection(),
            }
        } else {
            Ok(())
        };
        let restored = stage.set_edit_target(original_target);
        rollback?;
        restored?;
        result?;
        drop(visual);
        self.enqueue_visual_resync(path);
        Ok(true)
    }

    /// Verify the absence of a camera opinion even if its prim is not composed.
    pub fn visual_lod_matches_canonical(&self, path: &str, set_name: &str) -> anyhow::Result<bool> {
        anyhow::ensure!(is_lod_set(set_name), "unsupported LOD set");
        self.synchronize_visual()?;
        let visual = self.visual.borrow();
        let stage = &visual.as_ref().context("missing visual Stage")?.stage;
        let session = stage
            .session_layer()
            .context("missing visual session layer")?;
        if session
            .try_borrow()?
            .prim(path)?
            .is_some_and(|spec| spec.variant_selections().contains_key(set_name))
        {
            return Ok(false);
        }
        let prim = stage.prim(path)?;
        if !prim.is_loaded()? || !prim.is_defined()? {
            return Ok(true);
        }
        Ok(prim.variant_set(set_name).selection()?
            == self.stage.prim(path)?.variant_set(set_name).selection()?)
    }

    /// Load `prim`'s payload (and everything beneath it). This is a composition
    /// change — it fires the change sink, so the next `apply_changes` reconciles
    /// and the newly-composed subtree is projected. The reversible counterpart
    /// of BSN's `queue_spawn_scene`.
    pub fn load_payload(&self, prim: &str) -> anyhow::Result<()> {
        self.synchronize_visual()?;
        let p = openusd::sdf::path(prim)?;
        self.projection_stage()
            .load(p, openusd::usd::LoadPolicy::WithDescendants)?;
        self.manual_visual_payloads
            .borrow_mut()
            .insert(prim.to_owned());
        self.enqueue_visual_resync(prim);
        Ok(())
    }

    /// Unload `prim`'s payload — the projected subtree is despawned on the next
    /// `apply_changes` and the prim is marked
    /// [`UsdPayloadUnloaded`](crate::route::payload::UsdPayloadUnloaded).
    pub fn unload_payload(&self, prim: &str) -> anyhow::Result<()> {
        self.synchronize_visual()?;
        let p = openusd::sdf::path(prim)?;
        self.projection_stage().unload(p)?;
        self.manual_visual_payloads
            .borrow_mut()
            .insert(prim.to_owned());
        self.enqueue_visual_resync(prim);
        Ok(())
    }

    /// Enqueue a `resynced` change for `prim`. openusd's `load`/`unload` change
    /// composition but do **not** fire the authoring change sink (they are
    /// stage load-rule changes, not layer-edit commits), so we synthesize the
    /// notice ourselves — the reconcile then materializes/despawns the subtree.
    pub fn enqueue_resync(&self, prim: &str) {
        self.queue.borrow_mut().push(StageChange {
            resynced: vec![prim.to_string()],
            changed_info: Vec::new(),
        });
    }

    fn enqueue_visual_resync(&self, prim: &str) {
        if self.visual.borrow().is_some() {
            // Reject completions captured against the previous visual rules as
            // soon as composition changes, before reconciliation drains them.
            self.visual_revision.set(LiveRevision(
                self.visual_revision
                    .get()
                    .0
                    .checked_add(1)
                    .expect("visual stage revision exhausted"),
            ));
            self.visual_queue.borrow_mut().push(StageChange {
                resynced: vec![prim.to_owned()],
                changed_info: Vec::new(),
            });
        } else {
            self.enqueue_resync(prim);
        }
    }
}

fn is_lod_set(name: &str) -> bool {
    name.eq_ignore_ascii_case("lod") || name.eq_ignore_ascii_case("levelOfDetail")
}

fn validate_lod_correspondence(
    canonical: &openusd::usd::Prim,
    visual: &openusd::usd::Prim,
) -> anyhow::Result<()> {
    use openusd_schemas::geom::{BBoxCache, Purpose};
    let source = BBoxCache::new(None, Purpose::ORDERED)
        .world_bound(canonical)?
        .aligned_range();
    let candidate = BBoxCache::new(None, Purpose::ORDERED)
        .world_bound(visual)?
        .aligned_range();
    anyhow::ensure!(
        !source.is_empty() && !candidate.is_empty(),
        "authored LOD has no comparable bounds"
    );
    let min: [f64; 3] = source.min().into();
    let max: [f64; 3] = source.max().into();
    let candidate_min: [f64; 3] = candidate.min().into();
    let candidate_max: [f64; 3] = candidate.max().into();
    let tolerance = 0.05
        * (0..3)
            .map(|axis| (max[axis] - min[axis]).powi(2))
            .sum::<f64>()
            .sqrt();
    anyhow::ensure!(
        (0..3).all(|axis| (min[axis] - candidate_min[axis]).abs() <= tolerance
            && (max[axis] - candidate_max[axis]).abs() <= tolerance),
        "authored LOD changes model bounds"
    );
    let mut pending = vec![(canonical.clone(), visual.clone())];
    let mut count = 0;
    while let Some((source, candidate)) = pending.pop() {
        count += 1;
        anyhow::ensure!(
            count <= 4096,
            "authored LOD namespace exceeds validation budget"
        );
        anyhow::ensure!(
            source.path() == candidate.path() && source.type_name()? == candidate.type_name()?,
            "authored LOD changes source identity at {}",
            source.path()
        );
        let mut expected = source.children()?;
        let mut actual = candidate.children()?;
        anyhow::ensure!(
            expected.len() == actual.len(),
            "authored LOD changes child coverage at {}",
            source.path()
        );
        expected.sort_by(|a, b| a.path().as_str().cmp(b.path().as_str()));
        actual.sort_by(|a, b| a.path().as_str().cmp(b.path().as_str()));
        pending.extend(expected.into_iter().zip(actual));
    }
    Ok(())
}

impl Drop for LiveStage {
    fn drop(&mut self) {
        if let Some(id) = self.sink.take() {
            let _ = self.stage.remove_sink(id);
        }
    }
}
