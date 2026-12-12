#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod commands;
mod locale;
mod network_profile;
mod panel;
mod preview;
mod shortcuts;
mod window_placement;

use arco_core::profile::Profile;
use slint::ComponentHandle;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

slint::include_modules!();

const VERSION: &str = concat!("Arco Commander ", env!("CARGO_PKG_VERSION"));

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--search-worker")
    {
        return app::run_search_worker().map_err(Into::into);
    }
    let mut arguments = std::env::args_os().skip(1);
    let mut paths = [None, None];
    let mut profile = None;
    let mut portable = false;
    let mut instance = None;
    let mut session_url = None;
    let mut workspace = None;
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--help" | "-h" | "/?") => {
                arco_windows::attach_parent_console_for_help();
                println!(
                    "{VERSION}\n  --left PFAD | /L=PFAD\n  --right PFAD | /R=PFAD\n  --portable\n  --profile DATEI\n  --instance NAME\n  --session-url URL\n  --workspace NAME\n  --version"
                );
                return Ok(());
            }
            Some("--version" | "-V") => {
                arco_windows::attach_parent_console_for_help();
                println!("{VERSION}");
                return Ok(());
            }
            Some("--left") => paths[0] = Some(next_path(&mut arguments, "--left")?),
            Some("--right") => paths[1] = Some(next_path(&mut arguments, "--right")?),
            Some("--portable") => portable = true,
            Some("--workspace") => {
                if workspace.is_some() {
                    return Err("Gib genau einen Arbeitsbereich an.".into());
                }
                workspace = Some(
                    arguments
                        .next()
                        .and_then(|arg| arg.into_string().ok())
                        .filter(|name| {
                            !name.trim().is_empty() && !name.chars().any(char::is_control)
                        })
                        .ok_or("Der Name des Arbeitsbereichs fehlt oder ist ungültig.")?,
                );
            }
            Some("--profile") => profile = Some(next_path(&mut arguments, "--profile")?),
            Some("--session-url") => {
                if session_url.is_some() {
                    return Err("Gib genau eine Sitzungs-URL an.".into());
                }
                session_url = Some(
                    arguments
                        .next()
                        .and_then(|arg| arg.into_string().ok())
                        .ok_or("Die Sitzungs-URL fehlt oder ist ungültig.")?,
                );
            }
            Some("--arco-link") => {
                if session_url.is_some() {
                    return Err("Gib genau eine Sitzungs-URL an.".into());
                }
                session_url = Some(registered_session_url(&mut arguments)?);
            }
            Some(url) if url.starts_with("arco://") => {
                if session_url.is_some() {
                    return Err("Gib genau eine Sitzungs-URL an.".into());
                }
                session_url = Some(url.to_owned());
            }
            Some("--instance") => {
                let name = next_path(&mut arguments, "--instance")?;
                let name = name.to_str().filter(|name| !name.is_empty() && name.len() <= 64
                    && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
                    .ok_or("Der Instanzname darf nur Buchstaben, Ziffern, Bindestriche und Unterstriche enthalten.")?;
                instance = Some(name.to_ascii_lowercase());
            }
            _ => {
                let value = argument.to_string_lossy();
                let (side, value) = value
                    .split_once('=')
                    .ok_or_else(|| format!("Unbekannte Option {value}"))?;
                match side.to_ascii_uppercase().as_str() {
                    "/L" => paths[0] = Some(value.into()),
                    "/R" => paths[1] = Some(value.into()),
                    _ => return Err(format!("Unbekannte Option {side}").into()),
                }
            }
        }
    }
    if workspace.is_some() && (session_url.is_some() || paths.iter().any(Option::is_some)) {
        return Err(
            "--workspace lässt sich nicht mit Startpfaden oder Sitzungs-URLs kombinieren.".into(),
        );
    }
    let fallback = std::env::current_dir()?;
    let profile_name = |base: &str| {
        instance.as_ref().map_or_else(
            || format!("{base}.json"),
            |instance| format!("{base}-{instance}.json"),
        )
    };
    let profile = match profile {
        Some(path) => path,
        None if portable => std::env::current_exe()?.with_file_name(profile_name("arco-commander")),
        None => std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| fallback.clone())
            .join("Arco Commander")
            .join(profile_name("profile")),
    };
    let first_start = !profile.exists()
        && workspace.is_none()
        && session_url.is_none()
        && paths.iter().all(Option::is_none);
    let (mut saved, profile_error) = match Profile::load(&profile) {
        Ok(saved) => (saved, None),
        Err(error) => (Profile::default(), Some(error.to_string())),
    };
    let previously_active = saved.active_workspace.take();
    if workspace.is_none() && session_url.is_none() && paths.iter().all(Option::is_none) {
        workspace = previously_active.filter(|name| {
            saved
                .workspaces
                .get(name)
                .is_some_and(|workspace| workspace.auto_save)
        });
    }
    for (panel, path) in saved.panels.iter_mut().zip(paths) {
        if let Some(path) = path {
            let path = if path.is_absolute() {
                path
            } else {
                fallback.join(path)
            };
            if panel.tabs.is_empty() {
                panel.tabs.push(path);
            } else {
                panel.active_tab = panel.active_tab.min(panel.tabs.len() - 1);
                panel.tabs[panel.active_tab] = path;
                if let Some(options) = panel.tab_options.get_mut(panel.active_tab) {
                    *options = Default::default();
                }
            }
        }
    }
    let window = MainWindow::new()?;
    locale::select(saved.language)?;
    window
        .window()
        .set_size(slint::LogicalSize::new(1200.0, 760.0));
    let placement = saved.window_placement.clone();
    let state = app::run(&window, saved, fallback, profile, profile_error);
    window.show()?;
    window_placement::restore(window.window(), &placement);
    window.invoke_focus_panels();
    if let Some(name) = workspace {
        let mut app = state.borrow_mut();
        if let Err(error) = app.open_workspace(&name) {
            app.error("Arbeitsbereich öffnen", &error.to_string());
        }
    }
    if let Some(url) = session_url {
        let mut app = state.borrow_mut();
        if let Err(error) = app.prepare_session_url(&url) {
            app.error("Sitzungs-URL öffnen", &error.to_string());
        }
    }
    if first_start {
        state.borrow_mut().action("welcome");
    }
    slint::run_event_loop()?;
    Ok(())
}

fn next_path(
    arguments: &mut impl Iterator<Item = OsString>,
    name: &str,
) -> Result<PathBuf, String> {
    arguments
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| format!("Pfad für {name} fehlt"))
}

fn registered_session_url(
    arguments: &mut impl Iterator<Item = OsString>,
) -> Result<String, &'static str> {
    let url = arguments
        .next()
        .and_then(|value| value.into_string().ok())
        .filter(|url| {
            url.len() <= 8192
                && url
                    .get(.."arco://session/".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("arco://session/"))
                && !url.contains('"')
                && !url.chars().any(char::is_control)
        })
        .ok_or("Der Windows-Protokollhandler erwartet einen Arco-Profil-Link.")?;
    if arguments.next().is_some() {
        return Err("Der Windows-Protokollhandler akzeptiert genau einen Link.");
    }
    Ok(url)
}

#[cfg(test)]
#[test]
fn windows_url_handler_accepts_only_one_arco_link() {
    let parse =
        |values: &[&str]| registered_session_url(&mut values.iter().copied().map(OsString::from));
    assert!(parse(&["arco://session/profile=Team?path=%2F"]).is_ok());
    assert!(parse(&["arco://session/profile=Team", "--search-worker"]).is_err());
    assert!(parse(&["arco://session/team\" --left C:\\"]).is_err());
    assert!(parse(&["sftp://user@example.test/"]).is_err());
}

fn file_color(rgb: u32) -> slint::Color {
    slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut amount = bytes as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        amount /= 1024.0;
        if amount < 1024.0 {
            return format!("{amount:.1} {unit}");
        }
    }
    format!("{bytes} B")
}

fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    }
}
