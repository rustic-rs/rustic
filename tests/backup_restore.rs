//! Rustic Integration Test for Backups and Restore
//!
//! Runs the application as a subprocess and asserts its
//! output for the `init`, `backup`, `restore`, `check`,
//! and `snapshots` command
//!
//! You can run them with 'nextest':
//! `cargo nextest run -E 'test(backup)'`.

#[cfg(unix)]
use std::os::unix::fs::symlink;

use dircmp::Comparison;
use tempfile::{TempDir, tempdir};

use assert_cmd::Command;
use predicates::prelude::{PredicateBooleanExt, predicate};

mod repositories;
use repositories::src_snapshot;

use rustic_testing::TestResult;

pub fn rustic_runner(temp_dir: &TempDir) -> TestResult<Command> {
    let password = "test";
    let repo_dir = temp_dir.path().join("repo");

    let mut runner = Command::new(env!("CARGO_BIN_EXE_rustic"));

    runner
        .arg("-r")
        .arg(repo_dir)
        .arg("--password")
        .arg(password)
        .arg("--no-progress");

    Ok(runner)
}

fn setup() -> TestResult<TempDir> {
    let temp_dir = tempdir()?;
    rustic_runner(&temp_dir)?
        .args(["init"])
        .assert()
        .success()
        .stderr(predicate::str::contains("successfully created."))
        .stderr(predicate::str::contains("successfully added."));

    Ok(temp_dir)
}

#[test]
fn output_templates_streamed_and_json() -> TestResult<()> {
    let temp_dir = setup()?;
    let source = temp_dir.path().join("source");
    let templates = temp_dir.path().join("templates");
    std::fs::create_dir(&source)?;
    std::fs::create_dir(&templates)?;
    std::fs::write(source.join("item"), "data")?;
    rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(&source)
        .assert()
        .success();

    std::fs::write(
        templates.join("output_ls.j2"),
        "{% if kind == 'entry' %}entry:{{ path }}{% else %}total:{{ files }}{% endif %}",
    )?;
    let output = rustic_runner(&temp_dir)?
        .arg("--template-path")
        .arg(&templates)
        .args(["ls", "--recursive", "--summary", "latest"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("entry:") && stdout.contains("item"));
    assert!(stdout.contains("total:1"));

    std::fs::write(templates.join("output_ls.j2"), "{% invalid %}")?;
    let output = rustic_runner(&temp_dir)?
        .arg("--template-path")
        .arg(&templates)
        .args(["ls", "--json", "latest"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    rustic_runner(&temp_dir)?
        .arg("--template-path")
        .arg(&templates)
        .args(["ls", "latest"])
        .assert()
        .failure();
    Ok(())
}

#[test]
fn output_templates_long_listing_and_diff() -> TestResult<()> {
    let temp_dir = setup()?;
    let source = temp_dir.path().join("source");
    let templates = temp_dir.path().join("templates");
    std::fs::create_dir(&source)?;
    std::fs::create_dir(&templates)?;
    std::fs::write(source.join("item"), "first")?;
    rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(&source)
        .assert()
        .success();
    rustic_runner(&temp_dir)?
        .args(["ls", "--long", "--recursive", "latest"])
        .assert()
        .success()
        .stdout(predicate::str::contains("item"));
    std::fs::write(source.join("item"), "second")?;
    rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(&source)
        .assert()
        .success();
    std::fs::write(
        templates.join("output_diff.j2"),
        "{% if kind == 'entry' %}change:{{ change }}:{{ path }}{% else %}files:{{ statistics.files.changed }}{% endif %}",
    )?;
    rustic_runner(&temp_dir)?
        .arg("--template-path")
        .arg(&templates)
        .args(["diff", "latest~1", "latest"])
        .assert()
        .success()
        .stdout(predicate::str::contains("change:M:"))
        .stdout(predicate::str::contains("files:1"));
    Ok(())
}

#[test]
fn output_templates_find_list_and_restore() -> TestResult<()> {
    let temp_dir = setup()?;
    let source = temp_dir.path().join("source");
    let templates = temp_dir.path().join("templates");
    std::fs::create_dir(&source)?;
    std::fs::create_dir(&templates)?;
    std::fs::write(source.join("item"), "data")?;
    rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(&source)
        .assert()
        .success();

    rustic_runner(&temp_dir)?
        .args(["find", "--glob", "item"])
        .assert()
        .success()
        .stdout(predicate::str::contains("found in"))
        .stdout(predicate::str::contains("item"));
    rustic_runner(&temp_dir)?
        .args(["list", "snapshots"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
    rustic_runner(&temp_dir)?
        .args(["key", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("User"));
    rustic_runner(&temp_dir)?
        .args(["--dry-run", "rewrite", "latest"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Would have rewritten the following snapshots:",
        ));
    rustic_runner(&temp_dir)?
        .args(["restore", "latest"])
        .arg(temp_dir.path().join("restored-default"))
        .assert()
        .success()
        .stdout(predicate::str::contains("Files:"))
        .stdout(predicate::str::contains("restore done."));

    std::fs::write(
        templates.join("output_find.j2"),
        "{% if kind == 'entry' %}found-path:{{ path }}{% else %}{{ kind }}{% endif %}",
    )?;
    rustic_runner(&temp_dir)?
        .arg("--template-path")
        .arg(&templates)
        .args(["find", "--glob", "item"])
        .assert()
        .success()
        .stdout(predicate::str::contains("found-path:"))
        .stdout(predicate::str::contains("item"));

    std::fs::write(templates.join("output_list.j2"), "{{ kind }}:{{ id }}")?;
    rustic_runner(&temp_dir)?
        .arg("--template-path")
        .arg(&templates)
        .args(["list", "snapshots"])
        .assert()
        .success()
        .stdout(predicate::str::contains("snapshots:"));

    std::fs::write(
        templates.join("output_restore.j2"),
        "{% if kind == 'summary' %}restore-files:{{ files_restore }}{% else %}complete{% endif %}",
    )?;
    rustic_runner(&temp_dir)?
        .arg("--template-path")
        .arg(&templates)
        .args(["restore", "latest"])
        .arg(temp_dir.path().join("restored"))
        .assert()
        .success()
        .stdout(predicate::str::contains("restore-files:1"))
        .stdout(predicate::str::contains("complete"));
    Ok(())
}

#[test]
fn test_backup_and_check_passes() -> TestResult<()> {
    let temp_dir = setup()?;
    let backup = src_snapshot()?.into_path();

    {
        // Run `backup` for the first time
        rustic_runner(&temp_dir)?
            .arg("backup")
            .arg(backup.path())
            .assert()
            .success()
            .stderr(predicate::str::contains("successfully saved."));
    }

    {
        // Run `snapshots`
        rustic_runner(&temp_dir)?
            .arg("snapshots")
            .assert()
            .success()
            .stdout(predicate::str::contains("total: 1 snapshot(s)"));
    }

    {
        // Run `backup` a second time
        rustic_runner(&temp_dir)?
            .arg("backup")
            .arg(backup.path())
            .assert()
            .success()
            .stderr(predicate::str::contains("Added to the repo: 0 B"))
            .stderr(predicate::str::contains("successfully saved."));
    }

    {
        // Run `snapshots` a second time
        rustic_runner(&temp_dir)?
            .arg("snapshots")
            .assert()
            .success()
            .stdout(predicate::str::contains("total: 2 snapshot(s)"));
    }

    {
        // Run `check --read-data`
        rustic_runner(&temp_dir)?
            .args(["check", "--read-data"])
            .assert()
            .success()
            .stderr(predicate::str::contains("WARN").not())
            .stderr(predicate::str::contains("ERROR").not());
    }

    Ok(())
}

#[cfg(unix)]
#[test]
fn diff_reports_unchanged_symlinks_as_identical() -> TestResult<()> {
    let temp_dir = setup()?;
    let source = temp_dir.path().join("source");
    std::fs::create_dir(&source)?;
    std::fs::write(source.join("target.txt"), "target")?;
    symlink("target.txt", source.join("link.txt"))?;

    rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(&source)
        .assert()
        .success();

    std::fs::write(source.join("added.txt"), "added")?;

    rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(&source)
        .assert()
        .success();

    let output = rustic_runner(&temp_dir)?
        .args(["diff", "latest~1", "latest"])
        .output()?;

    assert!(
        output.status.success(),
        "diff command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains("Symlinks: 1 =, 0 +, 0 -, 0 M, 0 U"),
        "unexpected diff output: {stdout}"
    );
    assert!(
        !stdout.contains("link.txt"),
        "unchanged symlink was reported as changed: {stdout}"
    );

    Ok(())
}

#[test]
fn test_backup_records_cli_version_in_snapshot() -> TestResult<()> {
    let temp_dir = setup()?;
    let backup = src_snapshot()?.into_path();

    let version_output = Command::new(env!("CARGO_BIN_EXE_rustic"))
        .arg("--version")
        .output()?;
    assert!(version_output.status.success());
    let version = String::from_utf8(version_output.stdout)?;

    let backup_output = rustic_runner(&temp_dir)?
        .args(["backup", "--json"])
        .arg(backup.path())
        .output()?;
    assert!(backup_output.status.success());
    let snapshot: serde_json::Value = serde_json::from_slice(&backup_output.stdout)?;

    assert_eq!(snapshot["program_version"].as_str(), Some(version.trim()));

    Ok(())
}

#[cfg(unix)]
fn unreadable_backup_source() -> TestResult<Option<(TempDir, std::path::PathBuf)>> {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let src = tempdir()?;
    fs::write(src.path().join("ok.txt"), "ok")?;
    let secret = src.path().join("secret.txt");
    fs::write(&secret, "secret")?;
    fs::set_permissions(&secret, Permissions::from_mode(0o000))?;

    if File::open(&secret).is_ok() {
        fs::set_permissions(&secret, Permissions::from_mode(0o644))?;
        return Ok(None);
    }

    Ok(Some((src, secret)))
}

#[cfg(unix)]
#[test]
fn test_backup_unreadable_file_exits_3() -> TestResult<()> {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = setup()?;
    let Some((src, secret)) = unreadable_backup_source()? else {
        return Ok(());
    };

    let result = rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(src.path())
        .output()?;

    // Restore permissions so TempDir cleanup succeeds
    fs::set_permissions(&secret, Permissions::from_mode(0o644))?;

    assert_eq!(
        result.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("at least one source file could not be read"),
        "stderr: {stderr}"
    );

    Ok(())
}

#[cfg(unix)]
#[test]
fn test_backup_unreadable_file_json_exit_error() -> TestResult<()> {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = setup()?;
    let Some((src, secret)) = unreadable_backup_source()? else {
        return Ok(());
    };

    let password = "test";
    let repo_dir = temp_dir.path().join("repo");
    let result = Command::new(env!("CARGO_BIN_EXE_rustic"))
        .arg("-r")
        .arg(&repo_dir)
        .arg("--password")
        .arg(password)
        .arg("--json-progress")
        .arg("backup")
        .arg(src.path())
        .output()?;

    fs::set_permissions(&secret, Permissions::from_mode(0o644))?;

    assert_eq!(
        result.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );

    let stderr = String::from_utf8_lossy(&result.stderr);
    let json_msgs: Vec<serde_json::Value> = stderr
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();

    assert!(
        json_msgs.iter().any(|v| v["message_type"] == "error"),
        "expected JSON error message in stderr: {stderr}"
    );
    let exit_error = json_msgs
        .iter()
        .find(|v| v["message_type"] == "exit_error")
        .expect("expected JSON exit_error in stderr");
    assert_eq!(exit_error["code"], 3);
    assert!(
        exit_error["message"]
            .as_str()
            .is_some_and(|m| m.contains("at least one source file could not be read"))
    );

    let stdout = String::from_utf8_lossy(&result.stdout);
    let stdout_msgs: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        stdout_msgs.iter().any(|v| v["message_type"] == "summary"),
        "expected JSON summary on stdout: {stdout}"
    );

    Ok(())
}

#[test]
fn test_backup_and_restore_passes() -> TestResult<()> {
    let temp_dir = setup()?;
    let restore_dir = temp_dir.path().join("restore");
    let backup_files = src_snapshot()?.into_path();

    {
        // Run `backup` for the first time
        rustic_runner(&temp_dir)?
            .arg("backup")
            .arg(backup_files.path())
            .arg("--as-path")
            .arg("/")
            .assert()
            .success()
            .stderr(predicate::str::contains("successfully saved."));
    }
    {
        // Run `restore`
        rustic_runner(&temp_dir)?
            .arg("restore")
            .arg("latest")
            .arg(&restore_dir)
            .assert()
            .success()
            .stdout(predicate::str::contains("restore done"));
    }

    // Compare the backup and the restored directory
    let compare_result = Comparison::default().compare(backup_files.path(), &restore_dir)?;

    // no differences
    assert!(compare_result.is_empty());

    let dump_tar_file = restore_dir.join("test.tar");
    {
        // Run `dump`
        rustic_runner(&temp_dir)?
            .arg("dump")
            .arg("latest")
            .arg("--file")
            .arg(&dump_tar_file)
            .assert()
            .success();
    }
    // TODO: compare dump output with fixture

    Ok(())
}

#[test]
fn test_ls_json_long_has_metadata() -> TestResult<()> {
    let temp_dir = setup()?;
    let backup = src_snapshot()?.into_path();

    rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(backup.path())
        .assert()
        .success();

    let output = rustic_runner(&temp_dir)?
        .args(["ls", "--json", "--long", "latest"])
        .output()?;
    assert!(output.status.success());

    let entries: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)?;
    assert!(!entries.is_empty());
    for entry in &entries {
        assert!(entry["path"].is_string());
        assert!(entry["type"].is_string());
    }
    assert!(entries.iter().any(|entry| entry["type"] == "dir"));

    // parent dirs of the backup path have no metadata, but files have
    let files: Vec<_> = entries
        .iter()
        .filter(|entry| entry["type"] == "file")
        .collect();
    assert!(!files.is_empty());
    for file in files {
        assert!(file["mtime"].is_string());
        assert!(file["size"].is_u64());
    }

    Ok(())
}

#[test]
fn test_copy_to_failing_target_fails() -> TestResult<()> {
    let temp_dir = setup()?;
    let backup = src_snapshot()?.into_path();

    rustic_runner(&temp_dir)?
        .arg("backup")
        .arg(backup.path())
        .assert()
        .success();

    // a target profile whose repository doesn't exist
    let target = temp_dir.path().join("target");
    std::fs::write(
        target.with_extension("toml"),
        format!(
            "[repository]\nrepository = {:?}\npassword = \"test\"\n",
            temp_dir.path().join("nowhere")
        ),
    )?;

    rustic_runner(&temp_dir)?
        .arg("copy")
        .arg("--target")
        .arg(&target)
        .assert()
        .failure()
        .stderr(predicate::str::contains("error copying to target"));

    Ok(())
}

#[test]
fn test_snapshots_table_is_ordered_by_time() -> TestResult<()> {
    let temp_dir = setup()?;
    let source = temp_dir.path().join("source");
    std::fs::create_dir(&source)?;

    // Each snapshot has different content, so each one has its own tree.
    for i in 0..8 {
        std::fs::write(source.join("file.txt"), format!("content {i}"))?;
        rustic_runner(&temp_dir)?
            .arg("backup")
            .arg(&source)
            .assert()
            .success();
    }

    let json_output = rustic_runner(&temp_dir)?
        .args(["snapshots", "--json"])
        .output()?;
    assert!(json_output.status.success());
    let snapshots: serde_json::Value = serde_json::from_slice(&json_output.stdout)?;
    let expected: Vec<String> = snapshots[0]["snapshots"]
        .as_array()
        .expect("snapshots are a list")
        .iter()
        .map(|sn| sn["id"].as_str().expect("id is a string")[..8].to_string())
        .collect();
    assert_eq!(expected.len(), 8);

    let table_output = rustic_runner(&temp_dir)?.arg("snapshots").output()?;
    assert!(table_output.status.success());
    let stdout = String::from_utf8(table_output.stdout)?;
    let table_rows: Vec<(String, String)> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("| "))
        .filter_map(|line| {
            let mut cells = line.split('|');
            let id = cells.next()?.trim();
            let time = cells.next()?.trim();
            expected
                .iter()
                .any(|expected_id| expected_id == id)
                .then(|| (id.to_string(), time.to_string()))
        })
        .collect();

    assert_eq!(
        table_rows
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>(),
        expected,
        "the snapshots table is not ordered by time: {stdout}"
    );
    assert!(
        table_rows.windows(2).all(|pair| pair[0].1 <= pair[1].1),
        "the snapshots table timestamps are not in chronological order: {stdout}"
    );

    Ok(())
}
