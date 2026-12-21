use anyhow::Result;
use assert_cmd::Command;
use flate2::read::GzDecoder;
use rstest::{fixture, rstest};
use rustic_core::repofile::{BlobType, IndexFile};
use rustic_testing::TestResult;
use std::{
    fs::{self, File},
    path::Path,
};
use tar::Archive;
use tempfile::{TempDir, tempdir};

#[derive(Debug)]
pub struct TestSource(TempDir);

impl TestSource {
    pub fn new(tmp: TempDir) -> Self {
        Self(tmp)
    }

    pub fn into_path(self) -> TempDir {
        self.0
    }
}

fn open_and_unpack(open_path: &'static str, unpack_dir: &TempDir) -> Result<()> {
    let path = Path::new(open_path).canonicalize()?;
    let tar_gz = File::open(path)?;
    let tar = GzDecoder::new(tar_gz);
    let mut archive = Archive::new(tar);
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.unpack(unpack_dir)?;
    Ok(())
}

#[fixture]
fn rustic_repo() -> Result<TestSource> {
    let dir = tempdir()?;
    let path = "tests/repository-fixtures/rustic-repo.tar.gz";
    open_and_unpack(path, &dir)?;
    Ok(TestSource::new(dir))
}

#[fixture]
fn restic_repo() -> Result<TestSource> {
    let dir = tempdir()?;
    let path = "tests/repository-fixtures/restic-repo.tar.gz";
    open_and_unpack(path, &dir)?;
    Ok(TestSource::new(dir))
}

#[fixture]
fn rustic_copy_repo() -> Result<TestSource> {
    let dir = tempdir()?;
    let path = "tests/repository-fixtures/rustic-copy-repo.tar.gz";
    open_and_unpack(path, &dir)?;

    Ok(TestSource::new(dir))
}

#[fixture]
pub fn src_snapshot() -> Result<TestSource> {
    let dir = tempdir()?;
    let path = "tests/repository-fixtures/src-snapshot.tar.gz";
    open_and_unpack(path, &dir)?;
    Ok(TestSource::new(dir))
}

pub fn rustic_runner(temp_dir: &Path, password: &'static str) -> TestResult<Command> {
    let repo_dir = temp_dir.join("repo");
    let mut runner = Command::new(env!("CARGO_BIN_EXE_rustic"));

    runner
        .arg("-r")
        .arg(repo_dir)
        .arg("--password")
        .arg(password)
        .arg("--no-progress");

    Ok(runner)
}

#[rstest]
fn test_rustic_repo_passes(rustic_repo: Result<TestSource>) -> TestResult<()> {
    let rustic_repo = rustic_repo?;
    let repo_password = "rustic";
    let rustic_repo_path = rustic_repo.into_path();
    let rustic_repo_path = rustic_repo_path.path();

    {
        let mut runner = rustic_runner(rustic_repo_path, repo_password)?;
        runner.args(["check", "--read-data"]).assert().success();
    }

    {
        let mut runner = rustic_runner(rustic_repo_path, repo_password)?;
        runner
            .arg("snapshots")
            .assert()
            .success()
            .stdout(predicates::str::contains("2 snapshot(s)"));
    }

    {
        let mut runner = rustic_runner(rustic_repo_path, repo_password)?;
        runner
            .arg("diff")
            .arg("31d477a2")
            .arg("86371783")
            .assert()
            .success()
            .stdout(predicates::str::contains("1 -"));
    }

    Ok(())
}

#[rstest]
fn test_restic_repo_with_rustic_passes(restic_repo: Result<TestSource>) -> TestResult<()> {
    let restic_repo = restic_repo?;
    let repo_password = "restic";
    let restic_repo_path = restic_repo.into_path();
    let restic_repo_path = restic_repo_path.path();

    {
        let mut runner = rustic_runner(restic_repo_path, repo_password)?;
        runner.args(["check", "--read-data"]).assert().success();
    }

    {
        let mut runner = rustic_runner(restic_repo_path, repo_password)?;
        runner
            .arg("snapshots")
            .assert()
            .success()
            .stdout(predicates::str::contains("2 snapshot(s)"));
    }

    {
        let mut runner = rustic_runner(restic_repo_path, repo_password)?;
        runner
            .arg("diff")
            .arg("9305509c")
            .arg("af05ecb6")
            .assert()
            .success()
            .stdout(predicates::str::contains("1 -"));
    }

    Ok(())
}

#[test]
fn cat_outputs_stored_keys_packs_and_blobs() -> TestResult<()> {
    let temp_dir = tempdir()?;
    let profile = temp_dir.path().join("test.toml");
    let source = temp_dir.path().join("payload.bin");
    let payload: &[u8] = &[0, 0xff, 0xfe, 0x80];
    fs::write(&profile, "")?;
    fs::write(&source, payload)?;
    let runner = || -> TestResult<Command> {
        let mut cmd = rustic_runner(temp_dir.path(), "test")?;
        cmd.arg("--use-profile").arg(&profile).arg("--no-cache");
        Ok(cmd)
    };
    runner()?.arg("init").assert().success();
    runner()?.arg("backup").arg(&source).assert().success();

    let repo = temp_dir.path().join("repo");
    let key = fs::read_dir(repo.join("keys"))?.next().unwrap()?;
    let key_id = key.file_name();
    let key_id = &key_id.to_str().unwrap()[..8];
    let stored_key: serde_json::Value = serde_json::from_slice(&fs::read(key.path())?)?;
    let key_output = runner()?.args(["cat", "key", key_id]).assert().success();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&key_output.get_output().stdout)?,
        stored_key,
    );

    let index = fs::read_dir(repo.join("index"))?.next().unwrap()?;
    let index_output = runner()?
        .args(["cat", "index"])
        .arg(index.file_name())
        .assert()
        .success();
    let index: IndexFile = serde_json::from_slice(&index_output.get_output().stdout)?;
    let (data_pack, data_blob) = index
        .packs
        .iter()
        .flat_map(|pack| pack.blobs.iter().map(move |blob| (pack, blob)))
        .find(|(_, blob)| blob.tpe == BlobType::Data)
        .unwrap();
    let pack_id = data_pack.id.to_hex();
    let pack_path = repo.join("data").join(&pack_id[..2]).join(pack_id.as_str());
    runner()?
        .args(["cat", "pack", &pack_id[..8]])
        .assert()
        .success()
        .stdout(fs::read(pack_path)?);

    let blob_id = data_blob.id.to_hex();
    runner()?
        .args(["cat", "blob", blob_id.as_str()])
        .assert()
        .success()
        .stdout(payload);
    runner()?
        .args(["cat", "blob", &blob_id[..8]])
        .assert()
        .failure()
        .stdout("");

    let tree_blob = index
        .packs
        .iter()
        .flat_map(|pack| &pack.blobs)
        .find(|blob| blob.tpe == BlobType::Tree)
        .unwrap();
    let tree_id = tree_blob.id.to_hex();
    let tree = runner()?
        .args(["cat", "tree-blob", tree_id.as_str()])
        .assert()
        .success();
    let expected = tree.get_output().stdout.strip_suffix(b"\n").unwrap();
    runner()?
        .args(["cat", "blob", tree_id.as_str()])
        .assert()
        .success()
        .stdout(expected.to_vec());

    Ok(())
}

#[rstest]
#[ignore = "requires live fixture, run manually in CI"]
fn test_restic_latest_repo_with_rustic_passes() -> TestResult<()> {
    let path = "tests/repository-fixtures/";
    let repo_password = "restic";
    let restic_repo_path = Path::new(path).canonicalize()?;
    let restic_repo_path = restic_repo_path.as_path();

    {
        let mut runner = rustic_runner(restic_repo_path, repo_password)?;
        runner.args(["check", "--read-data"]).assert().success();
    }

    {
        let mut runner = rustic_runner(restic_repo_path, repo_password)?;
        runner
            .arg("snapshots")
            .assert()
            .success()
            .stdout(predicates::str::contains("2 snapshot(s)"));
    }

    Ok(())
}
