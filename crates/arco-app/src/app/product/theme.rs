//! Portable visual preferences, independent of private paths, plugins and commands.
use super::*;
use arco_core::profile::ListFont;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Theme {
    arco_theme: u8,
    system: bool,
    light: bool,
    accent: u8,
    density: u8,
    font: ListFont,
    size: u8,
}
impl Theme {
    fn gather(profile: &Profile) -> Self {
        Self {
            arco_theme: 1,
            system: profile.system_theme,
            light: profile.light_mode,
            accent: profile.accent,
            density: profile.density,
            font: profile.list_font,
            size: profile.list_font_size,
        }
    }
    fn apply(self, profile: &mut Profile) -> io::Result<()> {
        if self.arco_theme != 1
            || self.accent > 3
            || self.density > 2
            || !FILE_FONT_SIZES.contains(&self.size)
        {
            return Err(io::Error::other(
                "Ungültiges Design oder unbekannte Version.",
            ));
        }
        profile.system_theme = self.system;
        profile.light_mode = self.light;
        profile.accent = self.accent;
        profile.density = self.density;
        profile.list_font = self.font;
        profile.list_font_size = self.size;
        Ok(())
    }
}
impl App {
    pub(super) fn theme_path(&mut self, import: bool) -> io::Result<()> {
        let file = local(self)?.join("Arco-Design.json");
        self.dialog(
            "input",
            Pending::Product(Action::Theme(import)),
            Dialog {
                title: if import { "Design laden" } else { "Design exportieren" },
                description: "Farbschema, Akzent, Zeilenabstand und Schrift. Persönliche Pfade und Befehle bleiben im Profil.",
                value: &display_path(&file),
                placeholder: "Pfad zur Designdatei",
                confirm_label: if import { "Anwenden" } else { "Exportieren" },
                ..Default::default()
            },
        );
        Ok(())
    }
    pub(super) fn theme_file(&mut self, import: bool, value: &str) -> io::Result<()> {
        let path = Path::new(value.trim().trim_matches('"'));
        if !path.is_absolute() {
            return Err(io::Error::other("Bitte einen absoluten Pfad angeben."));
        }
        if import {
            use std::io::Read;
            let info = files::regular_metadata(path)?;
            if !info.is_file() || info.len() > 16384 {
                return Err(io::Error::other("Ungültige Designdatei."));
            }
            let theme: Theme = serde_json::from_reader(fs::File::open(path)?.take(16384))?;
            let mut profile = self.profile_snapshot();
            theme.apply(&mut profile)?;
            if self.save_profile {
                profile.save(&self.profile_path)?;
            }
            self.profile = profile;
            self.sync_ui_settings();
            self.publish(0);
            self.publish(1);
            self.status("Design angewendet.");
        } else {
            let mut stage = tempfile::NamedTempFile::new_in(
                path.parent()
                    .ok_or_else(|| io::Error::other("Dateiname fehlt."))?,
            )?;
            serde_json::to_writer_pretty(&mut stage, &Theme::gather(&self.profile))?;
            stage.as_file().sync_all()?;
            stage.persist_noclobber(path).map_err(|e| e.error)?;
            self.refresh(self.active);
            self.status("Design exportiert.");
        }
        Ok(())
    }
}

#[test]
fn theme_does_not_import_commands_or_change_other_settings() {
    let mut profile = Profile::default();
    profile.favorites.push("private".into());
    let mut json = serde_json::to_value(Theme::gather(&profile)).unwrap();
    assert!(!json.to_string().contains("private"));
    json["accent"] = 2.into();
    serde_json::from_value::<Theme>(json.clone())
        .unwrap()
        .apply(&mut profile)
        .unwrap();
    assert_eq!(profile.accent, 2);
    json["accent"] = 8.into();
    assert!(
        serde_json::from_value::<Theme>(json.clone())
            .unwrap()
            .apply(&mut profile)
            .is_err()
    );
    assert_eq!(profile.accent, 2);
    json["starter"] = serde_json::json!([]);
    assert!(serde_json::from_value::<Theme>(json).is_err());
}
