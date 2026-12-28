//! Config profile test: runs the application as a subprocess and asserts its
//! output for the `show-config` command

use std::{io::Read, sync::LazyLock};

use abscissa_core::testing::prelude::*;
use insta::assert_snapshot;
use rustic_testing::TestResult;

// Storing this value as a [`Lazy`] static ensures that all instances of
// the runner acquire a mutex when executing commands and inspecting
// exit statuses, serializing what would otherwise be multithreaded
// invocations as `cargo test` executes tests in parallel by default.
pub static LAZY_RUNNER: LazyLock<CmdRunner> = LazyLock::new(|| {
    let mut runner = CmdRunner::new(env!("CARGO_BIN_EXE_rustic"));
    runner.exclusive().capture_stdout();
    runner
});

fn cmd_runner() -> CmdRunner {
    LAZY_RUNNER.clone()
}

#[test]
fn test_show_config_passes() -> TestResult<()> {
    {
        let mut runner = cmd_runner();

        let mut cmd = runner.args(["show-config"]).run();

        let mut output = String::new();

        cmd.stdout().read_to_string(&mut output)?;

        assert_snapshot!(output);

        cmd.wait()?.expect_success();
    }

    Ok(())
}

#[test]
fn test_profile_loop_is_an_error() -> TestResult<()> {
    let dir = tempfile::tempdir()?;
    let profile = |name: &str| dir.path().join(format!("{name}.toml"));
    for (name, uses) in [("a", "b"), ("b", "a")] {
        std::fs::write(
            profile(name),
            format!("[global]\nuse-profiles = [{:?}]\n", profile(uses)),
        )?;
    }

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustic"))
        .arg("-P")
        .arg(profile("a"))
        .arg("show-config")
        .output()?;

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("uses itself"));

    Ok(())
}

#[test]
fn test_template_profile_selection_and_rendering() -> TestResult<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().join("profile");
    let toml = base.with_extension("toml");
    let template = dir.path().join("profile.toml.jj2");
    std::fs::write(&toml, "[repository]\nrepository = '{{ 1 + 1 }}'\n")?;
    std::fs::write(
        &template,
        "[repository]\nrepository = \"{{ env('PROFILE_TEST_REPO') }}-{{ 1 + 1 }}\"\n",
    )?;

    for (profile, expected) in [
        (&base, "{{ 1 + 1 }}"),
        (&toml, "{{ 1 + 1 }}"),
        (&template, "example-2"),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustic"))
            .args(["-P"])
            .arg(profile)
            .args(["show-config"])
            .env("PROFILE_TEST_REPO", "example")
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let config: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout)?)?;
        assert_eq!(config["repository"]["repository"].as_str(), Some(expected));
    }

    std::fs::remove_file(&toml)?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustic"))
        .arg("-P")
        .arg(&base)
        .arg("show-config")
        .env("PROFILE_TEST_REPO", "example")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout)?)?;
    assert_eq!(
        config["repository"]["repository"].as_str(),
        Some("example-2")
    );
    Ok(())
}

#[test]
fn test_template_env_function_defaults() -> TestResult<()> {
    let dir = tempfile::tempdir()?;
    let template = dir.path().join("env.toml.jj2");
    let run = |value: Option<&str>| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rustic"));
        command.arg("-P").arg(&template).arg("show-config");
        if let Some(value) = value {
            command.env("PROFILE_TEST_VALUE", value);
        } else {
            command.env_remove("PROFILE_TEST_VALUE");
        }
        command.output()
    };

    std::fs::write(
        &template,
        "[repository]\nrepository = \"{{ env('PROFILE_TEST_VALUE', 'fallback') }}\"\n",
    )?;
    for (value, expected) in [(Some("value"), "value"), (Some(""), ""), (None, "fallback")] {
        let output = run(value)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let config: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout)?)?;
        assert_eq!(config["repository"]["repository"].as_str(), Some(expected));
    }

    std::fs::write(
        &template,
        "[repository]\nrepository = \"{{ env('PROFILE_TEST_VALUE') }}\"\n",
    )?;
    let output = run(None)?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("PROFILE_TEST_VALUE"));
    Ok(())
}

#[test]
fn test_template_errors_and_profile_cycles() -> TestResult<()> {
    let dir = tempfile::tempdir()?;
    let template = dir.path().join("profile.toml.jj2");
    std::fs::write(&template, "[repository]\nrepository = '{{ missing }}'\n")?;
    let run = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_rustic"))
            .arg("-P")
            .arg(&template)
            .arg("show-config")
            .output()
    };
    let output = run()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("undefined"));

    std::fs::write(
        &template,
        format!(
            "[global]\nuse-profiles = [{:?}]\n",
            dir.path().join("profile")
        ),
    )?;
    let output = run()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("uses itself"));
    Ok(())
}

#[test]
fn test_recursive_template_with_environment_substitution() -> TestResult<()> {
    let dir = tempfile::tempdir()?;
    let parent = dir.path().join("parent.toml");
    let child = dir.path().join("child");
    std::fs::write(
        &parent,
        format!("[global]\nprofile-substitute-env = true\nuse-profiles = [{child:?}]\n"),
    )?;
    std::fs::write(
        dir.path().join("child.toml.jj2"),
        "[repository]\nrepository = '${PROFILE_TEST_REPO}-{{ 1 + 1 }}'\n",
    )?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustic"))
        .arg("-P")
        .arg(parent)
        .arg("show-config")
        .env("PROFILE_TEST_REPO", "example")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout)?)?;
    assert_eq!(
        config["repository"]["repository"].as_str(),
        Some("example-2")
    );
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn test_profile_directory_precedes_suffix_preference() -> TestResult<()> {
    let dir = tempfile::tempdir()?;
    let config_dir = dir.path().join("config").join("rustic");
    let cwd = dir.path().join("cwd");
    std::fs::create_dir_all(&config_dir)?;
    std::fs::create_dir_all(&cwd)?;
    std::fs::write(
        config_dir.join("selection.toml.jj2"),
        "[repository]\nrepository = '{{ 1 + 1 }}'\n",
    )?;
    std::fs::write(
        cwd.join("selection.toml"),
        "[repository]\nrepository = 'local'\n",
    )?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustic"))
        .args(["-P", "selection", "show-config"])
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .current_dir(cwd)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout)?)?;
    assert_eq!(config["repository"]["repository"].as_str(), Some("2"));
    Ok(())
}
