//! Crash recovery for local jobs. Records contain paths only, never connection credentials.
use super::*;
use crate::human_size;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};

#[derive(Clone, Debug)]
pub(crate) struct Ticket {
    path: PathBuf,
    _lock: Arc<File>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    title: String,
    paths: Vec<PathBuf>,
    destination: TransferDestination,
    moving: bool,
    mask: String,
    verify: bool,
    filtered: bool,
    date: String,
    #[serde(default)]
    result: String,
}

pub(crate) enum Action {
    Browse(Vec<PathBuf>),
    Recover(PathBuf),
    Remove(PathBuf),
    Undo(Vec<Receipt>),
    Submit(Box<TransferTask>),
    Restore(PathBuf),
}
mod undo;
pub(crate) use undo::Receipt;
pub(super) use undo::receipt;

fn folder(profile: &Path) -> PathBuf {
    let mut name = profile.as_os_str().to_owned();
    name.push(".transfers");
    PathBuf::from(name)
}
fn record(path: &Path) -> io::Result<Record> {
    let meta = files::regular_metadata(path)?;
    if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
        return Err(io::Error::other("Ungültiger Auftrag."));
    }
    let file = File::open(path)?;
    file.try_lock_shared()
        .map_err(|_| io::Error::other("Auftrag läuft."))?;
    use std::io::Read;
    Ok(serde_json::from_reader(io::BufReader::new(
        file.take(16 * 1024 * 1024),
    ))?)
}
impl Ticket {
    pub(super) fn start(profile: &Path, task: &TransferTask) -> io::Result<Self> {
        let dir = folder(profile);
        fs::create_dir_all(&dir)?;
        let mut stage = tempfile::Builder::new()
            .prefix("job-")
            .suffix(".pending")
            .tempfile_in(&dir)?;
        let data = Record {
            title: task.describe(),
            paths: task.paths.clone(),
            destination: task.destination.clone(),
            moving: task.operation == Transfer::Move,
            mask: task.mask.clone(),
            verify: task.verify,
            filtered: task.filter.is_some() || task.ignore.is_some(),
            date: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            result: String::new(),
        };
        stage
            .as_file()
            .try_lock()
            .map_err(|_| io::Error::other("Auftrag konnte nicht reserviert werden."))?;
        stage.write_all(&serde_json::to_vec(&data)?)?;
        if stage.as_file().metadata()?.len() > 16 * 1024 * 1024 {
            return Err(io::Error::other(
                "Auftrag für den Verlauf zu groß. Bitte Auswahl aufteilen.",
            ));
        }
        stage.as_file().sync_all()?;
        let (file, path) = stage.keep().map_err(|e| e.error)?;
        Ok(Self {
            path,
            _lock: Arc::new(file),
        })
    }
    pub(super) fn discard(&self) {
        let _ = fs::remove_file(&self.path);
    }
    pub(super) fn finish(&self, report: &TransferReport) -> io::Result<()> {
        use std::io::{Read, Seek};
        let mut file = &*self._lock;
        file.rewind()?;
        let mut data: Record =
            serde_json::from_reader(io::BufReader::new(file.take(16 * 1024 * 1024)))?;
        data.result = format!(
            "{} abgeschlossen · {} übersprungen · {} Fehler{}",
            report.completed,
            report.skipped,
            report.errors.len(),
            if report.cancelled {
                " · abgebrochen"
            } else {
                ""
            }
        );
        let parent = self.path.parent().unwrap();
        let mut out = tempfile::NamedTempFile::new_in(parent)?;
        out.write_all(&serde_json::to_vec(&data)?)?;
        out.as_file().sync_all()?;
        out.persist_noclobber(self.path.with_extension("history"))
            .map_err(|e| e.error)?;
        self.discard();
        let _ = prune(parent, 100);
        Ok(())
    }
}

pub(in crate::app) fn has_interrupted(profile: &Path) -> bool {
    fs::read_dir(folder(profile)).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let p = entry.path();
            entry.file_name().to_string_lossy().starts_with("job-")
                && p.extension().is_some_and(|ext| ext == "pending")
                && record(&p).is_ok()
        })
    })
}

fn history(profile: &Path) -> io::Result<Vec<(PathBuf, Record)>> {
    let dir = folder(profile);
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if !path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .starts_with("job-")
            || !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("pending" | "history")
            )
        {
            continue;
        }
        if let Ok(data) = record(&path) {
            rows.push((path, data));
        }
    }
    rows.sort_by(|a, b| {
        b.1.result
            .is_empty()
            .cmp(&a.1.result.is_empty())
            .then_with(|| b.1.date.cmp(&a.1.date))
    });
    Ok(rows)
}

impl TransferTask {
    pub(super) fn preview(&self, job: &JobContext) -> io::Result<String> {
        let mut text = String::new();
        let targets = match &self.destination {
            TransferDestination::Folder(p) => std::slice::from_ref(p),
            TransferDestination::Marked(paths) => paths.as_slice(),
        };
        let usage =
            files::measure_ignoring(&self.paths, &job.cancel, self.ignore.as_deref(), |_| {})?;
        writeln!(
            text,
            "{} Dateien · {} Ordner · {} je Ziel vor Filtern · {} Lesefehler",
            usage.files,
            usage.directories,
            human_size(usage.bytes),
            usage.errors.len()
        )
        .unwrap();
        for target in targets {
            let plan =
                files::transfer_plan(&self.paths, target, &self.mask, self.conflict, &job.cancel)?;
            if let Some(space) = arco_windows::disk_space(target) {
                writeln!(
                    text,
                    "\n{} · {} frei{}",
                    display_path(target),
                    human_size(space.available),
                    if space.available < usage.bytes {
                        " · Platz für eine vollständige Kopie reicht eventuell nicht aus"
                    } else {
                        ""
                    }
                )
                .unwrap();
            }
            for (from, to) in plan {
                files::check_cancel(&job.cancel)?;
                let status = match fs::symlink_metadata(&to) {
                    Ok(m) if m.is_dir() => "Ordner zusammenführen",
                    Ok(_) => "Ziel vorhanden",
                    Err(e) if e.kind() == io::ErrorKind::NotFound => "Neu",
                    Err(e) => return Err(e),
                };
                writeln!(
                    text,
                    "{status} · {} → {}",
                    display_path(from),
                    display_path(&to)
                )
                .unwrap();
            }
        }
        Ok(text)
    }
}
impl App {
    pub(crate) fn offer_backup(&mut self, restore: bool) -> io::Result<()> {
        if !self.save_profile {
            return Err(io::Error::other("Profil schreibgeschützt."));
        }
        let mut path = self.profile_path.as_os_str().to_owned();
        path.push(".bak");
        let path = PathBuf::from(path);
        if restore {
            if !path.is_file() {
                return Err(io::Error::other("Noch keine Sicherung vorhanden."));
            }
            self.dialog(
                "review",
                Pending::Journal(Action::Restore(path.clone())),
                Dialog {
                    title: "Profil wiederherstellen",
                    description: "Einstellungen der letzten Sicherung übernehmen. Offene Tabs bleiben erhalten. Bitte danach Arco neu starten.",
                    value: &display_path(&path),
                    confirm_label: "Wiederherstellen",
                    ..Default::default()
                },
            );
        } else {
            let mut export = self.profile_path.as_os_str().to_owned();
            export.push(Local::now().format(".%Y%m%d-%H%M%S.json").to_string());
            let export = PathBuf::from(export);
            if export.try_exists()? {
                return Err(io::Error::other("Sicherung existiert bereits."));
            }
            let data = self.profile_snapshot();
            let mut output =
                tempfile::NamedTempFile::new_in(std::path::absolute(&export)?.parent().unwrap())?;
            output.write_all(&serde_json::to_vec_pretty(&data)?)?;
            output.as_file().sync_all()?;
            output.persist_noclobber(&export).map_err(|e| e.error)?;
            self.text("Profilsicherung", &display_path(&export));
        }
        Ok(())
    }
    pub(in crate::app) fn restore_profile_backup(&mut self, path: &Path) -> io::Result<()> {
        if !path.is_file() || !self.save_profile {
            return Err(io::Error::other("Sicherung fehlt."));
        }
        let mut restored = arco_core::profile::Profile::load(path)?;
        restored.panels = self.profile_snapshot().panels;
        restored.adopt_baseline(&self.profile);
        restored.save(&self.profile_path)?;
        self.profile = restored;
        self.sync_ui_settings();
        self.reload_shortcuts();
        self.status("Sicherung übernommen. Bitte Arco neu starten.");
        Ok(())
    }
    pub(crate) fn preview_transfer(&mut self, task: TransferTask) {
        self.start_job("Übertragung planen", false, move |job| {
            let text = task.preview(&job)?;
            Ok(Outcome::TransferReview(Box::new(task), text))
        });
    }
    pub(crate) fn review_transfer(&mut self, task: Box<TransferTask>, text: String) {
        self.dialog(
            "review",
            Pending::Journal(Action::Submit(task)),
            Dialog {
                title: "Transfer prüfen",
                description: "Ziele der Auswahl. Unterordner und Konflikte werden beim Start erneut geprüft.",
                value: &text,
                confirm_label: "In Warteschlange",
                ..Default::default()
            },
        );
    }
    pub(crate) fn open_history(&mut self) -> io::Result<()> {
        let rows = history(&self.profile_path)?;
        if rows.is_empty() {
            self.text("Auftragsverlauf", "Noch keine lokalen Übertragungen.");
            return Ok(());
        }
        let labels: Vec<_> = rows
            .iter()
            .map(|(_, r)| {
                format!(
                    "{} · {} · {}",
                    r.date,
                    r.title,
                    if r.result.is_empty() {
                        "Unterbrochen"
                    } else {
                        &r.result
                    }
                )
            })
            .collect();
        let options: Vec<_> = labels.iter().map(String::as_str).collect();
        self.dialog(
            "confirm",
            Pending::Journal(Action::Browse(rows.into_iter().map(|r| r.0).collect())),
            Dialog {
                title: "Auftragsverlauf und Wiederherstellung",
                description: "Lokalen Auftrag prüfen oder erneut vorbereiten.",
                options: &options,
                ..Default::default()
            },
        );
        Ok(())
    }
    pub(crate) fn undo_transfer(&mut self) {
        if self.job.is_some() || self.transfers.pending_work() {
            self.status("Bitte zuerst alle Übertragungen abschließen.");
            return;
        }
        let Some(batch) = self.transfers.undo.last().cloned() else {
            self.text(
                "Rückgängig",
                "Keine rückgängig machbare Kopie oder Verschiebung in dieser Sitzung.",
            );
            return;
        };
        let text = batch
            .iter()
            .map(|r| {
                format!(
                    "{} · {} → {}",
                    r.summary(),
                    display_path(&r.new),
                    if r.moved {
                        display_path(&r.old)
                    } else {
                        "Papierkorb".into()
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.dialog(
            "delete",
            Pending::Journal(Action::Undo(batch)),
            Dialog {
                title: "Übertragung rückgängig machen",
                description: "Arco prüft alle Dateien und Ordner vorab. Zusätzliche oder geänderte Einträge verhindern die Rücknahme.",
                value: &text,
                confirm_label: "Rückgängig machen",
                ..Default::default()
            },
        );
    }
    pub(crate) fn journal_action(&mut self, action: Action, choice: usize) -> io::Result<()> {
        match action {
            Action::Submit(task) => self.enqueue_transfer(*task)?,
            Action::Browse(paths) => {
                let path = paths
                    .get(choice)
                    .ok_or_else(|| io::Error::other("Auftrag fehlt."))?;
                let data = record(path)?;
                let mut value = data
                    .paths
                    .iter()
                    .map(|p| display_path(p))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !data.mask.is_empty() {
                    value.push_str(&format!("\nZielmaske: {}", data.mask))
                }
                if data.filtered {
                    value.push_str(
                        "\nFilter oder Ignorierregeln aktiv. Bitte Auswahl und Regeln neu prüfen.",
                    )
                }
                self.dialog(
                    "review",
                    Pending::Journal(Action::Recover(path.clone())),
                    Dialog {
                        title: "Auftrag prüfen",
                        description: &data.title,
                        value: &value,
                        options: &["Erneut vorbereiten", "Aus dem Verlauf entfernen …"],
                        confirm_label: "Weiter",
                        ..Default::default()
                    },
                );
            }
            Action::Recover(path) if choice == 1 => {
                let data = record(&path)?;
                self.dialog(
                    "delete",
                    Pending::Journal(Action::Remove(path)),
                    Dialog {
                        title: "Eintrag aus Verlauf entfernen",
                        description: "Dateien bleiben erhalten. Die Wiederherstellungsdaten werden entfernt.",
                        value: &data.title,
                        confirm_label: "Eintrag entfernen",
                        ..Default::default()
                    },
                );
            }
            Action::Remove(path) => {
                record(&path)?;
                fs::remove_file(path)?;
                self.status("Eintrag entfernt.");
            }
            Action::Recover(path) => {
                let data = record(&path)?;
                if data.filtered {
                    return Err(io::Error::other(
                        "Bitte den gefilterten Auftrag mit der ursprünglichen Auswahl neu erstellen.",
                    ));
                }
                let mut paths = Vec::new();
                for p in data.paths {
                    if p.try_exists()? {
                        paths.push(p)
                    }
                }
                if paths.is_empty() {
                    return Err(io::Error::other("Keine Quelle mehr vorhanden."));
                }
                let task = TransferTask {
                    paths,
                    destination: data.destination,
                    operation: if data.moving {
                        Transfer::Move
                    } else {
                        Transfer::Copy
                    },
                    mask: data.mask,
                    conflict: Conflict::Fail,
                    ask_conflicts: true,
                    verify: data.verify,
                    ntfs: self.profile.transfer_ntfs,
                    descriptions: self.profile.transfer_descriptions,
                    filter: None,
                    ignore: self.ignore_list(),
                    ticket: None,
                    receipts: Default::default(),
                };
                self.preview_transfer(task);
            }
            Action::Undo(batch) => {
                if self.job.is_some() || self.transfers.pending_work() {
                    return Err(io::Error::other(
                        "Bitte zuerst laufende Aufträge abschließen.",
                    ));
                }
                self.transfers.undo.pop();
                self.start_operation_job(
                    "Übertragung rückgängig machen",
                    true,
                    JobDescription::new(
                        OperationKind::Move,
                        "Zielbestand prüfen".into(),
                        "".into(),
                    ),
                    move |job| Ok(undo::run(batch, &job)),
                );
            }

            Action::Restore(path) => self.restore_profile_backup(&path)?,
        }
        Ok(())
    }
}

fn prune(parent: &Path, keep: usize) -> io::Result<()> {
    let mut done = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "history")
            && entry.file_name().to_string_lossy().starts_with("job-")
            && entry.file_type()?.is_file()
        {
            done.push((entry.metadata()?.modified()?, path));
        }
    }
    done.sort_unstable_by(|a, b| b.cmp(a));
    for (_, path) in done.into_iter().skip(keep) {
        if record(&path).is_ok_and(|r| !r.result.is_empty()) {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_interrupted_and_completed_jobs_are_visible() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile.json");
        let task = TransferTask {
            paths: vec![dir.path().join("x")],
            destination: TransferDestination::Folder(dir.path().join("target")),
            operation: Transfer::Copy,
            mask: String::new(),
            verify: true,
            ticket: None,
            receipts: Default::default(),
            conflict: Conflict::Fail,
            ask_conflicts: true,
            ntfs: Default::default(),
            descriptions: false,
            filter: None,
            ignore: None,
        };
        let running = Ticket::start(&profile, &task).unwrap();
        assert!(history(&profile).unwrap().is_empty());
        assert!(!has_interrupted(&profile));
        drop(Ticket::start(&profile, &task).unwrap());
        assert!(has_interrupted(&profile));
        assert_eq!(history(&profile).unwrap().len(), 1);
        running
            .finish(&TransferReport {
                completed: 1,
                ..Default::default()
            })
            .unwrap();
        drop(running);
        let rows = history(&profile).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].1.result.is_empty());
        assert!(rows[1].1.result.contains("1 abgeschlossen"));
        prune(&folder(&profile), 0).unwrap();
        assert_eq!(history(&profile).unwrap().len(), 1);
    }
}
