use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_locate-git-projects-on-my-computer"))
        .args(args)
        .output()
        .expect("run fixture-only CLI command")
}

#[test]
fn explicit_nested_help_succeeds_and_describes_inert_proposals() {
    let output = run(&["source", "propose", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("--clone-root"));
    assert!(help.contains("--repo-url"));
    assert!(help.contains("No network"));
}

#[test]
fn missing_proposal_root_is_a_usage_error_not_successful_help() {
    let output = run(&[
        "source",
        "propose",
        "--repo-url",
        "https://github.com/example/project",
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stdout, Vec::<u8>::new());
    assert!(String::from_utf8_lossy(&output.stderr).contains("clone-root"));
}

#[test]
fn missing_proposal_url_is_a_usage_error_not_successful_help() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/inert-proposal-fixture");
    let output = run(&[
        "source",
        "propose",
        "--clone-root",
        root.to_str().expect("fixture path"),
    ]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stdout, Vec::<u8>::new());
    assert!(String::from_utf8_lossy(&output.stderr).contains("repo-url"));
}

#[test]
fn proposal_does_not_create_the_destination() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/inert-proposal-fixture");
    let destination = root.join("github.com/example/project");
    assert!(!destination.exists());
    let output = run(&[
        "source",
        "propose",
        "--repo-url",
        "https://github.com/example/project.git",
        "--clone-root",
        root.to_str().expect("fixture path"),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = String::from_utf8_lossy(&output.stdout);
    assert!(json.contains("\"version\": 1"));
    assert!(json.contains("unknown_not_checked"));
    assert!(!destination.exists());
}
