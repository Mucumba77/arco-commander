use super::*;
use arco_core::tools::{self, Hash};
use std::io::Read;
use std::process::{Command, Stdio};

const REPO: &str = "Mucumba77/arco-commander";
fn system(binary: &str) -> io::Result<Command> {
    let root = std::env::var_os("SystemRoot")
        .ok_or_else(|| io::Error::other("Windows-Verzeichnis fehlt."))?;
    Ok(Command::new(
        PathBuf::from(root).join("System32").join(binary),
    ))
}

fn run(mut command: Command, cancel: &AtomicBool, seconds: u64) -> io::Result<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut output = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?)
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            use std::io::Seek;
            output.rewind()?;
            let mut bytes = Vec::new();
            output.take(1024 * 1024).read_to_end(&mut bytes)?;
            let mut result = String::from_utf8_lossy(&bytes).into_owned();
            if bytes.len() == 1024 * 1024 {
                result.push_str("\nAusgabe auf 1 MiB begrenzt.")
            }
            if !status.success() {
                return Err(io::Error::other(format!("{status} · {result}")));
            }
            return Ok(result);
        }
        if cancel.load(Ordering::Relaxed) || start.elapsed().as_secs() > seconds {
            let _ = child.kill();
            let _ = child.wait();
            files::check_cancel(cancel)?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Zeitlimit erreicht.",
            ));
        }
        std::thread::sleep(Duration::from_millis(70));
    }
}

fn version(tag: &str) -> Option<[u32; 3]> {
    let parts = tag
        .strip_prefix('v')
        .unwrap_or(tag)
        .split('.')
        .map(|s| {
            if s.bytes().all(|c| c.is_ascii_digit()) {
                s.parse().ok()
            } else {
                None
            }
        })
        .collect::<Option<Vec<_>>>()?;
    parts.try_into().ok()
}
fn release(data: &str) -> io::Result<Option<Release>> {
    let json: serde_json::Value = serde_json::from_str(data)?;
    let bad = || io::Error::other("Ungültige GitHub-Versionsdaten.");
    let tag = json["tag_name"].as_str().ok_or_else(bad)?;
    if !tag.starts_with('v') {
        return Err(bad());
    }
    if version(tag).ok_or_else(bad)? <= version(env!("CARGO_PKG_VERSION")).ok_or_else(bad)? {
        return Ok(None);
    }
    let name = format!("arco-commander-{tag}-windows-x64.zip");
    let asset = json["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|f| f["name"] == name))
        .ok_or_else(bad)?;
    let digest = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(bad)?;
    let size = asset["size"]
        .as_u64()
        .filter(|n| *n > 0 && *n < 1024 * 1024 * 1024)
        .ok_or_else(bad)?;
    Ok(Some(Release {
        tag: tag.to_owned(),
        digest: digest.to_owned(),
        size,
    }))
}
fn curl() -> io::Result<Command> {
    let mut command = system("curl.exe")?;
    command.args([
        "-q",
        "--fail",
        "--silent",
        "--show-error",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "10",
        "--user-agent",
        "Arco-Commander",
    ]);
    Ok(command)
}
pub(in crate::app) fn latest(cancel: &AtomicBool) -> io::Result<Option<Release>> {
    let mut cmd = curl()?;
    cmd.arg(format!(
        "https://api.github.com/repos/{REPO}/releases/latest"
    ));
    release(&run(cmd, cancel, 25)?)
}

impl App {
    pub(super) fn check_release(&mut self) {
        self.start_job("Version prüfen", false, |job| {
            Ok(match latest(&job.cancel)? {
                Some(update) => Outcome::Release(update),
                None => Outcome::Text(
                    "Arco Commander".into(),
                    format!(
                        "Version {} · Keine neuere stabile Version verfügbar.",
                        env!("CARGO_PKG_VERSION")
                    ),
                ),
            })
        })
    }

    pub(in crate::app) fn offer_release(&mut self, update: Release) {
        let body = format!(
            "{} · Windows x64 · {}\nSHA-256 · {}\nDas ZIP wird neben dem Profil gespeichert. Die laufende Installation bleibt unverändert.",
            update.tag,
            human_size(update.size),
            update.digest
        );
        self.dialog(
            "review",
            Pending::Product(Action::Update(update)),
            Dialog {
                title: "Update verfügbar",
                description: "Windows-Paket von GitHub herunterladen und prüfen?",
                value: &body,
                confirm_label: "Herunterladen",
                ..Default::default()
            },
        );
    }
    pub(super) fn download_release(&mut self, update: Release) {
        let dir = self.profile_path.with_file_name("Updates");
        self.start_job("Update herunterladen", false, move |job| {
            fs::create_dir_all(&dir)?;
            let name = format!("arco-commander-{}-windows-x64.zip", update.tag);
            let final_path = dir.join(&name);
            let temp = tempfile::NamedTempFile::new_in(&dir)?;
            let mut command = curl()?;
            command
                .args([
                    "--location",
                    "--max-filesize",
                    &update.size.to_string(),
                    "--output",
                ])
                .arg(temp.path())
                .arg(format!(
                    "https://github.com/{REPO}/releases/download/{}/{name}",
                    update.tag
                ));
            run(command, &job.cancel, 600)?;
            if temp.as_file().metadata()?.len() != update.size
                || tools::checksum(temp.path(), Hash::Sha256, &job.cancel)? != update.digest
            {
                return Err(io::Error::other(
                    "Paketgröße oder Prüfsumme falsch. Download verworfen.",
                ));
            }
            files::check_cancel(&job.cancel)?;
            temp.persist_noclobber(&final_path).map_err(|e| e.error)?;
            Ok(Outcome::Text(
                "Update geprüft".into(),
                format!(
                    "{}\nArco schließen und die neue Version in einen eigenen Ordner entpacken.",
                    display_path(&final_path)
                ),
            ))
        })
    }
    pub(super) fn run_console(&mut self, path: PathBuf, script: Option<String>) {
        let side = self.active;
        let request = self.panels[side].request;
        let shell = script.is_some();
        let label = if shell { "PowerShell" } else { "Git-Status" };
        self.start_job(label, shell, move |job| {
            let mut command = if let Some(script) = script {
                let mut cmd = system(r"WindowsPowerShell\v1.0\powershell.exe")?;
                cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
                    .arg(format!(
                        "[Console]::OutputEncoding=[Text.Encoding]::UTF8; {script}"
                    ));
                cmd
            } else {
                let path = ["ProgramW6432", "ProgramFiles", "LOCALAPPDATA"]
                    .into_iter()
                    .filter_map(std::env::var_os)
                    .map(PathBuf::from)
                    .flat_map(|p| {
                        [
                            p.join(r"Git\cmd\git.exe"),
                            p.join(r"Programs\Git\cmd\git.exe"),
                        ]
                    })
                    .find(|p| p.is_file())
                    .ok_or_else(|| io::Error::other("Git für Windows nicht gefunden."))?;
                let mut cmd = Command::new(path);
                cmd.args([
                    "--no-optional-locks",
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.quotePath=false",
                    "status",
                    "--short",
                    "--branch",
                    "--no-renames",
                    "-z",
                    "--ignore-submodules=all",
                    "--",
                    ".",
                ]);
                cmd
            };
            command.current_dir(&path);
            let result = run(command, &job.cancel, 120)?;
            if !shell {
                let (summary, marks) = git_marks(&path, &result);
                return Ok(Outcome::GitStatus {
                    side,
                    request,
                    path,
                    summary,
                    marks,
                });
            }
            Ok(Outcome::Text(
                label.into(),
                format!(
                    "{}\n\n{}",
                    display_path(&path),
                    if result.is_empty() {
                        "Ohne Ausgabe abgeschlossen."
                    } else {
                        &result
                    }
                ),
            ))
        })
    }
}

fn git_marks(root: &Path, report: &str) -> (String, std::collections::BTreeMap<PathBuf, String>) {
    let mut marks = std::collections::BTreeMap::new();
    let mut summary = String::new();
    for row in report.split('\0').filter(|s| !s.is_empty()) {
        summary.push_str(&row.replace(['\r', '\n'], " "));
        summary.push('\n');
        if row.starts_with("##") || row.as_bytes().get(2) != Some(&b' ') {
            continue;
        }
        let Some(code) = row.get(..2).map(str::trim) else {
            continue;
        };
        let Some(std::path::Component::Normal(name)) = Path::new(&row[3..]).components().next()
        else {
            continue;
        };
        marks
            .entry(root.join(name))
            .and_modify(|previous: &mut String| {
                if previous != code {
                    *previous = "…".into()
                }
            })
            .or_insert_with(|| code.to_string());
    }
    (summary, marks)
}

#[cfg(test)]
mod tests {
    #[test]
    fn git_labels_preserve_names_and_group_children() {
        let base = std::path::Path::new("root");
        let (text, marks) = super::git_marks(base, "## main\0 M a b\0?? dir/sub\0 D dir/other\0");
        assert_eq!(marks[&base.join("a b")], "M");
        assert_eq!(marks[&base.join("dir")], "…");
        assert_eq!(marks.len(), 2);
        assert!(text.contains("main"));
    }
    #[test]
    fn updates_only_accept_versioned_windows_archives_with_digest() {
        assert_eq!(super::version("v2.10.0"), Some([2, 10, 0]));
        assert!(super::version("v2.0.0-beta").is_none());
        let json = serde_json::json!({"tag_name":"v99.1.1","assets":[{"name":"arco-commander-v99.1.1-windows-x64.zip","digest":format!("sha256:{}","a".repeat(64)),"size":80}]});
        assert!(super::release(&json.to_string()).unwrap().is_some());
        assert!(super::release(&json.to_string().replace("sha256", "sha1")).is_err());
    }
}
