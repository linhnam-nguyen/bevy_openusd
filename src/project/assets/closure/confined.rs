//! Resolver for generated, private CAD workspaces. No search outside the
//! enumerated regular files, package identifiers or remote asset schemes.
use anyhow::{Result, ensure};
use openusd::ar::{Asset, DefaultResolver, ResolvedPath, Resolver};
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
};

pub(crate) struct ConfinedResolver {
    root: PathBuf,
    files: BTreeSet<PathBuf>,
    reader: DefaultResolver,
}

impl ConfinedResolver {
    pub(crate) fn new(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let mut files = BTreeSet::new();
        let mut directories = vec![root.clone()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory)? {
                let path = entry?.path();
                let meta = fs::symlink_metadata(&path)?;
                ensure!(!meta.file_type().is_symlink(), "generated asset alias");
                let canonical = path.canonicalize()?;
                ensure!(
                    canonical.starts_with(&root) && canonical == path,
                    "generated asset escaped workspace"
                );
                if meta.is_dir() {
                    directories.push(path);
                } else {
                    ensure!(meta.is_file(), "generated asset is not regular");
                    ensure!(
                        !path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("usdz")),
                        "packaged CAD output is unsupported"
                    );
                    files.insert(path);
                }
            }
        }
        Ok(Self {
            reader: DefaultResolver::with_search_paths([root.clone()]),
            root,
            files,
        })
    }

    fn identifier(&self, asset: &str, anchor: Option<&ResolvedPath>) -> Option<PathBuf> {
        // Do not probe a path until its lexical identity is inside the allowlist.
        if asset.is_empty()
            || asset.contains(['[', ']', '\0'])
            || asset.contains("://")
            || asset.starts_with("anon:")
        {
            return None;
        }
        let path = Path::new(asset);
        let joined = if path.is_absolute() {
            path.to_owned()
        } else {
            let parent = anchor
                .and_then(|a| a.as_ref().parent())
                .unwrap_or(&self.root);
            parent.join(path)
        };
        let mut normalized = PathBuf::new();
        for part in joined.components() {
            match part {
                Component::ParentDir => {
                    if !normalized.pop() {
                        return None;
                    }
                }
                Component::CurDir => {}
                other => normalized.push(other.as_os_str()),
            }
        }
        normalized.starts_with(&self.root).then_some(normalized)
    }

    fn allowed(&self, path: &Path) -> bool {
        self.files.contains(path)
            && fs::symlink_metadata(path)
                .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
            && path.canonicalize().is_ok_and(|canonical| canonical == path)
    }
}

impl Resolver for ConfinedResolver {
    fn create_identifier(&self, asset_path: &str, anchor: Option<&ResolvedPath>) -> String {
        self.identifier(asset_path, anchor)
            .and_then(|path| path.to_str().map(str::to_owned))
            .unwrap_or_else(|| "anon:rejected-cad-asset".to_owned())
    }
    fn resolve(&self, asset_path: &str) -> Option<ResolvedPath> {
        let path = self.identifier(asset_path, None)?;
        self.allowed(&path).then(|| ResolvedPath::new(path))
    }
    fn resolve_for_new_asset(&self, _asset_path: &str) -> Option<ResolvedPath> {
        None
    }
    fn open_asset(&self, path: &ResolvedPath) -> std::io::Result<Box<dyn Asset>> {
        if !self.allowed(path.as_ref()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "CAD asset outside allowed closure",
            ));
        }
        self.reader.open_asset(path)
    }
    fn identity(&self) -> String {
        format!("confined-cad:{}", self.root.display())
    }
    fn cache_id(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/project/assets/closure/confined_tests.rs"]
mod tests;
