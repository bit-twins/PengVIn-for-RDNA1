use std::io::Write;
use std::path::{Path, PathBuf};

use pengvin_gui::Theme;
use serde::{Deserialize, Serialize};

use crate::install::{Channel, UpdateSource};
use crate::run::failure::{At, Failure};

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    notify_updates: bool,
    auto_update: bool,
    /// The release commit whose last automatic update failed to install or open; skipped until a newer one is offered.
    auto_update_failed: Option<String>,
    update_channel: Channel,
    theme: String,
    /// The windows' language by its code, as `pt_BR`; empty follows the desktop.
    language: String,
    profile: Option<String>,
    /// The card Play last ran on, as `vendor:device` in hex.
    gpu: Option<String>,
    evidence_seen: u64,
    report_states: std::collections::BTreeMap<String, String>,
    fluxer_dismissed: bool,
    /// Off until it has been tried: updates remove cargo's earlier builds of PengVIn's crates
    /// before building (`install.sh --clean-builds`). Set only by editing gui.json for now.
    clean_builds: bool,
    /// The card experiments run on, as `vendor:device` in hex; none means they take turns on every card.
    #[serde(default)]
    lab_gpu: Option<String>,
    /// The graphics card warning last dismissed: a different one shows again.
    card_dismissed: Option<String>,
    priority_dismissed: bool,
    nvidia_preview: bool,
    /// Falling snow over the Christmas theme.
    snow: bool,
    /// The title's splash screen in the Christmas look while the launcher has it.
    christmas_splash: bool,
    /// The last year the Christmas theme turned itself on, on December 25.
    christmas_year: i32,
    /// Where updates come from.
    update_source: UpdateSource,
    /// The starred mods, by id: the same mod is starred in the mods folder and in the catalog.
    favorite_mods: std::collections::BTreeSet<String>,
    /// The Installed list shows the mods that are on first, rather than every mod by name.
    enabled_mods_first: bool,
    /// The catalog shows what was updated last first, rather than its own order.
    newest_mods_first: bool,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            notify_updates: true,
            auto_update: false,
            auto_update_failed: None,
            update_channel: Channel::Stable,
            theme: String::new(),
            language: String::new(),
            profile: None,
            gpu: None,
            evidence_seen: 0,
            report_states: std::collections::BTreeMap::new(),
            fluxer_dismissed: false,
            clean_builds: false,
            card_dismissed: None,
            lab_gpu: None,
            priority_dismissed: false,
            nvidia_preview: false,
            snow: true,
            christmas_splash: true,
            christmas_year: 0,
            update_source: UpdateSource::default(),
            favorite_mods: std::collections::BTreeSet::new(),
            enabled_mods_first: false,
            newest_mods_first: false,
        }
    }
}

/// Why Nightly cannot be chosen from the default update source, shown when the choice is refused.
pub(crate) const NIGHTLY_UNAVAILABLE: &str = "Nightly updates are not available from the default update source. Use Stable, or choose another update source.";

impl Stored {
    /// A legacy file loads as the fork's supported channel. A legacy `gui.json` predates the
    /// Update Source preferences (it has no `update_source` at all), so its `unstable` was saved
    /// when no source could be chosen here; the default source it now implies is the fork's GitHub
    /// mirror, which carries no `unstable` branch. Only such a file is downgraded on read: a file
    /// that names its source keeps the channel it holds, even when that source is the default, so an
    /// explicit choice is never silently lost on a later read. Choosing Nightly from a source that
    /// cannot offer it is refused in `set_update_channel` instead, and switching to the default
    /// source downgrades in `set_update_source`, where the change is the player's own. `clean_builds`
    /// stays in both cases: the installer supports `--clean-builds` on every channel.
    fn downgrade_legacy(&mut self, legacy: bool) {
        if legacy
            && self.update_channel == Channel::Unstable
            && self.update_source == UpdateSource::default()
        {
            self.update_channel = Channel::Stable;
        }
    }
}

pub fn file() -> PathBuf {
    pengvin_core::paths::config_home().join("gui.json")
}

/// The launcher's own choices, kept apart from config.toml: update notices and the theme.
pub struct Preferences {
    file: PathBuf,
    stored: Stored,
}

impl Preferences {
    pub fn load() -> Result<Self, Failure> {
        Self::load_from(file())
    }

    /// The defaults, saved to `file` on the first change.
    pub fn fresh(file: PathBuf) -> Self {
        Self {
            file,
            stored: Stored::default(),
        }
    }

    fn load_from(file: PathBuf) -> Result<Self, Failure> {
        let stored = read(&file)?;
        Ok(Self { file, stored })
    }

    pub fn profile(&self) -> Option<String> {
        self.stored.profile.clone()
    }

    pub fn set_profile(&mut self, profile: Option<String>) -> Result<(), Failure> {
        self.update(|stored| stored.profile = profile)
    }

    pub fn gpu(&self) -> Option<String> {
        self.stored.gpu.clone()
    }

    pub fn set_gpu(&mut self, gpu: String) -> Result<(), Failure> {
        self.update(|stored| stored.gpu = Some(gpu))
    }

    pub fn lab_gpu(&self) -> Option<String> {
        self.stored.lab_gpu.clone()
    }

    pub fn set_lab_gpu(&mut self, gpu: Option<String>) -> Result<(), Failure> {
        self.update(|stored| stored.lab_gpu = gpu)
    }

    pub fn evidence_seen(&self) -> u64 {
        self.stored.evidence_seen
    }

    pub fn set_evidence_seen(&mut self, seen: u64) -> Result<(), Failure> {
        self.update(|stored| stored.evidence_seen = stored.evidence_seen.max(seen))
    }

    pub fn report_states(&self) -> &std::collections::BTreeMap<String, String> {
        &self.stored.report_states
    }

    pub fn set_report_states(&mut self, states: std::collections::BTreeMap<String, String>) -> Result<(), Failure> {
        self.update(|stored| stored.report_states = states)
    }

    pub fn fluxer_dismissed(&self) -> bool {
        self.stored.fluxer_dismissed
    }

    pub fn dismiss_fluxer(&mut self) -> Result<(), Failure> {
        self.update(|stored| stored.fluxer_dismissed = true)
    }

    pub fn clean_builds(&self) -> bool {
        self.stored.clean_builds
    }

    pub fn card_dismissed(&self) -> Option<&str> {
        self.stored.card_dismissed.as_deref()
    }

    pub fn dismiss_card(&mut self, warning: &str) -> Result<(), Failure> {
        self.update(|stored| stored.card_dismissed = Some(warning.to_owned()))
    }

    pub fn priority_dismissed(&self) -> bool {
        self.stored.priority_dismissed
    }

    pub fn dismiss_priority(&mut self) -> Result<(), Failure> {
        self.update(|stored| stored.priority_dismissed = true)
    }

    /// Whether the player read what the NVIDIA preview can do to the computer.
    pub fn nvidia_preview(&self) -> bool {
        self.stored.nvidia_preview
    }

    pub fn accept_nvidia_preview(&mut self) -> Result<(), Failure> {
        self.update(|stored| stored.nvidia_preview = true)
    }

    pub fn notify_updates(&self) -> bool {
        self.stored.notify_updates
    }

    pub fn auto_update(&self) -> bool {
        self.stored.auto_update
    }

    pub fn set_auto_update(&mut self, enabled: bool) -> Result<(), Failure> {
        let source = self.update_source().clone();
        self.update(|stored| {
            if !enabled || stored.update_source == source {
                stored.auto_update = enabled;
                stored.auto_update_failed = None;
            }
        })
    }

    /// Remember a release commit that failed to install or open so startup does not retry it in a loop.
    pub fn record_auto_update_failure(
        &mut self,
        channel: Channel,
        source: &UpdateSource,
        commit: String,
    ) -> Result<(), Failure> {
        self.update(|stored| {
            if stored.auto_update && stored.update_channel == channel && stored.update_source == *source {
                stored.auto_update_failed = Some(commit);
            }
        })
    }

    pub fn clear_auto_update_failure(&mut self) -> Result<(), Failure> {
        self.update(|stored| stored.auto_update_failed = None)
    }

    /// A check can take long enough for another window to change the update settings.
    pub fn still_auto_updating(&self, channel: Channel, source: &UpdateSource, offer: &str) -> bool {
        self.auto_update()
            && self.update_source() == source
            && self.stored.auto_update_failed.as_deref() != Some(offer)
            && read(&self.file).is_ok_and(|stored| {
                stored.auto_update
                    && stored.update_channel == channel
                    && stored.update_source == *source
                    && stored.auto_update_failed.as_deref() != Some(offer)
            })
    }

    pub fn update_channel(&self) -> Channel {
        self.stored.update_channel
    }

    pub fn update_source(&self) -> &UpdateSource {
        &self.stored.update_source
    }

    /// Whether the chosen update source can offer Nightly at all, as this window last read it.
    pub fn supports_unstable(&self) -> bool {
        self.stored.update_source.supports_unstable()
    }

    pub fn set_update_source(&mut self, source: UpdateSource) -> Result<(), Failure> {
        self.update(|stored| {
            // A different source can supply unsigned builds or run a custom fetch command.
            if stored.update_source != source {
                stored.auto_update = false;
                stored.auto_update_failed = None;
                // The default source has no Nightly to offer: switching to it leaves Stable,
                // in the same save, rather than a Nightly choice that only fails at install.sh.
                if !source.supports_unstable() {
                    stored.update_channel = Channel::Stable;
                }
                stored.update_source = source;
            }
        })
    }

    pub fn set_update_channel(&mut self, channel: Channel) -> Result<(), Failure> {
        // Refused here, where every caller reaches, rather than saved and silently lost at the
        // next read: the default source carries no `unstable` branch for install.sh to fetch.
        if channel == Channel::Unstable && !read(&self.file)?.update_source.supports_unstable() {
            return Err(Failure::Requirement(NIGHTLY_UNAVAILABLE.into()));
        }
        self.update(|stored| {
            // Checked again under the lock, against the source the file holds now: another window
            // may have switched to the default source since the refusal above was read.
            if channel == Channel::Unstable && !stored.update_source.supports_unstable() {
                return;
            }
            if stored.update_channel != channel {
                stored.auto_update_failed = None;
                stored.update_channel = channel;
            }
        })
    }

    pub fn theme(&self) -> Theme {
        match self.stored.theme.as_str() {
            "light" => Theme::Light,
            "dark" => Theme::Dark,
            "original" => Theme::Original,
            _ => Theme::Christmas,
        }
    }

    pub fn set_notify_updates(&mut self, enabled: bool) -> Result<(), Failure> {
        self.update(|stored| stored.notify_updates = enabled)
    }

    pub fn set_theme(&mut self, theme: Theme) -> Result<(), Failure> {
        let name = match theme {
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::Christmas => "christmas",
            Theme::Original => "original",
        };
        self.update(|stored| stored.theme = name.to_owned())
    }

    /// The windows' language by its code; empty follows the desktop.
    pub fn language(&self) -> &str {
        &self.stored.language
    }

    pub fn set_language(&mut self, code: &str) -> Result<(), Failure> {
        self.update(|stored| stored.language = code.to_owned())
    }

    pub fn favorite_mods(&self) -> &std::collections::BTreeSet<String> {
        &self.stored.favorite_mods
    }

    pub fn set_favorite_mod(&mut self, id: &str, on: bool) -> Result<(), Failure> {
        self.update(|stored| {
            if on {
                stored.favorite_mods.insert(id.to_owned());
            } else {
                stored.favorite_mods.remove(id);
            }
        })
    }

    pub fn enabled_mods_first(&self) -> bool {
        self.stored.enabled_mods_first
    }

    pub fn set_enabled_mods_first(&mut self, on: bool) -> Result<(), Failure> {
        self.update(|stored| stored.enabled_mods_first = on)
    }

    pub fn newest_mods_first(&self) -> bool {
        self.stored.newest_mods_first
    }

    pub fn set_newest_mods_first(&mut self, on: bool) -> Result<(), Failure> {
        self.update(|stored| stored.newest_mods_first = on)
    }

    pub fn snow(&self) -> bool {
        self.stored.snow
    }

    pub fn set_snow(&mut self, on: bool) -> Result<(), Failure> {
        self.update(|stored| stored.snow = on)
    }

    /// Whether the title's splash screen shows the Christmas logo: with the Christmas theme, unless turned off.
    pub fn christmas_splash(&self) -> bool {
        self.theme() == Theme::Christmas && self.stored.christmas_splash
    }

    pub fn set_christmas_splash(&mut self, on: bool) -> Result<(), Failure> {
        self.update(|stored| stored.christmas_splash = on)
    }

    /// On December 25 (`today` as year, month, day), puts on the Christmas theme once that year; the player can change
    /// it back and it stays changed. Whether it did.
    /// Whether `christmas_day` would turn the theme on today, as this window last read the file.
    pub fn christmas_due(&self, (year, month, day): (i32, u32, u32)) -> bool {
        (month, day) == (12, 25) && self.stored.christmas_year != year
    }

    pub fn christmas_day(&mut self, (year, month, day): (i32, u32, u32)) -> Result<bool, Failure> {
        if !self.christmas_due((year, month, day)) {
            return Ok(false);
        }
        // Another launcher window may have done it already: then the theme the player has now stays.
        self.update(|stored| {
            if stored.christmas_year != year {
                stored.christmas_year = year;
                stored.theme = "christmas".to_owned();
            }
        })?;
        Ok(true)
    }

    /// One change, made to what the file holds now rather than to what this window read before, so a change from
    /// another launcher window is kept. Windows take turns through a lock beside the file. This window takes the
    /// result only once it is written: a change that fails leaves nothing behind for a later save to write.
    fn update(&mut self, change: impl FnOnce(&mut Stored)) -> Result<(), Failure> {
        let folder = self.file.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(folder).at(folder.display())?;
        let lock_file = self.file.with_extension("json.lock");
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_file)
            .at(lock_file.display())?;
        lock.lock().at(lock_file.display())?;
        let mut stored = read(&self.file)?;
        change(&mut stored);
        let mut temporary = tempfile::NamedTempFile::new_in(folder).at(folder.display())?;
        let text = serde_json::to_string_pretty(&stored).unwrap_or_default();
        writeln!(temporary, "{text}").at(self.file.display())?;
        temporary
            .persist(&self.file)
            .map_err(|error| error.error)
            .at(self.file.display())?;
        self.stored = stored;
        Ok(())
    }
}

/// What the file holds, or the defaults when there is no file yet.
fn read(file: &Path) -> Result<Stored, Failure> {
    let (mut stored, legacy) = match std::fs::read_to_string(file) {
        Ok(text) => {
            // A file with no `update_source` at all predates the Update Source preferences:
            // the only shape `downgrade_legacy` may still rewrite. Every file this build writes
            // names its source, so an explicit choice is kept at every later read.
            let legacy = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .is_none_or(|object| !object.contains_key("update_source"));
            let stored = serde_json::from_str::<Stored>(&text)
                .map_err(|error| Failure::Config(format!("{}: {error}", file.display())))?;
            (stored, legacy)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Stored::default(), false),
        Err(error) => return Err(error).at(file.display()),
    };
    stored.downgrade_legacy(legacy);
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::Host;

    #[test]
    fn legacy_unstable_on_the_default_source_loads_as_stable() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("gui.json");
        std::fs::write(&file, r#"{"update_channel": "unstable", "clean_builds": true, "theme": "dark"}"#).unwrap();
        let mut preferences = Preferences::load_from(file.clone()).unwrap();
        assert_eq!(preferences.update_channel(), Channel::Stable);
        assert!(
            preferences.clean_builds(),
            "the installer supports --clean-builds, so the choice is kept"
        );
        assert_eq!(preferences.theme(), Theme::Dark);
        // The choice stays downgraded once anything else is saved.
        preferences.set_theme(Theme::Light).unwrap();
        let reloaded = Preferences::load_from(file).unwrap();
        assert_eq!(reloaded.update_channel(), Channel::Stable);
        assert_eq!(reloaded.theme(), Theme::Light);
    }

    #[test]
    fn unstable_on_a_chosen_source_is_kept() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("gui.json");
        std::fs::write(
            &file,
            r#"{"update_channel": "unstable", "update_source": {"host": "radicle", "address": "", "fetch": "git", "command": ""}}"#,
        )
        .unwrap();
        let mut preferences = Preferences::load_from(file.clone()).unwrap();
        assert_eq!(preferences.update_channel(), Channel::Unstable);
        assert_eq!(preferences.update_source().host, Host::Radicle);
        assert!(preferences.supports_unstable(), "Radicle may offer Nightly");
        // Choosing Nightly again through the setter is kept, not refused, on such a source.
        preferences.set_update_channel(Channel::Stable).unwrap();
        preferences.set_update_channel(Channel::Unstable).unwrap();
        assert_eq!(
            Preferences::load_from(file).unwrap().update_channel(),
            Channel::Unstable
        );
    }

    #[test]
    fn unstable_on_the_default_source_is_refused_not_saved_then_lost() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("gui.json");
        let mut preferences = Preferences::load_from(file.clone()).unwrap();
        assert!(
            !preferences.supports_unstable(),
            "the default source offers no Nightly"
        );
        let refused = preferences
            .set_update_channel(Channel::Unstable)
            .unwrap_err();
        assert!(
            refused.message().contains("default update source"),
            "the refusal says why Nightly was not taken: {}",
            refused.message()
        );
        assert_eq!(
            preferences.update_channel(),
            Channel::Stable,
            "nothing was saved"
        );
        assert_eq!(
            Preferences::load_from(file.clone())
                .unwrap()
                .update_channel(),
            Channel::Stable,
            "no Nightly is waiting in the file to be silently lost at a later read"
        );

        // On a source that may offer Nightly the same choice is taken and kept...
        let radicle = UpdateSource {
            host: Host::Radicle,
            address: String::new(),
            ..UpdateSource::default()
        };
        preferences.set_update_source(radicle).unwrap();
        assert!(preferences.supports_unstable());
        preferences.set_update_channel(Channel::Unstable).unwrap();
        assert_eq!(
            Preferences::load_from(file.clone())
                .unwrap()
                .update_channel(),
            Channel::Unstable
        );

        // ...and switching back to the default source leaves Stable in that same save.
        preferences
            .set_update_source(UpdateSource::default())
            .unwrap();
        assert!(!preferences.supports_unstable());
        assert_eq!(
            Preferences::load_from(file).unwrap().update_channel(),
            Channel::Stable
        );
    }

    #[test]
    fn an_explicit_unstable_on_the_default_source_is_kept_at_read() {
        // A file that names its source is not legacy, so a later read does not silently
        // downgrade the choice it holds; the player can still switch back to Stable.
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("gui.json");
        std::fs::write(
            &file,
            r#"{"update_channel": "unstable", "update_source": {"host": "github", "address": "https://github.com/bit-twins/PengVIn-for-RDNA1.git", "fetch": "git", "command": ""}}"#,
        )
        .unwrap();
        let mut preferences = Preferences::load_from(file.clone()).unwrap();
        assert_eq!(preferences.update_channel(), Channel::Unstable);
        assert!(!preferences.supports_unstable());
        preferences.set_update_channel(Channel::Stable).unwrap();
        assert_eq!(
            Preferences::load_from(file).unwrap().update_channel(),
            Channel::Stable
        );
    }
}
