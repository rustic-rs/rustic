//! One merged tree of all snapshots, with the versions of each entry
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{OsStr, OsString},
    hash::Hash,
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind};
use itertools::Itertools;
use jiff::{Timestamp, tz::TimeZone};
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Paragraph},
};
use rustic_core::{
    TreeId,
    repofile::{Node, SnapshotFile, Tree},
};
use similar::TextDiff;
use style::palette::tailwind;

use crate::{
    commands::tui::{
        TuiResult,
        diff::{Diff, DiffResult},
        restore::Restore,
        summary::SummaryMap,
        widgets::{
            Draw, PopUpInput, PopUpPrompt, PopUpText, ProcessEvent, PromptResult, SelectTable,
            TextInputResult, WithBlock, popup_prompt, popup_scrollable_text, popup_text,
        },
    },
    helpers::bytes_size_to_string,
    repository::IndexedRepo,
};

const MAX_TEXT_SIZE: u64 = 1_000_000;

const DELETED_COLOR: Color = tailwind::RED.c400;

const MAX_READERS: usize = 16;
/// Limits the memory needed for large folders which differ in many snapshots
const MAX_TREES_IN_MEMORY: usize = 16;
const SLOW_READ: Duration = Duration::from_millis(150);
const MAX_DIFF_TIME: Duration = Duration::from_secs(1);

const INFO_TEXT: &str = "(Esc) quit | (Enter) open | (Backspace) back | (Tab) switch pane | (v) view | (d) diff | (r) restore | (?) help";

const MIXED_HOSTS_TEXT: &str = "Snapshots of several hosts are mixed: files may wrongly show as changed or deleted. Use --filter-host or mark snapshots of one host.";

const HELP_TEXT: &str = r"
The left pane merges the content of a folder over all snapshots.
The right pane lists the versions of the selected entry, newest first. It also
shows when the entry was deleted, i.e. missing in some snapshots.
Versions of a folder include changes of metadata, e.g. times or permissions.

      Enter : enter folder / go to the versions of a file
  Backspace : back to the files / to the parent folder / leave this view
        Tab : switch pane, e.g. to select a version of a folder
          v : view the selected version (text files only, up to 1MB)
          d : diff the selected version with the previous one
          r : restore the selected version
      q,Esc : exit
          ? : show this help page
 ";

/// Consecutive snapshots in which an entry has the same content
#[derive(Debug)]
struct Version {
    /// `None` if the entry is deleted in these snapshots
    node: Option<Node>,
    /// indices of the snapshots, newest first
    snapshots: Range<usize>,
}

#[derive(Debug)]
struct Entry {
    name: OsString,
    is_dir: bool,
    versions: Vec<Version>,
}

impl Entry {
    fn is_deleted(&self) -> bool {
        self.versions[0].node.is_none()
    }

    /// The existing versions with their index, newest first
    fn existing(&self) -> impl Iterator<Item = (usize, &Node)> {
        self.versions
            .iter()
            .enumerate()
            .filter_map(|(idx, version)| Some((idx, version.node.as_ref()?)))
    }

    /// The next older existing version with its index
    fn previous(&self, idx: usize) -> Option<(usize, &Node)> {
        self.existing().find(|(older, _)| *older > idx)
    }
}

fn same_content(a: &Node, b: &Node) -> bool {
    a.node_type == b.node_type && a.content == b.content && a.subtree == b.subtree
}

/// Merges the trees of a folder, which must be added newest snapshot first
#[derive(Default)]
struct MergedTrees(BTreeMap<(bool, OsString), Vec<Version>>);

impl MergedTrees {
    /// Adds a tree which is the same in all given snapshots
    fn add(&mut self, tree: &Tree, snapshots: &Range<usize>) {
        for node in &tree.nodes {
            let folders_first = !node.is_dir();
            let versions = self
                .0
                .entry((folders_first, node.name().into_owned()))
                .or_default();
            let known = versions.last().map_or(0, |version| version.snapshots.end);
            if known < snapshots.start {
                versions.push(Version {
                    node: None,
                    snapshots: known..snapshots.start,
                });
            }
            match versions.last_mut() {
                Some(Version {
                    node: Some(newer),
                    snapshots: seen,
                }) if same_content(newer, node) => seen.end = snapshots.end,
                _ => versions.push(Version {
                    node: Some(node.clone()),
                    snapshots: snapshots.clone(),
                }),
            }
        }
    }

    fn into_entries(self) -> Vec<Entry> {
        self.0
            .into_iter()
            .map(|((is_file, name), versions)| Entry {
                name,
                is_dir: !is_file,
                versions,
            })
            .collect()
    }
}

/// Consecutive snapshots with the ids of their distinct trees
struct Batch<K> {
    ids: Vec<K>,
    snapshots: Range<usize>,
}

/// Splits the snapshots such that each batch has at most `max` distinct trees
fn batches<K: Copy + Eq + Hash>(trees: &[Option<K>], max: usize) -> Vec<Batch<K>> {
    let mut batches = Vec::new();
    let mut start = 0;
    while start < trees.len() {
        let mut ids = HashSet::new();
        let len = trees[start..]
            .iter()
            .take_while(|id| {
                id.is_none_or(|id| ids.contains(&id) || (ids.len() < max && ids.insert(id)))
            })
            .count();
        batches.push(Batch {
            ids: ids.into_iter().collect(),
            snapshots: start..start + len,
        });
        start += len;
    }
    batches
}

/// Calls `read` for all keys in parallel, and `on_wait` with the number of results so far if this
/// is not done shortly after `start`
fn read_parallel<K: Copy + Eq + Hash + Sync, V: Send>(
    keys: &[K],
    start: Instant,
    read: impl Fn(&K) -> Result<V> + Sync,
    mut on_wait: impl FnMut(usize),
) -> Result<HashMap<K, V>> {
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..keys.len().min(MAX_READERS) {
            let sender = sender.clone();
            let (next, read) = (&next, &read);
            _ = scope.spawn(move || {
                while let Some(idx) = Some(next.fetch_add(1, Ordering::Relaxed))
                    && idx < keys.len()
                    && sender.send((idx, read(&keys[idx]))).is_ok()
                {}
            });
        }
        // without other senders, receiving fails instead of blocking if a reader panics
        drop(sender);
        // the receiver must be dropped on errors, such that the readers stop
        let receiver = receiver;
        let mut values = HashMap::new();
        while values.len() < keys.len() {
            match receiver.recv_timeout(SLOW_READ.saturating_sub(start.elapsed())) {
                Ok((idx, value)) => _ = values.insert(keys[idx], value?),
                Err(_) => {
                    on_wait(values.len());
                    let (idx, value) = receiver.recv()?;
                    _ = values.insert(keys[idx], value?);
                }
            }
        }
        if start.elapsed() > SLOW_READ {
            on_wait(values.len());
        }
        Ok(values)
    })
}

/// `notes.md` -> `notes.2026-12-28_091706.md`, to not restore over the current file by default
fn restore_name(name: &OsStr, time: &str) -> String {
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or(name).to_string_lossy();
    path.extension().map_or_else(
        || format!("{stem}.{time}"),
        |ext| format!("{stem}.{time}.{}", ext.to_string_lossy()),
    )
}

fn local_time(time: Option<Timestamp>, format: &str) -> String {
    time.map_or_else(
        || "?".to_string(),
        |t| {
            t.to_zoned_datetime(TimeZone::system())
                .strftime(format)
                .to_string()
        },
    )
}

fn snapshot_time(snapshot: &SnapshotFile) -> String {
    local_time(Some(snapshot.time.timestamp()), "%Y-%m-%d %H:%M")
}

enum CurrentScreen<'a> {
    Browse,
    Message(PopUpText),
    ShowText(Box<PopUpInput>),
    Restore(Box<Restore<'a>>),
    Diff(Box<Diff<'a>>),
    PromptExit(PopUpPrompt),
    PromptLeave(PopUpPrompt),
}

pub enum HistoryResult {
    Exit,
    Return,
    None,
}

impl TuiResult for HistoryResult {
    fn exit(&self) -> bool {
        !matches!(self, Self::None)
    }
}

pub struct History<'a> {
    current_screen: CurrentScreen<'a>,
    repo: &'a IndexedRepo,
    snapshots: Vec<SnapshotFile>,
    path: PathBuf,
    parents: Vec<(Vec<Entry>, usize)>,
    entries: Vec<Entry>,
    entry_table: WithBlock<SelectTable>,
    version_table: WithBlock<SelectTable>,
    in_versions: bool,
}

impl<'a> History<'a> {
    pub fn new(
        repo: &'a IndexedRepo,
        mut snapshots: Vec<SnapshotFile>,
        path: Option<&Path>,
    ) -> Result<Self> {
        snapshots.sort_unstable_by(|a, b| b.cmp(a));
        let table = |header: &[&'static str]| {
            WithBlock::new(
                SelectTable::new(header.iter().copied().map(Text::from).collect()),
                Block::new(),
            )
        };
        let mut app = Self {
            current_screen: CurrentScreen::Browse,
            repo,
            snapshots,
            path: PathBuf::from("/"),
            parents: Vec::new(),
            entries: Vec::new(),
            entry_table: table(&["Name", "Versions", "Newest", "Status"]),
            version_table: table(&["Modified", "Size", "Snapshots", "Newest snapshot"]),
            in_versions: false,
        };
        let trees: Vec<_> = app.snapshots.iter().map(|sn| Some(sn.tree)).collect();
        let entries = app.read_entries(&trees)?;
        app.show(entries, 0);
        if let Some(path) = path {
            app.goto(path)?;
        } else {
            while let [entry] = app.entries.as_slice()
                && entry.is_dir
            {
                app.enter()?;
            }
            // the skipped folders have no other content: don't go back to them
            app.parents.clear();
        }
        Ok(app)
    }

    fn read_entries(&self, trees: &[Option<TreeId>]) -> Result<Vec<Entry>> {
        let start = Instant::now();
        let batches = batches(trees, MAX_TREES_IN_MEMORY);
        let total: usize = batches.iter().map(|batch| batch.ids.len()).sum();
        let mut progress = None;
        let mut read = 0;
        let mut merged = MergedTrees::default();
        for Batch { ids, snapshots } in batches {
            let by_id = read_parallel(
                &ids,
                start,
                |id| Ok(self.repo.get_tree(id)?),
                |done| {
                    let (progress, shown) = progress.get_or_insert_with(|| {
                        let progress = self.repo.progress_counter("loading folder...");
                        progress.set_length(total as u64);
                        (progress, 0)
                    });
                    progress.inc((read + done - *shown) as u64);
                    *shown = read + done;
                },
            )?;
            read += ids.len();
            let mut start = snapshots.start;
            for same in trees[snapshots].chunk_by(|a, b| a == b) {
                let end = start + same.len();
                if let Some(id) = same[0] {
                    merged.add(&by_id[&id], &(start..end));
                }
                start = end;
            }
        }
        Ok(merged.into_entries())
    }

    fn show(&mut self, entries: Vec<Entry>, selected: usize) {
        self.entries = entries;
        self.in_versions = false;

        let rows = self
            .entries
            .iter()
            .map(|entry| {
                let name = entry.name.to_string_lossy();
                let (status, style) = if entry.is_deleted() {
                    ("deleted", Style::new().fg(DELETED_COLOR))
                } else {
                    ("", Style::new())
                };
                [
                    if entry.is_dir {
                        format!("{name}/")
                    } else {
                        name.to_string()
                    },
                    entry.existing().count().to_string(),
                    local_time(
                        entry
                            .existing()
                            .next()
                            .and_then(|(_, node)| node.meta.mtime),
                        "%Y-%m-%d %H:%M",
                    ),
                    status.to_string(),
                ]
                .into_iter()
                .map(|text| Text::styled(text, style))
                .collect()
            })
            .collect();
        self.entry_table.widget.set_content(rows, 1);
        if self.entries.is_empty() {
            self.entry_table.widget.select(None);
        } else {
            self.entry_table.widget.set_to(selected);
        }
        self.update_versions();
    }

    fn update_versions(&mut self) {
        let rows: Vec<_> = self
            .selected_entry()
            .into_iter()
            .flat_map(|entry| &entry.versions)
            .map(|version| {
                let snapshot = &self.snapshots[version.snapshots.start];
                let (modified, size, style) = version.node.as_ref().map_or_else(
                    || {
                        (
                            "deleted".to_string(),
                            String::new(),
                            Style::new().fg(DELETED_COLOR),
                        )
                    },
                    |node| {
                        let size = if node.is_file() {
                            bytes_size_to_string(node.meta.size)
                        } else {
                            String::new()
                        };
                        (
                            local_time(node.meta.mtime, "%Y-%m-%d %H:%M:%S"),
                            size,
                            Style::new(),
                        )
                    },
                );
                [
                    modified,
                    size,
                    version.snapshots.len().to_string(),
                    format!("{} {}", snapshot.id, snapshot_time(snapshot)),
                ]
                .into_iter()
                .map(|text| Text::styled(text, style))
                .collect()
            })
            .collect();
        let newest = self
            .selected_entry()
            .and_then(|entry| entry.existing().next())
            .map(|(idx, _)| idx);
        self.version_table.widget.set_content(rows, 1);
        self.version_table.widget.select(None);
        if let Some(newest) = newest {
            self.version_table.widget.set_to(newest);
        }
    }

    fn selected_entry(&self) -> Option<&Entry> {
        self.entries.get(self.entry_table.widget.selected()?)
    }

    fn selected_version(&self) -> Option<(&Entry, usize, Option<&Node>)> {
        let entry = self.selected_entry()?;
        let idx = self.version_table.widget.selected()?;
        Some((entry, idx, entry.versions[idx].node.as_ref()))
    }

    fn enter(&mut self) -> Result<()> {
        let Some(entry) = self.selected_entry() else {
            return Ok(());
        };
        if !entry.is_dir {
            self.in_versions = true;
            return Ok(());
        }
        let mut trees = vec![None; self.snapshots.len()];
        for version in &entry.versions {
            trees[version.snapshots.clone()]
                .fill(version.node.as_ref().and_then(|node| node.subtree));
        }
        let name = entry.name.clone();
        let entries = self.read_entries(&trees)?;
        self.path.push(name);
        let selected = self.entry_table.widget.selected().unwrap_or_default();
        self.parents
            .push((std::mem::take(&mut self.entries), selected));
        self.show(entries, 0);
        Ok(())
    }

    fn goback(&mut self) {
        if self.in_versions {
            self.in_versions = false;
        } else if let Some((entries, selected)) = self.parents.pop() {
            _ = self.path.pop();
            self.show(entries, selected);
        }
    }

    fn goto(&mut self, path: &Path) -> Result<()> {
        let mut names = path
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .peekable();
        while let Some(name) = names.next() {
            let is_last = names.peek().is_none();
            let idx = self
                .entries
                .iter()
                .positions(|entry| entry.name == name && (is_last || entry.is_dir))
                .min_by_key(|idx| self.entries[*idx].is_deleted())
                .ok_or_else(|| anyhow::anyhow!("no snapshot has {}", path.display()))?;
            self.entry_table.widget.set_to(idx);
            self.update_versions();
            self.enter()?;
        }
        Ok(())
    }

    fn read_text(&self, node: &Node) -> Result<Option<String>> {
        // reading is not supported on cold repositories
        if !node.is_file()
            || node.meta.size > MAX_TEXT_SIZE
            || self.repo.config().is_hot == Some(true)
        {
            return Ok(None);
        }
        let data = self
            .repo
            .open_file(node)?
            .read_at(self.repo, 0, node.meta.size.try_into()?)?;
        Ok(String::from_utf8(data.to_vec()).ok())
    }

    fn view(&self) -> Result<Option<CurrentScreen<'a>>> {
        let Some((entry, idx, node)) = self.selected_version() else {
            return Ok(None);
        };
        let Some(node) = node else {
            return Ok(Some(deleted_message()));
        };
        Ok(Some(self.read_text(node)?.map_or_else(
            || message("view", "only text files up to 1MB can be viewed"),
            |text| show_text(self.source(entry, idx), &text),
        )))
    }

    fn diff(&self) -> Result<Option<CurrentScreen<'a>>> {
        let Some((entry, idx, node)) = self.selected_version() else {
            return Ok(None);
        };
        let Some(node) = node else {
            return Ok(Some(deleted_message()));
        };
        let Some((older_idx, older)) = entry.previous(idx) else {
            return Ok(Some(message("diff", "this is the oldest version")));
        };
        if same_content(older, node) {
            return Ok(Some(message("diff", "the previous version is identical")));
        }
        if entry.is_dir {
            return Ok(Some(self.diff_folder(entry, older_idx, idx)?));
        }
        let (Some(old), Some(new)) = (self.read_text(older)?, self.read_text(node)?) else {
            return Ok(Some(message(
                "diff",
                "only text files up to 1MB can be compared",
            )));
        };
        if old == new {
            return Ok(Some(message("diff", "the previous version is identical")));
        }
        let diff = TextDiff::configure()
            .timeout(MAX_DIFF_TIME)
            .diff_lines(&old, &new)
            .unified_diff()
            .header(&self.source(entry, older_idx), &self.source(entry, idx))
            .to_string();
        Ok(Some(show_text(
            format!("diff {}", entry.name.to_string_lossy()),
            &diff,
        )))
    }

    fn diff_folder(&self, entry: &Entry, older: usize, newer: usize) -> Result<CurrentScreen<'a>> {
        let path = self.path.join(&entry.name);
        let path = path.to_string_lossy();
        let mut diff = Diff::new(
            self.repo,
            self.snapshot(entry, older).clone(),
            self.snapshot(entry, newer).clone(),
            &path,
            &path,
            SummaryMap::default(),
        )?
        .close_with_esc();
        if diff.is_empty() {
            diff.toggle_ignore_metadata()?;
        }
        Ok(CurrentScreen::Diff(Box::new(diff)))
    }

    fn restore(&self) -> Option<CurrentScreen<'a>> {
        let (entry, idx, node) = self.selected_version()?;
        let Some(node) = node else {
            return Some(deleted_message());
        };
        let target = restore_name(&entry.name, &local_time(node.meta.mtime, "%Y-%m-%d_%H%M%S"));
        Some(CurrentScreen::Restore(Box::new(Restore::new(
            self.repo,
            node.clone(),
            self.source(entry, idx),
            &target,
        ))))
    }

    fn handle(&mut self, event: Event) -> Result<HistoryResult> {
        use KeyCode::{Backspace, Char, Enter, Esc, Left, Right, Tab};
        let done = match &mut self.current_screen {
            CurrentScreen::Browse => {
                let Event::Key(key) = event else {
                    return Ok(HistoryResult::None);
                };
                if key.kind != KeyEventKind::Press {
                    return Ok(HistoryResult::None);
                }
                let screen = match key.code {
                    Enter | Right => {
                        self.enter()?;
                        None
                    }
                    Backspace | Left if !self.in_versions && self.parents.is_empty() => {
                        Some(CurrentScreen::PromptLeave(popup_prompt(
                            "leave history",
                            "do you want to leave the history view? (y/n)".into(),
                        )))
                    }
                    Backspace | Left => {
                        self.goback();
                        None
                    }
                    Tab => {
                        self.in_versions = !self.in_versions;
                        None
                    }
                    Esc | Char('q') => Some(CurrentScreen::PromptExit(popup_prompt(
                        "exit rustic",
                        "do you want to exit? (y/n)".into(),
                    ))),
                    Char('?') => Some(message("help", HELP_TEXT)),
                    Char('v') => self.view()?,
                    Char('d') => self.diff()?,
                    Char('r') => self.restore(),
                    _ if self.in_versions => {
                        self.version_table.input(event);
                        None
                    }
                    _ => {
                        self.entry_table.input(event);
                        self.update_versions();
                        None
                    }
                };
                if let Some(screen) = screen {
                    self.current_screen = screen;
                }
                false
            }
            CurrentScreen::Message(_) => {
                matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press)
            }
            CurrentScreen::ShowText(text) => !matches!(text.input(event), TextInputResult::None),
            CurrentScreen::Restore(restore) => restore.input(event)?,
            CurrentScreen::Diff(diff) => match diff.input(event)? {
                DiffResult::Exit => return Ok(HistoryResult::Exit),
                DiffResult::Return(_) => true,
                DiffResult::None => false,
            },
            CurrentScreen::PromptExit(prompt) => match prompt.input(event) {
                PromptResult::Ok => return Ok(HistoryResult::Exit),
                PromptResult::Cancel => true,
                PromptResult::None => false,
            },
            CurrentScreen::PromptLeave(prompt) => match prompt.input(event) {
                PromptResult::Ok => return Ok(HistoryResult::Return),
                PromptResult::Cancel => true,
                PromptResult::None => false,
            },
        };
        if done {
            self.current_screen = CurrentScreen::Browse;
        }
        Ok(HistoryResult::None)
    }

    fn snapshot(&self, entry: &Entry, idx: usize) -> &SnapshotFile {
        &self.snapshots[entry.versions[idx].snapshots.start]
    }

    fn source(&self, entry: &Entry, idx: usize) -> String {
        let snapshot = self.snapshot(entry, idx);
        format!("{}:{}", snapshot.id, self.path.join(&entry.name).display())
    }
}

fn message(title: &'static str, text: &'static str) -> CurrentScreen<'static> {
    CurrentScreen::Message(popup_text(title, text.into()))
}

fn deleted_message() -> CurrentScreen<'static> {
    message("deleted", "the entry doesn't exist in these snapshots")
}

fn show_text(title: String, text: &str) -> CurrentScreen<'static> {
    let lines = (text.lines().count() + 1).min(40).try_into().unwrap();
    CurrentScreen::ShowText(Box::new(popup_scrollable_text(title, text, lines)))
}

impl ProcessEvent for History<'_> {
    type Result = Result<HistoryResult>;
    fn input(&mut self, event: Event) -> Result<HistoryResult> {
        self.handle(event).or_else(|err| {
            self.current_screen = show_text("error".to_string(), &err.to_string());
            Ok(HistoryResult::None)
        })
    }
}

impl Draw for History<'_> {
    fn draw(&mut self, area: Rect, f: &mut Frame<'_>) {
        if let CurrentScreen::Diff(diff) = &mut self.current_screen {
            diff.draw(area, f);
            return;
        }

        let mixed_hosts = !self.snapshots.iter().map(|sn| &sn.hostname).all_equal();
        let rows = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(u16::from(mixed_hosts)),
            Constraint::Length(1),
        ])
        .split(area);
        let panes = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(rows[0]);

        let block = |title: String, focus: bool| {
            let color = if focus {
                tailwind::BLUE.c400
            } else {
                tailwind::SLATE.c600
            };
            Block::new()
                .borders(Borders::ALL)
                .border_style(Style::new().fg(color))
                .title(title)
        };
        let versions_title = self.selected_entry().map_or_else(String::new, |entry| {
            format!("versions of {}", entry.name.to_string_lossy())
        });
        self.entry_table.block = block(self.path.display().to_string(), !self.in_versions)
            .title_bottom(self.snapshots.first().map_or_else(
                || "no snapshots".to_string(),
                |newest| {
                    format!(
                        "snapshots: {}, newest: {}",
                        self.snapshots.len(),
                        snapshot_time(newest)
                    )
                },
            ));
        self.version_table.block = block(versions_title, self.in_versions);
        self.entry_table.draw(panes[0], f);
        self.version_table.draw(panes[1], f);

        let footer = Paragraph::new(Line::from(INFO_TEXT))
            .style(
                Style::new()
                    .fg(tailwind::SLATE.c200)
                    .bg(tailwind::SLATE.c950),
            )
            .centered();
        f.render_widget(footer, rows[2]);
        let warning =
            Paragraph::new(MIXED_HOSTS_TEXT).style(Style::new().fg(tailwind::YELLOW.c400));
        f.render_widget(warning, rows[1]);

        match &mut self.current_screen {
            CurrentScreen::Browse | CurrentScreen::Diff(_) => {}
            CurrentScreen::Message(popup) => popup.draw(area, f),
            CurrentScreen::ShowText(popup) => popup.draw(area, f),
            CurrentScreen::Restore(restore) => restore.draw(area, f),
            CurrentScreen::PromptExit(popup) | CurrentScreen::PromptLeave(popup) => {
                popup.draw(area, f);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::tui::ls::tests::{get_repo_with_metadata_change, get_test_repo};
    use jiff::tz::offset;
    use ratatui::backend::TestBackend;
    use rustic_core::{
        DataId,
        repofile::{Metadata, NodeType},
    };
    use std::thread::sleep;

    fn file(name: &str, content: u8) -> Node {
        let mut node = Node::new_node(OsStr::new(name), NodeType::File, Metadata::default());
        node.content = Some(vec![format!("{content:064x}").parse::<DataId>().unwrap()]);
        node
    }

    fn dir(name: &str, subtree: u8) -> Node {
        let mut node = Node::new_node(OsStr::new(name), NodeType::Dir, Metadata::default());
        node.subtree = Some(format!("{subtree:064x}").parse::<TreeId>().unwrap());
        node
    }

    fn merge(trees: Vec<Option<Vec<Node>>>) -> Vec<Entry> {
        let mut merged = MergedTrees::default();
        for (idx, nodes) in trees.into_iter().enumerate() {
            if let Some(nodes) = nodes {
                merged.add(&Tree { nodes }, &(idx..idx + 1));
            }
        }
        merged.into_entries()
    }

    fn render(app: &mut History<'_>) -> (Buffer, Vec<String>) {
        let mut terminal = Terminal::new(TestBackend::new(150, 10)).unwrap();
        _ = terminal.draw(|f| app.draw(f.area(), f)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let lines = (0..10)
            .map(|y| (0..150).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        (buffer, lines)
    }

    #[test]
    fn groups_snapshots_by_content() {
        let mut touched = file("a", 1);
        touched.meta.mtime = Some(Timestamp::UNIX_EPOCH);
        let entries = merge(vec![
            Some(vec![file("a", 2)]),
            Some(vec![touched]),
            Some(vec![file("a", 1)]),
        ]);
        let snapshots: Vec<_> = entries[0]
            .versions
            .iter()
            .map(|v| v.snapshots.clone())
            .collect();
        assert_eq!(snapshots, [0..1, 1..3]);
    }

    #[test]
    fn shows_when_an_entry_was_deleted_and_added_again() {
        let entries = merge(vec![
            Some(vec![file("a", 1)]),
            Some(vec![]),
            None,
            Some(vec![file("a", 1)]),
            Some(vec![file("a", 2)]),
            Some(vec![]),
        ]);
        let timeline: Vec<_> = entries[0]
            .versions
            .iter()
            .map(|v| (v.node.is_some(), v.snapshots.clone()))
            .collect();
        assert_eq!(
            timeline,
            [(true, 0..1), (false, 1..3), (true, 3..4), (true, 4..5)]
        );
        assert!(!entries[0].is_deleted());

        let previous = |idx| entries[0].previous(idx).map(|(older, _)| older);
        assert_eq!(
            [previous(0), previous(2), previous(3)],
            [Some(2), Some(3), None]
        );
    }

    #[test]
    fn limits_the_trees_of_a_batch() {
        let batch = |ids: &[i32], snapshots| (ids.to_vec(), snapshots);
        let batches: Vec<_> = batches(
            &[Some(1), Some(1), None, Some(2), Some(1), Some(3), None],
            2,
        )
        .into_iter()
        .map(|batch| (batch.ids.into_iter().sorted().collect(), batch.snapshots))
        .collect();
        assert_eq!(batches, [batch(&[1, 2], 0..5), batch(&[3], 5..7)]);
    }

    #[test]
    fn going_back_shows_the_parent_again() {
        let (_dir, repo) = get_test_repo();
        let mut app = History::new(&repo, repo.get_all_snapshots().unwrap(), None).unwrap();
        let names = |app: &History<'_>| -> Vec<_> {
            app.entries.iter().map(|entry| entry.name.clone()).collect()
        };
        let folder = app.entries.iter().position(|entry| entry.is_dir).unwrap();
        app.entry_table.widget.set_to(folder);
        let (path, parent) = (app.path.clone(), names(&app));

        app.enter().unwrap();
        assert_ne!(app.path, path);
        app.goback();
        assert_eq!((&app.path, names(&app)), (&path, parent));
        assert_eq!(app.entry_table.widget.selected(), Some(folder));
    }

    #[test]
    fn selects_the_newest_existing_version() {
        let (_dir, repo) = get_test_repo();
        let mut app = History::new(&repo, repo.get_all_snapshots().unwrap(), None).unwrap();
        app.show(merge(vec![Some(vec![]), Some(vec![file("gone", 2)])]), 0);
        let (_, idx, node) = app.selected_version().unwrap();
        assert_eq!((idx, node.is_some()), (1, true));
    }

    #[test]
    fn keeps_deleted_entries() {
        let entries = merge(vec![
            Some(vec![file("kept", 1)]),
            None,
            Some(vec![file("gone", 2), file("kept", 1)]),
        ]);
        let deleted: Vec<_> = entries
            .iter()
            .map(|e| (e.name.to_str().unwrap(), e.is_deleted()))
            .collect();
        assert_eq!(deleted, [("gone", true), ("kept", false)]);
    }

    #[test]
    fn lists_folders_first_and_separates_a_file_replaced_by_a_folder() {
        let entries = merge(vec![
            Some(vec![file("a", 1), dir("x", 3)]),
            Some(vec![file("x", 2)]),
        ]);
        let names: Vec<_> = entries
            .iter()
            .map(|e| (e.name.to_str().unwrap(), e.is_dir))
            .collect();
        assert_eq!(names, [("x", true), ("a", false), ("x", false)]);
    }

    #[test]
    fn reads_in_parallel_and_reports_a_slow_read() {
        let start = Instant::now();
        let mut reported = Vec::new();
        let read = |key: &usize| {
            sleep(Duration::from_millis(300));
            Ok(key * 2)
        };
        let values = read_parallel(&[1, 2, 3, 4], start, read, |done| reported.push(done)).unwrap();
        assert_eq!(values, HashMap::from([(1, 2), (2, 4), (3, 6), (4, 8)]));
        assert!(start.elapsed() < Duration::from_millis(900));
        assert_eq!(reported.first(), Some(&0));
        assert_eq!(reported.last(), Some(&4));
    }

    #[test]
    fn does_not_report_a_fast_read() {
        let values = read_parallel(
            &[1, 2],
            Instant::now(),
            |key| Ok(*key),
            |_| panic!("not slow"),
        )
        .unwrap();
        assert_eq!(values.len(), 2);
    }

    #[test]
    fn returns_a_read_error() {
        let read = |key: &usize| {
            anyhow::ensure!(*key != 2, "broken");
            Ok(())
        };
        let err = read_parallel(&[1, 2, 3], Instant::now(), read, |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "broken");
    }

    #[test]
    fn shows_an_error_and_stays_in_the_folder() {
        let (_dir, repo) = get_test_repo();
        let snapshots = repo.get_all_snapshots().unwrap();
        let mut app = History::new(&repo, snapshots, None).unwrap();
        let (path, parents) = (app.path.clone(), app.parents.len());
        app.entries = merge(vec![Some(vec![dir("missing", 9)])]);

        let press = |code: KeyCode| Event::Key(code.into());
        assert!(!app.input(press(KeyCode::Enter)).unwrap().exit());
        assert!(matches!(app.current_screen, CurrentScreen::ShowText(_)));
        assert_eq!((&app.path, app.parents.len()), (&path, parents));

        assert!(!app.input(press(KeyCode::Esc)).unwrap().exit());
        assert!(matches!(app.current_screen, CurrentScreen::Browse));
    }

    #[test]
    fn highlights_deleted_entries_and_shows_the_newest_snapshot() {
        let (_dir, repo) = get_test_repo();
        let snapshots = repo.get_all_snapshots().unwrap();
        let mut app = History::new(&repo, snapshots, None).unwrap();
        let entries = merge(vec![
            Some(vec![file("kept", 1)]),
            Some(vec![file("gone", 2), file("kept", 1)]),
        ]);
        app.show(entries, 1);

        let (buffer, lines) = render(&mut app);

        assert!(lines[1].contains("Status"));
        assert!(lines[2].contains("gone") && lines[2].contains("deleted"));
        assert_eq!(buffer[(1, 2)].fg, DELETED_COLOR);
        assert_ne!(buffer[(1, 3)].fg, DELETED_COLOR);
    }

    #[test]
    fn shows_snapshot_times_in_the_local_time_zone() {
        let (_dir, repo) = get_test_repo();
        let mut app = History::new(&repo, repo.get_all_snapshots().unwrap(), None).unwrap();
        let time = app.snapshots[0].time.timestamp();
        let here = TimeZone::system().to_offset(time);
        let elsewhere = if here == offset(5) {
            offset(-5)
        } else {
            offset(5)
        };
        app.snapshots[0].time = time.to_zoned_datetime(TimeZone::fixed(elsewhere));
        app.show(merge(vec![Some(vec![file("a", 1)])]), 0);

        let (_, lines) = render(&mut app);
        let local = local_time(Some(time), "%Y-%m-%d %H:%M");
        assert!(lines[2].contains(&format!("{} {local}", app.snapshots[0].id)));
        assert!(lines[8].contains(&format!("newest: {local}")));
    }

    #[test]
    fn diffs_the_content_of_folders() {
        let (_dir, repo) = get_test_repo();
        let snapshots = repo.get_all_snapshots().unwrap();
        let root = Some(Path::new("/"));
        let mut app = History::new(&repo, snapshots, root).unwrap();
        let press = |app: &mut History<'_>, code: KeyCode| {
            assert!(!app.input(Event::Key(code.into())).unwrap().exit());
        };
        press(&mut app, KeyCode::Char('d'));
        assert!(render(&mut app).1.concat().contains("lib.rs"));

        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.current_screen, CurrentScreen::Browse));
    }

    #[test]
    fn diffs_the_metadata_of_folders_with_the_same_content() {
        let (_dir, repo, snapshots) = get_repo_with_metadata_change();
        let mut app = History::new(&repo, snapshots, Some(Path::new("/"))).unwrap();
        _ = app.input(Event::Key(KeyCode::Char('d').into())).unwrap();
        assert!(render(&mut app).1.concat().contains("U a"));
    }

    #[test]
    fn warns_if_snapshots_of_several_hosts_are_mixed() {
        let (_dir, repo) = get_test_repo();
        let mut app = History::new(&repo, repo.get_all_snapshots().unwrap(), None).unwrap();
        let warned = |app: &mut History<'_>| render(app).1.concat().contains("--filter-host");
        assert!(!warned(&mut app));

        let mut other = app.snapshots[0].clone();
        other.hostname = "other".to_string();
        app.snapshots.push(other);
        assert!(warned(&mut app));
    }

    #[test]
    fn a_path_prefers_what_still_exists() {
        let (_dir, repo) = get_test_repo();
        let mut app = History::new(&repo, repo.get_all_snapshots().unwrap(), None).unwrap();
        app.entries = merge(vec![
            Some(vec![file("notes", 1)]),
            Some(vec![dir("notes", 9)]),
        ]);
        app.goto(Path::new("notes")).unwrap();
        assert!(app.in_versions && !app.selected_entry().unwrap().is_dir);

        // only the deleted folder can contain something, but it cannot be read here
        let err = app.goto(Path::new("notes/old")).unwrap_err();
        assert!(!err.to_string().contains("no snapshot has"));
    }

    #[test]
    fn a_panicking_reader_does_not_block() {
        let (sender, receiver) = mpsc::channel();
        _ = thread::spawn(move || {
            let read = |_: &usize| -> Result<()> { panic!("expected by this test") };
            _ = std::panic::catch_unwind(|| read_parallel(&[1, 2], Instant::now(), read, |_| {}));
            _ = sender.send(());
        });
        assert!(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn restore_name_keeps_the_extension() {
        assert_eq!(restore_name(OsStr::new("notes.md"), "T"), "notes.T.md");
        assert_eq!(restore_name(OsStr::new("folder"), "T"), "folder.T");
        assert_eq!(restore_name(OsStr::new(".zshrc"), "T"), ".zshrc.T");
    }
}
