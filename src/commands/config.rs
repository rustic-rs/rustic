//! `config` subcommand

use crate::{Application, RUSTIC_APP, jinja::OutputTemplate, status_err};

use abscissa_core::{Command, Runnable, Shutdown};

use anyhow::{Result, bail};
use minijinja::context;

use rustic_core::ConfigOptions;

/// `config` subcommand
#[derive(clap::Parser, Command, Debug)]
pub(crate) struct ConfigCmd {
    /// Config options
    #[clap(flatten)]
    config_opts: ConfigOptions,
}

impl Runnable for ConfigCmd {
    fn run(&self) {
        if let Err(err) = self.inner_run() {
            status_err!("{}", err);
            RUSTIC_APP.shutdown(Shutdown::Crash);
        };
    }
}

impl ConfigCmd {
    fn inner_run(&self) -> Result<()> {
        let config = RUSTIC_APP.config();

        // Handle dry-run mode
        if config.global.dry_run {
            bail!("cannot modify config in dry-run mode!",);
        }

        let template = OutputTemplate::new("output_config.j2")?;
        let changed = config
            .repository
            .run_open(|mut repo| Ok(repo.apply_config(&self.config_opts)?))?;

        println!("{}", template.render(context!(changed => changed))?);

        Ok(())
    }
}
