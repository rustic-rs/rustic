//! `backup` subcommand

use std::collections::HashMap;
use std::fmt::Display;
use std::io::Write;
use std::path::PathBuf;
use std::{collections::BTreeMap, env};

use crate::commands::ls::LsCmd;
use crate::commands::program_version;
use crate::jinja::output_backup;
use crate::repository::IndexedIdsRepo;
use crate::{
    Application, RUSTIC_APP,
    commands::init::init,
    config::{hooks::Hooks, parse_labels},
    helpers::bytes_size_to_string,
    repository::Repo,
    status_err,
};

use abscissa_core::{Command, Runnable, Shutdown};
use anyhow::{Context, Result, anyhow, bail};
use clap::ValueHint;
use conflate::{Merge, MergeFrom};
use log::{debug, error, info, warn};
use rustic_backend::OpenDALBackend;
use rustic_core::{ChildStdoutSource, Excludes, LocalSource, ReadSource, StdinSource, StringList};
use serde::{Deserialize, Serialize};
use serde_with::serde_as;

use rustic_core::{
    BackupOptions, CommandInput, ConfigOptions, KeyOptions, LocalSourceFilterOptions,
    LocalSourceSaveOptions, ParentOptions, PathList, SnapshotOptions,
    repofile::{SnapshotFile, SnapshotId},
};

/// restic-compatible exit code: some source data could not be read
const EXIT_INVALID_SOURCE_DATA: i32 = 3;

const UNREADABLE_SOURCE_WARNING: &str = "Warning: at least one source file could not be read";

/// `backup` subcommand
#[serde_as]
#[derive(Clone, Command, Default, Debug, clap::Parser, Serialize, Deserialize, Merge)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
#[command(
    after_help = "Exit status:\n  0  backup was successful\n  1  fatal error (no snapshot created)\n  3  some source files could not be read (an incomplete snapshot may have been created)"
)]
// Note: using cli_sources, sources and snapshots within this struct is a hack to support serde(deny_unknown_fields)
// for deserializing the backup options from TOML
// Unfortunately we cannot work with nested flattened structures, see
// https://github.com/serde-rs/serde/issues/1547
// A drawback is that a wrongly set "snapshots = ..." won't get correct error handling and need to be manually checked, see below.
#[allow(clippy::struct_excessive_bools)]
pub struct BackupCmd {
    /// Backup source (can be specified multiple times), use - for stdin. If no source is given, uses all
    /// sources defined in the config file
    #[clap(value_name = "SOURCE", value_hint = ValueHint::AnyPath)]
    #[merge(skip)]
    #[serde(skip)]
    cli_sources: Vec<String>,

    /// Backup sources defined in the config profile by the given name (can be specified multiple times)
    #[clap(long = "name", value_name = "NAME", conflicts_with = "cli_sources")]
    #[merge(skip)]
    #[serde(skip)]
    cli_name: Vec<String>,

    /// Read backup sources from a file, one per line, taken literally: no comments, no
    /// globbing, no whitespace removal ("-" for stdin; can be specified multiple times)
    #[clap(long, value_name = "FILE", value_hint = ValueHint::FilePath, conflicts_with = "cli_name")]
    #[merge(skip)]
    #[serde(skip)]
    files_from_verbatim: Vec<PathBuf>,

    /// Read backup sources from a file, separated by NUL bytes, taken literally
    /// ("-" for stdin; can be specified multiple times)
    #[clap(long, value_name = "FILE", value_hint = ValueHint::FilePath, conflicts_with = "cli_name")]
    #[merge(skip)]
    #[serde(skip)]
    files_from_raw: Vec<PathBuf>,

    /// Don't run the backup, but only list files which would be backup'ed.
    #[clap(long)]
    #[merge(skip)]
    #[serde(skip)]
    ls: bool,

    #[clap(skip)]
    #[merge(skip)]
    name: Option<String>,

    /// Set filename to be used when backing up from stdin (default: "stdin")
    #[clap(long, value_name = "FILENAME", value_hint = ValueHint::FilePath)]
    #[merge(strategy=conflate::option::overwrite_none)]
    stdin_filename: Option<String>,

    /// Start the given command and use its output as stdin
    #[clap(long, value_name = "COMMAND")]
    #[merge(strategy=conflate::option::overwrite_none)]
    stdin_command: Option<CommandInput>,

    /// Manually set backup path in snapshot
    #[clap(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    #[merge(strategy=conflate::option::overwrite_none)]
    as_path: Option<PathBuf>,

    /// Don't scan the backup source for its size - this disables ETA estimation for backup.
    #[clap(long)]
    #[merge(strategy=conflate::bool::overwrite_false)]
    pub no_scan: bool,

    /// Output generated snapshot in json format
    #[clap(long)]
    #[merge(strategy=conflate::bool::overwrite_false)]
    json: bool,

    /// Show detailed information about generated snapshot
    #[clap(long, conflicts_with = "json")]
    #[merge(strategy=conflate::bool::overwrite_false)]
    long: bool,

    /// Initialize repository, if it doesn't exist yet
    #[clap(long)]
    #[merge(strategy=conflate::bool::overwrite_false)]
    init: bool,

    /// Node save options
    #[clap(flatten, next_help_heading = "Node modification options")]
    #[serde(flatten)]
    ignore_save_opts: LocalSourceSaveOptions,

    /// Parent processing options
    #[clap(flatten, next_help_heading = "Options for parent processing")]
    #[serde(flatten)]
    parent_opts: ParentOptions,

    /// Exclude options
    #[clap(flatten, next_help_heading = "Exclude options")]
    #[serde(flatten)]
    excludes: Excludes,

    /// Exclude options for local source
    #[clap(flatten, next_help_heading = "Exclude options for local source")]
    #[serde(flatten)]
    ignore_filter_opts: LocalSourceFilterOptions,

    /// Snapshot options
    #[clap(flatten, next_help_heading = "Snapshot options")]
    #[serde(flatten)]
    snap_opts: SnapshotOptions,

    /// Key options (when using --init)
    #[clap(flatten, next_help_heading = "Key options (when using --init)")]
    #[serde(skip)]
    #[merge(skip)]
    key_opts: KeyOptions,

    /// Config options (when using --init)
    #[clap(flatten, next_help_heading = "Config options (when using --init)")]
    #[serde(skip)]
    #[merge(skip)]
    config_opts: ConfigOptions,

    /// Hooks to use
    #[clap(skip)]
    hooks: Hooks,

    /// Backup snapshots to generate
    #[clap(skip)]
    #[merge(strategy = merge_snapshots)]
    snapshots: Vec<Self>,

    /// Backup source, used within config file
    #[clap(skip)]
    #[merge(skip)]
    sources: Vec<String>,

    /// Other options for this source
    #[clap(skip)]
    #[merge(strategy = conflate::btreemap::append_or_ignore)]
    options: BTreeMap<String, String>,

    /// Job name for the metrics. Default: rustic-backup
    #[clap(long, value_name = "JOB_NAME", env = "RUSTIC_METRICS_JOB")]
    #[merge(strategy=conflate::option::overwrite_none)]
    pub metrics_job: Option<String>,

    /// Additional labels to set to generated metrics
    #[clap(long, value_name = "NAME=VALUE", value_parser = parse_labels, default_value = "")]
    #[merge(strategy=conflate::btreemap::append_or_ignore)]
    metrics_labels: BTreeMap<String, String>,
}

impl BackupCmd {
    fn validate(&self) -> Result<(), &str> {
        // manually check for a "source" field, check is not done by serde, see above.
        if !self.sources.is_empty() {
            return Err("key \"sources\" is not valid in the [backup] section!");
        }

        // manually check for a "name" field, check is not done by serde, see above.
        if self.name.is_some() {
            return Err("key \"name\" is not valid in the [backup] section!");
        }

        let snapshot_opts = &self.snapshots;
        // manually check for a "sources" field, check is not done by serde, see above.
        if snapshot_opts.iter().any(|opt| !opt.snapshots.is_empty()) {
            return Err("key \"snapshots\" is not valid in a [[backup.snapshots]] section!");
        }
        Ok(())
    }
}

/// Merge backup snapshots to generate
///
/// If a snapshot is already defined on left, use that. Else add it.
///
/// # Arguments
///
/// * `left` - Vector of backup sources
pub(crate) fn merge_snapshots(left: &mut Vec<BackupCmd>, mut right: Vec<BackupCmd>) {
    let order = |opt1: &BackupCmd, opt2: &BackupCmd| {
        opt1.name
            .cmp(&opt2.name)
            .then(opt1.sources.cmp(&opt2.sources))
    };

    left.append(&mut right);
    left.sort_by(order);
    left.dedup_by(|opt1, opt2| order(opt1, opt2).is_eq());
}

impl Runnable for BackupCmd {
    fn run(&self) {
        let config = RUSTIC_APP.config();
        if let Err(err) = config.backup.validate() {
            status_err!("{}", err);
            RUSTIC_APP.shutdown(Shutdown::Crash);
        }

        match config.repository.run(|repo| self.inner_run(repo)) {
            Ok(0) => {}
            Ok(_) => {
                let json_output =
                    config.global.progress_options.json_progress || self.json || config.backup.json;
                if json_output {
                    write_json_exit_error(EXIT_INVALID_SOURCE_DATA, UNREADABLE_SOURCE_WARNING);
                } else {
                    warn!("{UNREADABLE_SOURCE_WARNING}");
                }
                RUSTIC_APP.shutdown_with_exitcode(Shutdown::Graceful, EXIT_INVALID_SOURCE_DATA);
            }
            Err(err) => {
                status_err!("{}", err);
                RUSTIC_APP.shutdown(Shutdown::Crash);
            }
        }
    }
}

impl BackupCmd {
    fn inner_run(&self, repo: Repo) -> Result<u64> {
        let config = RUSTIC_APP.config();
        let hooks = self.hooks(
            &config.backup.hooks,
            "backup",
            itertools::join(&config.backup.sources, ","),
        );

        if self.uses_files_from() {
            return hooks.use_with(|| {
                let sources = self.sources_with_files_from()?;
                let snapshots = self.get_snapshots_to_backup(&sources)?;
                let repo = self.open_backup_repo(repo, &snapshots)?;
                Self::backup_snapshots(snapshots, &repo)
            });
        }

        let snapshots = self.get_snapshots_to_backup(&self.cli_sources)?;
        let repo = self.open_backup_repo(repo, &snapshots)?;
        hooks.use_with(|| Self::backup_snapshots(snapshots, &repo))
    }

    fn open_backup_repo(
        &self,
        repo: Repo,
        snapshots: &[(Self, PathList)],
    ) -> Result<IndexedIdsRepo> {
        let config = RUSTIC_APP.config();

        // Initialize repository if init is set and it is not yet initialized
        let do_init =
            self.init || config.backup.init || snapshots.iter().any(|(opts, _)| opts.init);
        let repo = if do_init && repo.config_id()?.is_none() {
            if config.global.dry_run {
                bail!(
                    "cannot initialize repository {} in dry-run mode!",
                    repo.name
                );
            }
            init(
                repo,
                &config.repository.credential_opts,
                &self.key_opts,
                &self.config_opts,
            )?
        } else {
            repo.open(&config.repository.credential_opts)?
        };
        Ok(repo.to_indexed_ids()?)
    }

    fn backup_snapshots(snapshots: Vec<(Self, PathList)>, repo: &IndexedIdsRepo) -> Result<u64> {
        let mut is_err = false;
        let mut source_errors = 0;
        for (opts, sources) in snapshots {
            match opts.backup_snapshot(sources.clone(), repo) {
                Ok(n) => source_errors += n,
                Err(err) => {
                    error!("error backing up {sources}: {err}");
                    is_err = true;
                }
            }
        }
        if is_err {
            Err(anyhow!("Not all snapshots were generated successfully!"))
        } else {
            Ok(source_errors)
        }
    }

    fn get_snapshots_to_backup(&self, cli_sources: &[String]) -> Result<Vec<(Self, PathList)>> {
        let config = RUSTIC_APP.config();
        let mut config_snapshots = config
            .backup
            .snapshots
            .iter()
            .map(|opt| (opt.clone(), PathList::from_iter(&opt.sources)));

        if !cli_sources.is_empty() {
            let sources = PathList::from_iter(cli_sources);
            let mut opts = self.clone();
            // merge Options from config file, if given
            if let Some((config_opts, _)) = config_snapshots.find(|(_, s)| s == &sources) {
                info!("merging sources={sources} section from config file");
                opts.merge(config_opts);
            }
            return Ok(vec![(opts, sources)]);
        }

        let config_snapshots: Vec<_> = config_snapshots
            // filter out using cli_name, if given
            .filter(|(opt, _)| {
                self.cli_name.is_empty()
                    || opt
                        .name
                        .as_ref()
                        .is_some_and(|name| self.cli_name.contains(name))
            })
            .map(|(opt, sources)| (self.clone().merge_from(opt), sources))
            .collect();

        if config_snapshots.is_empty() {
            bail!("no backup source given.");
        }

        info!("using backup sources from config file.");
        Ok(config_snapshots)
    }

    fn uses_files_from(&self) -> bool {
        !self.files_from_verbatim.is_empty() || !self.files_from_raw.is_empty()
    }

    /// Positional sources plus the paths read from literal list files.
    fn sources_with_files_from(&self) -> Result<Vec<String>> {
        if self.stdin_command.is_some() || self.cli_sources.iter().any(|s| s == "-") {
            bail!(
                "backing up stdin cannot be combined with --files-from-verbatim or --files-from-raw"
            );
        }
        let mut sources =
            super::files_from::collect(&self.files_from_verbatim, &self.files_from_raw)?;
        sources.extend(self.cli_sources.iter().cloned());
        if sources.is_empty() {
            bail!("nothing to backup, please specify source files/dirs");
        }
        Ok(sources)
    }
    fn hooks(&self, hooks: &Hooks, action: &str, source: impl Display) -> Hooks {
        let mut hooks_variables =
            HashMap::from([("RUSTIC_ACTION".to_string(), action.to_string())]);

        if let Some(label) = &self.snap_opts.label {
            let _ = hooks_variables.insert("RUSTIC_BACKUP_LABEL".to_string(), label.to_string());
        }

        let source = source.to_string();
        if !source.is_empty() {
            let _ = hooks_variables.insert("RUSTIC_BACKUP_SOURCES".to_string(), source.clone());
        }

        let mut tags = StringList::default();
        tags.add_all(self.snap_opts.tags.clone());
        let tags = tags.to_string();
        if !tags.is_empty() {
            let _ = hooks_variables.insert("RUSTIC_BACKUP_TAGS".to_string(), tags);
        }

        let hooks = if action == "backup" {
            hooks.with_context("backup")
        } else {
            hooks.with_context(&format!("backup {source}"))
        };

        hooks.with_env(&hooks_variables)
    }

    fn backup_source(
        source: &PathList,
        from_list: bool,
        options: BTreeMap<String, String>,
        ls: bool,
        backup_opts: BackupOptions,
        snap: &mut SnapshotFile,
        repo: &IndexedIdsRepo,
    ) -> Result<(bool, u64)> {
        if from_list {
            let (checked, source_errors) = super::files_from::checked_paths(source);
            if checked.is_empty() {
                return Ok((false, source_errors));
            }
            let source = super::files_from::ListedSources::new(&checked, &backup_opts)?;
            let paths: Vec<_> = checked.into_iter().map(|(path, _)| path).collect();
            Self::archive(repo, &backup_opts, ls, &source, snap, &paths)?;
            return Ok((true, source_errors));
        }

        let backup_stdin = PathList::from_string("-")?;
        let source = source
            .clone()
            .sanitize()
            .with_context(|| format!("error sanitizing backup sources {source}"))?;

        if source.len() == 1
                // TODO: This check should not be done on PathList, but in the sources list directly
                && let Some(path) = source[0].to_string_lossy().strip_prefix("opendal:")
        {
            let source = OpenDALBackend::new(path, options)?.as_source(&backup_opts.excludes)?;
            Self::archive(repo, &backup_opts, ls, &source, snap, &[PathBuf::new()])?;
        } else if source == backup_stdin {
            let path = PathBuf::from(&backup_opts.stdin_filename);
            let backup_paths = vec![path.clone()];
            if let Some(command) = &backup_opts.stdin_command {
                let src = ChildStdoutSource::new(command, path)?;
                Self::archive(repo, &backup_opts, ls, &src, snap, &backup_paths)?;
                src.finish()?;
            } else {
                let src = StdinSource::new(path);
                Self::archive(repo, &backup_opts, ls, &src, snap, &backup_paths)?;
            }
        } else {
            let backup_path = source.paths();
            let src = LocalSource::new(
                backup_opts.ignore_save_opts,
                &backup_opts.excludes,
                &backup_opts.ignore_filter_opts,
                &backup_path,
            )?;
            Self::archive(repo, &backup_opts, ls, &src, snap, &backup_path)?;
        };
        Ok((true, 0))
    }

    pub fn archive<R>(
        repo: &IndexedIdsRepo,
        opts: &BackupOptions,
        ls: bool,
        src: &R,
        snap: &mut SnapshotFile,
        backup_paths: &[PathBuf],
    ) -> Result<()>
    where
        R: ReadSource + 'static,
        <R as ReadSource>::Open: Send,
        <R as ReadSource>::Iter: Send,
    {
        if ls {
            let lister = LsCmd {
                long: true,
                ..Default::default()
            };
            lister.display(src.entries().map(|e| Ok(e?.as_tree_entry())))?;
        } else {
            let snapshot = std::mem::take(snap);
            let snapshot = repo.archive(opts, src, snapshot, backup_paths)?;
            *snap = snapshot;
        }
        Ok(())
    }

    fn backup_snapshot(mut self, source: PathList, repo: &IndexedIdsRepo) -> Result<u64> {
        let config = RUSTIC_APP.config();
        let snapshot_opts = &config.backup.snapshots;
        if let Some(path) = &self.as_path {
            // as_path only works in combination with a single target
            if source.len() > 1 {
                bail!("as-path only works with a single source!");
            }
            // merge Options from config file using as_path, if given
            if let Some(path) = path.as_os_str().to_str()
                && let Some(idx) = snapshot_opts
                    .iter()
                    .position(|opt| opt.sources == vec![path])
            {
                info!("merging snapshot=\"{path}\" section from config file");
                self.merge(snapshot_opts[idx].clone());
            }
        }

        // use hooks definition before merging "backup" section
        let hooks = self.hooks.clone();

        // merge "backup" section from config file, if given
        self.merge(config.backup.clone());
        let from_list = self.uses_files_from();
        if from_list && self.stdin_command.is_some() {
            bail!("backing up stdin cannot be combined with source lists");
        }

        let hooks = self.hooks(&hooks, "source-specific-backup", &source);

        // use global group-by if not set
        let mut parent_opts = self.parent_opts;
        parent_opts.group_by = parent_opts.group_by.or(config.global.group_by);

        let backup_opts = BackupOptions::default()
            .stdin_filename(self.stdin_filename.unwrap_or_else(|| "stdin".to_string()))
            .stdin_command(self.stdin_command)
            .as_path(self.as_path)
            .parent_opts(parent_opts)
            .ignore_save_opts(self.ignore_save_opts)
            .excludes(self.excludes)
            .ignore_filter_opts(self.ignore_filter_opts)
            .no_scan(self.no_scan)
            .dry_run(config.global.dry_run);

        let mut snap = self.snap_opts.to_snapshot()?;
        snap.program_version = program_version();
        let (backed_up, source_errors) = hooks.use_with(|| {
            Self::backup_source(
                &source,
                from_list,
                self.options,
                self.ls,
                backup_opts,
                &mut snap,
                repo,
            )
        })?;

        if !backed_up {
            return Ok(source_errors);
        }
        if self.ls {
            // no output here
        } else if config.global.progress_options.json_progress {
            write_json_progress_summary(&snap)?;
        } else if self.json {
            let mut stdout = std::io::stdout();
            serde_json::to_writer_pretty(&mut stdout, &snap)?;
        } else if self.long {
            let output = output_backup(&snap)?;
            println!("{output}");
        } else {
            let summary = snap.summary.as_ref().unwrap();
            info!(
                "Files:       {} new, {} changed, {} unchanged",
                summary.files_new, summary.files_changed, summary.files_unmodified
            );
            info!(
                "Dirs:        {} new, {} changed, {} unchanged",
                summary.dirs_new, summary.dirs_changed, summary.dirs_unmodified
            );
            debug!("Data Blobs:  {} new", summary.data_blobs);
            debug!("Tree Blobs:  {} new", summary.tree_blobs);
            info!(
                "Added to the repo: {} (raw: {})",
                bytes_size_to_string(summary.data_added_packed),
                bytes_size_to_string(summary.data_added)
            );

            info!(
                "processed {} files, {}",
                summary.total_files_processed,
                bytes_size_to_string(summary.total_bytes_processed)
            );
            info!("snapshot {} successfully saved.", snap.id);
        }

        if config.global.is_metrics_configured() {
            // Merge global metrics labels
            conflate::btreemap::append_or_ignore(
                &mut self.metrics_labels,
                config.global.metrics_labels.clone(),
            );
            if let Err(err) = publish_metrics(&snap, self.metrics_job, self.metrics_labels) {
                warn!("error pushing metrics: {err}");
            }
        }

        info!("backup of {source} done.");
        Ok(source_errors + snap.summary.as_ref().map_or(0, |s| s.error_count))
    }
}

#[derive(Serialize)]
struct JsonProgressSummary {
    message_type: &'static str,
    files_new: u64,
    files_changed: u64,
    files_unmodified: u64,
    dirs_new: u64,
    dirs_changed: u64,
    dirs_unmodified: u64,
    data_blobs: u64,
    tree_blobs: u64,
    data_added: u64,
    data_added_packed: u64,
    total_files_processed: u64,
    total_bytes_processed: u64,
    total_duration: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_id: Option<SnapshotId>,
}

#[derive(Serialize)]
struct JsonExitError {
    message_type: &'static str,
    code: i32,
    message: &'static str,
}

fn write_json_exit_error(code: i32, message: &'static str) {
    let err = JsonExitError {
        message_type: "exit_error",
        code,
        message,
    };
    let mut stderr = std::io::stderr().lock();
    _ = serde_json::to_writer(&mut stderr, &err);
    _ = writeln!(stderr);
}

fn write_json_progress_summary(snap: &SnapshotFile) -> Result<()> {
    if let Some(summary) = snap.summary.as_ref() {
        let snapshot_id = (snap.id != SnapshotId::default()).then_some(snap.id);
        let json_rogress = JsonProgressSummary {
            message_type: "summary",
            files_new: summary.files_new,
            files_changed: summary.files_changed,
            files_unmodified: summary.files_unmodified,
            dirs_new: summary.dirs_new,
            dirs_changed: summary.dirs_changed,
            dirs_unmodified: summary.dirs_unmodified,
            data_blobs: summary.data_blobs,
            tree_blobs: summary.tree_blobs,
            data_added: summary.data_added,
            data_added_packed: summary.data_added_packed,
            total_files_processed: summary.total_files_processed,
            total_bytes_processed: summary.total_bytes_processed,
            total_duration: summary.total_duration,
            snapshot_id,
        };
        let mut stdout = std::io::stdout();
        serde_json::to_writer(&mut stdout, &json_rogress)?;
        println!();
    }
    Ok(())
}

#[cfg(not(any(feature = "prometheus", feature = "opentelemetry")))]
fn publish_metrics(
    snap: &SnapshotFile,
    job_name: Option<String>,
    mut labels: BTreeMap<String, String>,
) -> Result<()> {
    Err(anyhow!("metrics support is not compiled-in!"))
}

#[cfg(any(feature = "prometheus", feature = "opentelemetry"))]
fn publish_metrics(
    snap: &SnapshotFile,
    job_name: Option<String>,
    mut labels: BTreeMap<String, String>,
) -> Result<()> {
    use crate::metrics::MetricValue::*;
    use crate::metrics::{Metric, MetricsExporter};

    let summary = snap.summary.as_ref().expect("Reaching the 'push to prometheus' point should only happen for successful backups, which must have a summary set.");
    let metrics = [
        Metric {
            name: "rustic_backup_time",
            description: "Timestamp of this snapshot",
            value: Float(snap.time.timestamp().as_millisecond() as f64 / 1000.),
        },
        Metric {
            name: "rustic_backup_files_new",
            description: "New files compared to the last (i.e. parent) snapshot",
            value: Int(summary.files_new),
        },
        Metric {
            name: "rustic_backup_files_changed",
            description: "Changed files compared to the last (i.e. parent) snapshot",
            value: Int(summary.files_changed),
        },
        Metric {
            name: "rustic_backup_files_unmodified",
            description: "Unchanged files compared to the last (i.e. parent) snapshot",
            value: Int(summary.files_unmodified),
        },
        Metric {
            name: "rustic_backup_total_files_processed",
            description: "Total processed files",
            value: Int(summary.total_files_processed),
        },
        Metric {
            name: "rustic_backup_total_bytes_processed",
            description: "Total size of all processed files",
            value: Int(summary.total_bytes_processed),
        },
        Metric {
            name: "rustic_backup_dirs_new",
            description: "New directories compared to the last (i.e. parent) snapshot",
            value: Int(summary.dirs_new),
        },
        Metric {
            name: "rustic_backup_dirs_changed",
            description: "Changed directories compared to the last (i.e. parent) snapshot",
            value: Int(summary.dirs_changed),
        },
        Metric {
            name: "rustic_backup_dirs_unmodified",
            description: "Unchanged directories compared to the last (i.e. parent) snapshot",
            value: Int(summary.dirs_unmodified),
        },
        Metric {
            name: "rustic_backup_total_dirs_processed",
            description: "Total processed directories",
            value: Int(summary.total_dirs_processed),
        },
        Metric {
            name: "rustic_backup_total_dirsize_processed",
            description: "Total size of all processed dirs",
            value: Int(summary.total_dirsize_processed),
        },
        Metric {
            name: "rustic_backup_data_blobs",
            description: "Total number of data blobs added by this snapshot",
            value: Int(summary.data_blobs),
        },
        Metric {
            name: "rustic_backup_tree_blobs",
            description: "Total number of tree blobs added by this snapshot",
            value: Int(summary.tree_blobs),
        },
        Metric {
            name: "rustic_backup_data_added",
            description: "Total uncompressed bytes added by this snapshot",
            value: Int(summary.data_added),
        },
        Metric {
            name: "rustic_backup_data_added_packed",
            description: "Total bytes added to the repository by this snapshot",
            value: Int(summary.data_added_packed),
        },
        Metric {
            name: "rustic_backup_data_added_files",
            description: "Total uncompressed bytes (new/changed files) added by this snapshot",
            value: Int(summary.data_added_files),
        },
        Metric {
            name: "rustic_backup_data_added_files_packed",
            description: "Total bytes for new/changed files added to the repository by this snapshot",
            value: Int(summary.data_added_files_packed),
        },
        Metric {
            name: "rustic_backup_data_added_trees",
            description: "Total uncompressed bytes (new/changed directories) added by this snapshot",
            value: Int(summary.data_added_trees),
        },
        Metric {
            name: "rustic_backup_data_added_trees_packed",
            description: "Total bytes (new/changed directories) added to the repository by this snapshot",
            value: Int(summary.data_added_trees_packed),
        },
        Metric {
            name: "rustic_backup_backup_start",
            description: "Start time of the backup. This may differ from the snapshot `time`.",
            value: Float(summary.backup_start.timestamp().as_millisecond() as f64 / 1000.),
        },
        Metric {
            name: "rustic_backup_backup_end",
            description: "The time that the backup has been finished.",
            value: Float(summary.backup_end.timestamp().as_millisecond() as f64 / 1000.),
        },
        Metric {
            name: "rustic_backup_backup_duration",
            description: "Total duration of the backup in seconds, i.e. the time between `backup_start` and `backup_end`",
            value: Float(summary.backup_duration),
        },
        Metric {
            name: "rustic_backup_total_duration",
            description: "Total duration that the rustic command ran in seconds",
            value: Float(summary.total_duration),
        },
    ];

    _ = labels
        .entry("paths".to_string())
        .or_insert_with(|| format!("{}", snap.paths));
    _ = labels
        .entry("hostname".to_owned())
        .or_insert_with(|| snap.hostname.clone());
    _ = labels
        .entry("snapshot_label".to_string())
        .or_insert_with(|| snap.label.clone());
    _ = labels
        .entry("tags".to_string())
        .or_insert_with(|| format!("{}", snap.tags));

    let job_name = job_name.as_deref().unwrap_or("rustic_backup");
    let global_config = &RUSTIC_APP.config().global;

    #[cfg(feature = "prometheus")]
    if let Some(prometheus_endpoint) = &global_config.prometheus {
        use crate::metrics::prometheus::PrometheusExporter;

        let metrics_exporter = PrometheusExporter {
            endpoint: prometheus_endpoint.clone(),
            job_name: job_name.to_string(),
            grouping: labels.clone(),
            prometheus_user: global_config.prometheus_user.clone(),
            prometheus_pass: global_config.prometheus_pass.clone(),
        };

        metrics_exporter
            .push_metrics(metrics.as_slice())
            .context("pushing prometheus metrics")?;
    }

    #[cfg(not(feature = "prometheus"))]
    if global_config.prometheus.is_some() {
        bail!("prometheus metrics support is not compiled-in!");
    }

    #[cfg(feature = "opentelemetry")]
    if let Some(otlp_endpoint) = &global_config.opentelemetry {
        use crate::metrics::opentelemetry::OpentelemetryExporter;

        let metrics_exporter = OpentelemetryExporter {
            endpoint: otlp_endpoint.clone(),
            service_name: job_name.to_string(),
            labels: global_config.metrics_labels.clone(),
        };

        metrics_exporter
            .push_metrics(metrics.as_slice())
            .context("pushing opentelemetry metrics")?;
    }

    #[cfg(not(feature = "opentelemetry"))]
    if global_config.opentelemetry.is_some() {
        bail!("opentelemetry metrics support is not compiled-in!");
    }

    Ok(())
}
