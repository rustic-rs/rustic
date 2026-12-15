//! `forget` subcommand

use crate::jinja::output_forget;
use crate::repository::{OpenRepo, get_grouped_snapshots};
use crate::{Application, RUSTIC_APP, RusticConfig, status_err};

use abscissa_core::{Command, FrameworkError, Runnable};
use abscissa_core::{Shutdown, config::Override};
use anyhow::Result;
use conflate::Merge;
use jiff::ZonedDateTime;
use log::info;
use rustic_core::repofile::RusticTime;
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};

use crate::{commands::prune::PruneCmd, filtering::SnapshotFilter};

use rustic_core::{ForgetGroups, KeepOptions, SnapshotGroupCriterion};

/// `forget` subcommand
#[derive(clap::Parser, Command, Debug)]
pub(super) struct ForgetCmd {
    /// Snapshots to forget. If none is given, use filter options to filter from all snapshots
    ///
    /// Snapshots can be identified the following ways: "01a2b3c4" or "latest" or "latest~N" (N >= 0)
    #[clap(value_name = "ID")]
    ids: Vec<String>,

    /// Set the date/time (e.g. "2021-01-21) to use when evaluating retention rules; can be used to test the rules (default: now)
    #[clap(long,value_parser = RusticTime::parse_system)]
    pub forget_time: Option<ZonedDateTime>,

    /// Show infos in json format
    #[clap(long)]
    json: bool,

    /// Forget options
    #[clap(flatten)]
    config: ForgetOptions,

    /// Prune options (only when used with --prune)
    #[clap(
        flatten,
        next_help_heading = "PRUNE OPTIONS (only when used with --prune)"
    )]
    prune_opts: PruneCmd,
}

impl Override<RusticConfig> for ForgetCmd {
    // Process the given command line options, overriding settings from
    // a configuration file using explicit flags taken from command-line
    // arguments.
    fn override_config(&self, mut config: RusticConfig) -> Result<RusticConfig, FrameworkError> {
        let mut self_config = self.config.clone();
        // merge "forget" section from config file, if given
        self_config.merge(config.forget);
        // merge "snapshot-filter" section from config file, if given
        self_config.filter.merge(config.snapshot_filter.clone());
        config.forget = self_config;
        Ok(config)
    }
}

/// Forget options
#[serde_as]
#[derive(Clone, Default, Debug, clap::Parser, Serialize, Deserialize, Merge)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct ForgetOptions {
    /// Group snapshots by any combination of host,label,paths,tags (default: "host,label,paths")
    #[clap(long, short = 'g', value_name = "CRITERION")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[merge(strategy=conflate::option::overwrite_none)]
    group_by: Option<SnapshotGroupCriterion>,

    /// Also prune the repository
    #[clap(long)]
    #[merge(strategy=conflate::bool::overwrite_false)]
    prune: bool,

    /// Snapshot filter options
    #[clap(flatten, next_help_heading = "Snapshot filter options")]
    #[serde(flatten)]
    filter: SnapshotFilter,

    /// Retention options
    #[clap(flatten, next_help_heading = "Retention options")]
    #[serde(flatten)]
    keep: KeepOptions,
}

impl Runnable for ForgetCmd {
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

impl ForgetCmd {
    /// be careful about self vs `RUSTIC_APP.config()` usage
    /// only the `RUSTIC_APP.config()` involves the TOML and ENV merged configurations
    /// see <https://github.com/rustic-rs/rustic/issues/1242>
    fn inner_run(&self, repo: OpenRepo) -> Result<()> {
        let config = RUSTIC_APP.config();

        let group_by = config
            .forget
            .group_by
            .or(config.global.group_by)
            .unwrap_or_default();

        if let Some(time) = &self.forget_time {
            info!("using time: {time}");
        }
        let now = self.forget_time.clone().unwrap_or_else(ZonedDateTime::now);

        let groups = if self.ids.is_empty() {
            ForgetGroups::from_grouped_snapshots_with_retention(
                get_grouped_snapshots(&repo, group_by, &[], &config.forget.filter)?,
                &config.forget.keep,
                &now,
            )?
        } else {
            ForgetGroups::from_snapshots(
                repo.get_snapshots_from_strs(&self.ids, |sn| config.forget.filter.matches(sn))?,
                &now,
            )
        };

        if self.json {
            let mut stdout = std::io::stdout();
            serde_json::to_writer_pretty(&mut stdout, &groups)?;
        } else {
            let output = output_forget(&groups)?;
            info!("{output}");
        }

        let forget_snaps = groups.into_forget_ids();

        match (forget_snaps.is_empty(), config.global.dry_run, self.json) {
            (true, _, false) => info!("nothing to remove"),
            (false, true, false) => {
                info!("would have removed {} snapshots.", forget_snaps.len());
            }
            (false, false, _) => {
                repo.delete_snapshots(&forget_snaps)?;
            }
            (_, _, true) => {}
        }

        if config.forget.prune {
            let mut prune_opts = self.prune_opts.clone();
            prune_opts.opts.ignore_snaps = forget_snaps;
            prune_opts.run();
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{EntryPoint, RusticCmd};
    use clap::Parser;
    use conflate::Merge;

    fn resolve_forget_config(args: &[&str], profile_toml: &str) -> RusticConfig {
        let entry = EntryPoint::try_parse_from(args).expect("CLI args should parse");
        let mut config = entry.config.clone();
        let file_config: RusticConfig =
            toml::from_str(profile_toml).expect("profile TOML should parse");
        config.merge(file_config);
        match &entry.commands {
            RusticCmd::Forget(cmd) => cmd
                .override_config(config)
                .expect("override_config should succeed"),
            other => panic!("expected Forget command, got {other:?}"),
        }
    }

    #[test]
    fn forget_filter_precedence_config_and_cli() {
        // 1. Only [forget] filter
        let cfg = resolve_forget_config(
            &["rustic", "forget"],
            r#"
[forget]
filter-hosts = ["a"]
filter-last = "2"
"#,
        );
        let filter = serde_json::to_value(&cfg.forget.filter).unwrap();
        assert_eq!(filter["filter-hosts"], serde_json::json!(["a"]));
        assert_eq!(filter["filter-last"], serde_json::json!("2"));

        // 2. Only [snapshot-filter]
        let cfg = resolve_forget_config(
            &["rustic", "forget"],
            r#"
[snapshot-filter]
filter-hosts = ["snap"]
"#,
        );
        let filter = serde_json::to_value(&cfg.forget.filter).unwrap();
        assert_eq!(filter["filter-hosts"], serde_json::json!(["snap"]));

        // 3. [forget] overrides [snapshot-filter] on same field and merges other fields
        let cfg = resolve_forget_config(
            &["rustic", "forget"],
            r#"
[snapshot-filter]
filter-hosts = ["snap"]
filter-labels = ["snap-label"]

[forget]
filter-hosts = ["forget-host"]
"#,
        );
        let filter = serde_json::to_value(&cfg.forget.filter).unwrap();
        assert_eq!(filter["filter-hosts"], serde_json::json!(["forget-host"]));
        assert_eq!(filter["filter-labels"], serde_json::json!(["snap-label"]));

        // 4. CLI --filter-host AFTER `forget` overrides [forget] and [snapshot-filter]
        let cfg = resolve_forget_config(
            &["rustic", "forget", "--filter-host", "cli"],
            r#"
[snapshot-filter]
filter-hosts = ["snap"]

[forget]
filter-hosts = ["forget-host"]
filter-labels = ["forget-label"]
"#,
        );
        let filter = serde_json::to_value(&cfg.forget.filter).unwrap();
        assert_eq!(filter["filter-hosts"], serde_json::json!(["cli"]));
        assert_eq!(filter["filter-labels"], serde_json::json!(["forget-label"]));

        // 5. CLI --filter-host BEFORE `forget` overrides [forget] and [snapshot-filter]
        let cfg = resolve_forget_config(
            &["rustic", "--filter-host", "cli", "forget"],
            r#"
[snapshot-filter]
filter-hosts = ["snap"]

[forget]
filter-hosts = ["forget-host"]
filter-labels = ["forget-label"]
"#,
        );
        let filter = serde_json::to_value(&cfg.forget.filter).unwrap();
        assert_eq!(filter["filter-hosts"], serde_json::json!(["cli"]));
        assert_eq!(filter["filter-labels"], serde_json::json!(["forget-label"]));
    }
}
