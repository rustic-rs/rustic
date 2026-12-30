//! `list` subcommand

use std::num::NonZero;

use crate::{Application, RUSTIC_APP, jinja::OutputTemplate, repository::OpenRepo, status_err};

use abscissa_core::{Command, Runnable, Shutdown};
use anyhow::{Result, bail};
use minijinja::context;

use rustic_core::repofile::{IndexFile, IndexId, KeyId, PackId, SnapshotId};

/// `list` subcommand
#[derive(clap::Parser, Command, Debug)]
pub(crate) struct ListCmd {
    /// File types to list
    #[clap(value_parser=["blobs", "indexpacks", "indexcontent", "index", "packs", "snapshots", "keys"])]
    tpe: String,
}

impl Runnable for ListCmd {
    fn run(&self) {
        if let Err(err) = RUSTIC_APP
            .config()
            .repository
            .run_open(|repo| self.inner_run(repo))
        {
            status_err!("{}", err);
            RUSTIC_APP.shutdown(Shutdown::Crash);
        };
    }
}

impl ListCmd {
    fn inner_run(&self, repo: OpenRepo) -> Result<()> {
        let config = RUSTIC_APP.config();
        let template = OutputTemplate::new("output_list.j2")?;
        match self.tpe.as_str() {
            // special treatment for listing blobs: read the index and display it
            "blobs" | "indexpacks" | "indexcontent" => {
                for item in repo.stream_files::<IndexFile>()? {
                    let (_, index) = item?;
                    for pack in index.packs {
                        match self.tpe.as_str() {
                            "blobs" => {
                                for blob in pack.blobs {
                                    println!("{}", template.render(context!(
                                        kind => "blobs", blob_type => format!("{:?}", blob.tpe),
                                        id => format!("{:?}", blob.id)
                                    ))?);
                                }
                            }
                            "indexcontent" => {
                                for blob in pack.blobs {
                                    println!("{}", template.render(context!(
                                        kind => "indexcontent", blob_type => format!("{:?}", blob.tpe),
                                        id => format!("{:?}", blob.id), pack_id => format!("{:?}", pack.id),
                                        length => blob.location.length,
                                        uncompressed_length => blob.location.uncompressed_length.map_or(0, NonZero::get)
                                    ))?);
                                }
                            }
                            "indexpacks" => println!("{}", template.render(context!(
                                kind => "indexpacks", blob_type => format!("{:?}", pack.blob_type()),
                                id => format!("{:?}", pack.id), size => pack.pack_size(),
                                time => pack.time.map_or_else(String::new, |time| config.global.format_timestamp(time))
                            ))?),
                            t => {
                                bail!("invalid type: {}", t);
                            }
                        }
                    }
                }
            }
            "index" => {
                for id in repo.list::<IndexId>()? {
                    println!(
                        "{}",
                        template.render(context!(kind => "index", id => format!("{id:?}")))?
                    );
                }
            }
            "packs" => {
                for id in repo.list::<PackId>()? {
                    println!(
                        "{}",
                        template.render(context!(kind => "packs", id => format!("{id:?}")))?
                    );
                }
            }
            "snapshots" => {
                for id in repo.list::<SnapshotId>()? {
                    println!(
                        "{}",
                        template.render(context!(kind => "snapshots", id => format!("{id:?}")))?
                    );
                }
            }
            "keys" => {
                for id in repo.list::<KeyId>()? {
                    println!(
                        "{}",
                        template.render(context!(kind => "keys", id => format!("{id:?}")))?
                    );
                }
            }
            t => {
                bail!("invalid type: {}", t);
            }
        };

        Ok(())
    }
}
