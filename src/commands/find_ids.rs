//! Find snapshot paths that reference specific repository objects.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use rustic_core::{
    DataId, Id, TreeId,
    repofile::{BlobType, IndexFile, NodeType, SnapshotFile},
};
use serde::Serialize;

use crate::repository::IndexedRepo;

/// What the ids given to `find` are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdKind {
    Blob,
    Tree,
    Pack,
}

impl IdKind {
    fn name(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Pack => "pack",
        }
    }

    fn blob_type(self) -> Option<BlobType> {
        match self {
            Self::Blob => Some(BlobType::Data),
            Self::Tree => Some(BlobType::Tree),
            Self::Pack => None,
        }
    }
}

pub(crate) fn parse_object_id(value: &str) -> Result<String, String> {
    if value.is_empty() || value.len() > 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected a hexadecimal object ID or prefix (1–64 digits)".into());
    }
    Ok(value.to_ascii_lowercase())
}

#[derive(Serialize)]
struct Found {
    object_type: &'static str,
    id: String,
    path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    parent_tree: String,
    snapshot: String,
    time: String,
}

#[derive(Default)]
struct Targets {
    blobs: BTreeSet<Id>,
    trees: BTreeSet<Id>,
}

impl Targets {
    fn insert(&mut self, tpe: BlobType, id: Id) {
        let _ = match tpe {
            BlobType::Data => &mut self.blobs,
            BlobType::Tree => &mut self.trees,
        }
        .insert(id);
    }
}

struct Finder<'a> {
    repo: &'a IndexedRepo,
    targets: Targets,
    json: bool,
    found: Vec<Found>,
}

impl Finder<'_> {
    fn print(
        &mut self,
        tpe: &'static str,
        id: String,
        path: &str,
        parent: String,
        sn: &SnapshotFile,
    ) {
        let found = Found {
            object_type: tpe,
            id,
            path: path.to_string(),
            parent_tree: parent,
            snapshot: sn.id.to_hex().to_string(),
            time: sn.time.strftime("%Y-%m-%dT%H:%M:%S%.f%:z").to_string(),
        };
        if self.json {
            self.found.push(found);
            return;
        }
        println!("Found {tpe} {}", found.id);
        if tpe == "blob" {
            println!(" ... in file {}", found.path);
            println!("     (tree {})", found.parent_tree);
        } else {
            println!(" ... path {}", found.path);
        }
        println!(
            " ... in snapshot {} ({})",
            &found.snapshot[..8],
            sn.time.strftime("%Y-%m-%d %H:%M:%S")
        );
    }

    fn walk(&mut self, tree_id: TreeId, path: &str, sn: &SnapshotFile) -> Result<()> {
        if self.targets.trees.contains(&*tree_id) {
            self.print(
                "tree",
                tree_id.to_hex().to_string(),
                path,
                String::new(),
                sn,
            );
        }
        let tree = self.repo.get_tree(&tree_id)?;
        for node in &tree.nodes {
            let node_path = if path == "/" {
                format!("/{}", node.name)
            } else {
                format!("{path}/{}", node.name)
            };
            if node.node_type == NodeType::Dir {
                if let Some(subtree) = node.subtree {
                    self.walk(subtree, &node_path, sn)?;
                }
            } else if node.node_type == NodeType::File {
                for id in node.content.iter().flatten() {
                    if self.targets.blobs.contains(&**id) {
                        self.print(
                            "blob",
                            id.to_hex().to_string(),
                            &node_path,
                            tree_id.to_hex().to_string(),
                            sn,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn print_pack_of(&self, id: Id, tpe: BlobType) {
        let entry = match tpe {
            BlobType::Data => self.repo.get_index_entry(&DataId::from(id)),
            BlobType::Tree => self.repo.get_index_entry(&TreeId::from(id)),
        };
        let name = if tpe == BlobType::Data {
            "data"
        } else {
            "tree"
        };
        match entry {
            Ok(e) => {
                let pack = e.pack.to_hex().to_string();
                println!("Object belongs to pack {pack}");
                println!(
                    " ... Pack {}: <Blob ({name}) {}, offset {}, length {}, uncompressed length {}>",
                    &pack[..8],
                    id,
                    e.location.offset,
                    e.location.length,
                    e.location.uncompressed_length.map_or(0, |l| l.get())
                );
            }
            Err(_) => println!("Object {id} with type {name} not found in the index"),
        }
    }
}

fn record_match(kind: IdKind, pending: &mut BTreeMap<&str, Option<Id>>, id: Id) -> Result<bool> {
    let hex = id.to_hex();
    let mut matched = false;
    for (&prefix, resolved) in pending {
        if hex.starts_with(prefix) {
            if resolved.is_some_and(|previous| previous != id) {
                bail!("ambiguous {} ID prefix '{prefix}'", kind.name());
            }
            *resolved = Some(id);
            matched = true;
        }
    }
    Ok(matched)
}

fn collect_index_targets(
    index: IndexFile,
    kind: IdKind,
    pending: &mut BTreeMap<&str, Option<Id>>,
    targets: &mut Targets,
) -> Result<()> {
    let blob_type = kind.blob_type();
    for pack in index
        .packs
        .into_iter()
        .chain(index.packs_to_delete)
        .chain(index.packs_to_recover)
    {
        if let Some(tpe) = blob_type {
            for blob in pack.blobs {
                if blob.tpe == tpe && record_match(kind, pending, *blob.id)? {
                    targets.insert(tpe, *blob.id);
                }
            }
        } else if record_match(kind, pending, *pack.id)? {
            for blob in pack.blobs {
                targets.insert(blob.tpe, *blob.id);
            }
        }
    }
    Ok(())
}

fn resolve_targets(repo: &IndexedRepo, kind: IdKind, ids: &[String]) -> Result<Targets> {
    let mut targets = Targets::default();
    let mut pending = BTreeMap::new();
    let blob_type = kind.blob_type();
    for id in ids {
        match blob_type {
            Some(tpe) if id.len() == 64 => targets.insert(tpe, id.parse()?),
            _ => {
                let _ = pending.insert(id.as_str(), None);
            }
        }
    }
    if pending.is_empty() {
        return Ok(targets);
    }

    for file in repo.stream_files::<IndexFile>()? {
        let (_, index) = file?;
        collect_index_targets(index, kind, &mut pending, &mut targets)?;
    }
    for (prefix, resolved) in pending {
        if resolved.is_none() {
            bail!("unable to find {} ID '{prefix}' in the index", kind.name());
        }
    }
    Ok(targets)
}

/// Run `find` for blob, tree or pack ids over the given snapshots.
pub(crate) fn find_ids(
    repo: &IndexedRepo,
    kind: IdKind,
    ids: &[String],
    mut snapshots: Vec<SnapshotFile>,
    reverse: bool,
    show_pack_id: bool,
    json: bool,
) -> Result<()> {
    let mut finder = Finder {
        repo,
        targets: resolve_targets(repo, kind, ids)?,
        json,
        found: Vec::new(),
    };
    if reverse {
        snapshots.sort_by(|a, b| a.time.cmp(&b.time));
    } else {
        snapshots.sort_by(|a, b| b.time.cmp(&a.time));
    }
    for sn in &snapshots {
        finder.walk(sn.tree, "/", sn)?;
    }
    if json {
        println!("{}", serde_json::to_string(&finder.found)?);
    }
    if show_pack_id {
        for &id in &finder.targets.blobs {
            finder.print_pack_of(id, BlobType::Data);
        }
        for &id in &finder.targets.trees {
            finder.print_pack_of(id, BlobType::Tree);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn find_collects_targets_from_marked_packs() -> Result<()> {
        let data = "1".repeat(64);
        let tree = "2".repeat(64);
        let index = serde_json::from_value(json!({
            "packs": [],
            "packs_to_delete": [{
                "id": "a".repeat(64),
                "blobs": [{"id": data, "type": "data", "offset": 0, "length": 45}]
            }],
            "packs_to_recover": [{
                "id": "b".repeat(64),
                "blobs": [{"id": tree, "type": "tree", "offset": 0, "length": 48}]
            }]
        }))?;
        let mut pending = BTreeMap::from([("aaaa", None), ("bbbb", None)]);
        let mut targets = Targets::default();
        collect_index_targets(index, IdKind::Pack, &mut pending, &mut targets)?;
        assert!(pending.values().all(Option::is_some));
        assert_eq!(targets.blobs, BTreeSet::from([data.parse()?]));
        assert_eq!(targets.trees, BTreeSet::from([tree.parse()?]));
        Ok(())
    }

    #[test]
    fn find_rejects_ambiguous_prefixes_after_allowing_duplicate_entries() -> Result<()> {
        let first = "a".repeat(64).parse()?;
        let second = format!("aaa{}", "b".repeat(61)).parse()?;
        let mut pending = BTreeMap::from([("aaaa", None), ("aaa", None)]);
        assert!(record_match(IdKind::Blob, &mut pending, first)?);
        assert!(record_match(IdKind::Blob, &mut pending, first)?);
        let err = record_match(IdKind::Blob, &mut pending, second).unwrap_err();
        assert_eq!(err.to_string(), "ambiguous blob ID prefix 'aaa'");
        Ok(())
    }
}
