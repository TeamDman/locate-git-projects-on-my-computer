use crate::catalogue::GitTopology;
use crate::catalogue::MarkerEvidence;
use crate::catalogue::MarkerKind;
use crate::source_selection::SourceSelection;
use eyre::Context;
use facet::Facet;
use gix::Repository;
use gix::bstr::ByteSlice;
use gix::traverse::commit::simple::CommitTimeOrder;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use teamy_cancellation::CancellationScope;
use teamy_cancellation::CancellationToken;
use teamy_mft::query::QueryNeedle;
use teamy_mft::query::QueryPlan;
use teamy_mft::query::QueryRule;
use teamy_mft::query::QueryRuntime;
use tokio::task::JoinHandle;
use tokio::task::JoinSet;
use tracing::debug;
use tracing::info_span;
use tracing::warn;

const DEFAULT_ENRICHMENT_MAX_IN_FLIGHT: usize = 64;
const DEFAULT_AUTHOR_MIN_COMMITS: usize = 1;
const DEFAULT_AUTHOR_SCAN_CHUNK_SIZE: usize = 64;
const DEFAULT_AUTHOR_SCAN_BUDGET: Duration = Duration::ZERO;

#[cfg(feature = "tracy")]
macro_rules! tracy_scope {
    ($name:literal, $body:expr) => {
        tracing::debug_span!($name).in_scope(|| $body)
    };
}

#[cfg(not(feature = "tracy"))]
macro_rules! tracy_scope {
    ($name:literal, $body:expr) => {
        $body
    };
}

fn default_enrichment_max_in_flight() -> usize {
    DEFAULT_ENRICHMENT_MAX_IN_FLIGHT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryConfig {
    pub max_in_flight: Option<usize>,
    pub author_min_commits: usize,
    pub author_scan_budget: Duration,
    pub author_scan_chunk_size: usize,
    pub activity_cutoff: Option<SystemTime>,
    pub repo_state: RepoStateRequirements,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            max_in_flight: Some(default_enrichment_max_in_flight()),
            author_min_commits: DEFAULT_AUTHOR_MIN_COMMITS,
            author_scan_budget: DEFAULT_AUTHOR_SCAN_BUDGET,
            author_scan_chunk_size: DEFAULT_AUTHOR_SCAN_CHUNK_SIZE,
            activity_cutoff: None,
            repo_state: RepoStateRequirements::default(),
        }
    }
}

impl DiscoveryConfig {
    #[must_use]
    pub fn with_overrides(
        max_in_flight: Option<usize>,
        author_min_commits: Option<usize>,
        author_scan_budget_ms: Option<u64>,
        author_scan_chunk_size: Option<usize>,
        activity_cutoff: Option<SystemTime>,
        repo_state: RepoStateRequirements,
    ) -> Self {
        let defaults = Self::default();
        Self {
            max_in_flight: max_in_flight.or(defaults.max_in_flight),
            author_min_commits: author_min_commits.unwrap_or(DEFAULT_AUTHOR_MIN_COMMITS),
            author_scan_budget: author_scan_budget_ms
                .map_or(DEFAULT_AUTHOR_SCAN_BUDGET, Duration::from_millis),
            author_scan_chunk_size: author_scan_chunk_size
                .unwrap_or(DEFAULT_AUTHOR_SCAN_CHUNK_SIZE),
            activity_cutoff,
            repo_state,
        }
        .sanitized()
    }

    #[must_use]
    fn sanitized(self) -> Self {
        Self {
            max_in_flight: self.max_in_flight.filter(|value| *value > 0),
            author_min_commits: self.author_min_commits,
            author_scan_budget: self.author_scan_budget,
            author_scan_chunk_size: self.author_scan_chunk_size.max(1),
            activity_cutoff: self.activity_cutoff,
            repo_state: self.repo_state,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RepoStateRequirements {
    pub dirty: bool,
    pub ahead: bool,
    pub upstream: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectMetadataFilter {
    pub names: Vec<String>,
    pub authors: Vec<String>,
    pub urls: Vec<String>,
}

impl ProjectMetadataFilter {
    #[must_use]
    pub fn new(names: Vec<String>, authors: Vec<String>, urls: Vec<String>) -> Self {
        Self {
            names,
            authors,
            urls,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.authors.is_empty() && self.urls.is_empty()
    }

    #[must_use]
    pub fn matches_record(&self, record: &DiscoveredProjectRecord) -> bool {
        self.matches_values(
            record.project.names.iter(),
            record.project.authors.iter(),
            record.project.outlinks.iter(),
        )
    }

    fn matches_partial(&self, partial: &PartialProject) -> bool {
        self.matches_values(
            partial.names.iter(),
            partial.authors.iter(),
            partial.outlinks.iter(),
        )
    }

    fn matches_values<'a>(
        &self,
        names: impl IntoIterator<Item = &'a String>,
        authors: impl IntoIterator<Item = &'a String>,
        urls: impl IntoIterator<Item = &'a String>,
    ) -> bool {
        if self.is_empty() {
            return true;
        }

        contains_any_name(names, &self.names)
            || contains_any_case_insensitive_substring(authors, &self.authors)
            || contains_any(urls, &self.urls)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "This is a direct model of independent CLI repo-state filter flags."
)]
pub struct RepoStateFilter {
    pub dirty: bool,
    pub ahead: bool,
    pub ahead_or_dirty: bool,
    pub no_upstream: bool,
}

impl RepoStateFilter {
    #[must_use]
    pub const fn requirements(self) -> RepoStateRequirements {
        RepoStateRequirements {
            dirty: self.dirty || self.ahead_or_dirty,
            ahead: self.ahead || self.ahead_or_dirty,
            upstream: self.no_upstream,
        }
    }

    #[must_use]
    pub fn matches_record(self, record: &DiscoveredProjectRecord) -> bool {
        self.matches_values(
            record.project.is_dirty,
            record.project.is_ahead,
            record.has_upstream,
        )
    }

    fn matches_partial(self, partial: &PartialProject) -> bool {
        self.matches_values(partial.is_dirty, partial.is_ahead, partial.has_upstream)
    }

    fn matches_values(
        self,
        is_dirty: Option<bool>,
        is_ahead: Option<bool>,
        has_upstream: Option<bool>,
    ) -> bool {
        matches_required_bool(self.dirty, is_dirty)
            && matches_required_bool(self.ahead, is_ahead)
            && matches_ahead_or_dirty(self.ahead_or_dirty, is_ahead, is_dirty)
            && matches_required_bool(self.no_upstream, has_upstream.map(|value| !value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoveryQuery {
    pub metadata: ProjectMetadataFilter,
    pub repo_state: RepoStateFilter,
    pub include_cargo_cache: bool,
    pub cargo_home: Option<PathBuf>,
}

impl DiscoveryQuery {
    #[must_use]
    pub fn new(metadata: ProjectMetadataFilter, repo_state: RepoStateFilter) -> Self {
        Self {
            metadata,
            repo_state,
            include_cargo_cache: false,
            cargo_home: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoveredProjectRecord {
    pub project: DiscoveredProject,
    pub newest_branch_activity_at: Option<SystemTime>,
    pub has_upstream: Option<bool>,
    pub markers: Vec<MarkerEvidence>,
    pub topology: Vec<GitTopology>,
    pub repository_url_hints: Vec<String>,
}

impl DiscoveredProjectRecord {
    #[must_use]
    pub fn into_project(self) -> DiscoveredProject {
        self.into_project_at(SystemTime::now())
    }

    #[must_use]
    pub fn into_project_at(self, now: SystemTime) -> DiscoveredProject {
        let Self {
            mut project,
            newest_branch_activity_at,
            ..
        } = self;
        let (last_activity_on, last_activity_ago) =
            activity_output_fields(newest_branch_activity_at, now);
        project.last_activity_on = last_activity_on;
        project.last_activity_ago = last_activity_ago;
        project
    }
}

/// A single source project found on disk.
#[derive(Facet, Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoveredProject {
    /// The on-disk path for this specific discovered project entry.
    pub path_on_disk: String,
    /// Project names gathered from directory names or package metadata.
    pub names: Vec<String>,
    /// Source repository or file URIs associated with this entry.
    pub outlinks: Vec<String>,
    /// Authors gathered from repository history or package metadata.
    pub authors: Vec<String>,
    /// The newest discovered branch activity as an RFC 3339 timestamp.
    pub last_activity_on: Option<String>,
    /// The newest discovered branch activity relative to when the command ran.
    pub last_activity_ago: Option<String>,
    /// Whether tracked changes, staged changes, or untracked non-ignored files were found.
    pub is_dirty: Option<bool>,
    /// Explanation for why `is_dirty` is true, or `null` if clean or unknown.
    pub dirty_reason: Option<String>,
    /// Whether any local commit is not reachable from any remote ref.
    pub is_ahead: Option<bool>,
    /// Explanation for why `is_ahead` is true, or `null` if not ahead or unknown.
    pub ahead_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CargoManifest {
    package: Option<CargoPackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CargoPackage {
    name: Option<String>,
    repository: Option<CargoStringField>,
    homepage: Option<CargoStringField>,
    documentation: Option<CargoStringField>,
    authors: Option<CargoStringListField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceField {
    workspace: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CargoStringField {
    Value(String),
    Workspace(WorkspaceField),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CargoStringListField {
    Value(Vec<String>),
    Workspace(WorkspaceField),
}

#[derive(Debug, Clone)]
enum DiscoverySeed {
    GitMarker(PathBuf),
    CargoToml(PathBuf),
}

#[derive(Debug, Clone, Copy)]
enum DiscoveryMarker {
    GitDir,
    CargoToml,
}

impl DiscoveryMarker {
    const fn terminal_segment(self) -> &'static str {
        match self {
            Self::GitDir => ".git",
            Self::CargoToml => "Cargo.toml",
        }
    }

    fn query_plan(self) -> QueryPlan {
        QueryPlan::single_rule(QueryRule::EqualsCaseInsensitive(QueryNeedle::new(
            self.terminal_segment(),
        )))
    }
}

#[derive(Debug, Clone, Default)]
struct PartialProject {
    path_on_disk: String,
    git_dirs: BTreeSet<PathBuf>,
    markers: BTreeSet<MarkerEvidence>,
    topology: BTreeMap<String, GitTopology>,
    repository_url_hints: BTreeSet<String>,
    names: BTreeSet<String>,
    outlinks: BTreeSet<String>,
    authors: BTreeSet<String>,
    newest_branch_activity_at: Option<SystemTime>,
    is_dirty: Option<bool>,
    dirty_reason: Option<String>,
    is_ahead: Option<bool>,
    ahead_reason: Option<String>,
    has_upstream: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepoStateDetailMode {
    Skip,
    Boolean,
    Reason,
}

impl RepoStateDetailMode {
    const fn enabled(self) -> bool {
        !matches!(self, Self::Skip)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GitDetailRequirements {
    activity: bool,
    dirty: RepoStateDetailMode,
    ahead: RepoStateDetailMode,
    upstream: bool,
    authors: bool,
}

impl GitDetailRequirements {
    const fn for_filter(config: DiscoveryConfig, repo_state_detail: RepoStateDetailMode) -> Self {
        Self {
            activity: config.activity_cutoff.is_some(),
            dirty: if config.repo_state.dirty {
                repo_state_detail
            } else {
                RepoStateDetailMode::Skip
            },
            ahead: if config.repo_state.ahead {
                repo_state_detail
            } else {
                RepoStateDetailMode::Skip
            },
            upstream: config.repo_state.upstream,
            authors: false,
        }
    }

    const fn for_output(config: DiscoveryConfig, already_collected: Self) -> Self {
        Self {
            activity: config.activity_cutoff.is_none() && !already_collected.activity,
            dirty: if config.repo_state.dirty
                && !matches!(already_collected.dirty, RepoStateDetailMode::Reason)
            {
                RepoStateDetailMode::Reason
            } else {
                RepoStateDetailMode::Skip
            },
            ahead: if config.repo_state.ahead
                && !matches!(already_collected.ahead, RepoStateDetailMode::Reason)
            {
                RepoStateDetailMode::Reason
            } else {
                RepoStateDetailMode::Skip
            },
            upstream: false,
            authors: !already_collected.authors,
        }
    }

    const fn is_empty(self) -> bool {
        !self.activity
            && !self.dirty.enabled()
            && !self.ahead.enabled()
            && !self.upstream
            && !self.authors
    }

    const fn none() -> Self {
        Self {
            activity: false,
            dirty: RepoStateDetailMode::Skip,
            ahead: RepoStateDetailMode::Skip,
            upstream: false,
            authors: false,
        }
    }
}

/// Discover source projects on disk.
///
/// The implementation uses Teamy MFT's indexed query API to discover `.git`
/// directories and `Cargo.toml` files, then enriches each discovered project
/// path with best-effort metadata from git history and Cargo package metadata.
///
/// # Errors
///
/// This function will return an error if the indexed discovery query fails,
/// such as when Teamy MFT has no configured sync directory or no readable index
/// data is available.
pub async fn discover_projects() -> eyre::Result<Vec<DiscoveredProject>> {
    let cancellation_token = CancellationToken::new();
    let now = SystemTime::now();
    let records = cancellation_token
        .cancellable_scope(|cancellation| async move {
            discover_project_records_with_query(
                DiscoveryConfig::default(),
                DiscoveryQuery::default(),
                &cancellation,
            )
            .await
        })
        .await?;
    Ok(records
        .into_iter()
        .map(|record| record.into_project_at(now))
        .collect())
}

/// Discover source project records on disk with an explicit discovery configuration.
///
/// # Errors
///
/// This function will return an error if candidate discovery or metadata enrichment fails.
pub async fn discover_project_records_with_config(
    config: DiscoveryConfig,
    cancellation_token: CancellationToken,
) -> eyre::Result<Vec<DiscoveredProjectRecord>> {
    cancellation_token
        .cancellable_scope(|cancellation| async move {
            discover_project_records_with_query(config, DiscoveryQuery::default(), &cancellation)
                .await
        })
        .await
}

/// Discover source project records on disk using query-aware enrichment.
///
/// Metadata filters are applied before expensive git repository state checks so
/// state-only work is done for the smallest known candidate set. Matching
/// projects are forwarded to the sink as soon as their enrichment completes.
///
/// # Errors
///
/// This function will return an error if candidate discovery or metadata enrichment fails.
pub async fn discover_project_records_with_query(
    config: DiscoveryConfig,
    query: DiscoveryQuery,
    cancellation: &CancellationScope,
) -> eyre::Result<Vec<DiscoveredProjectRecord>> {
    let mut records = Vec::new();
    discover_project_records_with_query_and_sink(config, query, cancellation, true, |record| {
        records.push(record);
        Ok(())
    })
    .await?;
    records.sort_by(|left, right| {
        project_key(&left.project.path_on_disk).cmp(&project_key(&right.project.path_on_disk))
    });
    Ok(records)
}

/// Discover source project records and forward each final record to a sink.
///
/// `collect_output_details` controls whether fields that are only needed for
/// complete records (branch activity for display, deferred git authors) are
/// gathered. Interactive path streaming can pass `false` to publish matches
/// without waiting for output-only work.
///
/// # Errors
///
/// This function will return an error if candidate discovery, metadata
/// enrichment, or the sink fails.
pub async fn discover_project_records_with_query_and_sink(
    config: DiscoveryConfig,
    query: DiscoveryQuery,
    cancellation: &CancellationScope,
    collect_output_details: bool,
    mut sink: impl FnMut(DiscoveredProjectRecord) -> eyre::Result<()>,
) -> eyre::Result<()> {
    let mut config = config.sanitized();
    let query_requirements = query.repo_state.requirements();
    config.repo_state.dirty |= query_requirements.dirty;
    config.repo_state.ahead |= query_requirements.ahead;
    config.repo_state.upstream |= query_requirements.upstream;
    let author_scan_budget_ms =
        u64::try_from(config.author_scan_budget.as_millis()).unwrap_or(u64::MAX);
    let _span = info_span!(
        "discover_projects",
        max_in_flight = config.max_in_flight.unwrap_or(0),
        author_min_commits = config.author_min_commits,
        author_scan_budget_ms,
        author_scan_chunk_size = config.author_scan_chunk_size,
        activity_filter = config.activity_cutoff.is_some(),
        metadata_filter = !query.metadata.is_empty(),
        dirty_state = config.repo_state.dirty,
        ahead_state = config.repo_state.ahead,
        upstream_state = config.repo_state.upstream,
    )
    .entered();
    cancellation.bail_if_cancelled()?;

    let source_selection =
        SourceSelection::resolve(query.cargo_home.as_deref(), query.include_cargo_cache)?;
    let seeds = {
        let _span = info_span!("discover_candidate_paths").entered();
        discover_candidate_paths(cancellation, &source_selection).await?
    };
    cancellation.bail_if_cancelled()?;

    let filter_detail_mode = if query.metadata.is_empty() {
        RepoStateDetailMode::Boolean
    } else {
        RepoStateDetailMode::Reason
    };
    let filter_requirements = GitDetailRequirements::for_filter(config, filter_detail_mode);
    let output_requirements = if collect_output_details {
        GitDetailRequirements::for_output(config, filter_requirements)
    } else {
        GitDetailRequirements::none()
    };

    let mut emit = |partial: PartialProject| -> eyre::Result<()> {
        let record = partials_to_records(vec![partial])
            .pop()
            .ok_or_else(|| eyre::eyre!("partial project did not produce a record"))?;
        sink(record)
    };

    let is_name_only_filter = !query.metadata.names.is_empty()
        && query.metadata.authors.is_empty()
        && query.metadata.urls.is_empty();

    if is_name_only_filter {
        let (path_matched, unmatched_cargo_groups) =
            split_seeds_for_name_filter(seeds, &query.metadata.names);
        process_seed_wave(
            path_matched,
            config,
            filter_requirements,
            output_requirements,
            &query,
            cancellation,
            &mut emit,
        )
        .await?;
        cancellation.bail_if_cancelled()?;
        process_unmatched_cargo_name_groups(
            unmatched_cargo_groups,
            config,
            filter_requirements,
            output_requirements,
            &query,
            cancellation,
            &mut emit,
        )
        .await?;
        return Ok(());
    }

    process_seed_wave(
        seeds,
        config,
        filter_requirements,
        output_requirements,
        &query,
        cancellation,
        &mut emit,
    )
    .await
}

async fn process_seed_wave(
    seeds: Vec<DiscoverySeed>,
    config: DiscoveryConfig,
    filter_requirements: GitDetailRequirements,
    output_requirements: GitDetailRequirements,
    query: &DiscoveryQuery,
    cancellation: &CancellationScope,
    emit: &mut impl FnMut(PartialProject) -> eyre::Result<()>,
) -> eyre::Result<()> {
    if seeds.is_empty() {
        return Ok(());
    }

    if filter_requirements.is_empty() && output_requirements.is_empty() {
        return collect_metadata_partials_with_sink(
            seeds,
            config,
            !query.metadata.authors.is_empty(),
            query,
            cancellation,
            emit,
        )
        .await;
    }

    let mut ready = Vec::new();
    collect_metadata_partials_with_sink(
        seeds,
        config,
        !query.metadata.authors.is_empty(),
        query,
        cancellation,
        &mut |partial| {
            ready.push(partial);
            Ok(())
        },
    )
    .await?;
    cancellation.bail_if_cancelled()?;

    if filter_requirements.is_empty() {
        return run_git_detail_phase(ready, config, output_requirements, cancellation, emit).await;
    }

    let mut survivors = Vec::new();
    run_git_detail_phase(
        ready,
        config,
        filter_requirements,
        cancellation,
        |partial| {
            if partial_matches_activity_cutoff(&partial, config.activity_cutoff)
                && query.repo_state.matches_partial(&partial)
            {
                survivors.push(partial);
            }
            Ok(())
        },
    )
    .await?;
    cancellation.bail_if_cancelled()?;

    if output_requirements.is_empty() {
        for partial in survivors {
            emit(partial)?;
        }
    } else {
        run_git_detail_phase(survivors, config, output_requirements, cancellation, emit).await?;
    }
    Ok(())
}

// cli[discovery.parallel-candidate-queries]
// cli[discovery.parallel-enrichment]
// cli[discovery.best-effort-enrichment]
// tool[profiling.discovery-phases-spanned]
// tool[profiling.discovery-bounded-fields]
/// Discover source projects on disk with an explicit discovery configuration.
///
/// # Errors
///
/// This function will return an error if candidate discovery or metadata enrichment fails.
pub async fn discover_projects_with_config(
    config: DiscoveryConfig,
    cancellation_token: CancellationToken,
) -> eyre::Result<Vec<DiscoveredProject>> {
    let now = SystemTime::now();
    Ok(
        discover_project_records_with_config(config, cancellation_token)
            .await?
            .into_iter()
            .map(|record| record.into_project_at(now))
            .collect(),
    )
}

async fn join_next_task<T: Send + 'static>(
    join_set: &mut JoinSet<T>,
    cancellation: &CancellationScope,
) -> eyre::Result<T> {
    let next = tokio::select! {
        next = join_set.join_next() => next,
        () = cancellation.cancelled() => {
            join_set.abort_all();
            cancellation.bail_if_cancelled()?;
            return Err(eyre::eyre!(
                "cancellation wait completed without a cancellation request"
            ));
        }
    };
    next.ok_or_else(|| eyre::eyre!("enrichment task set unexpectedly empty"))?
        .wrap_err("discovery enrichment task failed")
}

fn merge_partial_group(partials: Vec<PartialProject>) -> PartialProject {
    merge_partial_projects(partials)
        .into_iter()
        .next()
        .expect("a project group always contains at least one partial")
}

fn seed_project_dir(seed: &DiscoverySeed) -> &Path {
    let path = match seed {
        DiscoverySeed::GitMarker(path) | DiscoverySeed::CargoToml(path) => path,
    };
    path.parent().unwrap_or(path)
}

fn seed_project_key(seed: &DiscoverySeed) -> String {
    project_key(&path_to_output_string(seed_project_dir(seed)))
}

/// Split seeds purely in memory for a name-only metadata filter.
///
/// Direct directory-name matches are returned in Wave 1 with zero disk I/O so
/// interactive streaming emits them immediately. Remaining directories with a
/// `Cargo.toml` are grouped for parallel, cancellable package-name scanning in
/// Wave 2; unrelated Git-only directories are dropped immediately.
fn split_seeds_for_name_filter(
    seeds: Vec<DiscoverySeed>,
    names: &[String],
) -> (Vec<DiscoverySeed>, Vec<(PathBuf, Vec<DiscoverySeed>)>) {
    let mut path_matched = Vec::new();
    let mut unmatched_by_dir = BTreeMap::<PathBuf, Vec<DiscoverySeed>>::new();
    let mut cargo_by_dir = BTreeMap::<PathBuf, PathBuf>::new();

    for seed in seeds {
        let project_dir = seed_project_dir(&seed).to_path_buf();
        let dir_name_matches = project_dir
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name_matches_any_filter(name, names));
        if dir_name_matches {
            path_matched.push(seed);
            continue;
        }
        if let DiscoverySeed::CargoToml(path) = &seed {
            cargo_by_dir.insert(project_dir.clone(), path.clone());
        }
        unmatched_by_dir.entry(project_dir).or_default().push(seed);
    }

    let unmatched_cargo_groups = cargo_by_dir
        .into_iter()
        .filter_map(|(dir, cargo_toml)| {
            unmatched_by_dir
                .remove(&dir)
                .map(|group_seeds| (cargo_toml, group_seeds))
        })
        .collect();

    (path_matched, unmatched_cargo_groups)
}

async fn process_unmatched_cargo_name_groups(
    groups: Vec<(PathBuf, Vec<DiscoverySeed>)>,
    config: DiscoveryConfig,
    filter_requirements: GitDetailRequirements,
    output_requirements: GitDetailRequirements,
    query: &DiscoveryQuery,
    cancellation: &CancellationScope,
    emit: &mut impl FnMut(PartialProject) -> eyre::Result<()>,
) -> eyre::Result<()> {
    const CARGO_NAME_SCAN_BATCH_SIZE: usize = 64;
    if groups.is_empty() {
        return Ok(());
    }

    let mut join_set = JoinSet::new();
    let names = query.metadata.names.clone();
    let max_in_flight = config
        .max_in_flight
        .unwrap_or(DEFAULT_ENRICHMENT_MAX_IN_FLIGHT);
    let mut iter = groups.into_iter();
    let mut next_batch = || -> Vec<(PathBuf, Vec<DiscoverySeed>)> {
        iter.by_ref().take(CARGO_NAME_SCAN_BATCH_SIZE).collect()
    };

    loop {
        cancellation.bail_if_cancelled()?;
        while join_set.len() < max_in_flight {
            let batch = next_batch();
            if batch.is_empty() {
                break;
            }
            let names = names.clone();
            let cancellation = cancellation.clone();
            join_set.spawn_blocking(move || -> eyre::Result<Vec<DiscoverySeed>> {
                let mut matched = Vec::new();
                for (cargo_toml, group_seeds) in batch {
                    cancellation.bail_if_cancelled()?;
                    if cargo_toml_package_name_matches_fast(&cargo_toml, &names) {
                        matched.extend(group_seeds);
                    }
                }
                Ok(matched)
            });
        }

        if join_set.is_empty() {
            break;
        }

        let matched_seeds = join_next_task(&mut join_set, cancellation).await??;
        if !matched_seeds.is_empty() {
            process_seed_wave(
                matched_seeds,
                config,
                filter_requirements,
                output_requirements,
                query,
                cancellation,
                emit,
            )
            .await?;
        }
    }

    Ok(())
}

#[cfg(test)]
fn prioritize_seeds_for_metadata_filter(
    seeds: Vec<DiscoverySeed>,
    metadata: &ProjectMetadataFilter,
) -> Vec<DiscoverySeed> {
    if metadata.names.is_empty() || !metadata.authors.is_empty() || !metadata.urls.is_empty() {
        return seeds;
    }

    let (mut path_matched, unmatched_cargo_groups) =
        split_seeds_for_name_filter(seeds, &metadata.names);
    for (cargo_toml, group_seeds) in unmatched_cargo_groups {
        if cargo_toml_package_name_matches_fast(&cargo_toml, &metadata.names) {
            path_matched.extend(group_seeds);
        }
    }
    path_matched
}

fn cargo_toml_package_name_matches_fast(cargo_toml: &Path, names: &[String]) -> bool {
    let Ok(contents) = std::fs::read_to_string(cargo_toml) else {
        return false;
    };
    if !names
        .iter()
        .any(|needle| contains_ascii_case_insensitive(&contents, needle))
    {
        return false;
    }
    parse_cargo_package_name(&contents)
        .as_deref()
        .is_some_and(|name| name_matches_any_filter(name, names))
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim();
    if needle.is_empty() {
        return false;
    }
    if needle.is_ascii() {
        let needle_bytes = needle.as_bytes();
        haystack
            .as_bytes()
            .windows(needle_bytes.len())
            .any(|window| window.eq_ignore_ascii_case(needle_bytes))
    } else {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    }
}

async fn collect_metadata_partials_with_sink(
    seeds: Vec<DiscoverySeed>,
    config: DiscoveryConfig,
    collect_authors: bool,
    query: &DiscoveryQuery,
    cancellation: &CancellationScope,
    on_ready: &mut impl FnMut(PartialProject) -> eyre::Result<()>,
) -> eyre::Result<()> {
    let mut pending = BTreeMap::<String, usize>::new();
    for seed in &seeds {
        *pending.entry(seed_project_key(seed)).or_default() += 1;
    }
    let mut grouped = BTreeMap::<String, Vec<PartialProject>>::new();
    let mut join_set = JoinSet::new();

    {
        let _span = info_span!(
            "dispatch_enrichment_tasks",
            seeds = seeds.len(),
            max_in_flight = config.max_in_flight.unwrap_or(0),
        )
        .entered();

        for seed in seeds {
            cancellation.bail_if_cancelled()?;
            while config
                .max_in_flight
                .is_some_and(|max_in_flight| join_set.len() >= max_in_flight)
            {
                drain_metadata_task(
                    &mut join_set,
                    &mut pending,
                    &mut grouped,
                    on_ready,
                    query,
                    cancellation,
                )
                .await?;
            }

            let key = seed_project_key(&seed);
            let cancellation = cancellation.clone();
            join_set.spawn_blocking(move || {
                let result = enrich_seed(seed, config, collect_authors, &cancellation);
                (key, result)
            });
        }
    }

    {
        let _span = info_span!("collect_enrichment_results").entered();
        while !join_set.is_empty() {
            drain_metadata_task(
                &mut join_set,
                &mut pending,
                &mut grouped,
                on_ready,
                query,
                cancellation,
            )
            .await?;
        }
    }

    Ok(())
}

async fn drain_metadata_task(
    join_set: &mut JoinSet<(String, eyre::Result<Option<PartialProject>>)>,
    pending: &mut BTreeMap<String, usize>,
    grouped: &mut BTreeMap<String, Vec<PartialProject>>,
    on_ready: &mut impl FnMut(PartialProject) -> eyre::Result<()>,
    query: &DiscoveryQuery,
    cancellation: &CancellationScope,
) -> eyre::Result<()> {
    let (key, result) = join_next_task(join_set, cancellation).await?;
    if let Some(partial) = result? {
        grouped.entry(key.clone()).or_default().push(partial);
    }
    let remaining = pending
        .get_mut(&key)
        .ok_or_else(|| eyre::eyre!("missing pending seed count for project {key}"))?;
    *remaining = remaining.saturating_sub(1);
    if *remaining == 0 {
        pending.remove(&key);
        let partials = grouped.remove(&key).unwrap_or_default();
        if !partials.is_empty() {
            let merged = merge_partial_group(partials);
            if query.metadata.matches_partial(&merged) {
                on_ready(merged)?;
            }
        }
    }
    Ok(())
}

async fn run_git_detail_phase(
    candidates: Vec<PartialProject>,
    config: DiscoveryConfig,
    requirements: GitDetailRequirements,
    cancellation: &CancellationScope,
    mut on_complete: impl FnMut(PartialProject) -> eyre::Result<()>,
) -> eyre::Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    if requirements.is_empty() {
        for partial in candidates {
            on_complete(partial)?;
        }
        return Ok(());
    }

    let mut candidates = candidates
        .into_iter()
        .map(|partial| (project_key(&partial.path_on_disk), partial))
        .collect::<BTreeMap<_, _>>();
    let mut pending = BTreeMap::<String, usize>::new();
    let mut join_set = JoinSet::new();

    {
        let _span = info_span!(
            "dispatch_git_detail_tasks",
            git_dirs = candidates
                .values()
                .map(|partial| partial.git_dirs.len())
                .sum::<usize>(),
            max_in_flight = config.max_in_flight.unwrap_or(0),
            activity = requirements.activity,
            dirty = requirements.dirty.enabled(),
            ahead = requirements.ahead.enabled(),
            upstream = requirements.upstream,
            authors = requirements.authors,
        )
        .entered();

        let keys = candidates.keys().cloned().collect::<Vec<_>>();
        for key in keys {
            let has_no_git_dirs = candidates
                .get(&key)
                .is_some_and(|partial| partial.git_dirs.is_empty());
            if has_no_git_dirs {
                if let Some(partial) = candidates.remove(&key) {
                    on_complete(partial)?;
                }
                continue;
            }
            let git_dirs = candidates.get(&key).map_or_else(Vec::new, |partial| {
                partial.git_dirs.iter().cloned().collect::<Vec<_>>()
            });
            for git_dir in git_dirs {
                *pending.entry(key.clone()).or_default() += 1;
                cancellation.bail_if_cancelled()?;
                while config
                    .max_in_flight
                    .is_some_and(|max_in_flight| join_set.len() >= max_in_flight)
                {
                    drain_detail_task(
                        &mut join_set,
                        &mut candidates,
                        &mut pending,
                        &mut on_complete,
                        cancellation,
                    )
                    .await?;
                }

                let key = key.clone();
                let cancellation = cancellation.clone();
                join_set.spawn_blocking(move || {
                    let result =
                        enrich_git_detail_seed(&git_dir, config, requirements, &cancellation);
                    (key, result)
                });
            }
        }
    }

    {
        let _span = info_span!("collect_git_detail_results").entered();
        while !join_set.is_empty() {
            drain_detail_task(
                &mut join_set,
                &mut candidates,
                &mut pending,
                &mut on_complete,
                cancellation,
            )
            .await?;
        }
    }

    Ok(())
}

async fn drain_detail_task(
    join_set: &mut JoinSet<(String, eyre::Result<PartialProject>)>,
    candidates: &mut BTreeMap<String, PartialProject>,
    pending: &mut BTreeMap<String, usize>,
    on_complete: &mut impl FnMut(PartialProject) -> eyre::Result<()>,
    cancellation: &CancellationScope,
) -> eyre::Result<()> {
    let (key, result) = join_next_task(join_set, cancellation).await?;
    let detail = result?;
    let candidate = candidates
        .remove(&key)
        .ok_or_else(|| eyre::eyre!("missing candidate project for git detail result"))?;
    let merged = merge_partial_group(vec![candidate, detail]);
    let remaining = pending
        .get_mut(&key)
        .ok_or_else(|| eyre::eyre!("missing pending git detail count for project {key}"))?;
    *remaining = remaining.saturating_sub(1);
    if *remaining == 0 {
        pending.remove(&key);
        on_complete(merged)?;
    } else {
        candidates.insert(key, merged);
    }
    Ok(())
}

fn partial_matches_activity_cutoff(
    partial: &PartialProject,
    activity_cutoff: Option<SystemTime>,
) -> bool {
    let Some(cutoff) = activity_cutoff else {
        return true;
    };
    partial
        .newest_branch_activity_at
        .is_some_and(|activity| activity >= cutoff)
}

// cli[discovery.query-pattern.git]
// cli[discovery.query-pattern.cargo-toml]
async fn discover_candidate_paths(
    cancellation: &CancellationScope,
    source_selection: &SourceSelection,
) -> eyre::Result<Vec<DiscoverySeed>> {
    cancellation.bail_if_cancelled()?;
    let git_dirs_task = {
        let cancellation = cancellation.clone();
        tokio::task::spawn_blocking(move || {
            let _span = info_span!("query_git_directories").entered();
            query_teamy_mft_paths(DiscoveryMarker::GitDir, &cancellation)
                .wrap_err("failed querying Teamy MFT index for .git directories")
        })
    };
    let cargo_tomls_task = {
        let cancellation = cancellation.clone();
        tokio::task::spawn_blocking(move || {
            let _span = info_span!("query_cargo_toml_files").entered();
            query_teamy_mft_paths(DiscoveryMarker::CargoToml, &cancellation)
                .wrap_err("failed querying Teamy MFT index for Cargo.toml files")
        })
    };

    let (git_dirs, cargo_tomls) = cancellation
        .cancellable_scope(|_| async {
            tokio::try_join!(
                join_query_task(git_dirs_task, ".git directories"),
                join_query_task(cargo_tomls_task, "Cargo.toml files"),
            )
        })
        .await?;
    cancellation.bail_if_cancelled()?;

    let mut seeds = Vec::with_capacity(git_dirs.len() + cargo_tomls.len());

    for git_dir in git_dirs {
        if file_name_equals_ascii(&git_dir, ".git")
            && source_selection.accepts_indexed_path(&git_dir)
        {
            seeds.push(DiscoverySeed::GitMarker(git_dir));
        }
    }

    for cargo_toml in cargo_tomls {
        if file_name_equals_ascii(&cargo_toml, "Cargo.toml")
            && source_selection.accepts_indexed_path(&cargo_toml)
        {
            seeds.push(DiscoverySeed::CargoToml(cargo_toml));
        }
    }

    debug!(
        candidate_count = seeds.len(),
        "discovered candidate project markers"
    );
    Ok(seeds)
}

fn query_teamy_mft_paths(
    marker: DiscoveryMarker,
    cancellation: &CancellationScope,
) -> eyre::Result<Vec<PathBuf>> {
    let query_plan = marker.query_plan();
    query_plan.ensure_selected_profile_allowed()?;
    let mut paths = Vec::new();
    QueryRuntime::published_index_only().visit_rows(query_plan, cancellation, |row| {
        paths.push(row.path.into());
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(paths)
}

async fn join_query_task(
    task: JoinHandle<eyre::Result<Vec<PathBuf>>>,
    description: &'static str,
) -> eyre::Result<Vec<PathBuf>> {
    task.await
        .wrap_err_with(|| format!("Teamy MFT query task failed for {description}"))?
}

fn is_exact_dot_git_directory(path: &Path) -> bool {
    path.is_dir() && file_name_equals_ascii(path, ".git")
}

fn is_exact_dot_git_file(path: &Path) -> bool {
    path.is_file() && file_name_equals_ascii(path, ".git")
}

fn is_exact_cargo_toml_file(path: &Path) -> bool {
    path.is_file() && file_name_equals_ascii(path, "Cargo.toml")
}

fn file_name_equals_ascii(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
}

// tool[profiling.hot-loop-spans-tracy-gated]
#[cfg_attr(feature = "tracy", tracing::instrument(level = "debug", skip_all))]
fn enrich_seed(
    seed: DiscoverySeed,
    config: DiscoveryConfig,
    collect_authors: bool,
    cancellation: &CancellationScope,
) -> eyre::Result<Option<PartialProject>> {
    cancellation.bail_if_cancelled()?;
    match seed {
        DiscoverySeed::GitMarker(git_dir) => {
            if !is_exact_dot_git_directory(&git_dir) && !is_exact_dot_git_file(&git_dir) {
                return Ok(None);
            }
            enrich_git_seed(&git_dir, config, collect_authors, cancellation).map(Some)
        }
        DiscoverySeed::CargoToml(cargo_toml) => {
            if !is_exact_cargo_toml_file(&cargo_toml) {
                return Ok(None);
            }
            enrich_cargo_toml_seed(&cargo_toml).map(Some)
        }
    }
}

// cli[enrichment.gix-repository-metadata]
// cli[enrichment.git-remotes]
// cli[enrichment.git-authors]
// cli[enrichment.git-author-scan-minimum]
// cli[enrichment.git-author-scan-budget]
#[cfg_attr(feature = "tracy", tracing::instrument(level = "debug", skip_all))]
fn enrich_git_seed(
    git_dir: &Path,
    config: DiscoveryConfig,
    collect_authors: bool,
    cancellation: &CancellationScope,
) -> eyre::Result<PartialProject> {
    let Some(project_dir) = git_dir.parent() else {
        eyre::bail!("git directory has no parent: {}", git_dir.display());
    };

    let mut project = PartialProject {
        path_on_disk: path_to_output_string(project_dir),
        ..Default::default()
    };
    project.git_dirs.insert(git_dir.to_path_buf());
    project.markers.insert(MarkerEvidence {
        kind: if git_dir.is_file() {
            MarkerKind::GitFile
        } else {
            MarkerKind::GitDirectory
        },
        path: path_to_output_string(git_dir),
    });
    collect_path_name(project_dir, &mut project.names);

    match open_git_marker(git_dir) {
        Ok(repository) => {
            collect_git_topology(&repository, &mut project);
            #[cfg(feature = "tracy")]
            let _span = tracing::debug_span!("collect_git_repository_metadata").entered();
            tracy_scope!(
                "collect_git_outlinks",
                collect_git_outlinks(&repository, &mut project.outlinks)
            );
            project
                .repository_url_hints
                .extend(project.outlinks.iter().cloned());
            if collect_authors {
                tracy_scope!(
                    "collect_git_authors",
                    collect_git_authors(&repository, &mut project.authors, config, cancellation,)
                )?;
            }
            cancellation.bail_if_cancelled()?;
        }
        Err(error) => {
            debug!(path = %project_dir.display(), %error, "failed opening git repository for metadata enrichment");
        }
    }

    Ok(project)
}

#[cfg_attr(feature = "tracy", tracing::instrument(level = "debug", skip_all))]
fn enrich_git_detail_seed(
    git_dir: &Path,
    config: DiscoveryConfig,
    requirements: GitDetailRequirements,
    cancellation: &CancellationScope,
) -> eyre::Result<PartialProject> {
    let Some(project_dir) = git_dir.parent() else {
        eyre::bail!("git directory has no parent: {}", git_dir.display());
    };

    let mut project = PartialProject {
        path_on_disk: path_to_output_string(project_dir),
        ..Default::default()
    };
    project.git_dirs.insert(git_dir.to_path_buf());

    match open_git_marker(git_dir) {
        Ok(repository) => {
            if requirements.activity {
                #[cfg(feature = "tracy")]
                let _span = tracing::debug_span!("newest_branch_activity_at").entered();
                project.newest_branch_activity_at =
                    newest_branch_activity_at(&repository, config.activity_cutoff);
            }
            cancellation.bail_if_cancelled()?;
            if requirements.authors {
                tracy_scope!(
                    "collect_git_authors",
                    collect_git_authors(&repository, &mut project.authors, config, cancellation,)
                )?;
            }
            {
                #[cfg(feature = "tracy")]
                let _span = tracing::debug_span!("collect_repo_state").entered();
                collect_repo_state(&repository, &mut project, requirements);
            }
        }
        Err(error) => {
            debug!(path = %project_dir.display(), %error, "failed opening git repository for detail enrichment");
        }
    }

    Ok(project)
}

fn open_git_marker(marker: &Path) -> eyre::Result<Repository> {
    if marker.is_file() {
        gix::open(marker.parent().unwrap_or(marker)).map_err(Into::into)
    } else {
        gix::open(marker).map_err(Into::into)
    }
}

fn collect_git_topology(repository: &Repository, project: &mut PartialProject) {
    let git_dir = repository.path();
    let common_dir = repository.common_dir();
    project.topology.insert(
        path_to_output_string(git_dir),
        GitTopology {
            worktree_root: repository.workdir().map(path_to_output_string),
            git_dir: path_to_output_string(git_dir),
            common_dir: path_to_output_string(common_dir),
            linked_worktree: git_dir != common_dir,
            bare: repository.is_bare(),
        },
    );
}

// cli[enrichment.git-repo-state]
fn collect_repo_state(
    repository: &Repository,
    project: &mut PartialProject,
    requirements: GitDetailRequirements,
) {
    if requirements.dirty.enabled() {
        #[cfg(feature = "tracy")]
        let _span = tracing::debug_span!("repository_dirty_state").entered();
        match requirements.dirty {
            RepoStateDetailMode::Skip => {}
            RepoStateDetailMode::Boolean => {
                project.is_dirty = Some(repository_is_dirty(repository).unwrap_or(false));
            }
            RepoStateDetailMode::Reason => {
                let dirty = repository_dirty_state(repository);
                project.is_dirty = dirty.is_some().into();
                project.dirty_reason = dirty;
            }
        }
    }
    if requirements.ahead.enabled() {
        #[cfg(feature = "tracy")]
        let _span = tracing::debug_span!("repository_ahead_state").entered();
        match requirements.ahead {
            RepoStateDetailMode::Skip => {}
            RepoStateDetailMode::Boolean => {
                project.is_ahead = Some(repository_is_ahead(repository));
            }
            RepoStateDetailMode::Reason => {
                let ahead = repository_ahead_state(repository);
                project.is_ahead = ahead.is_some().into();
                project.ahead_reason = ahead;
            }
        }
    }
    if requirements.upstream {
        #[cfg(feature = "tracy")]
        let _span = tracing::debug_span!("repository_has_upstream").entered();
        project.has_upstream = repository_has_upstream(repository);
    }
}

fn repository_dirty_state(repository: &Repository) -> Option<String> {
    let mut iter = repository
        .status(gix::progress::Discard)
        .ok()?
        .untracked_files(gix::status::UntrackedFiles::Files)
        .into_iter(Vec::new())
        .ok()?;

    iter.find_map(|item| item.ok().and_then(dirty_reason_for_status_item))
}

fn repository_is_dirty(repository: &Repository) -> Option<bool> {
    let mut iter = repository
        .status(gix::progress::Discard)
        .ok()?
        .untracked_files(gix::status::UntrackedFiles::Files)
        .into_iter(Vec::new())
        .ok()?;

    Some(iter.any(|item| item.is_ok_and(|item| status_item_is_dirty(&item))))
}

fn repository_ahead_state(repository: &Repository) -> Option<String> {
    let (commit_id, has_no_remote_refs) = repository_ahead_commit(repository)?;
    Some(format_ahead_reason(
        repository,
        commit_id,
        has_no_remote_refs,
    ))
}

fn repository_is_ahead(repository: &Repository) -> bool {
    repository_ahead_commit(repository).is_some()
}

fn repository_ahead_commit(repository: &Repository) -> Option<(gix::ObjectId, bool)> {
    let local_tip_ids = local_tip_ids(repository);
    if local_tip_ids.is_empty() {
        return None;
    }

    let remote_tip_ids = remote_tip_ids(repository);
    let has_no_remote_refs = remote_tip_ids.is_empty();
    let mut walk = repository
        .rev_walk(local_tip_ids)
        .with_hidden(remote_tip_ids)
        .all()
        .ok()?;

    let info = walk.find_map(Result::ok)?;
    Some((info.id, has_no_remote_refs))
}

fn dirty_reason_for_status_item(item: gix::status::Item) -> Option<String> {
    match item {
        gix::status::Item::IndexWorktree(item) => item.summary().map(|summary| {
            format!(
                "{}: {}",
                status_summary_label(summary),
                status_item_path(&item)
            )
        }),
        gix::status::Item::TreeIndex(change) => Some(format!(
            "staged change: {}",
            change.location().to_str_lossy()
        )),
    }
}

fn status_item_is_dirty(item: &gix::status::Item) -> bool {
    match item {
        gix::status::Item::IndexWorktree(item) => item.summary().is_some(),
        gix::status::Item::TreeIndex(_) => true,
    }
}

fn status_summary_label(summary: gix::status::index_worktree::iter::Summary) -> &'static str {
    match summary {
        gix::status::index_worktree::iter::Summary::Removed => "tracked file removed",
        gix::status::index_worktree::iter::Summary::Added => "untracked file",
        gix::status::index_worktree::iter::Summary::Modified => "tracked file modified",
        gix::status::index_worktree::iter::Summary::TypeChange => "tracked file type changed",
        gix::status::index_worktree::iter::Summary::Renamed => "tracked file renamed",
        gix::status::index_worktree::iter::Summary::Copied => "tracked file copied",
        gix::status::index_worktree::iter::Summary::IntentToAdd => "intent-to-add entry",
        gix::status::index_worktree::iter::Summary::Conflict => "conflicted index entry",
    }
}

fn status_item_path(item: &gix::status::index_worktree::Item) -> String {
    item.rela_path().to_str_lossy().into_owned()
}

fn format_ahead_reason(
    repository: &Repository,
    commit_id: gix::ObjectId,
    has_no_remote_refs: bool,
) -> String {
    let commit = repository.find_commit(commit_id).ok();
    let subject = commit
        .as_ref()
        .map(gix::Commit::message_raw_sloppy)
        .and_then(first_message_line);
    let commit = format_commit_for_reason(commit_id, subject.as_deref());
    let branch_names = local_branch_names_containing_commit(repository, commit_id);
    let branch_context = format_branch_context_for_reason(&branch_names);

    if has_no_remote_refs {
        format!("local commit {commit}{branch_context} exists, but no remote refs were found")
    } else {
        format!("local commit {commit}{branch_context} is not reachable from any remote ref")
    }
}

fn format_commit_for_reason(commit_id: gix::ObjectId, subject: Option<&str>) -> String {
    match subject {
        Some(subject) => format!("{commit_id} ({subject})"),
        None => commit_id.to_string(),
    }
}

fn local_branch_names_containing_commit(
    repository: &Repository,
    commit_id: gix::ObjectId,
) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(references) = repository.references() else {
        return names;
    };
    let Ok(iter) = references.local_branches() else {
        return names;
    };

    for reference in iter.flatten() {
        let name = reference.name().shorten().to_str_lossy().into_owned();
        let Ok(tip_id) = reference.into_fully_peeled_id() else {
            continue;
        };

        if commit_is_reachable_from_tip(repository, commit_id, tip_id.detach()) {
            names.push(name);
        }
    }

    names.sort();
    names.dedup();
    names
}

fn commit_is_reachable_from_tip(
    repository: &Repository,
    commit_id: gix::ObjectId,
    tip_id: gix::ObjectId,
) -> bool {
    tip_id == commit_id
        || repository
            .merge_base(tip_id, commit_id)
            .is_ok_and(|merge_base| merge_base.detach() == commit_id)
}

fn format_branch_context_for_reason(branch_names: &[String]) -> String {
    match branch_names {
        [] => String::new(),
        [branch] => format!(" on branch {branch}"),
        branches => format!(" on branches {}", branches.join(", ")),
    }
}

fn first_message_line(message: &gix::bstr::BStr) -> Option<String> {
    message
        .lines()
        .find_map(|line| normalize_non_empty_string(line.to_str_lossy().as_ref()))
}

fn repository_has_upstream(repository: &Repository) -> Option<bool> {
    let head = repository.head().ok()?;
    let Some(reference) = head.try_into_referent() else {
        return Some(false);
    };
    reference
        .remote_tracking_ref_name(gix::remote::Direction::Fetch)
        .map(|result| result.is_ok())
        .or(Some(false))
}

fn local_tip_ids(repository: &Repository) -> Vec<gix::ObjectId> {
    let mut tip_ids = Vec::new();
    let Ok(references) = repository.references() else {
        return tip_ids;
    };

    collect_branch_tip_ids(references.local_branches().ok(), &mut tip_ids);

    if let Ok(head) = repository.head()
        && let Some(id) = head.id()
    {
        tip_ids.push(id.detach());
    }

    tip_ids.sort();
    tip_ids.dedup();
    tip_ids
}

fn remote_tip_ids(repository: &Repository) -> Vec<gix::ObjectId> {
    let mut tip_ids = Vec::new();
    let Ok(references) = repository.references() else {
        return tip_ids;
    };

    collect_branch_tip_ids(references.remote_branches().ok(), &mut tip_ids);
    tip_ids.sort();
    tip_ids.dedup();
    tip_ids
}

fn collect_git_outlinks(repository: &Repository, outlinks: &mut BTreeSet<String>) {
    for remote_name in repository.remote_names() {
        let Ok(remote) = repository.find_remote(remote_name.as_ref()) else {
            continue;
        };

        collect_git_remote_url(remote.url(gix::remote::Direction::Fetch), outlinks);
        collect_git_remote_url(remote.url(gix::remote::Direction::Push), outlinks);
    }
}

fn collect_git_remote_url(url: Option<&gix::Url>, outlinks: &mut BTreeSet<String>) {
    let Some(url) = url else {
        return;
    };

    let url = url.to_bstring();
    if let Some(url) = normalize_non_empty_string(String::from_utf8_lossy(url.as_ref()).as_ref()) {
        outlinks.insert(url);
    }
}

fn collect_git_authors(
    repository: &Repository,
    authors: &mut BTreeSet<String>,
    config: DiscoveryConfig,
    cancellation: &CancellationScope,
) -> eyre::Result<()> {
    let Ok(head_commit) = repository.head_commit() else {
        return Ok(());
    };
    let Ok(mut rev_walk) = repository
        .rev_walk([head_commit.id])
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            CommitTimeOrder::default(),
        ))
        .all()
    else {
        return Ok(());
    };

    let started_at = Instant::now();
    let mut scanned_commits = 0usize;

    while should_continue_author_scan(scanned_commits, started_at, config) {
        cancellation.bail_if_cancelled()?;
        let chunk_limit = next_author_scan_chunk_limit(scanned_commits, config);
        let mut scanned_in_chunk = 0usize;

        while scanned_in_chunk < chunk_limit {
            cancellation.bail_if_cancelled()?;
            let Some(info_result) = rev_walk.next() else {
                return Ok(());
            };

            scanned_in_chunk = scanned_in_chunk.saturating_add(1);

            let Ok(info) = info_result else {
                continue;
            };
            let Ok(commit) = info.object() else {
                continue;
            };
            let Ok(commit_ref) = commit.decode() else {
                continue;
            };
            let Ok(author) = commit_ref.author() else {
                continue;
            };

            if let Some(author) = format_gix_signature(author) {
                authors.insert(author);
            }
        }

        scanned_commits = scanned_commits.saturating_add(scanned_in_chunk);
    }
    Ok(())
}

// cli[command.surface.activity-filter]
fn newest_branch_activity_at(
    repository: &Repository,
    cutoff: Option<SystemTime>,
) -> Option<SystemTime> {
    let tip_ids = branch_tip_ids(repository);
    if tip_ids.is_empty() {
        return None;
    }

    let sorting = cutoff.and_then(system_time_to_unix_seconds).map_or(
        gix::revision::walk::Sorting::ByCommitTime(CommitTimeOrder::default()),
        |seconds| gix::revision::walk::Sorting::ByCommitTimeCutoff {
            seconds,
            order: CommitTimeOrder::default(),
        },
    );

    let mut walk = repository.rev_walk(tip_ids).sorting(sorting).all().ok()?;
    let newest = walk
        .find_map(Result::ok)
        .and_then(|info| info.commit_time)
        .and_then(unix_seconds_to_system_time);

    match (newest, cutoff) {
        (Some(newest), Some(cutoff)) if newest >= cutoff => Some(newest),
        (Some(_) | None, Some(_)) => None,
        (newest, None) => newest,
    }
}

fn branch_tip_ids(repository: &Repository) -> Vec<gix::ObjectId> {
    let mut tip_ids = Vec::new();
    let Ok(references) = repository.references() else {
        return tip_ids;
    };

    collect_branch_tip_ids(references.local_branches().ok(), &mut tip_ids);
    collect_branch_tip_ids(references.remote_branches().ok(), &mut tip_ids);
    tip_ids
}

fn collect_branch_tip_ids(
    iter: Option<gix::reference::iter::Iter<'_, '_>>,
    tip_ids: &mut Vec<gix::ObjectId>,
) {
    let Some(iter) = iter else {
        return;
    };

    for reference in iter.flatten() {
        let Ok(id) = reference.into_fully_peeled_id() else {
            continue;
        };
        tip_ids.push(id.detach());
    }
}

fn system_time_to_unix_seconds(value: SystemTime) -> Option<gix::date::SecondsSinceUnixEpoch> {
    let duration = value.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_secs()).ok()
}

fn unix_seconds_to_system_time(value: gix::date::SecondsSinceUnixEpoch) -> Option<SystemTime> {
    let seconds = u64::try_from(value).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

fn should_continue_author_scan(
    scanned_commits: usize,
    started_at: Instant,
    config: DiscoveryConfig,
) -> bool {
    scanned_commits < config.author_min_commits || started_at.elapsed() < config.author_scan_budget
}

fn next_author_scan_chunk_limit(scanned_commits: usize, config: DiscoveryConfig) -> usize {
    if scanned_commits < config.author_min_commits {
        config
            .author_min_commits
            .saturating_sub(scanned_commits)
            .min(config.author_scan_chunk_size)
            .max(1)
    } else {
        config.author_scan_chunk_size
    }
}

fn format_gix_signature(signature: gix::actor::SignatureRef<'_>) -> Option<String> {
    format_signature(bstr_to_utf8(signature.name), bstr_to_utf8(signature.email))
}

fn bstr_to_utf8(value: &gix::bstr::BStr) -> Option<&str> {
    std::str::from_utf8(value.as_ref()).ok()
}

#[cfg_attr(feature = "tracy", tracing::instrument(level = "debug", skip_all))]
fn enrich_cargo_toml_seed(cargo_toml_path: &Path) -> eyre::Result<PartialProject> {
    let Some(project_dir) = cargo_toml_path.parent() else {
        eyre::bail!(
            "Cargo.toml path has no parent: {}",
            cargo_toml_path.display()
        );
    };

    let mut project = PartialProject {
        path_on_disk: path_to_output_string(project_dir),
        ..Default::default()
    };
    collect_path_name(project_dir, &mut project.names);

    let contents = std::fs::read_to_string(cargo_toml_path)
        .wrap_err_with(|| format!("failed reading {}", cargo_toml_path.display()))?;
    project.markers.insert(MarkerEvidence {
        kind: MarkerKind::CargoManifest,
        path: path_to_output_string(cargo_toml_path),
    });

    match parse_cargo_manifest(&contents) {
        Ok(manifest) => {
            if let Some(package) = manifest.package {
                collect_cargo_name_field(package.name.as_deref(), &mut project.names);
                collect_cargo_link_field(
                    package.repository.clone(),
                    &mut project.repository_url_hints,
                );
                collect_cargo_link_field(package.repository, &mut project.outlinks);
                collect_cargo_link_field(package.homepage, &mut project.outlinks);
                collect_cargo_link_field(package.documentation, &mut project.outlinks);

                if let Some(authors) = package.authors.and_then(CargoStringListField::into_owned) {
                    for author in authors {
                        if let Some(author) = normalize_non_empty_string(&author) {
                            project.authors.insert(author);
                        }
                    }
                }
            }
        }
        Err(error) => {
            if cargo_toml_looks_like_template(&contents) {
                debug!(path = %cargo_toml_path.display(), %error, "skipping templated Cargo.toml during metadata enrichment");
            } else {
                warn!(path = %cargo_toml_path.display(), %error, "failed parsing Cargo.toml for metadata enrichment");
            }
        }
    }

    Ok(project)
}

fn parse_cargo_manifest(contents: &str) -> eyre::Result<CargoManifest> {
    let document = contents
        .parse::<toml_edit::DocumentMut>()
        .wrap_err("failed parsing Cargo.toml as TOML")?;
    let Some(package) = document
        .get("package")
        .and_then(toml_edit::Item::as_table_like)
    else {
        return Ok(CargoManifest::default());
    };
    Ok(CargoManifest {
        package: Some(CargoPackage {
            name: package
                .get("name")
                .and_then(toml_edit::Item::as_str)
                .map(str::to_owned),
            repository: parse_cargo_string_field(package.get("repository")),
            homepage: parse_cargo_string_field(package.get("homepage")),
            documentation: parse_cargo_string_field(package.get("documentation")),
            authors: parse_cargo_string_list_field(package.get("authors")),
        }),
    })
}

fn parse_cargo_string_field(item: Option<&toml_edit::Item>) -> Option<CargoStringField> {
    let item = item?;
    if let Some(value) = item.as_str() {
        return Some(CargoStringField::Value(value.to_owned()));
    }
    item.as_table_like()
        .and_then(|table| table.get("workspace"))
        .and_then(toml_edit::Item::as_bool)
        .filter(|workspace| *workspace)
        .map(|_| CargoStringField::Workspace(WorkspaceField { workspace: true }))
}

fn parse_cargo_string_list_field(item: Option<&toml_edit::Item>) -> Option<CargoStringListField> {
    let item = item?;
    if let Some(array) = item.as_array() {
        return Some(CargoStringListField::Value(
            array
                .iter()
                .filter_map(toml_edit::Value::as_str)
                .map(str::to_owned)
                .collect(),
        ));
    }
    item.as_table_like()
        .and_then(|table| table.get("workspace"))
        .and_then(toml_edit::Item::as_bool)
        .filter(|workspace| *workspace)
        .map(|_| CargoStringListField::Workspace(WorkspaceField { workspace: true }))
}

fn parse_cargo_package_name(contents: &str) -> Option<String> {
    let document = contents.parse::<toml_edit::DocumentMut>().ok()?;
    document
        .get("package")?
        .get("name")?
        .as_str()
        .and_then(normalize_non_empty_string)
}

fn normalize_non_empty_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn cargo_toml_looks_like_template(contents: &str) -> bool {
    contents.contains("{{") || contents.contains("}}")
}

fn collect_path_name(path: &Path, names: &mut BTreeSet<String>) {
    if let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str)
        && let Some(name) = normalize_non_empty_string(name)
    {
        names.insert(name);
    }
}

fn collect_cargo_name_field(field: Option<&str>, names: &mut BTreeSet<String>) {
    if let Some(name) = field.and_then(normalize_non_empty_string) {
        names.insert(name);
    }
}

fn collect_cargo_link_field(field: Option<CargoStringField>, outlinks: &mut BTreeSet<String>) {
    if let Some(link) = field.and_then(CargoStringField::into_owned)
        && let Some(link) = normalize_non_empty_string(&link)
    {
        outlinks.insert(link);
    }
}

impl CargoStringField {
    fn into_owned(self) -> Option<String> {
        match self {
            Self::Value(value) => Some(value),
            Self::Workspace(_) => None,
        }
    }
}

impl CargoStringListField {
    fn into_owned(self) -> Option<Vec<String>> {
        match self {
            Self::Value(values) => Some(values),
            Self::Workspace(_) => None,
        }
    }
}

fn format_signature(name: Option<&str>, email: Option<&str>) -> Option<String> {
    let name = name.and_then(normalize_non_empty_string);
    let email = email.and_then(normalize_non_empty_string);

    match (name, email) {
        (Some(name), Some(email)) => Some(format!("{name} <{email}>")),
        (Some(name), None) => Some(name),
        (None, Some(email)) => Some(format!("<{email}>")),
        (None, None) => None,
    }
}

fn activity_output_fields(
    activity_at: Option<SystemTime>,
    now: SystemTime,
) -> (Option<String>, Option<String>) {
    let Some(activity_at) = activity_at else {
        return (None, None);
    };

    (
        Some(humantime::format_rfc3339_seconds(activity_at).to_string()),
        Some(format_relative_activity(activity_at, now)),
    )
}

fn format_relative_activity(activity_at: SystemTime, now: SystemTime) -> String {
    match now.duration_since(activity_at) {
        Ok(duration) => format!("{} ago", format_human_duration(duration)),
        Err(_) => match activity_at.duration_since(now) {
            Ok(duration) => format!("in {}", format_human_duration(duration)),
            Err(_) => "0s ago".to_owned(),
        },
    }
}

fn format_human_duration(duration: Duration) -> String {
    humantime::format_duration(Duration::from_secs(duration.as_secs())).to_string()
}

#[cfg(test)]
fn merge_partials(
    partials: Vec<PartialProject>,
    activity_cutoff: Option<SystemTime>,
) -> Vec<DiscoveredProjectRecord> {
    let mut partials = merge_partial_projects(partials);
    partials.retain(|partial| partial_matches_activity_cutoff(partial, activity_cutoff));
    partials_to_records(partials)
}

fn merge_partial_projects(partials: Vec<PartialProject>) -> Vec<PartialProject> {
    let mut merged = BTreeMap::<String, PartialProject>::new();

    for partial in partials {
        let key = project_key(&partial.path_on_disk);
        let entry = merged.entry(key).or_insert_with(|| PartialProject {
            path_on_disk: partial.path_on_disk.clone(),
            ..Default::default()
        });
        entry.git_dirs.extend(partial.git_dirs);
        entry.markers.extend(partial.markers);
        entry.topology.extend(partial.topology);
        entry
            .repository_url_hints
            .extend(partial.repository_url_hints);
        entry.names.extend(partial.names);
        entry.outlinks.extend(partial.outlinks);
        entry.authors.extend(partial.authors);
        entry.newest_branch_activity_at = match (
            entry.newest_branch_activity_at,
            partial.newest_branch_activity_at,
        ) {
            (Some(left), Some(right)) => Some(left.max(right)),
            (Some(value), None) | (None, Some(value)) => Some(value),
            (None, None) => None,
        };
        entry.is_dirty = merge_optional_bool_or(entry.is_dirty, partial.is_dirty);
        entry.dirty_reason = merge_optional_string(entry.dirty_reason.take(), partial.dirty_reason);
        entry.is_ahead = merge_optional_bool_or(entry.is_ahead, partial.is_ahead);
        entry.ahead_reason = merge_optional_string(entry.ahead_reason.take(), partial.ahead_reason);
        entry.has_upstream = merge_optional_bool_or(entry.has_upstream, partial.has_upstream);
    }

    merged.into_values().collect()
}

fn partials_to_records(partials: Vec<PartialProject>) -> Vec<DiscoveredProjectRecord> {
    partials
        .into_iter()
        .map(|partial| DiscoveredProjectRecord {
            project: DiscoveredProject {
                path_on_disk: partial.path_on_disk,
                names: partial.names.into_iter().collect(),
                outlinks: partial.outlinks.into_iter().collect(),
                authors: partial.authors.into_iter().collect(),
                last_activity_on: None,
                last_activity_ago: None,
                is_dirty: partial.is_dirty,
                dirty_reason: partial.dirty_reason,
                is_ahead: partial.is_ahead,
                ahead_reason: partial.ahead_reason,
            },
            newest_branch_activity_at: partial.newest_branch_activity_at,
            has_upstream: partial.has_upstream,
            markers: partial.markers.into_iter().collect(),
            topology: partial.topology.into_values().collect(),
            repository_url_hints: partial.repository_url_hints.into_iter().collect(),
        })
        .collect()
}

fn merge_optional_string(left: Option<String>, right: Option<String>) -> Option<String> {
    left.or(right)
}

fn merge_optional_bool_or(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left || right),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn contains_any<'a>(values: impl IntoIterator<Item = &'a String>, filters: &[String]) -> bool {
    let values = values.into_iter().collect::<Vec<_>>();
    filters.iter().any(|filter| values.contains(&filter))
}

fn contains_any_case_insensitive_substring<'a>(
    values: impl IntoIterator<Item = &'a String>,
    filters: &[String],
) -> bool {
    let values = values.into_iter().collect::<Vec<_>>();
    filters
        .iter()
        .filter_map(|filter| {
            let trimmed = filter.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_lowercase())
        })
        .any(|filter| {
            values
                .iter()
                .any(|value| value.to_lowercase().contains(&filter))
        })
}

fn contains_any_name<'a>(values: impl IntoIterator<Item = &'a String>, filters: &[String]) -> bool {
    values
        .into_iter()
        .any(|value| name_matches_any_filter(value, filters))
}

pub(crate) fn name_matches_any_filter(name: &str, filters: &[String]) -> bool {
    let name = normalized_name_for_matching(name);
    filters.iter().any(|filter| {
        let filter = normalized_name_for_matching(filter.trim());
        !filter.is_empty() && name.contains(&filter)
    })
}

fn normalized_name_for_matching(value: &str) -> String {
    normalize_name_for_matching(value).to_lowercase()
}

fn normalize_name_for_matching(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '-' | '_' => '_',
            other => other,
        })
        .collect()
}

fn matches_ahead_or_dirty(required: bool, is_ahead: Option<bool>, is_dirty: Option<bool>) -> bool {
    !required || is_ahead.unwrap_or(false) || is_dirty.unwrap_or(false)
}

fn matches_required_bool(required: bool, value: Option<bool>) -> bool {
    !required || value.unwrap_or(false)
}

fn project_key(path: &str) -> String {
    if cfg!(windows) {
        path.to_ascii_lowercase()
    } else {
        path.to_owned()
    }
}

fn path_to_output_string(path: &Path) -> String {
    path.as_os_str().to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::CargoManifest;
    use super::CargoStringField;
    use super::CargoStringListField;
    use super::DiscoveredProject;
    use super::DiscoveredProjectRecord;
    use super::DiscoveryConfig;
    use super::PartialProject;
    use super::RepoStateRequirements;
    use super::WorkspaceField;
    use super::activity_output_fields;
    use super::first_message_line;
    use super::format_branch_context_for_reason;
    use super::format_commit_for_reason;
    use super::format_human_duration;
    use super::format_relative_activity;
    use super::format_signature;
    use super::merge_partials;
    use super::next_author_scan_chunk_limit;
    use super::project_key;
    use super::should_continue_author_scan;
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::time::Duration;
    use std::time::Instant;
    use std::time::SystemTime;

    #[test]
    fn parses_cargo_manifest_name_repository_and_authors() {
        let manifest: CargoManifest = super::parse_cargo_manifest(
            r#"
                [package]
                name = "example-repo"
                repository = "https://github.com/example/repo"
                homepage = "https://example.com/project"
                documentation = "https://docs.rs/example"
                authors = ["Ada <ada@example.com>", "Grace <grace@example.com>"]
            "#,
        )
        .expect("cargo manifest should parse");

        let package = manifest.package.expect("package table should exist");
        assert_eq!(package.name.as_deref(), Some("example-repo"));
        assert_eq!(
            package.repository,
            Some(CargoStringField::Value(
                "https://github.com/example/repo".to_owned()
            ))
        );
        assert_eq!(
            package.homepage,
            Some(CargoStringField::Value(
                "https://example.com/project".to_owned()
            ))
        );
        assert_eq!(
            package.documentation,
            Some(CargoStringField::Value(
                "https://docs.rs/example".to_owned()
            ))
        );
        assert_eq!(
            package.authors,
            Some(CargoStringListField::Value(vec![
                "Ada <ada@example.com>".to_owned(),
                "Grace <grace@example.com>".to_owned(),
            ]))
        );
    }

    #[test]
    fn parses_workspace_inherited_cargo_manifest_metadata() {
        let manifest: CargoManifest = super::parse_cargo_manifest(
            r"
                [package]
                repository.workspace = true
                homepage.workspace = true
                documentation.workspace = true
                authors.workspace = true
            ",
        )
        .expect("cargo manifest should parse workspace metadata");

        let package = manifest.package.expect("package table should exist");
        assert_eq!(
            package.repository,
            Some(CargoStringField::Workspace(WorkspaceField {
                workspace: true,
            }))
        );
        assert_eq!(
            package.homepage,
            Some(CargoStringField::Workspace(WorkspaceField {
                workspace: true,
            }))
        );
        assert_eq!(
            package.documentation,
            Some(CargoStringField::Workspace(WorkspaceField {
                workspace: true,
            }))
        );
        assert_eq!(
            package.authors,
            Some(CargoStringListField::Workspace(WorkspaceField {
                workspace: true,
            }))
        );
    }

    #[test]
    fn collects_all_cargo_link_fields_into_outlinks() {
        let mut outlinks = BTreeSet::new();

        super::collect_cargo_link_field(
            Some(CargoStringField::Value(
                "https://github.com/example/repo".to_owned(),
            )),
            &mut outlinks,
        );
        super::collect_cargo_link_field(
            Some(CargoStringField::Value(
                "https://example.com/project".to_owned(),
            )),
            &mut outlinks,
        );
        super::collect_cargo_link_field(
            Some(CargoStringField::Workspace(WorkspaceField {
                workspace: true,
            })),
            &mut outlinks,
        );

        assert_eq!(
            outlinks.into_iter().collect::<Vec<_>>(),
            vec![
                "https://example.com/project".to_owned(),
                "https://github.com/example/repo".to_owned(),
            ]
        );
    }

    #[test]
    fn collects_path_and_cargo_names_into_names() {
        let mut names = BTreeSet::new();

        super::collect_path_name(Path::new(r"C:\Repos\example-repo"), &mut names);
        super::collect_cargo_name_field(Some("crate-name"), &mut names);

        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            vec!["crate-name".to_owned(), "example-repo".to_owned()]
        );
    }

    #[test]
    fn detects_template_placeholders_in_manifest_contents() {
        assert!(super::cargo_toml_looks_like_template(
            "name = \"{{crate_name}}\""
        ));
        assert!(!super::cargo_toml_looks_like_template(
            "name = \"normal-package\""
        ));
    }

    #[test]
    fn merges_metadata_for_same_project_path() {
        let mut first = PartialProject {
            path_on_disk: r"C:\Repo".to_owned(),
            ..Default::default()
        };
        first.names = BTreeSet::from(["Repo".to_owned()]);
        first.outlinks = BTreeSet::from(["https://example.com/one".to_owned()]);
        first.authors = BTreeSet::from(["Ada <ada@example.com>".to_owned()]);

        let mut second = PartialProject {
            path_on_disk: r"C:\Repo".to_owned(),
            ..Default::default()
        };
        second.names = BTreeSet::from(["repo-crate".to_owned()]);
        second.outlinks = BTreeSet::from([
            "https://example.com/one".to_owned(),
            "https://example.com/two".to_owned(),
        ]);
        second.authors = BTreeSet::from(["Grace <grace@example.com>".to_owned()]);

        let merged = merge_partials(vec![first, second], None);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].project.path_on_disk, r"C:\Repo");
        assert_eq!(
            merged[0].project.names,
            vec!["Repo".to_owned(), "repo-crate".to_owned()]
        );
        assert_eq!(
            merged[0].project.outlinks,
            vec![
                "https://example.com/one".to_owned(),
                "https://example.com/two".to_owned(),
            ]
        );
        assert_eq!(
            merged[0].project.authors,
            vec![
                "Ada <ada@example.com>".to_owned(),
                "Grace <grace@example.com>".to_owned(),
            ]
        );
    }

    #[test]
    fn formats_git_signature_like_git() {
        assert_eq!(
            format_signature(Some("Ada"), Some("ada@example.com")),
            Some("Ada <ada@example.com>".to_owned())
        );
        assert_eq!(format_signature(Some("Ada"), None), Some("Ada".to_owned()));
        assert_eq!(
            format_signature(None, Some("ada@example.com")),
            Some("<ada@example.com>".to_owned())
        );
        assert_eq!(format_signature(None, None), None);
    }

    #[test]
    fn project_key_is_case_insensitive_on_windows() {
        if cfg!(windows) {
            assert_eq!(project_key(r"C:\Repo"), project_key(r"c:\repo"));
        }
    }

    #[test]
    fn discovery_config_treats_zero_max_in_flight_as_unbounded() {
        let config = DiscoveryConfig::with_overrides(
            Some(0),
            Some(8),
            Some(250),
            Some(0),
            None,
            RepoStateRequirements::default(),
        );

        assert_eq!(config.max_in_flight, None);
        assert_eq!(config.author_min_commits, 8);
        assert_eq!(config.author_scan_budget, Duration::from_millis(250));
        assert_eq!(config.author_scan_chunk_size, 1);
        assert_eq!(config.activity_cutoff, None);
    }

    #[test]
    fn author_scan_continues_until_minimum_commits_are_scanned() {
        let config = DiscoveryConfig {
            max_in_flight: None,
            author_min_commits: 4,
            author_scan_budget: Duration::ZERO,
            author_scan_chunk_size: 2,
            activity_cutoff: None,
            repo_state: RepoStateRequirements::default(),
        };
        let started_at = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("test instant");

        assert!(should_continue_author_scan(0, started_at, config));
        assert!(should_continue_author_scan(3, started_at, config));
        assert!(!should_continue_author_scan(4, started_at, config));
    }

    #[test]
    fn author_scan_uses_budget_after_minimum_commits_are_scanned() {
        let config = DiscoveryConfig {
            max_in_flight: None,
            author_min_commits: 2,
            author_scan_budget: Duration::from_secs(5),
            author_scan_chunk_size: 3,
            activity_cutoff: None,
            repo_state: RepoStateRequirements::default(),
        };

        assert!(should_continue_author_scan(2, Instant::now(), config));
        assert!(!should_continue_author_scan(
            2,
            Instant::now()
                .checked_sub(Duration::from_secs(10))
                .expect("test instant"),
            config,
        ));
    }

    #[test]
    fn author_scan_chunk_limit_finishes_minimum_before_regular_chunks() {
        let config = DiscoveryConfig {
            max_in_flight: None,
            author_min_commits: 5,
            author_scan_budget: Duration::from_secs(1),
            author_scan_chunk_size: 3,
            activity_cutoff: None,
            repo_state: RepoStateRequirements::default(),
        };

        assert_eq!(next_author_scan_chunk_limit(0, config), 3);
        assert_eq!(next_author_scan_chunk_limit(3, config), 2);
        assert_eq!(next_author_scan_chunk_limit(5, config), 3);
    }

    #[test]
    fn merge_partials_keeps_newest_branch_activity() {
        let newer = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(10);

        let first = PartialProject {
            path_on_disk: r"C:\Repo".to_owned(),
            newest_branch_activity_at: Some(older),
            ..Default::default()
        };
        let second = PartialProject {
            path_on_disk: r"C:\Repo".to_owned(),
            newest_branch_activity_at: Some(newer),
            ..Default::default()
        };

        let merged = merge_partials(vec![first, second], None);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].newest_branch_activity_at, Some(newer));
    }

    #[test]
    fn merge_partials_keeps_repo_state_reasons() {
        let first = PartialProject {
            path_on_disk: r"C:\Repo".to_owned(),
            is_dirty: Some(true),
            dirty_reason: Some("tracked file modified: src/main.rs".to_owned()),
            ..Default::default()
        };
        let second = PartialProject {
            path_on_disk: r"C:\Repo".to_owned(),
            is_ahead: Some(true),
            ahead_reason: Some(
                "local commit abc123 is not reachable from any remote ref".to_owned(),
            ),
            ..Default::default()
        };

        let merged = merge_partials(vec![first, second], None);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].project.is_dirty, Some(true));
        assert_eq!(
            merged[0].project.dirty_reason.as_deref(),
            Some("tracked file modified: src/main.rs")
        );
        assert_eq!(merged[0].project.is_ahead, Some(true));
        assert_eq!(
            merged[0].project.ahead_reason.as_deref(),
            Some("local commit abc123 is not reachable from any remote ref")
        );
    }

    #[test]
    fn merge_partials_applies_activity_cutoff() {
        let newer = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(10);

        let recent = PartialProject {
            path_on_disk: r"C:\Recent".to_owned(),
            newest_branch_activity_at: Some(newer),
            ..Default::default()
        };
        let stale = PartialProject {
            path_on_disk: r"C:\Stale".to_owned(),
            newest_branch_activity_at: Some(older),
            ..Default::default()
        };
        let cargo_only = PartialProject {
            path_on_disk: r"C:\CargoOnly".to_owned(),
            ..Default::default()
        };

        let merged = merge_partials(
            vec![recent, stale, cargo_only],
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(15)),
        );

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].project.path_on_disk, r"C:\Recent");
    }

    #[test]
    fn project_record_formats_activity_fields_for_output() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_hours(72);
        let activity_at = SystemTime::UNIX_EPOCH + Duration::from_hours(48);
        let expected_ago = format!(
            "{} ago",
            humantime::format_duration(Duration::from_hours(24))
        );
        let project = DiscoveredProjectRecord {
            project: DiscoveredProject {
                path_on_disk: r"C:\Repo".to_owned(),
                ..Default::default()
            },
            newest_branch_activity_at: Some(activity_at),
            has_upstream: None,
            ..Default::default()
        }
        .into_project_at(now);

        assert_eq!(
            project.last_activity_on.as_deref(),
            Some("1970-01-03T00:00:00Z")
        );
        assert_eq!(
            project.last_activity_ago.as_deref(),
            Some(expected_ago.as_str())
        );
    }

    #[test]
    fn activity_output_fields_are_null_when_no_activity_is_known() {
        let project = DiscoveredProject {
            path_on_disk: r"C:\Repo".to_owned(),
            ..Default::default()
        };

        let json = facet_json::to_string_pretty(&project).expect("project should serialize");

        assert!(json.contains("\"last_activity_on\": null"));
        assert!(json.contains("\"last_activity_ago\": null"));
        assert!(json.contains("\"dirty_reason\": null"));
        assert!(json.contains("\"ahead_reason\": null"));
    }

    #[test]
    fn commit_reasons_include_subject_when_present() {
        let id = gix::ObjectId::empty_blob(gix::hash::Kind::Sha1);

        assert_eq!(
            format_commit_for_reason(id, Some("local work")),
            format!("{id} (local work)")
        );
        assert_eq!(format_commit_for_reason(id, None), id.to_string());
    }

    #[test]
    fn first_message_line_uses_first_non_empty_line() {
        assert_eq!(
            first_message_line(" \nsubject\n\nbody".into()),
            Some("subject".to_owned())
        );
        assert_eq!(first_message_line("\n \n".into()), None);
    }

    #[test]
    fn branch_context_names_matching_branches() {
        assert_eq!(format_branch_context_for_reason(&[]), "");
        assert_eq!(
            format_branch_context_for_reason(&["main".to_owned()]),
            " on branch main"
        );
        assert_eq!(
            format_branch_context_for_reason(&["feature".to_owned(), "main".to_owned()]),
            " on branches feature, main"
        );
    }

    #[test]
    fn activity_output_fields_return_none_without_timestamp() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(5);

        assert_eq!(activity_output_fields(None, now), (None, None));
    }

    #[test]
    fn relative_activity_formats_future_values() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let activity_at = SystemTime::UNIX_EPOCH + Duration::from_secs(25);

        assert_eq!(
            format_relative_activity(activity_at, now),
            format!("in {}", humantime::format_duration(Duration::from_secs(15)))
        );
    }

    #[test]
    fn human_duration_drops_subsecond_noise() {
        assert_eq!(
            format_human_duration(Duration::from_millis(1_999)),
            humantime::format_duration(Duration::from_secs(1)).to_string()
        );
    }

    #[test]
    fn indexed_git_file_opens_linked_worktree_and_retains_topology() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-fixtures")
            .join(format!("linked-{}-{nonce}", std::process::id()));
        let main = fixture.join("main");
        std::fs::create_dir_all(&main).expect("fixture directory");
        let _repository = gix::init(&main).expect("fixture repository");
        let linked = fixture.join("linked");
        let administrative = main.join(".git/worktrees/linked");
        std::fs::create_dir_all(&linked).expect("linked root");
        std::fs::create_dir_all(&administrative).expect("linked metadata");
        std::fs::write(administrative.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        std::fs::write(administrative.join("commondir"), "../..\n").expect("commondir");
        std::fs::write(
            administrative.join("gitdir"),
            format!("{}\n", linked.join(".git").display()),
        )
        .expect("gitdir backlink");
        let marker = linked.join(".git");
        std::fs::write(&marker, "gitdir: ../main/.git/worktrees/linked\n").expect("gitfile");
        assert!(super::is_exact_dot_git_file(&marker));
        assert!(
            super::DiscoveryMarker::GitDir
                .query_plan()
                .query
                .matches(marker.to_string_lossy().as_ref())
        );
        let partial = teamy_cancellation::CancellationToken::new()
            .with_scope(|cancellation| {
                super::enrich_seed(
                    super::DiscoverySeed::GitMarker(marker),
                    DiscoveryConfig::default(),
                    false,
                    &cancellation,
                )
            })
            .expect("enrich linked worktree")
            .expect("linked worktree marker should exist");
        assert!(
            partial
                .markers
                .iter()
                .any(|marker| marker.kind == crate::catalogue::MarkerKind::GitFile)
        );
        let topology = partial.topology.values().next().expect("opened topology");
        assert!(topology.linked_worktree);
        assert!(!topology.bare);
        assert!(topology.worktree_root.as_deref().is_some_and(|root| {
            crate::source_selection::is_same_or_descendant(Path::new(root), &linked)
        }));
    }

    #[test]
    fn cargo_repository_hint_excludes_homepage_and_documentation() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-fixtures")
            .join(format!("cargo-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&fixture).expect("fixture directory");
        let manifest = fixture.join("Cargo.toml");
        std::fs::write(&manifest, "[package]\nname='fixture'\nrepository='https://github.com/example/fixture'\nhomepage='https://example.com'\ndocumentation='https://docs.rs/fixture'\n").expect("fixture manifest");
        let partial = super::enrich_cargo_toml_seed(&manifest).expect("enrich Cargo");
        assert_eq!(
            partial.repository_url_hints,
            BTreeSet::from(["https://github.com/example/fixture".to_owned()])
        );
        assert_eq!(partial.outlinks.len(), 3);
        assert_eq!(
            partial.markers.iter().next().expect("marker").kind,
            crate::catalogue::MarkerKind::CargoManifest
        );
    }

    #[test]
    fn name_filters_use_case_insensitive_normalized_substrings() {
        let filters = vec!["obs".to_owned()];
        assert!(super::name_matches_any_filter("obs-studio", &filters));
        assert!(super::name_matches_any_filter("OBS", &filters));
        assert!(!super::name_matches_any_filter("studio", &filters));

        let filters = vec!["rc-zip".to_owned()];
        assert!(super::name_matches_any_filter("rc_zip", &filters));
        assert!(!super::name_matches_any_filter("rczip", &filters));
    }

    #[test]
    fn name_only_filter_skips_non_matching_git_directories() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-fixtures")
            .join(format!("name-filter-{}-{nonce}", std::process::id()));
        let obs = root.join("obs-studio");
        let other = root.join("other-repo");
        let matching_cargo = root.join("matching-cargo");
        let nonmatching_cargo = root.join("nonmatching-cargo");
        for dir in [&obs, &other, &matching_cargo, &nonmatching_cargo] {
            std::fs::create_dir_all(dir.join(".git")).expect("git directory");
        }
        std::fs::write(
            matching_cargo.join("Cargo.toml"),
            "[package]\nname = 'obs-tool'\n",
        )
        .expect("matching manifest");
        std::fs::write(
            nonmatching_cargo.join("Cargo.toml"),
            "[package]\nname = 'other-tool'\n",
        )
        .expect("nonmatching manifest");
        let seeds = vec![
            super::DiscoverySeed::GitMarker(obs.join(".git")),
            super::DiscoverySeed::GitMarker(other.join(".git")),
            super::DiscoverySeed::CargoToml(matching_cargo.join("Cargo.toml")),
            super::DiscoverySeed::GitMarker(matching_cargo.join(".git")),
            super::DiscoverySeed::CargoToml(nonmatching_cargo.join("Cargo.toml")),
            super::DiscoverySeed::GitMarker(nonmatching_cargo.join(".git")),
        ];
        let filtered = super::prioritize_seeds_for_metadata_filter(
            seeds,
            &super::ProjectMetadataFilter::new(vec!["obs".to_owned()], Vec::new(), Vec::new()),
        );
        let paths = filtered
            .iter()
            .map(|seed| match seed {
                super::DiscoverySeed::GitMarker(path) | super::DiscoverySeed::CargoToml(path) => {
                    path.clone()
                }
            })
            .collect::<Vec<_>>();

        assert_eq!(paths.first(), Some(&obs.join(".git")));
        assert!(paths.contains(&matching_cargo.join("Cargo.toml")));
        assert!(paths.contains(&matching_cargo.join(".git")));
        assert!(!paths.contains(&other.join(".git")));
        assert!(!paths.contains(&nonmatching_cargo.join(".git")));
        assert!(!paths.contains(&nonmatching_cargo.join("Cargo.toml")));
    }

    #[tokio::test]
    async fn cancelled_scope_aborts_pending_enrichment_tasks() {
        let token = teamy_cancellation::CancellationToken::new();
        let error = token
            .cancellable_scope(|scope| async move {
                let mut join_set = tokio::task::JoinSet::new();
                join_set.spawn(async { std::future::pending::<()>().await });
                scope.request_cancel("cancelled during discovery");
                super::join_next_task(&mut join_set, &scope).await
            })
            .await
            .expect_err("cancelled join should fail");

        assert!(error.to_string().contains("cancelled during discovery"));
    }

    #[tokio::test]
    async fn cancellable_writer_stops_after_cancellation() {
        use std::io::Write;
        use teamy_cancellation::CancellationErrorExt;

        let token = teamy_cancellation::CancellationToken::new();
        token
            .cancellable_scope(|scope| async move {
                scope.request_cancel("cancelled during output");
                let mut sink = Vec::new();
                let mut writer = teamy_cancellation::CancellableWriter::new(&mut sink, &scope);
                let error = writer
                    .write_all(b"hello")
                    .expect_err("write should observe cancellation");
                assert!(error.is_cancellation());
                Ok::<(), eyre::Report>(())
            })
            .await
            .expect("scope callback");
    }
}
