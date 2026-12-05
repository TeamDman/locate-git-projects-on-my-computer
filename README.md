# locate-git-projects-on-my-computer

Locate source projects on disk by combining git repository signals with package metadata discovered from files such as `Cargo.toml`.

The current implementation uses `teamy-mft` as the indexed discovery backend, then enriches each discovered project path with git metadata from `gix` and Cargo metadata from `facet-toml`.

## Current Status

The first real implementation slice is in place.

- indexed discovery comes from Teamy MFT search indexes
- `.git` and `Cargo.toml` markers are merged by project directory
- indexed `.git` files are accepted for linked worktrees and submodules; successfully opened Git topology is recorded in the opt-in catalogue
- projects under the resolved Cargo home are excluded unless `--include-cargo-cache` is supplied
- git remotes, git author identities, and last observed branch activity are gathered with `gix`
- git dirty/ahead state is gathered with `gix`
- Cargo package names, links, and authors are gathered from `Cargo.toml`
- optional metadata and repo-state filters narrow the emitted results

## Usage

Run these examples from this repository's checkout. `cargo run --` builds and runs the local source; it does not replace an executable already installed in `PATH`. Check an installed command with `Get-Command locate-git-projects-on-my-computer`, `--version` and `--help` before assuming it has the local prototype's options. Compare the revision and build time, since different builds currently share version `0.2.0`.

Run the default discovery command:

```powershell
cargo run --
```

This requires Teamy MFT synced index data to be available.

Start with help before running discovery:

```powershell
cargo run -- --help
cargo run -- source propose --help
```

Emit a versioned local catalogue with marker origin and explicit coverage limits:

```powershell
cargo run -- --catalogue --name example-project
```

The default output remains the existing JSON array. `--catalogue` emits an object with top-level `version: 1`, build provenance, coverage and `projects`. Entries retain `.git` directory/file and Cargo-manifest markers, opened worktree/Git/common-directory topology, bounded author metadata, and unknown dirty/ahead state. Nested packages can share `containing_checkout`; this association uses only emitted checkouts. A project count is not a repository count. Old JSON cannot recover marker origin.

`--catalogue` selects the JSON output shape; it does not refresh the MFT index or save a persistent catalogue by itself. `--name` filters results and does not restrict the discovery/enrichment scope to matching directories.

Look for an existing checkout first. Opt into cached dependency source when needed:

```powershell
cargo run -- --catalogue --name example-crate --include-cargo-cache
cargo run -- --catalogue --include-cargo-cache --cargo-home 'D:\ToolCaches\cargo'
```

`--cargo-home` changes source selection for this invocation only. Otherwise the tool resolves `CARGO_HOME`, falling back to the user's `.cargo` directory. By default the entire resolved home is excluded **before enrichment**. It does not exclude every historical cache elsewhere by filename pattern. The catalogue distinguishes `cached_crate_source` (`registry/src`), `cached_git_checkout` (`git/checkouts`) and other locations within that home. Cargo's internal layout can change. Verify a cache's version/revision against the consuming lockfile before using it as dependency evidence; the locator does not perform that comparison. Cached sources are not necessarily an authored project or independent repository. Credentials and Cargo configuration are not source-marker inputs.

Propose a clone destination without cloning, checking the destination, querying visibility or creating directories:

```powershell
cargo run -- source propose --repo-url https://github.com/example/project.git --clone-root 'D:\Repos'
```

This emits version 1 inert JSON using host/namespace/project components beneath the explicit absolute root. HTTPS, `ssh://git@host/...` and `git@host:namespace/project` are supported. Credentials, query strings, traversal and encoded separators are rejected; unsafe filename characters and Windows reserved names are encoded. Existence, visibility and compatibility with the target tools' full-path limits remain unknown. The command does not inspect existing sources or apply the proposal. A Cargo `repository` field and Git remote URLs supply repository hints; homepage/documentation URLs remain generic outlinks and do not identify clone sources.

Indexed discovery uses the published Teamy MFT index with unknown freshness/completeness, without recursive fallback or cache refresh. Git files must be in that index and open successfully. Bare repositories and all external/shared Git storage are not comprehensively discovered. A public-looking remote never classifies local ignored files or author metadata as public. Keep emitted catalogues local until their contents have been reviewed.

Write logs to disk while keeping human-readable logs on stderr:

```powershell
cargo run -- --log-file .\logs
```

Filter the emitted projects by exact discovered metadata values:

```powershell
cargo run -- --name locate-git-projects-on-my-computer --author "TeamDman" --url https://github.com/TeamDman/locate-git-projects-on-my-computer
```

Filter by repository state:

```powershell
cargo run -- --dirty
cargo run -- --ahead
cargo run -- --ahead-or-dirty
cargo run -- --no-upstream
```

Repo-state filters combine with metadata filters by conjunction. For example, `--author TeamDman --dirty` keeps projects that match the author filter and are dirty.

Dirty means staged changes, unstaged tracked changes, or untracked non-ignored files. Ahead means at least one local commit is not reachable from any remote ref. `--no-upstream` is a separate current-branch upstream filter and does not imply `--ahead`.

## Output Shape

The default command emits a pretty-printed JSON array. Each element is intended to represent one discovered on-disk project entry with:

- `path_on_disk`
- `names`
- `outlinks`
- `authors`
- `last_activity_on`
- `last_activity_ago`
- `is_dirty`
- `dirty_reason`
- `is_ahead`
- `ahead_reason`

## Environment Variables

- `LOCATE_GIT_PROJECTS_ON_MY_COMPUTER_HOME_DIR`: overrides the resolved application home directory
- `LOCATE_GIT_PROJECTS_ON_MY_COMPUTER_CACHE_DIR`: overrides the resolved cache directory
- `TEAMY_MFT_SYNC_DIR`: overrides the Teamy MFT sync directory used for indexed discovery
- `CARGO_HOME`: selects the Cargo home excluded by default; `--cargo-home` overrides it for source selection only
- `RUST_LOG`: provides a tracing filter when `--log-filter` is not supplied

## Quality Gate

```powershell
./check-all.ps1
```

## Tracy Profiling

```powershell
./run-tracing.ps1
```
