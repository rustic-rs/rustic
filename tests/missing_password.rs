//! Runs `rustic` without a password where it cannot ask for one, as stderr is not a terminal.

use std::path::Path;

use assert_cmd::Command;
use predicates::str::contains;
use rstest::rstest;
use rustic_testing::TestResult;
use tempfile::tempdir;

fn rustic_runner(empty_profile: &Path, repo_dir: &Path) -> Command {
    let mut runner = Command::new(env!("CARGO_BIN_EXE_rustic"));
    runner
        .env_remove("RUSTIC_PASSWORD")
        .env_remove("RUSTIC_PASSWORD_FILE")
        .env_remove("RUSTIC_PASSWORD_COMMAND")
        .env_remove("RUSTIC_KEY")
        .env_remove("RUSTIC_KEY_FILE")
        .env_remove("RUSTIC_KEY_COMMAND")
        .arg("--use-profile")
        .arg(empty_profile)
        .arg("-r")
        .arg(repo_dir)
        .args(["--no-progress", "--no-cache"]);
    runner
}

#[rstest]
#[case::init("new-repo", &["init"], "`password-file`")]
#[case::open("repo", &["snapshots"], "`password-file`")]
#[case::new_key("repo", &["--password", "test", "key", "add"], "`--new-password-file`")]
fn missing_password_is_reported(
    #[case] repo: &str,
    #[case] args: &[&str],
    #[case] option: &str,
) -> TestResult<()> {
    let dir = tempdir()?;
    let profile = dir.path().join("empty.toml");
    std::fs::write(&profile, "")?;
    rustic_runner(&profile, &dir.path().join("repo"))
        .args(["--password", "test", "init"])
        .assert()
        .success();

    rustic_runner(&profile, &dir.path().join(repo))
        .args(args)
        .assert()
        .failure()
        .stderr(contains("no password given"))
        .stderr(contains(option));
    Ok(())
}
