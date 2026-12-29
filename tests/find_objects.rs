use std::{fs, path::Path};

use assert_cmd::Command;
use predicates::str::contains;
use rustic_core::repofile::IndexFile;
use rustic_testing::TestResult;
use serde_json::Value;
use tempfile::tempdir;

fn rustic(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustic"));
    command
        .current_dir(dir)
        .args(["--no-progress", "--no-cache", "--password", "test", "-r"])
        .arg(dir.join("repo"));
    command
}

fn json<T: serde::de::DeserializeOwned>(dir: &Path, args: &[&str]) -> TestResult<T> {
    let result = rustic(dir).args(args).assert().success();
    Ok(serde_json::from_slice(&result.get_output().stdout)?)
}

#[test]
fn find_objects_across_snapshots() -> TestResult<()> {
    let temp = tempdir()?;
    let dir = temp.path();
    fs::create_dir_all(dir.join("source/a"))?;
    fs::create_dir_all(dir.join("source/b"))?;
    fs::create_dir_all(dir.join("source/z"))?;
    fs::write(dir.join("source/z/file.txt"), "find test")?;
    rustic(dir).arg("init").assert().success();
    for time in ["2025-01-01 10:00:00+0000", "2025-01-02 10:00:00+0000"] {
        rustic(dir)
            .args(["backup", "--as-path", "source", "--time", time, "source"])
            .assert()
            .success();
    }

    let tree: Value = json(dir, &["cat", "tree", "latest:source"])?;
    let nodes = tree["nodes"].as_array().unwrap();
    assert_eq!(nodes[0]["subtree"], nodes[1]["subtree"]);
    let empty = nodes[0]["subtree"].as_str().unwrap();
    let populated = nodes[2]["subtree"].as_str().unwrap();
    let prefixes = format!("{},{}", empty[..12].to_ascii_uppercase(), &populated[..12]);
    let common = ["find", "--tree", &prefixes, "--json"];
    let hits: Vec<Value> = json(dir, &common)?;
    let paths: Vec<_> = hits
        .iter()
        .map(|hit| hit["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "/source/a",
            "/source/b",
            "/source/z",
            "/source/a",
            "/source/b",
            "/source/z"
        ]
    );
    assert_ne!(hits[0]["snapshot"], hits[3]["snapshot"]);
    assert!(hits[0]["time"].as_str().unwrap() > hits[3]["time"].as_str().unwrap());
    let hits_reverse: Vec<Value> = json(dir, &[&common[..], &["--reverse"]].concat())?;
    assert_eq!(&hits_reverse[..3], &hits[3..]);
    assert_eq!(&hits_reverse[3..], &hits[..3]);

    let subtree: Value = json(dir, &["cat", "tree", "latest:source/z"])?;
    let blob = subtree["nodes"][0]["content"][0].as_str().unwrap();
    let hits_blob: Vec<Value> = json(dir, &["find", "--blob", blob, "latest", "--json"])?;
    assert_eq!(hits_blob.len(), 1);
    assert_eq!(hits_blob[0]["id"], blob);
    assert_eq!(hits_blob[0]["path"], "/source/z/file.txt");
    assert_eq!(hits_blob[0]["snapshot"], hits[0]["snapshot"]);

    let mut pack = None;
    for entry in fs::read_dir(dir.join("repo/index"))? {
        let name = entry?.file_name();
        let index: IndexFile = json(dir, &["cat", "index", name.to_str().unwrap()])?;
        if let Some(found) = index
            .packs
            .iter()
            .find(|pack| pack.blobs.iter().any(|entry| &*entry.id.to_hex() == blob))
        {
            pack = Some(found.id.to_hex().to_string());
            break;
        }
    }
    let pack = pack.expect("blob should be in an indexed pack");
    let hits_pack: Vec<Value> = json(dir, &["find", "--pack", &pack, "--json", "latest"])?;
    assert_eq!(hits_pack, hits_blob);
    rustic(dir)
        .args(["find", "--blob", blob, "--show-pack-id", "latest"])
        .assert()
        .success()
        .stdout(contains(format!("Object belongs to pack {pack}")));
    let missing = "0".repeat(64);
    rustic(dir)
        .args(["find", "--blob", &missing, "--show-pack-id"])
        .assert()
        .success()
        .stdout(contains(
            "Object 00000000 with type data not found in the index",
        ));
    rustic(dir)
        .args(["find", "--glob", "file.txt"])
        .assert()
        .success()
        .stdout(contains("file.txt"));
    Ok(())
}

#[test]
fn find_rejects_invalid_object_options() {
    let command = || Command::new(env!("CARGO_BIN_EXE_rustic"));
    command()
        .args(["find", "--blob", "banana"])
        .assert()
        .code(2)
        .stderr(contains("expected a hexadecimal object ID"));
    for flag in ["--json", "--reverse", "--show-pack-id"] {
        command()
            .args(["find", "--glob", "file.txt", flag])
            .assert()
            .code(2);
    }
    command()
        .args(["find", "--blob", "abcd", "--json", "--show-pack-id"])
        .assert()
        .code(2);
    command()
        .args(["find", "--blob", "abcd", "--tree", "abcd"])
        .assert()
        .code(2);
}
