//! User preferences, kept in `~/.config/tuxdrop2/settings.ini`.

use std::io;
use std::path::{Path, PathBuf};

use gtk4::glib::{self, KeyFile, KeyFileFlags};

const GROUP: &str = "general";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Send a Bluetooth advertisement that wakes nearby Apple receivers.
    pub ble: bool,
    /// Receive with LocalSend, also after the next login.
    pub localsend: bool,
    /// Where received files are saved.
    pub download_dir: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ble: true,
            localsend: false,
            download_dir: default_download_dir(),
        }
    }
}

fn default_download_dir() -> PathBuf {
    choose_download_dir(
        glib::user_special_dir(glib::UserDirectory::Downloads),
        &glib::home_dir(),
    )
}

/// xdg-user-dirs points a disabled folder at the home directory itself. Treat
/// that as unset, so received files don't land loose in the home directory.
fn choose_download_dir(xdg: Option<PathBuf>, home: &Path) -> PathBuf {
    xdg.filter(|dir| dir != home)
        .unwrap_or_else(|| home.join("Downloads"))
}

/// Present when TuxDrop2 should start in the tray at login.
fn autostart_path() -> PathBuf {
    glib::user_config_dir()
        .join("autostart")
        .join("io.github.sangaritta.TuxDrop2.desktop")
}

pub fn starts_at_login() -> bool {
    autostart_path().is_file()
}

pub fn set_start_at_login(on: bool) -> io::Result<()> {
    let path = autostart_path();
    if !on {
        return match std::fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        };
    }
    let exe = std::env::current_exe()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, autostart_entry(&exe))
}

fn autostart_entry(exe: &Path) -> String {
    // Quoted, so a path with spaces stays one argument.
    let exec = format!("\"{}\"", exe.display());
    include_str!("../data/io.github.sangaritta.TuxDrop2.autostart.desktop")
        .replace("@TUXDROP2@", &exec)
}

fn path() -> PathBuf {
    glib::user_config_dir()
        .join("tuxdrop2")
        .join("settings.ini")
}

impl Settings {
    /// Reads the saved settings, falling back to the defaults for anything
    /// missing or unreadable.
    pub fn load() -> Self {
        let defaults = Self::default();
        let file = KeyFile::new();
        if file.load_from_file(path(), KeyFileFlags::NONE).is_err() {
            return defaults;
        }
        Self {
            ble: file.boolean(GROUP, "ble").unwrap_or(defaults.ble),
            localsend: file
                .boolean(GROUP, "localsend")
                .unwrap_or(defaults.localsend),
            download_dir: file
                .string(GROUP, "download-dir")
                .map(PathBuf::from)
                .unwrap_or(defaults.download_dir),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let file = KeyFile::new();
        file.set_boolean(GROUP, "ble", self.ble);
        file.set_boolean(GROUP, "localsend", self.localsend);
        file.set_string(GROUP, "download-dir", &self.download_dir.to_string_lossy());
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        file.save_to_file(&path)
            .map_err(|err| io::Error::other(err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_folder_set_to_home_counts_as_unset() {
        let home = Path::new("/home/x");
        let pick = |xdg: Option<&str>| choose_download_dir(xdg.map(PathBuf::from), home);
        assert_eq!(pick(Some("/home/x/")), home.join("Downloads"));
        assert_eq!(pick(None), home.join("Downloads"));
        assert_eq!(pick(Some("/data/in")), PathBuf::from("/data/in"));
    }

    #[test]
    fn the_autostart_entry_runs_this_program_in_the_background() {
        let entry = autostart_entry(Path::new("/opt/my apps/tuxdrop2"));
        assert!(entry.contains("Exec=\"/opt/my apps/tuxdrop2\" --gapplication-service\n"));
    }
}
