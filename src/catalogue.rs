use crate::discovery::DiscoveredProject;
use crate::discovery::DiscoveredProjectRecord;
use crate::discovery::DiscoveryConfig;
use crate::source_selection::CargoCacheKind;
use crate::source_selection::SourceSelection;
use crate::source_selection::normalized_metadata_path;
use facet::Facet;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::SystemTime;

/// Marker evidence is retained only by the opt-in versioned catalogue.
#[derive(Facet, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MarkerEvidence {
    pub kind: MarkerKind,
    pub path: String,
}

#[derive(Facet, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
#[facet(rename_all = "snake_case")]
pub enum MarkerKind {
    GitDirectory,
    GitFile,
    CargoManifest,
}

/// Paths reported by an opened Git repository, rather than inferred from a URL.
#[derive(Facet, Debug, Clone, PartialEq, Eq)]
pub struct GitTopology {
    pub worktree_root: Option<String>,
    pub git_dir: String,
    pub common_dir: String,
    pub linked_worktree: bool,
    pub bare: bool,
}

#[derive(Facet, Debug)]
pub struct Catalogue {
    pub version: u32,
    pub generated_at: String,
    pub provenance: CatalogueProvenance,
    pub coverage: CatalogueCoverage,
    pub projects: Vec<CatalogueEntry>,
}

#[derive(Facet, Debug)]
pub struct CatalogueProvenance {
    pub executable_version: String,
    pub executable_revision: String,
    pub executable_build_unix_ms: String,
    pub cargo_home: String,
    pub include_cargo_cache: bool,
    pub author_min_commits: usize,
    pub author_scan_budget_ms: u64,
}

#[derive(Facet, Debug)]
pub struct CatalogueCoverage {
    pub backend: String,
    pub index_freshness: String,
    pub index_completeness: String,
    pub bare_repository_discovery: String,
    pub author_completeness: String,
    pub classification: String,
    pub limitations: Vec<String>,
}

#[derive(Facet, Debug)]
pub struct CatalogueEntry {
    pub project: DiscoveredProject,
    pub markers: Vec<MarkerEvidence>,
    pub source_kind: String,
    pub cache_kind: Option<CargoCacheKind>,
    pub repository_url_hints: Vec<String>,
    pub visibility: String,
    pub topology: Vec<GitTopology>,
    pub containing_checkout: Option<String>,
    pub unknowns: Vec<String>,
}

impl Catalogue {
    #[must_use]
    pub fn from_records(
        records: Vec<DiscoveredProjectRecord>,
        now: SystemTime,
        config: DiscoveryConfig,
        selection: &SourceSelection,
    ) -> Self {
        let roots = records
            .iter()
            .flat_map(|record| &record.topology)
            .filter_map(|topology| topology.worktree_root.as_deref())
            .map(|root| (normalized_metadata_path(Path::new(root)), root.to_owned()))
            .collect::<BTreeMap<_, _>>();
        let containing_roots = records
            .iter()
            .map(|record| nearest_emitted_checkout(Path::new(&record.project.path_on_disk), &roots))
            .collect::<Vec<_>>();
        let projects = records.into_iter().zip(containing_roots).map(|(record, containing_checkout)| {
            let cache_kind = selection.cache_kind(Path::new(&record.project.path_on_disk));
            let source_kind = match cache_kind {
                Some(CargoCacheKind::RegistrySource) => "cached_crate_source",
                Some(CargoCacheKind::GitCheckout) => "cached_git_checkout",
                Some(CargoCacheKind::OtherCargoHomeLocation) => "other_cargo_home_location",
                None if record.topology.iter().any(|topology| topology.worktree_root.is_some()) => "existing_checkout",
                None if !record.topology.is_empty() => "existing_git_repository",
                None if containing_checkout.is_some() => "existing_checkout_package",
                None => "existing_source_project",
            }.to_owned();
            let mut unknowns = vec!["visibility and release audience are unknown".to_owned(), "author index is bounded and may omit contributors".to_owned()];
            if record.project.is_dirty.is_none() { unknowns.push("dirty state unknown".to_owned()); }
            if record.project.is_ahead.is_none() { unknowns.push("ahead state unknown".to_owned()); }
            if record.topology.is_empty() { unknowns.push("no Git topology opened for this entry; containing-checkout links cover emitted entries only".to_owned()); }
            let markers = record.markers.clone();
            let topology = record.topology.clone();
            let repository_url_hints = record.repository_url_hints.clone();
            CatalogueEntry { project: record.into_project_at(now), markers, source_kind, cache_kind, repository_url_hints, visibility: "unknown".to_owned(), topology, containing_checkout, unknowns }
        }).collect();
        Self {
            version: 1,
            generated_at: chrono::DateTime::<chrono::Utc>::from(now).to_rfc3339(),
            provenance: CatalogueProvenance { executable_version: crate::APP_SEMVER.to_owned(), executable_revision: crate::APP_GIT_REVISION.to_owned(), executable_build_unix_ms: crate::APP_BUILD_UNIX_MS.to_owned(), cargo_home: selection.cargo_home.to_string_lossy().into_owned(), include_cargo_cache: selection.include_cargo_cache, author_min_commits: config.author_min_commits, author_scan_budget_ms: u64::try_from(config.author_scan_budget.as_millis()).unwrap_or(u64::MAX) },
            coverage: CatalogueCoverage {
                backend: "teamy_mft_published_index".to_owned(), index_freshness: "unknown".to_owned(), index_completeness: "unknown".to_owned(), bare_repository_discovery: "not_supported".to_owned(), author_completeness: "bounded_head_history_plus_manifest_metadata".to_owned(), classification: "local_report_unreviewed".to_owned(),
                limitations: vec!["Source-project entries are not independent repository counts; nested packages can share a checkout.".to_owned(), "Only indexed .git directories/files and Cargo.toml files are considered; no recursive fallback or cache refresh.".to_owned(), "Git-file targets may lie outside the worktree; opened topology is evidence, not authority to move external storage.".to_owned(), "Old unversioned JSON does not retain marker origin; origins cannot be reconstructed without new discovery.".to_owned(), "Repository hints exclude Cargo homepage/documentation links, but do not prove repository identity or visibility.".to_owned()],
            }, projects,
        }
    }
}

fn nearest_emitted_checkout(path: &Path, roots: &BTreeMap<String, String>) -> Option<String> {
    let mut key = normalized_metadata_path(path);
    loop {
        if let Some(root) = roots.get(&key) {
            return Some(root.clone());
        }
        let parent_separator = key.rfind('/')?;
        key.truncate(parent_separator);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_keeps_marker_origin_unknown_state_and_nested_package_link() {
        let root = std::env::current_dir()
            .expect("cwd")
            .join("fixture-checkout");
        let root_string = root.to_string_lossy().into_owned();
        let checkout = DiscoveredProjectRecord {
            project: DiscoveredProject {
                path_on_disk: root_string.clone(),
                ..Default::default()
            },
            markers: vec![MarkerEvidence {
                kind: MarkerKind::GitFile,
                path: root.join(".git").to_string_lossy().into_owned(),
            }],
            topology: vec![GitTopology {
                worktree_root: Some(root_string.clone()),
                git_dir: "external/worktrees/fixture".to_owned(),
                common_dir: "external".to_owned(),
                linked_worktree: true,
                bare: false,
            }],
            ..Default::default()
        };
        let package = DiscoveredProjectRecord {
            project: DiscoveredProject {
                path_on_disk: root.join("crates/pkg").to_string_lossy().into_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        let selection = SourceSelection {
            cargo_home: root.with_file_name("fixture-cargo-home"),
            configured_cargo_home: root.with_file_name("fixture-cargo-home"),
            include_cargo_cache: false,
        };
        let catalogue = Catalogue::from_records(
            vec![checkout, package],
            SystemTime::UNIX_EPOCH,
            DiscoveryConfig::default(),
            &selection,
        );
        assert_eq!(
            catalogue.projects[1].source_kind,
            "existing_checkout_package"
        );
        assert_eq!(catalogue.projects[1].containing_checkout, Some(root_string));
        let json = facet_json::to_string_pretty(&catalogue).expect("serialize catalogue");
        assert!(json.contains("\"version\": 1"));
        assert!(json.contains("git_file"));
        assert!(json.contains("dirty state unknown"));
    }
}
