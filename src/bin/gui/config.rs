//! Zero-dependency persistence for the GUI theme preference.

use std::path::{Path, PathBuf};

use crate::style::{LOOKS, ThemeChoice};

const FILE_NAME: &str = "gui.conf";

fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("xisf2png"))
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())?;
        Some(home.join("Library/Application Support/xisf2png"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return Some(xdg.join("xisf2png"));
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())?;
        Some(home.join(".config/xisf2png"))
    }
}

fn config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join(FILE_NAME))
}

fn default_theme() -> ThemeChoice {
    ThemeChoice::Custom(LOOKS[0])
}

fn parse_theme_from_str(contents: &str) -> ThemeChoice {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("theme")
        {
            return ThemeChoice::find(val);
        }
    }
    default_theme()
}

fn load_theme_from(path: &Path) -> ThemeChoice {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_theme_from_str(&contents),
        Err(_) => default_theme(),
    }
}

fn save_theme_to(path: &Path, choice: &ThemeChoice) {
    let valid_id = choice.id();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, format!("theme={valid_id}\n"));
}

pub fn load_theme() -> ThemeChoice {
    config_path().map_or_else(default_theme, |p| load_theme_from(&p))
}

pub fn save_theme(choice: &ThemeChoice) {
    if let Some(path) = config_path() {
        save_theme_to(&path, choice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::Theme;

    #[test]
    fn parse_theme_from_str_handles_comments_whitespace_and_unknown() {
        let raw = "
            # GUI settings
            other = ignored
            theme = Nebula
        ";
        assert_eq!(parse_theme_from_str(raw).id(), "nebula");
        assert_eq!(parse_theme_from_str("theme=unknown-id").id(), "dark");
        assert_eq!(parse_theme_from_str("# empty").id(), "dark");
    }

    #[test]
    fn write_and_read_roundtrip() {
        let dir = std::env::temp_dir().join(format!("xisf2png-config-test-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(load_theme_from(&path), default_theme());
        save_theme_to(&path, &ThemeChoice::find("aurora"));
        assert_eq!(load_theme_from(&path).id(), "aurora");
        save_theme_to(&path, &ThemeChoice::find("BLOSSOM"));
        assert_eq!(load_theme_from(&path).id(), "blossom");

        for builtin in [
            Theme::Dracula,
            Theme::CatppuccinMocha,
            Theme::Dark,
            Theme::Light,
        ] {
            let choice = ThemeChoice::Builtin(builtin);
            save_theme_to(&path, &choice);
            assert_eq!(load_theme_from(&path), choice);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
