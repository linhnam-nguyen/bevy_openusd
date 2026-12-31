use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, ensure};
use openusd::ar::{
    self, Asset, AssetBuffer, DefaultResolver, ResolvedPath, Resolver, SharedBuffer,
};
use openusd::usd::{InitialLoadSet, PrimPredicate, Stage};
use openusd::usd_utils::all_dependencies;

use super::binary_backing::{
    BinaryBackingAdmission, QualifiedBinaryBacking, RegistryBinaryAdmission, VerifiedBinaryBacking,
    is_usda_path,
};
use super::change::LiveRevision;

type LayerBytes = HashMap<PathBuf, SharedBuffer>;
type IdentifierKey = (String, Option<PathBuf>);

/// Resolver observations are recorded only during discovery. Once the source
/// is sealed, all resolver instances share these same immutable associations.
#[derive(Default)]
struct SourceBindings {
    files: BTreeMap<PathBuf, PathBuf>,
    observed: BTreeMap<String, PathBuf>,
    unresolved: BTreeSet<String>,
    identifiers: BTreeMap<IdentifierKey, String>,
    short_prefixes: BTreeMap<PathBuf, PathBuf>,
    directories: BTreeSet<PathBuf>,
    #[cfg(windows)]
    inspected_short_prefixes: BTreeSet<PathBuf>,
    conflict: bool,
    incomplete: bool,
}

impl SourceBindings {
    fn insert_file(&mut self, spelling: &Path, resolved: &Path) -> bool {
        let key = binding_key(spelling);
        if self
            .files
            .get(&key)
            .is_some_and(|existing| existing != resolved)
        {
            self.conflict = true;
            return false;
        }
        self.files.insert(key, resolved.to_owned());
        self.directories
            .extend(resolved.ancestors().skip(1).map(binding_key));
        true
    }

    fn observe(&mut self, spelling: &str, resolved: &Path) -> bool {
        if self
            .observed
            .get(spelling)
            .is_some_and(|existing| existing != resolved)
        {
            self.conflict = true;
            return false;
        }
        self.observed
            .insert(spelling.to_owned(), resolved.to_owned());
        self.insert_file(Path::new(spelling), resolved) && self.insert_file(resolved, resolved)
    }

    fn observe_unresolved(&mut self, spelling: &str) {
        self.unresolved.insert(spelling.to_owned());
    }

    fn record_identifier(&mut self, key: IdentifierKey, identifier: String) {
        if self
            .identifiers
            .get(&key)
            .is_some_and(|old| old != &identifier)
        {
            self.conflict = true;
        } else {
            self.identifiers.insert(key, identifier);
        }
    }

    fn resolve(&self, spelling: &Path) -> Option<&PathBuf> {
        let key = binding_key(spelling);
        if let Some(path) = self.files.get(&key) {
            return Some(path);
        }
        // Translate only observed short components, not live OS aliases. Walk
        // from the root so mixed short/long spellings normalize consistently.
        let mut path = PathBuf::new();
        for component in key.components() {
            match component {
                std::path::Component::ParentDir => {
                    // A parent step is a lexical equivalent only after a
                    // captured physical directory, never after an unknown alias.
                    if !self.directories.contains(&path) || !path.pop() {
                        return None;
                    }
                }
                std::path::Component::CurDir => {}
                item => path.push(item.as_os_str()),
            }
            if let Some(prefix) = self.short_prefixes.get(&path) {
                path = prefix.clone();
            }
        }
        self.files.get(&path)
    }

    fn identity_bytes(&self) -> Result<Vec<u8>> {
        ensure!(
            !self.conflict && !self.incomplete,
            "incomplete or conflicting sealed USD resolver bindings"
        );
        fn append(bytes: &mut Vec<u8>, value: &str) {
            bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
        fn append_path(bytes: &mut Vec<u8>, path: &Path) -> Result<()> {
            append(
                bytes,
                path.to_str().context("non-UTF8 sealed resolver binding")?,
            );
            Ok(())
        }
        let mut bytes = b"nemeton.captured-resolver-bindings.v1\0".to_vec();
        for map in [&self.files, &self.short_prefixes] {
            bytes.extend_from_slice(&(map.len() as u64).to_le_bytes());
            for (key, value) in map {
                append_path(&mut bytes, key)?;
                append_path(&mut bytes, value)?;
            }
        }
        bytes.extend_from_slice(&(self.identifiers.len() as u64).to_le_bytes());
        for ((asset, anchor), identifier) in &self.identifiers {
            append(&mut bytes, asset);
            bytes.push(u8::from(anchor.is_some()));
            if let Some(anchor) = anchor {
                append_path(&mut bytes, anchor)?;
            }
            append(&mut bytes, identifier);
        }
        Ok(bytes)
    }
}

/// Normalize equivalent lexical spellings without consulting the filesystem.
pub(super) fn binding_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = path.to_str() {
        if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
            return lexical_path(Path::new(&format!(r"\\{unc}")));
        }
        if let Some(plain) = path.strip_prefix(r"\\?\") {
            // Only DOS drive paths have a corresponding ordinary spelling.
            if plain.as_bytes().get(1) == Some(&b':') {
                return lexical_path(Path::new(plain));
            }
        }
    }
    #[cfg(not(windows))]
    if !path.is_absolute()
        && let Some(path) = path.to_str()
    {
        return lexical_path(Path::new(&path.replace('\\', "/")));
    }
    lexical_path(path)
}

/// Capture actual Windows 8.3 component spellings while the source is still
/// being qualified. No short-name or other OS lookup is performed after seal.
#[cfg(windows)]
fn capture_short_prefixes(bindings: &mut SourceBindings, path: &Path) -> Result<()> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetShortPathNameW(long_path: *const u16, short_path: *mut u16, capacity: u32) -> u32;
    }

    for prefix in path
        .ancestors()
        .filter(|prefix| prefix.file_name().is_some())
    {
        if !bindings.inspected_short_prefixes.insert(prefix.to_owned()) {
            continue;
        }
        let mut wide: Vec<u16> = prefix.as_os_str().encode_wide().collect();
        ensure!(!wide.contains(&0), "invalid NUL in USD source path");
        wide.push(0);
        // SAFETY: wide is NUL-terminated; a null output and zero capacity query
        // the size without writing through that pointer.
        let capacity = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        if capacity == 0 {
            // Short names are optional on Windows volumes. Observed aliases
            // remain captured; an unobserved unsupported spelling is a miss.
            continue;
        }
        let mut output = vec![0u16; capacity as usize];
        // SAFETY: output has capacity writable UTF-16 elements, wide remains
        // NUL-terminated and both buffers live through the synchronous call.
        let written = unsafe { GetShortPathNameW(wide.as_ptr(), output.as_mut_ptr(), capacity) };
        ensure!(
            written > 0 && written < capacity,
            "Windows short-name mapping changed during capture"
        );
        let short = PathBuf::from(std::ffi::OsString::from_wide(&output[..written as usize]));
        let Some(short_name) = short.file_name() else {
            continue;
        };
        let Some(parent) = prefix.parent() else {
            continue;
        };
        let canonical = binding_key(prefix);
        let alias_path = parent.join(short_name);
        let alias = binding_key(&alias_path);
        if alias == canonical {
            continue;
        }
        ensure!(
            alias_path.canonicalize()?.as_path() == prefix,
            "Windows short-name mapping changed during USD capture"
        );
        if let Some(existing) = bindings.short_prefixes.get(&alias) {
            ensure!(
                existing == &canonical,
                "conflicting captured Windows short-name mapping"
            );
        } else {
            bindings.short_prefixes.insert(alias, canonical);
        }
    }
    Ok(())
}

pub(crate) struct SnapshotTextures {
    pub(super) stage_identity: (u64, u64),
    missing_required_texture: Rc<Cell<bool>>,
    source: Rc<RefCell<LayerBytes>>,
    bindings: Rc<RefCell<SourceBindings>>,
}

impl SnapshotTextures {
    pub(crate) fn read(&self, path: &str) -> Option<Vec<u8>> {
        let resolver = SnapshotResolver {
            filesystem: DefaultResolver::new(),
            source: self.source.clone(),
            bindings: self.bindings.clone(),
            revisions: HashMap::new(),
            binary_backing: None,
            binary_admission: None,
            sealed: true,
        };
        let result = resolver
            .resolve(path)
            .and_then(|resolved| resolver.open_asset(&resolved).ok())
            .and_then(|asset| asset.into_buffer().ok())
            .map(|bytes| bytes.as_ref().to_vec());
        if result.is_none() {
            self.missing_required_texture.set(true);
        }
        result
    }
}

/// A file-backed document's projection context. OpenUSD owns composition and
/// payload rules in each stage. Only immutable encoded inputs cross registries.
pub(super) struct VisualStage {
    path: PathBuf,
    missing_required_texture: Rc<Cell<bool>>,
    source: Rc<RefCell<LayerBytes>>,
    sealed_file_digests: RefCell<Option<BTreeMap<PathBuf, String>>>,
    bindings: Rc<RefCell<SourceBindings>>,
    revisions: LayerBytes,
    binary_backing: Option<Rc<VerifiedBinaryBacking>>,
    canonical_admission: Option<Rc<RefCell<RegistryBinaryAdmission>>>,
    visual_admission: Option<Rc<RefCell<RegistryBinaryAdmission>>>,
    session_path: PathBuf,
    pub(super) stage: Stage,
    pub(super) authoring_revision: LiveRevision,
}

struct SnapshotResolver {
    filesystem: DefaultResolver,
    source: Rc<RefCell<LayerBytes>>,
    bindings: Rc<RefCell<SourceBindings>>,
    revisions: LayerBytes,
    binary_backing: Option<Rc<VerifiedBinaryBacking>>,
    binary_admission: Option<Rc<RefCell<RegistryBinaryAdmission>>>,
    sealed: bool,
}

impl SnapshotResolver {
    fn record_binary_admitted(&self, key: PathBuf, mapped: bool) {
        if let Some(admission) = &self.binary_admission {
            let mut admission = admission.borrow_mut();
            admission.fallback_reasons.remove(&key);
            if mapped {
                admission.mapped.insert(key.clone());
            } else {
                admission.mapped.remove(&key);
            }
            admission.admitted.insert(key);
        }
    }

    fn record_binary_fallback(&self, key: PathBuf, reason: &str) {
        if let Some(admission) = &self.binary_admission {
            let mut admission = admission.borrow_mut();
            admission.admitted.remove(&key);
            admission.mapped.remove(&key);
            admission.fallback_reasons.insert(key, reason.to_owned());
        }
    }
    /// DefaultResolver can canonicalize an authored path in create_identifier
    /// before resolve sees it. Record the original absolute/anchored spelling
    /// at this same unsealed boundary, not just the returned canonical name.
    fn capture_identifier_alias(
        &self,
        asset_path: &str,
        anchor: Option<&ResolvedPath>,
        identifier: &str,
    ) {
        if asset_path.is_empty()
            || ar::split_package_relative_path_outer(asset_path).is_some()
            || !Path::new(identifier).is_absolute()
        {
            return;
        }
        let Some(resolved) = self.filesystem.resolve(identifier) else {
            return;
        };
        let raw = Path::new(asset_path);
        let candidate = if raw.is_absolute() {
            raw.to_owned()
        } else {
            let package = anchor.and_then(|path| {
                ar::split_package_relative_path_outer(&path.to_string_lossy())
                    .map(|(outer, _)| PathBuf::from(outer))
            });
            let directory = package
                .as_deref()
                .or(anchor.map(|path| path.as_ref()))
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .or_else(|| std::env::current_dir().ok());
            let Some(directory) = directory else {
                return;
            };
            directory.join(binding_key(raw))
        };
        let Some(spelling) = candidate.to_str() else {
            self.bindings.borrow_mut().conflict = true;
            return;
        };
        let mut bindings = self.bindings.borrow_mut();
        if self.filesystem.resolve(spelling).as_ref() != Some(&resolved) {
            bindings.conflict = true;
            return;
        }
        bindings.observe(spelling, resolved.as_ref());
    }
}

impl Resolver for SnapshotResolver {
    fn create_identifier(&self, asset_path: &str, anchor: Option<&ResolvedPath>) -> String {
        let key = (
            asset_path.to_owned(),
            anchor.map(|path| path.as_ref().to_path_buf()),
        );
        if self.sealed {
            if let Some(identifier) = self.bindings.borrow().identifiers.get(&key) {
                return identifier.clone();
            }
            if let Some((outer, inner)) = ar::split_package_relative_path_outer(asset_path) {
                let outer = self.create_identifier(&outer, anchor);
                return ar::join_package_relative_path(&outer, &inner);
            }
            let raw = Path::new(asset_path);
            if raw.is_absolute() {
                return asset_path.to_owned();
            }
            let name = binding_key(raw);
            let package = anchor.and_then(|path| {
                ar::split_package_relative_path_outer(&path.to_string_lossy())
                    .map(|(outer, _)| PathBuf::from(outer))
            });
            if let Some(directory) = package
                .as_deref()
                .or(anchor.map(|path| path.as_ref()))
                .and_then(Path::parent)
            {
                let anchored = directory.join(&name);
                if let Some(path) = self.resolve(&anchored.to_string_lossy()) {
                    return path.to_string_lossy().into_owned();
                }
                // Explicit relative paths must remain relative to their layer.
                if asset_path.starts_with("./")
                    || asset_path.starts_with("../")
                    || asset_path.starts_with(".\\")
                    || asset_path.starts_with("..\\")
                {
                    return anchored.to_string_lossy().into_owned();
                }
            }
            return name.to_string_lossy().into_owned();
        }
        let identifier = self.filesystem.create_identifier(asset_path, anchor);
        self.capture_identifier_alias(asset_path, anchor, &identifier);
        self.bindings
            .borrow_mut()
            .record_identifier(key, identifier.clone());
        identifier
    }

    fn resolve(&self, asset_path: &str) -> Option<ResolvedPath> {
        // Retained names are authoritative even if their original files are
        // missing (Git materialization/relocation) or have since been replaced.
        let key = Path::new(asset_path);
        if self.revisions.contains_key(key) || self.source.borrow().contains_key(key) {
            if !self.sealed
                && ar::split_package_relative_path_outer(asset_path).is_none()
                && !self.bindings.borrow_mut().observe(asset_path, key)
            {
                return None;
            }
            return Some(ResolvedPath::new(key.to_owned()));
        }
        if let Some((outer, inner)) = ar::split_package_relative_path_outer(asset_path) {
            // Resolve the outer package from retained bytes, not from the live
            // filesystem; package_entry will then read its immutable buffer.
            let outer = self.resolve(&outer)?;
            let outer = outer.to_string_lossy();
            openusd::usdz::package_entry(self, &outer, &inner).ok()?;
            return Some(ResolvedPath::new(ar::join_package_relative_path(
                &outer, &inner,
            )));
        }
        if self.sealed {
            let normalized = binding_key(key);
            if let Some((path, _)) = self
                .revisions
                .iter()
                .find(|(path, _)| binding_key(path) == normalized)
            {
                return Some(ResolvedPath::new(path.clone()));
            }
            let bindings = self.bindings.borrow();
            let resolved = bindings.resolve(key)?;
            return (self.source.borrow().contains_key(resolved)
                || self.revisions.contains_key(resolved))
            .then(|| ResolvedPath::new(resolved.clone()));
        }
        let Some(resolved) = self.filesystem.resolve(asset_path) else {
            self.bindings.borrow_mut().observe_unresolved(asset_path);
            return None;
        };
        self.bindings
            .borrow_mut()
            .observe(asset_path, resolved.as_ref())
            .then_some(resolved)
    }

    fn resolve_for_new_asset(&self, asset_path: &str) -> Option<ResolvedPath> {
        self.filesystem.resolve_for_new_asset(asset_path)
    }

    fn is_context_dependent_path(&self, path: &str) -> bool {
        self.filesystem.is_context_dependent_path(path)
    }

    fn in_memory_identifier<'a>(&self, path: &'a str) -> std::borrow::Cow<'a, str> {
        self.filesystem.in_memory_identifier(path)
    }

    fn cache_id(&self) -> Option<u64> {
        self.filesystem.cache_id()
    }

    fn open_layer_cache(&self, resolved_path: &ResolvedPath) -> Option<AssetBuffer> {
        if !self.sealed {
            return None;
        }
        let backing = self.binary_backing.as_ref()?;
        let raw_key: &Path = resolved_path.as_ref();
        let key = binding_key(raw_key);
        if !is_usda_path(&key)
            || ar::split_package_relative_path_outer(&key.to_string_lossy()).is_some()
        {
            return None;
        }
        let is_dirty = self.revisions.contains_key(raw_key)
            || self.revisions.keys().any(|rev| binding_key(rev) == key);
        if is_dirty {
            if backing.contains_key(&key) {
                self.record_binary_fallback(key, "dirty_revision_override");
            }
            return None;
        }
        match backing.get(&key)? {
            Ok(usdc_bytes) => {
                let is_mapped = usdc_bytes.is_mapping();
                self.record_binary_admitted(key, is_mapped);
                Some(AssetBuffer::Shared(usdc_bytes.clone()))
            }
            Err(reason) => {
                self.record_binary_fallback(key, reason);
                None
            }
        }
    }

    fn open_asset(&self, path: &ResolvedPath) -> io::Result<Box<dyn Asset>> {
        let key: &Path = path.as_ref();
        if let Some(bytes) = self.revisions.get(key).cloned() {
            return Ok(Box::new(Cursor::new(AssetBuffer::Shared(bytes))));
        }
        if let Some(bytes) = self.source.borrow().get(key).cloned() {
            return Ok(Box::new(Cursor::new(AssetBuffer::Shared(bytes))));
        }
        let bytes = if let Some((outer, inner)) =
            ar::split_package_relative_path_outer(&path.to_string_lossy())
        {
            openusd::usdz::package_entry(self, &outer, &inner).map_err(io::Error::other)?
        } else {
            if self.sealed {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("USD asset {path} is outside the retained source closure"),
                ));
            }
            self.filesystem.open_asset(path)?.into_buffer()?
        }
        .into_shared();
        self.source
            .borrow_mut()
            .insert(key.to_owned(), bytes.clone());
        Ok(Box::new(Cursor::new(AssetBuffer::Shared(bytes))))
    }
}

fn compute_sealed_file_digests(source: &LayerBytes) -> BTreeMap<PathBuf, String> {
    source
        .iter()
        .filter(|(path, _)| {
            ar::split_package_relative_path_outer(&path.to_string_lossy()).is_none()
        })
        .map(|(path, bytes)| {
            (
                path.clone(),
                blake3::hash(bytes.as_ref()).to_hex().to_string(),
            )
        })
        .collect()
}

fn lexical_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            // Preserve parent steps until lookup can prove their prefixes
            // refer to captured physical directories.
            item => result.push(item.as_os_str()),
        }
    }
    result
}

impl VisualStage {
    pub(super) fn opened_root_bytes(&self) -> Option<SharedBuffer> {
        self.source.borrow().get(&self.path).cloned()
    }

    pub(super) fn opened_source_path(&self) -> &Path {
        &self.path
    }

    pub(super) fn opened_source_files(&self) -> std::collections::BTreeMap<PathBuf, SharedBuffer> {
        self.source
            .borrow()
            .iter()
            .filter(|(path, _)| {
                ar::split_package_relative_path_outer(&path.to_string_lossy()).is_none()
            })
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect()
    }

    pub(super) fn sealed_file_digests(&self) -> BTreeMap<PathBuf, String> {
        if let Some(cached) = self.sealed_file_digests.borrow().as_ref() {
            return cached.clone();
        }
        let computed = compute_sealed_file_digests(&self.source.borrow());
        *self.sealed_file_digests.borrow_mut() = Some(computed.clone());
        computed
    }

    pub(super) fn has_sealed_file_digests(&self) -> bool {
        self.sealed_file_digests.borrow().is_some()
    }

    pub(super) fn seed_sealed_file_digests(&self, digests: BTreeMap<PathBuf, String>) {
        if self.sealed_file_digests.borrow().is_some() {
            return;
        }
        let source = self.source.borrow();
        let expected_count = source
            .keys()
            .filter(|path| ar::split_package_relative_path_outer(&path.to_string_lossy()).is_none())
            .count();
        if digests.len() != expected_count {
            return;
        }
        if digests.keys().all(|path| {
            source.contains_key(path)
                && ar::split_package_relative_path_outer(&path.to_string_lossy()).is_none()
        }) {
            *self.sealed_file_digests.borrow_mut() = Some(digests);
        }
    }
    pub(super) fn opened_resolver_bindings(&self) -> Result<Vec<u8>> {
        ensure!(
            !self.missing_required_texture.get(),
            "sealed texture input unavailable"
        );
        self.bindings.borrow().identity_bytes()
    }

    pub(super) fn source_proof(&self) -> Result<OpenedSourceProof> {
        self.opened_resolver_bindings()?;
        let bindings = self.bindings.borrow();
        ensure!(
            !bindings
                .unresolved
                .iter()
                .any(|spelling| bindings.observed.contains_key(spelling)),
            "inconsistent USD resolver probes during capture"
        );
        Ok(OpenedSourceProof {
            entry: self.path.clone(),
            files: self.opened_source_files(),
            observed: bindings.observed.clone(),
            unresolved: bindings.unresolved.clone(),
            identifiers: bindings.identifiers.clone(),
            #[cfg(windows)]
            short_prefixes: bindings.short_prefixes.clone(),
        })
    }

    pub(super) fn texture_source(&self, stage_identity: (u64, u64)) -> SnapshotTextures {
        SnapshotTextures {
            stage_identity,
            missing_required_texture: self.missing_required_texture.clone(),
            source: self.source.clone(),
            bindings: self.bindings.clone(),
        }
    }

    pub(super) fn binary_backing_admission(&self) -> Option<BinaryBackingAdmission> {
        Some(BinaryBackingAdmission {
            canonical: self.canonical_admission.as_ref()?.borrow().clone(),
            visual: self.visual_admission.as_ref()?.borrow().clone(),
        })
    }

    pub(super) fn open_pair(path: &Path) -> Result<(Stage, Self)> {
        Self::open_pair_with_project(path, None)
    }

    pub(super) fn open_project_pair(path: &Path, project_root: &Path) -> Result<(Stage, Self)> {
        Self::open_pair_with_project(path, Some(project_root))
    }

    fn open_pair_with_project(path: &Path, project_root: Option<&Path>) -> Result<(Stage, Self)> {
        let path = path.canonicalize().context("resolve USD document entry")?;
        // Discovery is staged and never installed. The two published stages
        // use independent registries over exactly the same sealed source bytes.
        let captured = capture_source_snapshot(&path)?;
        Self::compose_pair(path, captured, None, project_root, None)
    }

    pub(super) fn open_prepared_pair(
        path: &Path,
        prepared: PreparedDocumentSource,
        project_root: Option<&Path>,
        binary_backing: Option<QualifiedBinaryBacking>,
    ) -> Result<(Stage, Self)> {
        prepared.validate_current(path)?;
        let PreparedDocumentSource {
            entry,
            source,
            bindings,
            sealed_file_digests,
        } = prepared;
        Self::compose_pair(
            entry,
            CapturedSource {
                source: Rc::new(RefCell::new(source)),
                bindings: Rc::new(RefCell::new(bindings)),
            },
            Some(sealed_file_digests),
            project_root,
            binary_backing,
        )
    }

    fn compose_pair(
        path: PathBuf,
        captured: CapturedSource,
        precomputed_digests: Option<BTreeMap<PathBuf, String>>,
        project_root: Option<&Path>,
        binary_backing: Option<QualifiedBinaryBacking>,
    ) -> Result<(Stage, Self)> {
        let CapturedSource { source, bindings } = captured;
        let canonical_project_root = project_root.and_then(|root| root.canonicalize().ok());
        if let Some(root) = canonical_project_root.as_deref() {
            for (logical, bytes) in source.borrow_mut().iter_mut() {
                // Root and authored text remain owned; package-relative views
                // and external/unknown dependencies keep their original bytes.
                if logical != &path
                    && logical.starts_with(root)
                    && logical
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("usdc"))
                    && ar::split_package_relative_path_outer(&logical.to_string_lossy()).is_none()
                    && let Some(view) = super::sealed_source::mapped_copy(bytes)
                {
                    *bytes = view;
                }
            }
        }
        let binary_backing = binary_backing.map(|backing| {
            let source_guard = source.borrow();
            let project_mapping = canonical_project_root
                .as_deref()
                .map(|root| (path.as_path(), root));
            Rc::new(backing.into_verified(&source_guard, project_mapping))
        });
        let canonical_admission = binary_backing
            .as_ref()
            .map(|_| Rc::new(RefCell::new(RegistryBinaryAdmission::default())));
        let stage = open(
            &path,
            &source,
            &bindings,
            HashMap::new(),
            binary_backing.clone(),
            canonical_admission.clone(),
            true,
        )?;
        validate_composition(&stage)?;
        let session_path = path.with_extension("nemeton_visual_session.usda");
        ensure!(
            !source.borrow().contains_key(&session_path),
            "visual session name collides with a source layer"
        );
        let visual_admission = binary_backing
            .as_ref()
            .map(|_| Rc::new(RefCell::new(RegistryBinaryAdmission::default())));
        let visual = open_visual(
            &path,
            &source,
            &bindings,
            HashMap::new(),
            binary_backing.clone(),
            visual_admission.clone(),
            &session_path,
        )?;
        validate_composition(&visual)?;
        Ok((
            stage,
            Self {
                path,
                missing_required_texture: Rc::new(Cell::new(false)),
                source,
                sealed_file_digests: RefCell::new(precomputed_digests),
                bindings,
                revisions: HashMap::new(),
                binary_backing,
                canonical_admission,
                visual_admission,
                session_path,
                stage: visual,
                authoring_revision: LiveRevision::default(),
            },
        ))
    }

    /// Mirror pure non-structural root-layer transform property edits onto the
    /// existing visual stage without reopening all unmodified dependency layers.
    ///
    /// Returns `Ok(true)` when the visual stage was updated in place, or
    /// `Ok(false)` when any precondition is not satisfied so the caller must
    /// run full [`Self::synchronize`].
    pub(super) fn try_synchronize_fast_root_properties(
        &mut self,
        canonical: &Stage,
        revision: LiveRevision,
        changes: &[super::change::StageChange],
    ) -> Result<bool> {
        use openusd::sdf::{FieldKey, Path as SdfPath, SpecType, Variability};
        use openusd::vt::Value;

        if self.authoring_revision == revision {
            return Ok(true);
        }
        if changes.is_empty() || !canonical.composition_errors().is_empty() {
            return Ok(false);
        }

        // Collect unique changed property paths; reject any resync or non-xform edit.
        let mut property_paths: Vec<SdfPath> = Vec::new();
        let mut seen_paths: BTreeSet<String> = BTreeSet::new();
        for change in changes {
            if !change.resynced.is_empty() || change.changed_info.is_empty() {
                return Ok(false);
            }
            for raw in &change.changed_info {
                let Ok(prop_path) = openusd::sdf::path(raw) else {
                    return Ok(false);
                };
                if !prop_path.is_property() {
                    return Ok(false);
                }
                let Some((prim_path, prop_name)) = prop_path.split_property() else {
                    return Ok(false);
                };
                if prim_path.is_abs_root()
                    || !(prop_name == "xformOpOrder" || prop_name.starts_with("xformOp:"))
                {
                    return Ok(false);
                }
                if seen_paths.insert(prop_path.as_str().to_owned()) {
                    property_paths.push(prop_path);
                }
            }
        }
        if property_paths.is_empty() {
            return Ok(false);
        }

        // Only the canonical root layer may be dirty, and no non-root revision
        // overrides may be active.
        let canonical_root = canonical.root_layer();
        let canonical_root_id = canonical_root.identifier();
        let root_key = binding_key(&self.path);
        if self
            .revisions
            .keys()
            .any(|key| binding_key(key) != root_key)
        {
            return Ok(false);
        }
        let Some(canonical_root_resolved) = canonical_root.resolved_path() else {
            return Ok(false);
        };
        if binding_key(Path::new(canonical_root_resolved)) != root_key {
            return Ok(false);
        }
        if !canonical_root.try_borrow()?.is_dirty() {
            return Ok(false);
        }
        for identifier in canonical.layer_identifiers() {
            let Some(layer) = canonical.layer(&identifier)? else {
                continue;
            };
            if layer.try_borrow()?.is_dirty() && layer.identifier() != canonical_root_id {
                return Ok(false);
            }
        }

        enum MirrorOp {
            Remove(SdfPath),
            Set {
                path: SdfPath,
                type_name: String,
                custom: bool,
                variability: Variability,
                default_value: Option<Value>,
            },
        }

        let visual_root = self.stage.root_layer();
        let visual_session = self.stage.session_layer();
        let mut ops: Vec<MirrorOp> = Vec::with_capacity(property_paths.len());

        {
            let canonical_guard = canonical_root.try_borrow()?;
            let canonical_data = canonical_guard.data();
            let visual_root_guard = visual_root.try_borrow()?;
            let visual_root_data = visual_root_guard.data();
            let session_guard = match visual_session.as_ref() {
                Some(session) => Some(session.try_borrow()?),
                None => None,
            };

            for prop_path in &property_paths {
                let prim_path = prop_path.prim_path();
                let canonical_prim = canonical.prim(prim_path.clone())?;
                if !canonical_prim.is_valid()?
                    || !canonical_prim.is_defined()?
                    || canonical_prim.is_prototype()?
                    || canonical_prim.is_in_prototype()?
                    || canonical_prim.is_instance_proxy()?
                {
                    return Ok(false);
                }
                let visual_prim = self.stage.prim(prim_path.clone())?;
                if !visual_prim.is_valid()?
                    || !visual_prim.is_defined()?
                    || visual_prim.is_prototype()?
                    || visual_prim.is_in_prototype()?
                    || visual_prim.is_instance_proxy()?
                {
                    return Ok(false);
                }
                if visual_root_data.spec_type(&prim_path) != Some(SpecType::Prim) {
                    return Ok(false);
                }
                if let Some(session) = session_guard.as_ref()
                    && session.data().spec_type(prop_path).is_some()
                {
                    return Ok(false);
                }

                match canonical_data.spec_type(prop_path) {
                    None => {
                        ops.push(MirrorOp::Remove(prop_path.clone()));
                    }
                    Some(SpecType::Attribute) => {
                        let Some(field_names) = canonical_data.list_fields(prop_path) else {
                            return Ok(false);
                        };
                        let allowed = |name: &str| {
                            name == FieldKey::TypeName.as_str()
                                || name == FieldKey::Default.as_str()
                                || name == FieldKey::Custom.as_str()
                                || name == FieldKey::Variability.as_str()
                        };
                        if !field_names.iter().all(|name| allowed(name)) {
                            return Ok(false);
                        }
                        if !matches!(
                            visual_root_data.spec_type(prop_path),
                            None | Some(SpecType::Attribute)
                        ) {
                            return Ok(false);
                        }
                        if let Some(visual_fields) = visual_root_data.list_fields(prop_path)
                            && !visual_fields.iter().all(|name| allowed(name))
                        {
                            return Ok(false);
                        }
                        let Some(raw_type) =
                            canonical_data.try_field(prop_path, FieldKey::TypeName.as_str())?
                        else {
                            return Ok(false);
                        };
                        let type_name = match raw_type.as_ref() {
                            Value::Token(token) => token.as_str().to_owned(),
                            Value::String(text) => text.clone(),
                            _ => return Ok(false),
                        };
                        if type_name.is_empty() {
                            return Ok(false);
                        }
                        let custom = match canonical_data
                            .try_field(prop_path, FieldKey::Custom.as_str())?
                            .as_deref()
                        {
                            Some(Value::Bool(flag)) => *flag,
                            None => false,
                            Some(_) => return Ok(false),
                        };
                        let variability = match canonical_data
                            .try_field(prop_path, FieldKey::Variability.as_str())?
                            .as_deref()
                        {
                            Some(Value::Variability(value)) => *value,
                            None => Variability::Varying,
                            Some(_) => return Ok(false),
                        };
                        let default_value = match canonical_data
                            .try_field(prop_path, FieldKey::Default.as_str())?
                        {
                            Some(raw) => {
                                let owned = raw.into_owned();
                                if matches!(owned, Value::ValueBlock) {
                                    return Ok(false);
                                }
                                Some(owned)
                            }
                            None => None,
                        };
                        ops.push(MirrorOp::Set {
                            path: prop_path.clone(),
                            type_name,
                            custom,
                            variability,
                            default_value,
                        });
                    }
                    Some(_) => return Ok(false),
                }
            }
        }

        // Export only the small dirty canonical root layer so any future full
        // resync/reopen observes the exact latest root bytes.
        let root_bytes = SharedBuffer::new(canonical_root.export_to_string()?.into_bytes());

        let original_target = self.stage.edit_target();
        if self
            .stage
            .set_edit_target(self.stage.edit_target_root())
            .is_err()
        {
            return Ok(false);
        }
        let mirror_result: Result<(), openusd::usd::StageAuthoringError> = (|| {
            let mut has_sets = false;
            for op in &ops {
                if matches!(op, MirrorOp::Set { .. }) {
                    has_sets = true;
                    break;
                }
            }
            if has_sets {
                self.stage.edit(|edit| {
                    for op in &ops {
                        if let MirrorOp::Set {
                            path,
                            type_name,
                            custom,
                            variability,
                            default_value,
                        } = op
                        {
                            let mut builder = edit
                                .attribute_builder(path.clone(), type_name.as_str())
                                .custom(*custom)
                                .variability(*variability)
                                .clear();
                            if let Some(value) = default_value.clone() {
                                builder = builder.set(value);
                            }
                            builder.build()?;
                        }
                    }
                    Ok::<_, openusd::usd::StageAuthoringError>(())
                })?;
            }
            for op in &ops {
                if let MirrorOp::Remove(path) = op {
                    let _ = self.stage.remove_property(path.clone())?;
                }
            }
            Ok(())
        })();
        let restore_result = self.stage.set_edit_target(original_target);
        if mirror_result.is_err()
            || restore_result.is_err()
            || !self.stage.composition_errors().is_empty()
        {
            return Ok(false);
        }

        self.revisions
            .insert(PathBuf::from(canonical_root_resolved), root_bytes);
        if let (Some(backing), Some(admission)) = (&self.binary_backing, &self.visual_admission)
            && backing.contains_key(&root_key)
        {
            let mut guard = admission.borrow_mut();
            guard.admitted.remove(&root_key);
            guard.mapped.remove(&root_key);
            guard
                .fallback_reasons
                .insert(root_key, "dirty_revision_override".to_owned());
        }
        self.authoring_revision = revision;
        Ok(true)
    }

    /// Publish a new visual stage only after its full visible composition
    /// succeeds. Keep the existing visual payload policy across authoring.
    pub(super) fn synchronize(&mut self, canonical: &Stage, revision: LiveRevision) -> Result<()> {
        if self.authoring_revision == revision {
            return Ok(());
        }
        validate_composition(canonical)?;
        let mut revisions = self.revisions.clone();
        for identifier in canonical.layer_identifiers() {
            let Some(layer) = canonical.layer(&identifier)? else {
                continue;
            };
            if layer.try_borrow()?.is_dirty() {
                let path = layer.resolved_path().with_context(|| {
                    format!("cannot capture unsaved opinions in memory-only layer {identifier}")
                })?;
                let bytes = SharedBuffer::new(layer.export_to_string()?.into_bytes());
                revisions.insert(PathBuf::from(path), bytes);
            }
        }
        // Re-evaluate camera overrides against the newly authored variant
        // topology. Replaying old opinions could conceal an author's edit.
        let next_visual_admission = self
            .binary_backing
            .as_ref()
            .map(|_| Rc::new(RefCell::new(RegistryBinaryAdmission::default())));
        let stage = open_visual(
            &self.path,
            &self.source,
            &self.bindings,
            revisions.clone(),
            self.binary_backing.clone(),
            next_visual_admission.clone(),
            &self.session_path,
        )?;
        stage.set_load_rules(self.stage.load_rules());
        validate_composition(&stage)?;
        self.stage = stage;
        self.revisions = revisions;
        self.visual_admission = next_visual_admission;
        self.authoring_revision = revision;
        Ok(())
    }
}

pub(super) fn open_read_only(path: &Path) -> Result<Stage> {
    let path = path
        .canonicalize()
        .context("resolve authoritative USD entry")?;
    let CapturedSource { source, bindings } = capture_source_snapshot(&path)?;
    let stage = open(&path, &source, &bindings, HashMap::new(), None, None, true)?;
    validate_composition(&stage)?;
    Ok(stage)
}

pub(super) fn open_prepared_read_only(
    path: &Path,
    prepared: PreparedDocumentSource,
    binary_backing: Option<QualifiedBinaryBacking>,
) -> Result<Stage> {
    prepared.validate_current(path)?;
    let PreparedDocumentSource {
        entry,
        source,
        bindings,
        ..
    } = prepared;
    let binary_backing =
        binary_backing.map(|backing| Rc::new(backing.into_verified(&source, None)));
    let source = Rc::new(RefCell::new(source));
    let bindings = Rc::new(RefCell::new(bindings));
    let stage = open(
        &entry,
        &source,
        &bindings,
        HashMap::new(),
        binary_backing,
        None,
        true,
    )?;
    validate_composition(&stage)?;
    Ok(stage)
}

pub(super) fn open_retained(
    path: &Path,
    source: impl IntoIterator<Item = (PathBuf, Vec<u8>)>,
) -> Result<Stage> {
    let source: LayerBytes = source
        .into_iter()
        .map(|(path, bytes)| (path, SharedBuffer::new(bytes)))
        .collect();
    let mut bindings = SourceBindings::default();
    for path in source.keys() {
        if ar::split_package_relative_path_outer(&path.to_string_lossy()).is_none() {
            ensure!(
                bindings.insert_file(path, path),
                "conflicting retained source paths"
            );
        }
    }
    let stage = open_with_resolver(
        path,
        SnapshotResolver {
            filesystem: DefaultResolver::new(),
            source: Rc::new(RefCell::new(source)),
            bindings: Rc::new(RefCell::new(bindings)),
            revisions: HashMap::new(),
            binary_backing: None,
            binary_admission: None,
            sealed: true,
        },
    )?;
    validate_composition(&stage)?;
    Ok(stage)
}

/// Capture the exact native dependency graph *before* either published stage
/// exists. Do not treat a Stage::open (which can lazily read assets) as a
/// complete snapshot. All late reads of uncaptured files must fail closed.
/// Unsupported native dependencies (e.g. an unexpanded clip template) abort
/// the candidate open rather than silently mixing filesystem revisions.
struct CapturedSource {
    source: Rc<RefCell<LayerBytes>>,
    bindings: Rc<RefCell<SourceBindings>>,
}

/// Thread-transferable captured input. The inspection Stage is dropped on its
/// originating thread; canonical and visual Stage instances are constructed
/// later on their owning thread. The existing mmap admission remains local.
pub struct PreparedDocumentSource {
    entry: PathBuf,
    source: LayerBytes,
    bindings: SourceBindings,
    sealed_file_digests: BTreeMap<PathBuf, String>,
}

impl PreparedDocumentSource {
    /// Capture native dependencies and complete resolver observations. No
    /// thread-local OpenUSD object may escape this boundary.
    pub fn capture(path: &Path) -> Result<Self> {
        fn requires_send<T: Send>() {}
        requires_send::<Self>();
        let entry = path.canonicalize().context("resolve prepared USD entry")?;
        let CapturedSource { source, bindings } = capture_source_snapshot(&entry)?;
        // Incomplete captures are not transferable proof; the ordinary open
        // path may still provide source presentation with fallback materials.
        bindings.borrow().identity_bytes()?;
        let source = std::mem::take(&mut *source.borrow_mut());
        let bindings = std::mem::take(&mut *bindings.borrow_mut());
        let sealed_file_digests = compute_sealed_file_digests(&source);
        Ok(Self {
            entry,
            source,
            bindings,
            sealed_file_digests,
        })
    }

    /// Returns the sealed canonical file buffers captured for this source.
    pub fn source_files(&self) -> &HashMap<PathBuf, SharedBuffer> {
        &self.source
    }

    /// Computes a detached [`SourceFingerprint`] for the captured source closure.
    pub fn source_fingerprint(&self) -> Result<SourceFingerprint> {
        self.bindings.identity_bytes()?;
        Ok(SourceFingerprint {
            entry: self.entry.clone(),
            files: self.sealed_file_digests.clone(),
            observed: self.bindings.observed.clone(),
            unresolved: self.bindings.unresolved.clone(),
            identifiers: self
                .bindings
                .identifiers
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            #[cfg(windows)]
            short_prefixes: self.bindings.short_prefixes.clone(),
        })
    }

    fn opened_source_proof(&self) -> Result<OpenedSourceProof> {
        self.bindings.identity_bytes()?;
        Ok(OpenedSourceProof {
            entry: self.entry.clone(),
            files: self
                .source
                .iter()
                .filter(|(path, _)| {
                    ar::split_package_relative_path_outer(&path.to_string_lossy()).is_none()
                })
                .map(|(path, bytes)| (path.clone(), bytes.clone()))
                .collect(),
            observed: self.bindings.observed.clone(),
            unresolved: self.bindings.unresolved.clone(),
            identifiers: self.bindings.identifiers.clone(),
            #[cfg(windows)]
            short_prefixes: self.bindings.short_prefixes.clone(),
        })
    }

    fn validate_current(&self, path: &Path) -> Result<()> {
        self.opened_source_proof()?.validate_current(path)
    }
}

/// Detached evidence for the immutable inputs of a fully captured USD stage.
pub struct OpenedSourceProof {
    entry: PathBuf,
    files: BTreeMap<PathBuf, SharedBuffer>,
    observed: BTreeMap<String, PathBuf>,
    unresolved: BTreeSet<String>,
    identifiers: BTreeMap<IdentifierKey, String>,
    #[cfg(windows)]
    short_prefixes: BTreeMap<PathBuf, PathBuf>,
}

/// Persistent evidence detached from a completely captured native source.
/// Never contains a Stage, a resolver instance, or mutable source bytes.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SourceFingerprint {
    entry: PathBuf,
    files: BTreeMap<PathBuf, String>,
    observed: BTreeMap<String, PathBuf>,
    unresolved: BTreeSet<String>,
    // JSON object keys cannot encode the tuple used by IdentifierKey.
    identifiers: Vec<(IdentifierKey, String)>,
    #[cfg(windows)]
    short_prefixes: BTreeMap<PathBuf, PathBuf>,
}

impl SourceFingerprint {
    /// Returns the canonical file digests captured in this source fingerprint.
    pub fn file_digests(&self) -> &BTreeMap<PathBuf, String> {
        &self.files
    }

    /// Revalidate exact physical source bytes and native resolver observations
    /// without constructing a Stage or traversing composed prims.
    pub fn validate_current(&self, entry: &Path) -> Result<()> {
        ensure!(
            entry.canonicalize()? == self.entry,
            "USD source entry binding changed"
        );
        ensure!(
            self.files.contains_key(&self.entry),
            "incomplete source fingerprint"
        );
        for (path, expected) in &self.files {
            let mut file = std::fs::File::open(path)?;
            let mut hasher = blake3::Hasher::new();
            let mut buffer = [0; 64 * 1024];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hasher.update(&buffer[..count]);
            }
            ensure!(
                hasher.finalize().to_hex().as_str() == expected.as_str(),
                "USD source changed: {}",
                path.display()
            );
        }
        let filesystem = DefaultResolver::new();
        let identifiers: BTreeMap<_, _> = self.identifiers.iter().cloned().collect();
        ensure!(
            identifiers.len() == self.identifiers.len(),
            "duplicate resolver identifiers"
        );
        verify_source_bindings(&filesystem, &self.observed, &identifiers)?;
        for spelling in &self.unresolved {
            ensure!(
                filesystem.resolve(spelling).is_none(),
                "USD path now resolves: {spelling}"
            );
        }
        #[cfg(windows)]
        {
            let mut current = SourceBindings::default();
            for path in self.files.keys() {
                capture_short_prefixes(&mut current, path)?;
            }
            ensure!(
                current.short_prefixes == self.short_prefixes,
                "USD short-path bindings changed"
            );
        }
        ensure!(
            entry.canonicalize()? == self.entry,
            "USD source entry binding changed"
        );
        Ok(())
    }
}

impl OpenedSourceProof {
    /// Persist only digests and observed bindings, never the source buffers.
    pub fn fingerprint(&self) -> SourceFingerprint {
        SourceFingerprint {
            entry: self.entry.clone(),
            files: self
                .files
                .iter()
                .map(|(path, bytes)| {
                    (
                        path.clone(),
                        blake3::hash(bytes.as_ref()).to_hex().to_string(),
                    )
                })
                .collect(),
            observed: self.observed.clone(),
            unresolved: self.unresolved.clone(),
            identifiers: self
                .identifiers
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            #[cfg(windows)]
            short_prefixes: self.short_prefixes.clone(),
        }
    }

    /// Rechecks the live entry, exact file bytes and resolver decisions without opening a stage.
    ///
    /// # Errors
    ///
    /// Returns an error if an input is unreadable or any observed source decision changed.
    pub fn validate_current(&self, entry: &Path) -> Result<()> {
        let entry_bytes = self
            .files
            .get(&self.entry)
            .context("sealed source proof missing entry file")?;
        self.validate_non_root_and_bindings(entry)?;
        verify_source_bytes(&self.entry, entry_bytes)?;
        ensure!(
            entry.canonicalize()? == self.entry,
            "USD source entry binding changed"
        );
        Ok(())
    }

    /// Rechecks the live entry path, exact disk bytes of every non-root
    /// dependency, and all observed resolver decisions without opening a stage.
    ///
    /// # Errors
    ///
    /// Returns an error if any non-root input or observed resolver decision changed.
    pub fn validate_non_root_and_bindings(&self, entry: &Path) -> Result<()> {
        ensure!(
            entry.canonicalize()? == self.entry,
            "USD source entry binding changed"
        );
        for (path, bytes) in &self.files {
            if path == &self.entry {
                continue;
            }
            verify_source_bytes(path, bytes)?;
        }
        let filesystem = DefaultResolver::new();
        verify_source_bindings(&filesystem, &self.observed, &self.identifiers)?;
        for spelling in &self.unresolved {
            ensure!(
                filesystem.resolve(spelling).is_none(),
                "USD path now resolves: {spelling}"
            );
        }
        #[cfg(windows)]
        {
            let mut current = SourceBindings::default();
            for path in self.files.keys() {
                capture_short_prefixes(&mut current, path)?;
            }
            ensure!(
                current.short_prefixes == self.short_prefixes,
                "USD short-path bindings changed"
            );
        }
        ensure!(
            entry.canonicalize()? == self.entry,
            "USD source entry binding changed"
        );
        Ok(())
    }
}

fn verify_source_bytes(path: &Path, expected: &SharedBuffer) -> Result<()> {
    let mut current = std::fs::File::open(path)
        .with_context(|| format!("revalidate USD source snapshot {}", path.display()))?;
    let mut buffer = [0; 64 * 1024];
    for chunk in expected.as_ref().chunks(buffer.len()) {
        ensure!(
            current.read_exact(&mut buffer[..chunk.len()]).is_ok()
                && buffer[..chunk.len()] == *chunk,
            "USD source changed: {}",
            path.display()
        );
    }
    ensure!(
        current.read(&mut buffer[..1])? == 0,
        "USD source grew: {}",
        path.display()
    );
    Ok(())
}

fn verify_source_bindings(
    filesystem: &DefaultResolver,
    observed: &BTreeMap<String, PathBuf>,
    identifiers: &BTreeMap<IdentifierKey, String>,
) -> Result<()> {
    for (spelling, resolved) in observed {
        let current = filesystem
            .resolve(spelling)
            .with_context(|| format!("USD alias no longer resolves: {spelling}"))?;
        ensure!(
            current.as_ref() == resolved,
            "USD alias changed: {spelling}"
        );
    }
    for ((asset, anchor), identifier) in identifiers {
        let anchor = anchor.as_ref().map(|path| ResolvedPath::new(path.clone()));
        ensure!(
            filesystem.create_identifier(asset, anchor.as_ref()) == *identifier,
            "USD identifier changed: {asset}"
        );
    }
    Ok(())
}

fn capture_source_snapshot(path: &Path) -> Result<CapturedSource> {
    let source = Rc::new(RefCell::new(HashMap::new()));
    let bindings = Rc::new(RefCell::new(SourceBindings::default()));
    let inspection = open(path, &source, &bindings, HashMap::new(), None, None, false)?;
    validate_composition(&inspection)?;
    let identifier = path
        .to_str()
        .context("USD snapshot path must be valid UTF-8")?;
    let dependencies = all_dependencies(&inspection, identifier)
        .context("discover complete immutable USD source dependencies")?;
    // Native discovery reports unresolved assets separately. Ordinary source
    // opening can still display fallback materials; persistent Ready cannot
    // claim a complete resolver closure for an unresolved required input.
    bindings.borrow_mut().incomplete = !dependencies.unresolved.is_empty();

    // Use this same resolver for every native path, so package/anchor rules
    // agree with the staged inspection. The staged Stage is discarded.
    let resolver = SnapshotResolver {
        filesystem: DefaultResolver::new(),
        source: source.clone(),
        bindings: bindings.clone(),
        revisions: HashMap::new(),
        binary_backing: None,
        binary_admission: None,
        sealed: false,
    };
    let _scope = ar::CacheScope::begin();
    let mut required = BTreeSet::new();
    required.insert(identifier.to_owned());
    required.extend(dependencies.layers);
    required.extend(dependencies.assets);
    for asset in required {
        let resolved = resolver
            .resolve(&asset)
            .with_context(|| format!("USD source dependency no longer resolves: {asset}"))?;
        resolver
            .open_asset(&resolved)
            .with_context(|| format!("capture USD source dependency: {asset}"))?;
    }
    drop(inspection);
    // Native discovery may resolve an identifier while probing a dependency
    // without opening the resulting file. Every accepted binding must have
    // a retained destination, including such successful probes.
    let observed: BTreeSet<_> = bindings.borrow().observed.values().cloned().collect();
    for path in observed {
        if !source.borrow().contains_key(&path) {
            resolver
                .open_asset(&ResolvedPath::new(path))
                .context("capture observed USD resolver destination")?;
        }
    }

    // Detect a file being replaced during capture, rather than publishing an
    // internally inconsistent mix. Package-entry keys are virtual: verifying
    // their captured outer archive already covers their encoded source.
    for (name, expected) in source.borrow().iter() {
        if ar::split_package_relative_path_outer(&name.to_string_lossy()).is_some() {
            continue;
        }
        verify_source_bytes(name, expected)?;
    }
    {
        let mut captured = bindings.borrow_mut();
        ensure!(
            !captured.conflict,
            "conflicting USD source bindings during capture"
        );
        // Check the actual unsealed resolver, not the retained-map fast path.
        // This verifies the alias association as well as the bytes above.
        verify_source_bindings(
            &resolver.filesystem,
            &captured.observed,
            &captured.identifiers,
        )?;
        for path in source.borrow().keys() {
            if ar::split_package_relative_path_outer(&path.to_string_lossy()).is_some() {
                continue;
            }
            ensure!(
                captured.insert_file(path, path),
                "conflicting captured USD source path"
            );
            #[cfg(windows)]
            capture_short_prefixes(&mut captured, path)?;
        }
        for resolved in captured.files.values() {
            ensure!(
                source.borrow().contains_key(resolved),
                "resolved USD asset not retained: {}",
                resolved.display()
            );
        }
    }
    Ok(CapturedSource { source, bindings })
}

fn open(
    path: &Path,
    source: &Rc<RefCell<LayerBytes>>,
    bindings: &Rc<RefCell<SourceBindings>>,
    revisions: LayerBytes,
    binary_backing: Option<Rc<VerifiedBinaryBacking>>,
    binary_admission: Option<Rc<RefCell<RegistryBinaryAdmission>>>,
    sealed: bool,
) -> Result<Stage> {
    open_with_resolver(
        path,
        SnapshotResolver {
            filesystem: DefaultResolver::new(),
            source: source.clone(),
            bindings: bindings.clone(),
            revisions,
            binary_backing,
            binary_admission,
            sealed,
        },
    )
}

fn open_with_resolver(path: &Path, resolver: SnapshotResolver) -> Result<Stage> {
    let identifier = path
        .to_str()
        .context("USD stage path must be valid UTF-8")?;
    Ok(Stage::builder()
        .resolver(resolver)
        .schema_registry(openusd_schemas::schema_registry())
        .load(InitialLoadSet::LoadAll)
        .open(identifier)?)
}

fn open_visual(
    path: &Path,
    source: &Rc<RefCell<LayerBytes>>,
    bindings: &Rc<RefCell<SourceBindings>>,
    mut revisions: LayerBytes,
    binary_backing: Option<Rc<VerifiedBinaryBacking>>,
    binary_admission: Option<Rc<RefCell<RegistryBinaryAdmission>>>,
    session_path: &Path,
) -> Result<Stage> {
    let identifier = path
        .to_str()
        .context("USD stage path must be valid UTF-8")?;
    let session_name = session_path
        .to_str()
        .context("visual session path must be UTF-8")?;
    revisions.insert(
        session_path.to_owned(),
        SharedBuffer::new(b"#usda 1.0\n".to_vec()),
    );
    Ok(Stage::builder()
        .resolver(SnapshotResolver {
            filesystem: DefaultResolver::new(),
            source: source.clone(),
            bindings: bindings.clone(),
            revisions,
            binary_backing,
            binary_admission,
            sealed: true,
        })
        .schema_registry(openusd_schemas::schema_registry())
        .session_layer(session_name)
        .load(InitialLoadSet::LoadAll)
        .open(identifier)?)
}

fn validate_composition(stage: &Stage) -> Result<()> {
    stage.traverse(PrimPredicate::ALL, |path| {
        if let Ok(prim) = stage.prim(path) {
            let _ = prim.prim_index().graph();
        }
    })?;
    let errors = stage.composition_errors();
    ensure!(errors.is_empty(), "USD composition errors: {errors:?}");
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/live/visual_stage_snapshot.rs"]
mod tests;
