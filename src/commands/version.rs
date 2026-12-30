use abscissa_core::{Application, Command, Runnable, Shutdown, status_err};
use clap::Parser;
use minijinja::context;

use crate::{RUSTIC_APP, jinja::OutputTemplate};

// `version` command
#[derive(Command, Debug, Parser)]
pub struct VersionCmd {}

impl Runnable for VersionCmd {
    // Print the version and exit
    fn run(&self) {
        let output = OutputTemplate::new("output_version.j2")
            .and_then(|template| template.render(context!(version => crate::commands::version())));
        match output {
            Ok(output) => println!("{output}"),
            Err(err) => {
                status_err!("{}", err);
                RUSTIC_APP.shutdown(Shutdown::Crash);
            }
        }
    }
}
