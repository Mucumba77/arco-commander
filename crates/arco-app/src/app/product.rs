use super::*;
pub(super) mod processes;
mod space;
mod theme;
use crate::human_size;
pub(super) use space::UsageMap;
use std::fmt::Write as _;
use std::fs;

pub(crate) enum Action {
    Tag(Vec<PathBuf>),
    Tags,
    SmartSave(PathBuf),
    SmartPick(Vec<String>, bool),
    ExitUnsaved,
    Welcome,
    Inspect(Vec<PathBuf>),
    Theme(bool),
    BackupImport,
    BackupConfirm(PathBuf),
    Update(Release),
    Shell(PathBuf),
}

const TAGS: [&str; 5] = [
    "Wichtig",
    "In Arbeit",
    "Prüfen",
    "Erledigt",
    "Markierung entfernen",
];

fn local(app: &App) -> io::Result<PathBuf> {
    if !app.current().is_local() {
        return Err(io::Error::other(
            "Bitte zuerst ein lokales Verzeichnis öffnen.",
        ));
    }
    Ok(app.current().path.clone())
}

impl App {
    pub(crate) fn product_action(&mut self, command: &str) -> bool {
        let result = match command {
            "theme-export" | "theme-import" => self.theme_path(command == "theme-import"),
            "history-local" => self.open_history(),
            "undo-local" => {
                self.undo_transfer();
                Ok(())
            }
            "recover-edits" => {
                let path = super::ftp_edit::recovery_directory();
                std::fs::create_dir_all(&path).and_then(|_| arco_windows::open(&path))
            }
            "backup-profile" | "restore-profile" => self.offer_backup(command == "restore-profile"),
            "tag-open" | "tag-items" | "smart-save" | "smart-open" | "smart-remove"
            | "disk-map" | "git-status" | "welcome" | "import-backup" | "check-update"
            | "ps-command" => self.product_dialog(command),
            _ => return false,
        };
        if let Err(e) = result {
            self.error("Aktion nicht möglich", &e.to_string());
        }
        true
    }
}

impl App {
    fn product_dialog(&mut self, command: &str) -> io::Result<()> {
        match command {
            "welcome" => self.dialog(
                "confirm",
                Pending::Product(Action::Welcome),
                Dialog {
                    title: "Willkommen bei Arco Commander",
                    description: "Tab wechselt die Seite. F5 kopiert, F6 verschiebt. Strg+K findet Befehle.",
                    options: &[
                        "Darstellung und Bedienung einrichten",
                        "Total-Commander-Einstellungen übernehmen",
                        "Netzwerkprofile einrichten",
                        "Tastatur und Befehle anzeigen",
                    ],
                    ..Default::default()
                },
            ),
            "tag-open" => {
                local(self)?;
                self.dialog(
                    "confirm",
                    Pending::Product(Action::Tags),
                    Dialog {
                        title: "Markierte Dateien und Ordner",
                        description: "Zeigt noch vorhandene Einträge mit dieser Farbe aus allen lokalen Ordnern.",
                        options: &TAGS[..4],
                        ..Default::default()
                    },
                );
            }
            "tag-items" => {
                local(self)?;
                let paths = self.current().paths();
                if paths.is_empty() {
                    return Err(io::Error::other("Keine Auswahl."));
                }
                self.dialog(
                    "confirm",
                    Pending::Product(Action::Tag(paths)),
                    Dialog {
                        title: "Farbmarkierung setzen",
                        description: "Markierungen sind im Profil an den lokalen Pfad gebunden.",
                        options: &TAGS,
                        ..Default::default()
                    },
                );
            }
            "smart-save" => {
                let path = local(self)?;
                self.dialog(
                    "input",
                    Pending::Product(Action::SmartSave(path)),
                    Dialog {
                        title: "Intelligenter Ordner",
                        description: "Speichert Startordner und Dateimaske. Beim Öffnen werden auch Unterordner neu durchsucht.",
                        placeholder: "Name",
                        second_placeholder: "Dateimaske",
                        second: "*.pdf",
                        confirm_label: "Speichern",
                        ..Default::default()
                    },
                );
            }
            "smart-open" | "smart-remove" => {
                local(self)?;
                let names: Vec<_> = self.profile.smart_folders.keys().cloned().collect();
                if names.is_empty() {
                    if command == "smart-remove" {
                        return Err(io::Error::other("Keine intelligenten Ordner gespeichert."));
                    }
                    return self.product_dialog("smart-save");
                }
                let remove = command == "smart-remove";
                let opts: Vec<_> = names.iter().map(String::as_str).collect();
                self.dialog(
                    "confirm",
                    Pending::Product(Action::SmartPick(names.clone(), remove)),
                    Dialog {
                        title: if remove { "Gespeicherte Suche entfernen" } else { "Intelligenten Ordner öffnen" },
                        options: &opts,
                        ..Default::default()
                    },
                );
            }
            "import-backup" => self.dialog(
                "input",
                Pending::Product(Action::BackupImport),
                Dialog {
                    title: "Profilsicherung auswählen",
                    description: "Nur eigene, vertrauenswürdige Sicherungen verwenden. Das Profil enthält auch Befehle und Pluginpfade.",
                    placeholder: "Vollständiger Pfad zur JSON-Sicherung",
                    confirm_label: "Prüfen",
                    ..Default::default()
                },
            ),
            "disk-map" => {
                let path = local(self)?;
                self.start_job("Speicherbelegung berechnen",false,move |job|{
                    Ok(Outcome::Space(UsageMap::scan(path,&job)?))
                });
            }
            "git-status" => self.run_console(local(self)?, None),
            "ps-command" => {
                if self.current().ftp.is_some() {
                    self.action("ftp-command");
                    return Ok(());
                }
                let path = local(self)?;
                self.dialog(
                    "input",
                    Pending::Product(Action::Shell(path.clone())),
                    Dialog {
                        title: "PowerShell · Ausgabe in Arco",
                        description: &display_path(&path),
                        placeholder: "PowerShell-Befehl",
                        confirm_label: "Ausführen",
                        ..Default::default()
                    },
                );
            }
            "check-update" => self.check_release(),
            _ => (),
        }
        Ok(())
    }

    pub(crate) fn product_submit(
        &mut self,
        action: Action,
        value: &str,
        second: &str,
        index: usize,
    ) -> io::Result<()> {
        match action {
            Action::ExitUnsaved => {
                if self.job.is_some() || self.transfers.pending_work() {
                    return Err(io::Error::other("Es laufen noch Aufträge."));
                }
                for terminal in self.terminals.drain(..) {
                    terminal.invoke_close_terminal();
                }
                for lister in self.listers.drain(..) {
                    lister.window.invoke_close_lister();
                }
                self.close_separate_search();
                self.ui()
                    .hide()
                    .map_err(|e| io::Error::other(e.to_string()))?;
            }
            Action::Welcome => self.action(
                ["settings", "import-tc", "ftp-profiles", "help"]
                    .get(index)
                    .ok_or_else(|| io::Error::other("Ungültige Auswahl"))?,
            ),
            Action::Inspect(paths) => {
                let path = paths
                    .get(index)
                    .ok_or_else(|| io::Error::other("Eintrag fehlt."))?;
                let meta = files::regular_metadata(path)?;
                if meta.is_dir() {
                    self.load(self.active, path.clone(), Navigation::Jump);
                } else if meta.is_file() {
                    self.open_lister(path.clone());
                }
            }
            Action::Theme(import) => self.theme_file(import, value)?,
            Action::Tags => {
                let label = *TAGS[..4]
                    .get(index)
                    .ok_or_else(|| io::Error::other("Farbe fehlt."))?;
                let paths: Vec<_> = self
                    .profile
                    .tags
                    .iter()
                    .filter(|(_, tag)| tag.as_str() == label)
                    .map(|(p, _)| p.clone())
                    .collect();
                let side = self.active;
                let location = self.current().location();
                let request = self.panels[side].request;
                self.start_job("Farbmarkierungen", false, move |job| {
                    let mut entries = files::Directory {
                        entries: vec![],
                        errors: vec![],
                    };
                    for path in paths {
                        files::check_cancel(&job.cancel)?;
                        match files::Entry::read(path.clone(), path.as_os_str().to_owned()) {
                            Ok(entry) => entries.entries.push(entry),
                            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                            Err(e) => entries
                                .errors
                                .push(format!("{} · {e}", display_path(&path))),
                        }
                    }
                    Ok(Outcome::Entries {
                        side,
                        request,
                        location,
                        entries,
                        label: label.to_owned(),
                        scope: arco_core::view_settings::Scope::Search,
                    })
                });
            }
            Action::Tag(paths) => {
                let tag = TAGS
                    .get(index)
                    .ok_or_else(|| io::Error::other("Ungültige Markierung"))?;
                for path in paths {
                    if index == 4 {
                        self.profile.tags.remove(&path);
                    } else {
                        self.profile.tags.insert(path, tag.to_string());
                    }
                }
                self.save_checked()?;
                self.publish(0);
                self.publish(1);
            }
            Action::SmartSave(path) => {
                let name = value.trim();
                if name.is_empty() || second.trim().is_empty() {
                    return Err(io::Error::other("Name und Dateimaske fehlen."));
                }
                if self.profile.smart_folders.contains_key(name) {
                    return Err(io::Error::other("Name bereits vergeben."));
                }
                files::compile_masks(second)?;
                self.profile
                    .smart_folders
                    .insert(name.into(), (path, second.trim().into()));
                self.save_checked()?;
            }
            Action::SmartPick(names, remove) => {
                let name = names
                    .get(index)
                    .ok_or_else(|| io::Error::other("Suche fehlt."))?
                    .clone();
                if remove {
                    self.profile.smart_folders.remove(&name);
                    return self.save_checked();
                }
                let (root, mask) = self
                    .profile
                    .smart_folders
                    .get(&name)
                    .cloned()
                    .ok_or_else(|| io::Error::other("Suchordner fehlt."))?;
                let side = self.active;
                let location = self.current().location();
                let request = self.panels[side].request;
                let query = arco_core::tools::Search {
                    names: files::compile_masks(&mask)?,
                    text: None,
                    min_size: None,
                    max_size: None,
                    max_depth: None,
                    show_hidden: self.profile.show_hidden,
                    ignore: self.ignore_list(),
                };
                self.start_job("Intelligenter Ordner", false, move |job| {
                    let mut entries =
                        arco_core::tools::search(std::slice::from_ref(&root), &query, &job.cancel)?;
                    entries.entries = entries
                        .entries
                        .into_iter()
                        .filter(|e| e.kind == files::Kind::File)
                        .map(|e| {
                            let name = e.path.as_os_str().to_owned();
                            e.with_display_name(name)
                        })
                        .collect();
                    Ok(Outcome::Entries {
                        side,
                        location,
                        request,
                        entries,
                        label: format!("{name} · {}", display_path(&root)),
                        scope: arco_core::view_settings::Scope::Search,
                    })
                });
            }
            Action::BackupImport => {
                let path = PathBuf::from(value.trim());
                if !path.is_absolute() || !files::regular_metadata(&path)?.is_file() {
                    return Err(io::Error::other("Bitte eine Sicherungsdatei angeben."));
                }
                let data = Profile::load(&path)?;
                let detail = format!(
                    "{}\n{} Netzwerkprofile · {} Plugins · {} Favoriten",
                    display_path(&path),
                    data.ftp_profiles.len(),
                    data.plugins.len(),
                    data.favorites.len()
                );
                self.dialog(
                    "review",
                    Pending::Product(Action::BackupConfirm(path)),
                    Dialog {
                        title: "Einstellungen wiederherstellen",
                        description: "Nur vertrauenswürdige Sicherungen laden. Die aktuellen Einstellungen werden ersetzt.",
                        value: &detail,
                        confirm_label: "Übernehmen",
                        ..Default::default()
                    },
                );
            }
            Action::BackupConfirm(path) => self.restore_profile_backup(&path)?,
            Action::Update(version) => self.download_release(version),
            Action::Shell(path) => self.run_console(path, Some(value.to_owned())),
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Release {
    pub tag: String,
    pub digest: String,
    pub size: u64,
}
