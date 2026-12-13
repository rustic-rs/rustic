//! Integration tests for `forget` snapshot filtering options.

use std::path::Path;

use assert_cmd::Command;
use rustic_testing::TestResult;
use serde_json::Value;
use tempfile::{TempDir, tempdir};

fn rustic_runner(empty_profile: &Path, repo_dir: &Path) -> Command {
    let mut runner = Command::new(env!("CARGO_BIN_EXE_rustic"));
    runner
        .arg("--use-profile")
        .arg(empty_profile)
        .arg("-r")
        .arg(repo_dir)
        .args(["--password", "test", "--no-progress", "--no-cache"]);
    runner
}

fn setup_repo_with_source() -> TestResult<(
    TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
)> {
    let temp_dir = tempdir()?;
    let empty_profile = temp_dir.path().join("empty.toml");
    std::fs::write(&empty_profile, "")?;
    let repo_dir = temp_dir.path().join("repo");
    let source = temp_dir.path().join("source");
    std::fs::create_dir(&source)?;
    std::fs::write(source.join("file.txt"), "hello")?;

    rustic_runner(&empty_profile, &repo_dir)
        .arg("init")
        .assert()
        .success();

    Ok((temp_dir, empty_profile, repo_dir, source))
}

fn create_backup(
    empty_profile: &Path,
    repo_dir: &Path,
    source: &Path,
    host: &str,
) -> TestResult<()> {
    rustic_runner(empty_profile, repo_dir)
        .args(["backup", "--host", host])
        .arg(source)
        .assert()
        .success();
    Ok(())
}

fn write_profile(
    dir: &Path,
    name: &str,
    repo_dir: &Path,
    extra_toml: &str,
) -> TestResult<std::path::PathBuf> {
    let profile_path = dir.join(name);
    let repo_str = serde_json::to_string(&repo_dir.to_string_lossy())?;
    let content = format!(
        "[repository]\nrepository = {repo_str}\npassword = \"test\"\nno-cache = true\n\n[global]\nno-progress = true\n\n{extra_toml}\n"
    );
    std::fs::write(&profile_path, content)?;
    Ok(profile_path)
}

fn run_forget_json(args: &[&str]) -> TestResult<Vec<Value>> {
    let output = Command::new(env!("CARGO_BIN_EXE_rustic"))
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "forget failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn test_forget_config_filter_hosts_grouped() -> TestResult<()> {
    let (temp_dir, empty_profile, repo_dir, source) = setup_repo_with_source()?;

    create_backup(&empty_profile, &repo_dir, &source, "a")?;
    create_backup(&empty_profile, &repo_dir, &source, "a")?;
    create_backup(&empty_profile, &repo_dir, &source, "b")?;
    create_backup(&empty_profile, &repo_dir, &source, "b")?;

    let profile = write_profile(
        temp_dir.path(),
        "forget-filter.toml",
        &repo_dir,
        r#"
[forget]
filter-hosts = ["a"]
keep-last = 1
"#,
    )?;
    let profile_str = profile.to_string_lossy();

    // Dry-run should only consider host "a" and plan to remove 1 snapshot.
    let groups = run_forget_json(&["-P", &profile_str, "--dry-run", "forget", "--json"])?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["group_key"]["hostname"], "a");
    let items = groups[0]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items
            .iter()
            .filter(|item| item["keep"] == Value::Bool(false))
            .count(),
        1
    );

    // Real forget should remove 1 snapshot from host "a" and leave both host "b" snapshots intact.
    Command::new(env!("CARGO_BIN_EXE_rustic"))
        .args(["-P", &profile_str, "forget"])
        .assert()
        .success();

    let snaps_out = rustic_runner(&empty_profile, &repo_dir)
        .args(["snapshots", "--json"])
        .output()?;
    assert!(snaps_out.status.success());
    let snap_groups: Vec<Value> = serde_json::from_slice(&snaps_out.stdout)?;
    let mut counts_by_host = std::collections::BTreeMap::new();
    for group in snap_groups {
        let host = group["group_key"]["hostname"].as_str().unwrap().to_string();
        let count = group["snapshots"].as_array().unwrap().len();
        *counts_by_host.entry(host).or_insert(0) += count;
    }
    assert_eq!(counts_by_host.get("a"), Some(&1));
    assert_eq!(counts_by_host.get("b"), Some(&2));

    Ok(())
}

#[test]
fn test_forget_config_filter_ids_latest() -> TestResult<()> {
    let (temp_dir, empty_profile, repo_dir, source) = setup_repo_with_source()?;

    create_backup(&empty_profile, &repo_dir, &source, "a")?;
    create_backup(&empty_profile, &repo_dir, &source, "b")?;

    let profile = write_profile(
        temp_dir.path(),
        "forget-latest.toml",
        &repo_dir,
        r#"
[forget]
filter-hosts = ["a"]
"#,
    )?;
    let profile_str = profile.to_string_lossy();

    // Even though host "b" is newer, "latest" should resolve against [forget].filter-hosts = ["a"].
    let groups = run_forget_json(&[
        "-P",
        &profile_str,
        "--dry-run",
        "forget",
        "--json",
        "latest",
    ])?;
    assert_eq!(groups.len(), 1);
    let items = groups[0]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["snapshot"]["hostname"], "a");
    assert_eq!(items[0]["keep"], Value::Bool(false));

    Ok(())
}

#[test]
fn test_forget_config_filter_last_post_process() -> TestResult<()> {
    let (temp_dir, empty_profile, repo_dir, source) = setup_repo_with_source()?;

    create_backup(&empty_profile, &repo_dir, &source, "a")?;
    create_backup(&empty_profile, &repo_dir, &source, "a")?;
    create_backup(&empty_profile, &repo_dir, &source, "a")?;

    let profile = write_profile(
        temp_dir.path(),
        "forget-last.toml",
        &repo_dir,
        r#"
[forget]
filter-last = "1"
keep-none = true
"#,
    )?;
    let profile_str = profile.to_string_lossy();

    // filter-last in [forget] should post-process each group down to 1 snapshot.
    let groups = run_forget_json(&["-P", &profile_str, "--dry-run", "forget", "--json"])?;
    assert_eq!(groups.len(), 1);
    let items = groups[0]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["keep"], Value::Bool(false));

    Ok(())
}

#[test]
fn test_forget_config_filter_precedence() -> TestResult<()> {
    let (temp_dir, empty_profile, repo_dir, source) = setup_repo_with_source()?;

    create_backup(&empty_profile, &repo_dir, &source, "a")?;
    create_backup(&empty_profile, &repo_dir, &source, "a")?;
    create_backup(&empty_profile, &repo_dir, &source, "b")?;
    create_backup(&empty_profile, &repo_dir, &source, "b")?;
    create_backup(&empty_profile, &repo_dir, &source, "c")?;
    create_backup(&empty_profile, &repo_dir, &source, "c")?;

    let profile = write_profile(
        temp_dir.path(),
        "forget-precedence.toml",
        &repo_dir,
        r#"
[snapshot-filter]
filter-hosts = ["a"]

[forget]
filter-hosts = ["b"]
keep-last = 1
"#,
    )?;
    let profile_str = profile.to_string_lossy();

    // [forget] filter overrides [snapshot-filter]
    let groups = run_forget_json(&["-P", &profile_str, "--dry-run", "forget", "--json"])?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["group_key"]["hostname"], "b");

    // CLI --filter-host before `forget` overrides [forget]
    let groups = run_forget_json(&[
        "-P",
        &profile_str,
        "--filter-host",
        "c",
        "--dry-run",
        "forget",
        "--json",
    ])?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["group_key"]["hostname"], "c");

    // CLI --filter-host after `forget` overrides [forget]
    let groups = run_forget_json(&[
        "-P",
        &profile_str,
        "--dry-run",
        "forget",
        "--filter-host",
        "c",
        "--json",
    ])?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["group_key"]["hostname"], "c");

    Ok(())
}
