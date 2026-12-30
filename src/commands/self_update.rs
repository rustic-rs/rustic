//! `self-update` subcommand

use crate::{Application, RUSTIC_APP};

use abscissa_core::{Command, Runnable, Shutdown, status_err};

#[cfg(feature = "self-update")]
use crate::jinja::OutputTemplate;
use anyhow::Result;
#[cfg(feature = "self-update")]
use minijinja::context;

/// `self-update` subcommand
#[derive(clap::Parser, Command, Debug)]
pub(crate) struct SelfUpdateCmd {
    /// Do not ask before processing the self-update
    #[clap(long, conflicts_with = "dry_run")]
    force: bool,
}

impl Runnable for SelfUpdateCmd {
    fn run(&self) {
        if let Err(err) = self.inner_run() {
            status_err!("{}", err);
            RUSTIC_APP.shutdown(Shutdown::Crash);
        };
    }
}

impl SelfUpdateCmd {
    #[cfg(feature = "self-update")]
    fn inner_run(&self) -> Result<()> {
        let template = OutputTemplate::new("output_self_update.j2")?;
        let current_version = semver::Version::parse(self_update::cargo_crate_version!())?;

        let release = self_update::backends::github::Update::configure()
            .repo_owner("rustic-rs")
            .repo_name("rustic")
            .bin_name("rustic")
            .show_download_progress(true)
            .current_version(current_version.to_string().as_str())
            .no_confirm(self.force)
            .build()?;

        let latest_release = release.get_latest_release()?;
        let Some(latest_release) = latest_release.latest() else {
            println!("{}", template.render(context!(kind => "unavailable"))?);
            return Ok(());
        };

        let upstream_version = semver::Version::parse(latest_release.version())?;

        match current_version.cmp(&upstream_version) {
            std::cmp::Ordering::Greater => {
                println!("{}", template.render(context!(kind => "newer", current_version => current_version.to_string(), upstream_version => upstream_version.to_string()))?);
            }
            std::cmp::Ordering::Equal => {
                println!(
                    "{}",
                    template.render(
                        context!(kind => "current", current_version => current_version.to_string())
                    )?
                );
            }
            std::cmp::Ordering::Less => {
                let status = release.update()?;

                if let self_update::VersionStatus::Updated(str) = status {
                    println!(
                        "{}",
                        template.render(context!(kind => "updated", version => str))?
                    );
                }
            }
        }

        Ok(())
    }
    #[cfg(not(feature = "self-update"))]
    fn inner_run(&self) -> Result<()> {
        anyhow::bail!(
            "This version of rustic was built without the \"self-update\" feature. Please use your system package manager to update it."
        );
    }
}
