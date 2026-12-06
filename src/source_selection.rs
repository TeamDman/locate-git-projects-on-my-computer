use eyre::Context;
use facet::Facet;
use std::path::Path;
use std::path::PathBuf;

/// How an indexed source location relates to the resolved Cargo home.
#[derive(Facet, Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[facet(rename_all = "snake_case")]
pub enum CargoCacheKind {
    RegistrySource,
    GitCheckout,
    OtherCargoHomeLocation,
}

/// Runtime source selection; resolving it does not change Cargo configuration.
#[derive(Debug, Clone)]
pub struct SourceSelection {
    pub cargo_home: PathBuf,
    pub configured_cargo_home: PathBuf,
    pub include_cargo_cache: bool,
}

impl SourceSelection {
    /// # Errors
    /// Returns an error when no home can be resolved or the path cannot be made absolute.
    pub fn resolve(override_home: Option<&Path>, include_cargo_cache: bool) -> eyre::Result<Self> {
        eyre::ensure!(
            !override_home.is_some_and(|home| home.as_os_str().is_empty()),
            "--cargo-home must not be empty"
        );
        let home = override_home
            .map(Path::to_path_buf)
            .or_else(|| {
                std::env::var_os("CARGO_HOME")
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| {
                directories_next::BaseDirs::new().map(|dirs| dirs.home_dir().join(".cargo"))
            })
            .ok_or_else(|| eyre::eyre!("cannot resolve Cargo home; provide --cargo-home"))?;
        let absolute = std::path::absolute(home).wrap_err("cannot resolve Cargo home path")?;
        Ok(Self {
            cargo_home: absolute.canonicalize().unwrap_or_else(|_| absolute.clone()),
            configured_cargo_home: absolute,
            include_cargo_cache,
        })
    }

    #[must_use]
    pub fn cache_kind(&self, path: &Path) -> Option<CargoCacheKind> {
        if let Some(kind) = self.cache_kind_lexical(path) {
            return Some(kind);
        }
        let canonical = path.canonicalize().ok()?;
        self.cache_kind_lexical(&canonical)
    }

    /// Classify a path purely from its lexical spelling against the configured
    /// and canonicalized Cargo home roots without issuing filesystem syscalls.
    ///
    /// Suitable for MFT-indexed physical NTFS paths where `self.cargo_home` is
    /// already canonicalized at startup.
    #[must_use]
    pub fn cache_kind_lexical(&self, path: &Path) -> Option<CargoCacheKind> {
        for root in [&self.cargo_home, &self.configured_cargo_home] {
            if !is_same_or_descendant(path, root) {
                continue;
            }
            return Some(if is_same_or_descendant(path, &root.join("registry/src")) {
                CargoCacheKind::RegistrySource
            } else if is_same_or_descendant(path, &root.join("git/checkouts")) {
                CargoCacheKind::GitCheckout
            } else {
                CargoCacheKind::OtherCargoHomeLocation
            });
        }
        None
    }

    #[must_use]
    pub fn accepts(&self, path: &Path) -> bool {
        self.include_cargo_cache || self.cache_kind(path).is_none()
    }

    #[must_use]
    pub fn accepts_indexed_path(&self, path: &Path) -> bool {
        self.include_cargo_cache || self.cache_kind_lexical(path).is_none()
    }
}

/// Separator-bounded comparison, case-insensitive on Windows; not an access-control check.
#[must_use]
pub fn is_same_or_descendant(path: &Path, root: &Path) -> bool {
    let path = normalized_metadata_path(path);
    let root = normalized_metadata_path(root);
    path == root
        || path
            .strip_prefix(&root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// A comparison key for path associations only; does not establish filesystem identity or permissions.
#[must_use]
pub fn normalized_metadata_path(path: &Path) -> String {
    let value = path.to_string_lossy().replace('\\', "/");
    let value = value.trim_end_matches('/');
    if cfg!(windows) {
        let value = value.to_lowercase();
        if let Some(rest) = value.strip_prefix("//?/unc/") {
            format!("//{rest}")
        } else {
            value.strip_prefix("//?/").unwrap_or(&value).to_owned()
        }
    } else {
        value.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_cargo_home_by_default_without_excluding_siblings() {
        let root = std::env::current_dir()
            .expect("cwd")
            .join("fixture-cargo-home");
        let mut selection = SourceSelection {
            cargo_home: root.clone(),
            configured_cargo_home: root.clone(),
            include_cargo_cache: false,
        };
        let crate_path = root.join("registry/src/index/crate/Cargo.toml");
        assert!(!selection.accepts(&crate_path));
        assert_eq!(
            selection.cache_kind(&crate_path),
            Some(CargoCacheKind::RegistrySource)
        );
        assert_eq!(
            selection.cache_kind(&root.join("git/checkouts/repo/.git")),
            Some(CargoCacheKind::GitCheckout)
        );
        assert!(
            selection.accepts(
                &root
                    .with_file_name("fixture-cargo-home-other")
                    .join("Cargo.toml")
            )
        );
        selection.include_cargo_cache = true;
        assert!(selection.accepts(&crate_path));
    }

    #[test]
    fn configured_ancestry_remains_excluded_when_resolved_home_differs() {
        let root = std::env::current_dir().expect("cwd");
        let selection = SourceSelection {
            cargo_home: root.join("fixture-resolved-home"),
            configured_cargo_home: root.join("fixture-configured-alias"),
            include_cargo_cache: false,
        };
        assert!(
            !selection.accepts(
                &selection
                    .configured_cargo_home
                    .join("registry/src/crate/Cargo.toml")
            )
        );
    }

    #[cfg(windows)]
    #[test]
    fn compares_verbatim_and_plain_windows_paths() {
        assert!(is_same_or_descendant(
            Path::new(r"\\?\C:\Repos\Project\crate"),
            Path::new(r"C:\repos\project")
        ));
        assert!(is_same_or_descendant(
            Path::new(r"\\?\UNC\server\share\repo"),
            Path::new(r"\\server\share")
        ));
        assert!(!is_same_or_descendant(
            Path::new(r"C:\Repos\ProjectOther"),
            Path::new(r"C:\Repos\Project")
        ));
    }
}
