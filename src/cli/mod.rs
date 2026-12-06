pub mod facet_shape;
pub mod global_args;
pub mod output;
pub mod source;

use crate::catalogue::MarkerKind;
use crate::cli::global_args::GlobalArgs;
use crate::cli::output::CliOutput;
use crate::cli::output::OutputFormat;
use crate::discovery::DiscoveredProjectRecord;
use crate::discovery::DiscoveryConfig;
use crate::discovery::DiscoveryQuery;
use crate::discovery::ProjectMetadataFilter;
use crate::discovery::RepoStateFilter;
use crate::discovery::RepoStateRequirements;
use arbitrary::Arbitrary;
use eyre::Context;
use facet::Facet;
use figue::FigueBuiltins;
use figue::{self as args};
use source::SourceArgs;
use std::io::Write;
use std::time::SystemTime;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, Debug, PartialEq)]
#[repr(u8)]
pub enum LocatorCommand {
    /// Propose source locations without cloning, scanning or moving.
    Source(SourceArgs),
}

/// Locate source projects on disk and emit structured discovery results.
///
/// Environment variables:
/// - `LOCATE_GIT_PROJECTS_ON_MY_COMPUTER_HOME_DIR` overrides the resolved application home directory.
/// - `LOCATE_GIT_PROJECTS_ON_MY_COMPUTER_CACHE_DIR` overrides the resolved cache directory.
/// - `TEAMY_MFT_SYNC_DIR` overrides the Teamy MFT sync directory used for indexed discovery.
/// - `RUST_LOG` provides a tracing filter when `--log-filter` is omitted.
#[derive(Facet, Arbitrary, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Figue models boolean CLI flags directly as bool fields."
)]
pub struct Cli {
    /// Optional source-planning command. Omit to discover indexed projects.
    #[facet(args::subcommand)]
    pub command: Option<LocatorCommand>,
    /// Global arguments (`debug`, `log_filter`, `log_file`, `stop_after`).
    #[facet(flatten)]
    pub global_args: GlobalArgs,

    /// Keep projects whose discovered names contain at least one provided value.
    #[facet(args::named, default)]
    pub name: Vec<String>,

    /// Keep projects whose discovered authors case-insensitively contain at least one provided value.
    #[facet(args::named, default)]
    pub author: Vec<String>,

    /// Keep projects whose discovered outlinks contain at least one provided value.
    #[facet(args::named, default)]
    pub url: Vec<String>,

    /// Keep git repositories whose branch activity contains a commit newer than now minus the provided humantime duration.
    #[facet(args::named)]
    pub activity: Option<String>,

    /// Keep git repositories with at least one local commit not reachable from any remote ref.
    #[facet(args::named, default)]
    pub ahead: bool,

    /// Keep git repositories with staged changes, unstaged tracked changes, or untracked non-ignored files.
    #[facet(args::named, default)]
    pub dirty: bool,

    /// Keep git repositories that are ahead of any remote ref or dirty.
    #[facet(args::named, default)]
    pub ahead_or_dirty: bool,

    /// Keep repositories whose current branch has no configured upstream.
    #[facet(args::named, default)]
    pub no_upstream: bool,

    // cli[command.surface.discovery-tuning-flags]
    /// Maximum number of metadata-enrichment tasks to allow in flight.
    ///
    /// If omitted, discovery uses the repository default.
    /// If set to `0`, discovery spawns an enrichment task per candidate and lets Tokio's blocking pool schedule them.
    #[facet(args::named)]
    pub enrichment_max_in_flight: Option<usize>,

    // cli[command.surface.discovery-tuning-flags]
    /// Minimum number of reachable commits to scan for authors before time budgeting can stop the walk.
    ///
    /// If omitted, discovery uses its default.
    #[facet(args::named)]
    pub author_min_commits: Option<usize>,

    // cli[command.surface.discovery-tuning-flags]
    /// Maximum wall-clock time in milliseconds to spend scanning authors for one repository after the minimum scan depth is satisfied.
    ///
    /// If omitted, discovery uses its default. A value of `0` stops immediately after the minimum scan depth is reached.
    #[facet(args::named)]
    pub author_scan_budget_ms: Option<u64>,

    // cli[command.surface.discovery-tuning-flags]
    /// Number of commits to scan between time-budget checks while gathering authors.
    ///
    /// If omitted, discovery uses its default.
    #[facet(args::named)]
    pub author_scan_chunk_size: Option<usize>,

    /// Emit a version 1 catalogue with marker origin, topology and explicit coverage unknowns.
    #[facet(args::named, default)]
    pub catalogue: bool,

    /// Include indexed projects under the resolved Cargo home (excluded by default).
    #[facet(args::named, default)]
    pub include_cargo_cache: bool,

    /// Override Cargo home for this invocation's source selection; otherwise `CARGO_HOME` or `~/.cargo`.
    #[facet(args::named)]
    pub cargo_home: Option<String>,

    /// Standard CLI options (help, version, completions).
    #[facet(flatten)]
    #[arbitrary(default)]
    pub builtins: FigueBuiltins,
}

impl PartialEq for Cli {
    fn eq(&self, other: &Self) -> bool {
        // Ignore builtins in comparison since FigueBuiltins doesn't implement PartialEq
        self.global_args == other.global_args
            && self.command == other.command
            && self.catalogue == other.catalogue
            && self.include_cargo_cache == other.include_cargo_cache
            && self.cargo_home == other.cargo_home
            && self.name == other.name
            && self.author == other.author
            && self.url == other.url
            && self.activity == other.activity
            && self.ahead == other.ahead
            && self.dirty == other.dirty
            && self.ahead_or_dirty == other.ahead_or_dirty
            && self.no_upstream == other.no_upstream
            && self.enrichment_max_in_flight == other.enrichment_max_in_flight
            && self.author_min_commits == other.author_min_commits
            && self.author_scan_budget_ms == other.author_scan_budget_ms
            && self.author_scan_chunk_size == other.author_scan_chunk_size
    }
}

impl Cli {
    fn discovery_config(&self) -> DiscoveryConfig {
        DiscoveryConfig::with_overrides(
            self.enrichment_max_in_flight,
            self.author_min_commits,
            self.author_scan_budget_ms,
            self.author_scan_chunk_size,
            activity_cutoff_from_now(self.activity.as_deref(), SystemTime::now()),
            self.repo_state_requirements(),
        )
    }

    fn discovery_query(&self) -> DiscoveryQuery {
        let mut query = DiscoveryQuery::new(
            ProjectMetadataFilter::new(self.name.clone(), self.author.clone(), self.url.clone()),
            self.repo_state_filter(),
        );
        query.include_cargo_cache = self.include_cargo_cache;
        query.cargo_home = self.cargo_home.as_ref().map(std::path::PathBuf::from);
        query
    }

    fn repo_state_filter(&self) -> RepoStateFilter {
        RepoStateFilter {
            dirty: self.dirty,
            ahead: self.ahead,
            ahead_or_dirty: self.ahead_or_dirty,
            no_upstream: self.no_upstream,
        }
    }

    fn repo_state_requirements(&self) -> RepoStateRequirements {
        self.repo_state_filter().requirements()
    }

    /// # Errors
    ///
    /// This function will return an error if the tokio runtime cannot be built or if the command fails.
    pub fn invoke(
        mut self,
        cancellation: &CancellationScope,
        output_is_terminal: bool,
    ) -> eyre::Result<CliOutput> {
        if let Some(command) = self.command.take() {
            cancellation.bail_if_cancelled()?;
            return match command {
                LocatorCommand::Source(args) => args.invoke(cancellation),
            };
        }
        let discovery_config = self.discovery_config();
        let discovery_query = self.discovery_query();
        let catalogue_requested = self.catalogue;
        let requested_format = self.global_args.output_format;
        let source_selection = crate::source_selection::SourceSelection::resolve(
            discovery_query.cargo_home.as_deref(),
            discovery_query.include_cargo_cache,
        )?;
        let format = if catalogue_requested {
            requested_format.unwrap_or(OutputFormat::Json)
        } else {
            requested_format.unwrap_or(if output_is_terminal {
                OutputFormat::Text
            } else {
                OutputFormat::Json
            })
        };
        let stream_text = format == OutputFormat::Text && !catalogue_requested;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .wrap_err("Failed to build tokio runtime")?;
        let result = runtime.block_on(cancellation.cancellable_scope(|cancellation| async move {
            cancellation.bail_if_cancelled()?;
            if stream_text {
                let use_color = should_color_text_output(output_is_terminal);
                let stdout = std::io::stdout();
                let mut stdout = stdout.lock();
                let mut writer = CancellableWriter::new(&mut stdout, &cancellation);
                crate::discovery::discover_project_records_with_query_and_sink(
                    discovery_config,
                    discovery_query,
                    &cancellation,
                    false,
                    |record| {
                        let line = format_stream_project_line(&record, use_color);
                        writeln!(writer, "{line}").wrap_err("failed writing discovery result")?;
                        writer
                            .flush()
                            .wrap_err("failed flushing discovery result")?;
                        Ok(())
                    },
                )
                .await?;
                return Ok(CliOutput::none());
            }
            let now = SystemTime::now();
            let records = crate::discovery::discover_project_records_with_query(
                discovery_config,
                discovery_query,
                &cancellation,
            )
            .await?;
            cancellation.bail_if_cancelled()?;
            if catalogue_requested {
                Ok(CliOutput::facet(crate::catalogue::Catalogue::from_records(
                    records,
                    SystemTime::now(),
                    discovery_config,
                    &source_selection,
                )))
            } else {
                let projects = records
                    .into_iter()
                    .map(|record| record.into_project_at(now))
                    .collect::<Vec<_>>();
                Ok(CliOutput::facet(projects))
            }
        }));
        if cancellation.is_cancelled() {
            runtime.shutdown_background();
        }
        result
    }
}

const ANSI_CYAN: &str = "\x1b[36m";
const ANSI_ORANGE: &str = "\x1b[38;5;208m";
const ANSI_RESET: &str = "\x1b[0m";

fn should_color_text_output(output_is_terminal: bool) -> bool {
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    if std::env::var_os("CLICOLOR_FORCE").is_some_and(|value| !value.is_empty() && value != "0") {
        return true;
    }
    output_is_terminal
}

fn format_stream_project_line(record: &DiscoveredProjectRecord, use_color: bool) -> String {
    if !use_color {
        return record.project.path_on_disk.clone();
    }
    let has_git = record
        .markers
        .iter()
        .any(|marker| matches!(marker.kind, MarkerKind::GitDirectory | MarkerKind::GitFile));
    if has_git {
        return format!("{ANSI_CYAN}{}{ANSI_RESET}", record.project.path_on_disk);
    }
    let has_cargo = record
        .markers
        .iter()
        .any(|marker| matches!(marker.kind, MarkerKind::CargoManifest));
    if has_cargo {
        return format!("{ANSI_ORANGE}{}{ANSI_RESET}", record.project.path_on_disk);
    }
    record.project.path_on_disk.clone()
}

#[cfg(test)]
fn matches_any_filter(
    record: &DiscoveredProjectRecord,
    names: &[String],
    authors: &[String],
    urls: &[String],
) -> bool {
    ProjectMetadataFilter::new(names.to_vec(), authors.to_vec(), urls.to_vec())
        .matches_record(record)
}

#[cfg(test)]
fn matches_repo_state_filters(record: &DiscoveredProjectRecord, cli: &Cli) -> bool {
    cli.repo_state_filter().matches_record(record)
}

#[cfg(test)]
fn matches_ahead_or_dirty(required: bool, record: &DiscoveredProjectRecord) -> bool {
    !required
        || record.project.is_ahead.unwrap_or(false)
        || record.project.is_dirty.unwrap_or(false)
}

#[cfg(test)]
fn matches_required_bool(required: bool, value: Option<bool>) -> bool {
    !required || value.unwrap_or(false)
}

fn activity_cutoff_from_now(value: Option<&str>, now: SystemTime) -> Option<SystemTime> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }

    humantime::parse_duration(value)
        .ok()
        .and_then(|duration| now.checked_sub(duration))
}

#[cfg(test)]
fn contains_any(values: &[String], filters: &[String]) -> bool {
    filters.iter().any(|filter| values.contains(filter))
}

// cli[command.surface.author-filter-case-insensitive-substring]
#[cfg(test)]
fn contains_any_case_insensitive_substring(values: &[String], filters: &[String]) -> bool {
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

#[cfg(test)]
fn contains_any_name(values: &[String], filters: &[String]) -> bool {
    values
        .iter()
        .any(|value| crate::discovery::name_matches_any_filter(value, filters))
}

#[cfg(test)]
fn normalize_name_for_matching(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '-' | '_' => '_',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::ANSI_CYAN;
    use super::ANSI_ORANGE;
    use super::ANSI_RESET;
    use super::Cli;
    use super::activity_cutoff_from_now;
    use super::contains_any;
    use super::contains_any_case_insensitive_substring;
    use super::contains_any_name;
    use super::format_stream_project_line;
    use super::matches_ahead_or_dirty;
    use super::matches_any_filter;
    use super::matches_repo_state_filters;
    use super::matches_required_bool;
    use super::normalize_name_for_matching;
    use crate::catalogue::MarkerEvidence;
    use crate::catalogue::MarkerKind;
    use crate::cli::global_args::GlobalArgs;
    use crate::discovery::DiscoveredProject;
    use crate::discovery::DiscoveredProjectRecord;
    use crate::discovery::RepoStateRequirements;
    use std::time::Duration;
    use std::time::SystemTime;

    #[test]
    fn unfiltered_cli_keeps_all_projects() {
        let project = sample_record();

        assert!(matches_any_filter(&project, &[], &[], &[]));
    }

    #[test]
    fn filters_match_when_any_requested_value_is_present() {
        let project = sample_record();

        assert!(matches_any_filter(
            &project,
            &["repo-name".to_owned()],
            &[],
            &[]
        ));
        assert!(matches_any_filter(
            &project,
            &[],
            &["Ada <ada@example.com>".to_owned()],
            &[]
        ));
        assert!(matches_any_filter(&project, &[], &["ada".to_owned()], &[]));
        assert!(matches_any_filter(
            &project,
            &[],
            &["EXAMPLE.COM".to_owned()],
            &[]
        ));
        assert!(matches_any_filter(
            &project,
            &[],
            &[],
            &["https://example.com".to_owned()]
        ));
        assert!(matches_any_filter(
            &project,
            &["missing".to_owned()],
            &["Ada <ada@example.com>".to_owned()],
            &[]
        ));
    }

    #[test]
    fn filters_reject_projects_without_any_requested_values() {
        let project = sample_record();

        assert!(!matches_any_filter(
            &project,
            &["missing".to_owned()],
            &["Unknown <unknown@example.com>".to_owned()],
            &["https://other.example.com".to_owned()]
        ));
    }

    #[test]
    fn repo_state_filters_are_conjunctive() {
        let mut project = sample_record();
        project.project.is_dirty = Some(true);
        project.project.is_ahead = Some(false);
        project.has_upstream = Some(false);

        let mut cli = sample_cli();
        cli.name = vec!["repo-name".to_owned()];
        cli.dirty = true;
        cli.no_upstream = true;

        assert!(matches_any_filter(
            &project,
            &cli.name,
            &cli.author,
            &cli.url
        ));
        assert!(matches_repo_state_filters(&project, &cli));

        cli.ahead = true;
        assert!(!matches_repo_state_filters(&project, &cli));
    }

    #[test]
    fn ahead_or_dirty_accepts_either_state() {
        let mut project = sample_record();
        project.project.is_dirty = Some(false);
        project.project.is_ahead = Some(true);

        assert!(matches_ahead_or_dirty(true, &project));

        project.project.is_ahead = Some(false);
        assert!(!matches_ahead_or_dirty(true, &project));
        assert!(matches_ahead_or_dirty(false, &project));
    }

    #[test]
    fn required_bool_rejects_unknown_state() {
        assert!(matches_required_bool(false, None));
        assert!(matches_required_bool(true, Some(true)));
        assert!(!matches_required_bool(true, Some(false)));
        assert!(!matches_required_bool(true, None));
    }

    #[test]
    fn repo_state_requirements_only_request_needed_state() {
        let cli = sample_cli();
        assert_eq!(
            cli.repo_state_requirements(),
            RepoStateRequirements::default()
        );

        let mut cli = sample_cli();
        cli.dirty = true;
        assert_eq!(
            cli.repo_state_requirements(),
            RepoStateRequirements {
                dirty: true,
                ahead: false,
                upstream: false,
            }
        );

        let mut cli = sample_cli();
        cli.ahead_or_dirty = true;
        assert_eq!(
            cli.repo_state_requirements(),
            RepoStateRequirements {
                dirty: true,
                ahead: true,
                upstream: false,
            }
        );

        let mut cli = sample_cli();
        cli.no_upstream = true;
        assert_eq!(
            cli.repo_state_requirements(),
            RepoStateRequirements {
                dirty: false,
                ahead: false,
                upstream: true,
            }
        );
    }

    #[test]
    fn contains_any_uses_exact_membership() {
        assert!(contains_any(&["repo".to_owned()], &["repo".to_owned()]));
        assert!(!contains_any(&["repo".to_owned()], &["rep".to_owned()]));
    }

    #[test]
    fn author_filters_use_case_insensitive_substring_matching() {
        assert!(contains_any_case_insensitive_substring(
            &["Ada Lovelace <ada@example.com>".to_owned()],
            &["lovelace".to_owned()]
        ));
        assert!(contains_any_case_insensitive_substring(
            &["Ada Lovelace <ada@example.com>".to_owned()],
            &["ADA@EXAMPLE".to_owned()]
        ));
        assert!(!contains_any_case_insensitive_substring(
            &["Ada Lovelace <ada@example.com>".to_owned()],
            &["grace".to_owned()]
        ));
        assert!(!contains_any_case_insensitive_substring(
            &["Ada Lovelace <ada@example.com>".to_owned()],
            &["   ".to_owned()]
        ));
    }

    #[test]
    fn contains_any_name_normalizes_dashes_and_underscores() {
        assert!(contains_any_name(
            &["rc-zip".to_owned()],
            &["rc_zip".to_owned()]
        ));
        assert!(contains_any_name(
            &["rc_zip".to_owned()],
            &["rc-zip".to_owned()]
        ));
        assert!(!contains_any_name(
            &["rczip".to_owned()],
            &["rc_zip".to_owned()]
        ));
        assert!(contains_any_name(
            &["obs-studio".to_owned()],
            &["obs".to_owned()]
        ));
        assert!(contains_any_name(&["OBS".to_owned()], &["obs".to_owned()]));
        assert!(!contains_any_name(
            &["studio".to_owned()],
            &["obs".to_owned()]
        ));
    }

    #[test]
    fn normalize_name_for_matching_only_rewrites_dash_and_underscore() {
        assert_eq!(normalize_name_for_matching("rc-zip"), "rc_zip");
        assert_eq!(normalize_name_for_matching("rc_zip"), "rc_zip");
        assert_eq!(normalize_name_for_matching("Rc.Zip"), "Rc.Zip");
    }

    #[test]
    fn activity_cutoff_parses_humantime_relative_to_now() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_hours(120);
        let cutoff =
            activity_cutoff_from_now(Some("1day"), now).expect("humantime value should parse");

        assert_eq!(cutoff, now - Duration::from_hours(24));
    }

    #[test]
    fn activity_cutoff_ignores_empty_or_invalid_values() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10);

        assert_eq!(activity_cutoff_from_now(Some("   "), now), None);
        assert_eq!(activity_cutoff_from_now(Some("not-a-duration"), now), None);
        assert_eq!(activity_cutoff_from_now(None, now), None);
    }

    #[test]
    fn stream_line_colors_git_cyan_and_cargo_only_orange() {
        let mut git_only = sample_record();
        git_only.project.path_on_disk = r"D:\Repos\Games\Cursor-Hero".to_owned();
        git_only.markers.push(MarkerEvidence {
            kind: MarkerKind::GitDirectory,
            path: r"D:\Repos\Games\Cursor-Hero\.git".to_owned(),
        });
        assert_eq!(
            format_stream_project_line(&git_only, true),
            format!(r"{ANSI_CYAN}D:\Repos\Games\Cursor-Hero{ANSI_RESET}")
        );
        assert_eq!(
            format_stream_project_line(&git_only, false),
            r"D:\Repos\Games\Cursor-Hero"
        );

        let mut git_and_cargo = git_only.clone();
        git_and_cargo.markers.push(MarkerEvidence {
            kind: MarkerKind::CargoManifest,
            path: r"D:\Repos\Games\Cursor-Hero\Cargo.toml".to_owned(),
        });
        assert_eq!(
            format_stream_project_line(&git_and_cargo, true),
            format!(r"{ANSI_CYAN}D:\Repos\Games\Cursor-Hero{ANSI_RESET}")
        );

        let mut git_file = sample_record();
        git_file.project.path_on_disk = r"D:\Repos\Worktrees\sfm".to_owned();
        git_file.markers.push(MarkerEvidence {
            kind: MarkerKind::GitFile,
            path: r"D:\Repos\Worktrees\sfm\.git".to_owned(),
        });
        assert_eq!(
            format_stream_project_line(&git_file, true),
            format!(r"{ANSI_CYAN}D:\Repos\Worktrees\sfm{ANSI_RESET}")
        );

        let mut cargo_only = sample_record();
        cargo_only.project.path_on_disk =
            r"D:\Repos\Games\Cursor-Hero\crates\sprint_tool_types".to_owned();
        cargo_only.markers.push(MarkerEvidence {
            kind: MarkerKind::CargoManifest,
            path: r"D:\Repos\Games\Cursor-Hero\crates\sprint_tool_types\Cargo.toml".to_owned(),
        });
        assert_eq!(
            format_stream_project_line(&cargo_only, true),
            format!(
                r"{ANSI_ORANGE}D:\Repos\Games\Cursor-Hero\crates\sprint_tool_types{ANSI_RESET}"
            )
        );
        assert_eq!(
            format_stream_project_line(&cargo_only, false),
            r"D:\Repos\Games\Cursor-Hero\crates\sprint_tool_types"
        );
    }

    fn sample_record() -> DiscoveredProjectRecord {
        DiscoveredProjectRecord {
            project: DiscoveredProject {
                path_on_disk: String::new(),
                names: vec!["repo_name".to_owned()],
                outlinks: vec!["https://example.com".to_owned()],
                authors: vec!["Ada <ada@example.com>".to_owned()],
                last_activity_on: None,
                last_activity_ago: None,
                is_dirty: None,
                dirty_reason: None,
                is_ahead: None,
                ahead_reason: None,
            },
            newest_branch_activity_at: None,
            has_upstream: None,
            ..Default::default()
        }
    }

    fn sample_cli() -> Cli {
        Cli {
            command: None,
            catalogue: false,
            include_cargo_cache: false,
            cargo_home: None,
            global_args: GlobalArgs::default(),
            name: Vec::new(),
            author: Vec::new(),
            url: Vec::new(),
            activity: None,
            ahead: false,
            dirty: false,
            ahead_or_dirty: false,
            no_upstream: false,
            enrichment_max_in_flight: None,
            author_min_commits: None,
            author_scan_budget_ms: None,
            author_scan_chunk_size: None,
            builtins: figue::FigueBuiltins::default(),
        }
    }
}
