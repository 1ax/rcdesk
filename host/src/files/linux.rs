use std::path::{Path, PathBuf};

pub fn downloads_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set, cannot locate XDG Downloads"))?;
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    Ok(downloads_dir_from(&home, &config))
}

fn downloads_dir_from(home: &Path, config_home: &Path) -> PathBuf {
    let config = config_home.join("user-dirs.dirs");
    std::fs::read_to_string(config)
        .ok()
        .and_then(|text| parse_download_dir(&text, home))
        .unwrap_or_else(|| home.join("Downloads"))
}

fn parse_download_dir(text: &str, home: &Path) -> Option<PathBuf> {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some(value) = line.strip_prefix("XDG_DOWNLOAD_DIR=") else {
            continue;
        };
        let value = unquote(value.trim())?;
        let path = if value == "$HOME" {
            home.to_path_buf()
        } else if let Some(relative) = value.strip_prefix("$HOME/") {
            home.join(relative)
        } else {
            PathBuf::from(value)
        };
        if path.is_absolute() {
            return Some(path);
        }
    }
    None
}

fn unquote(value: &str) -> Option<String> {
    let inner = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'))?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            out.push(chars.next()?);
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdg_download_dir_expands_home_and_escapes() {
        let home = Path::new("/home/user");
        assert_eq!(
            parse_download_dir("XDG_DOWNLOAD_DIR=\"$HOME/Загрузки\"\n", home),
            Some(home.join("Загрузки"))
        );
        assert_eq!(
            parse_download_dir("XDG_DOWNLOAD_DIR=\"$HOME/My\\ Files\"\n", home),
            Some(home.join("My Files"))
        );
    }

    #[test]
    fn xdg_download_dir_accepts_an_absolute_custom_path() {
        assert_eq!(
            parse_download_dir(
                "XDG_DOWNLOAD_DIR=\"/srv/downloads\"\n",
                Path::new("/home/u")
            ),
            Some(PathBuf::from("/srv/downloads"))
        );
    }

    #[test]
    fn malformed_or_relative_xdg_download_dir_is_ignored() {
        let home = Path::new("/home/user");
        assert_eq!(parse_download_dir("XDG_DOWNLOAD_DIR=Downloads", home), None);
        assert_eq!(
            parse_download_dir("XDG_DOWNLOAD_DIR=\"relative\"", home),
            None
        );
        assert_eq!(
            parse_download_dir("XDG_DESKTOP_DIR=\"$HOME/Desktop\"", home),
            None
        );
    }

    #[test]
    fn missing_xdg_config_falls_back_to_home_downloads() {
        let root = std::env::temp_dir().join(format!("rcdesk-xdg-test-{}", std::process::id()));
        let home = root.join("home");
        let config = root.join("missing");
        assert_eq!(downloads_dir_from(&home, &config), home.join("Downloads"));
    }
}
