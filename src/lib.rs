pub mod catalogue;
pub mod cli;
pub mod discovery;
pub mod logging_init;
pub mod paths;
pub mod source_selection;
#[cfg(windows)]
mod windows_startup;

use crate::cli::Cli;
use chrono::DateTime;
use chrono::Local;
use chrono::Utc;
use std::io::IsTerminal;
use std::io::Write;
use std::io::{self};
use teamy_cancellation::CtrlCHandler;

/// Version string components embedded by Cargo and the build script.
pub const APP_SEMVER: &str = env!("CARGO_PKG_VERSION");
pub const APP_GIT_REVISION: &str = env!("GIT_REVISION");
pub const APP_BUILD_UNIX_MS: &str = env!("BUILD_UNIX_MS");

fn version() -> String {
    let built_at = APP_BUILD_UNIX_MS
        .parse::<i64>()
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map_or_else(
            || String::from("unknown build time"),
            |timestamp| {
                timestamp
                    .with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M:%S %Z")
                    .to_string()
            },
        );

    format!("{APP_SEMVER} (rev {APP_GIT_REVISION}, built {built_at})")
}

/// Entrypoint for the program.
///
/// # Errors
///
/// This function will return an error if `color_eyre` installation, CLI parsing, logging initialization, cancellation setup, or command execution fails.
///
/// # Panics
///
/// Panics if the CLI schema is invalid (should never happen with correct code).
pub fn main() -> eyre::Result<()> {
    // Install color_eyre for better error reports
    color_eyre::install()?;
    let cancellation_token = CtrlCHandler::default().install()?;

    #[cfg(windows)]
    {
        // Enable ANSI support on Windows
        // This fails in a pipe scenario, so we ignore the error
        let _ = windows_startup::enable_ansi_support();

        // Warn if UTF-8 is not enabled on Windows
        #[cfg(windows)]
        windows_startup::warn_if_utf8_not_enabled();
    };

    // Parse command line arguments using figue
    // This pinned Figue cohort represents missing required arguments as Help.
    // Its corrected-usage suggestion distinguishes those errors from explicit help.
    let version = version();
    let outcome = figue::Driver::new(
        figue::builder::<Cli>()
            .expect("schema should be valid")
            .cli(move |cli| cli.args_os(std::env::args_os().skip(1)).strict())
            .help(move |help| {
                help.version(version)
                    .include_implementation_source_file(true)
                    .include_implementation_git_url(
                        "TeamDman/locate-git-projects-on-my-computer",
                        env!("GIT_REVISION"),
                    )
            })
            .build(),
    )
    .run();
    let cli: Cli = match outcome.into_result() {
        Ok(output) => output.value,
        Err(figue::DriverError::Help {
            text,
            suggestion: Some(suggestion),
        }) => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "{text}");
            let _ = writeln!(stderr, "{}", suggestion.render_pretty());
            std::process::exit(2);
        }
        Err(error) => figue::DriverOutcome::err(error).unwrap(),
    };

    let _stop_after_duration_thread = cli
        .global_args
        .stop_after
        .start_stop_after_duration_thread(cancellation_token.clone())?;

    // Initialize logging
    logging_init::init_logging(&cli.global_args, cancellation_token.clone())?;

    // Invoke whatever command was requested and render its output once at the top level
    let requested_output_format = cli.global_args.output_format;
    cancellation_token.with_scope(|cancellation| {
        let stdout = io::stdout();
        let output_is_terminal = stdout.is_terminal();
        let output = cli.invoke(&cancellation, output_is_terminal)?;
        cancellation.bail_if_cancelled()?;
        output.emit_to(
            &mut stdout.lock(),
            requested_output_format,
            output_is_terminal,
            &cancellation,
        )?;
        cancellation.bail_if_cancelled()?;
        Ok(())
    })
}
