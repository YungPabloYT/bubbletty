use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use cpui::Color;
use directories::BaseDirs;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    pub shell: Option<String>,
    pub shell_args: Vec<String>,
    pub working_directory: Option<PathBuf>,
    pub allow_osc52_clipboard: bool,
    pub env: BTreeMap<String, String>,
    pub keybindings: BTreeMap<String, String>,
    pub font_family: Option<String>,
    pub font_size: f32,
    pub scrollback: usize,
    pub theme: ThemeConfig,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub background: String,
    pub background_opacity: f32,
    pub background_blur: bool,
    pub foreground: String,
    pub cursor: String,
    pub cursor_smear: bool,
    pub cursor_smear_duration_ms: u64,
    pub palette: [String; 16],
}

#[derive(Clone, Copy)]
pub struct TerminalColors {
    pub background: Color,
    pub foreground: Color,
    pub cursor: Color,
    palette: [Color; 16],
}

impl Default for Config {
    fn default() -> Self {
        Self {
            shell: None,
            shell_args: Vec::new(),
            working_directory: None,
            allow_osc52_clipboard: true,
            env: BTreeMap::new(),
            keybindings: BTreeMap::new(),
            font_family: None,
            font_size: 14.0,
            scrollback: 10_000,
            theme: ThemeConfig::default(),
        }
    }
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            background: "#101318".into(),
            background_opacity: 0.9,
            background_blur: false,
            foreground: "#d8dee9".into(),
            cursor: "#88c0d0".into(),
            cursor_smear: false,
            cursor_smear_duration_ms: 180,
            palette: [
                "#3b4252", "#bf616a", "#a3be8c", "#ebcb8b", "#81a1c1", "#b48ead",
                "#88c0d0", "#e5e9f0", "#4c566a", "#bf616a", "#a3be8c", "#ebcb8b",
                "#81a1c1", "#b48ead", "#8fbcbb", "#eceff4",
            ]
            .map(str::to_owned),
        }
    }
}

impl Config {
    pub fn load(explicit_path: Option<&Path>) -> Result<Self> {
        let path = match explicit_path {
            Some(path) => Some(path.to_path_buf()),
            None => Self::default_path(),
        };
        if explicit_path.is_none() {
            if let Some(path) = path.as_deref() {
                ensure_default_config(path)?;
            }
        }
        let config = match path {
            Some(path) if path.exists() => {
                let contents = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                toml::from_str(&contents).with_context(|| format!("parsing {}", path.display()))?
            }
            Some(path) if explicit_path.is_some() => {
                bail!("configuration file does not exist: {}", path.display())
            }
            _ => Self::default(),
        };

        config.validate()?;
        Ok(config)
    }

    pub fn default_path() -> Option<PathBuf> {
        default_config_path()
    }

    fn validate(&self) -> Result<()> {
        if self
            .font_family
            .as_deref()
            .is_some_and(|family| family.trim().is_empty())
        {
            bail!("font_family must not be empty");
        }
        if self
            .shell
            .as_deref()
            .is_some_and(|shell| shell.trim().is_empty())
        {
            bail!("shell must not be empty");
        }
        if self
            .working_directory
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            bail!("working_directory must not be empty");
        }
        if self
            .env
            .keys()
            .any(|key| key.is_empty() || key.contains('=') || key.contains('\0'))
        {
            bail!("environment variable names must be non-empty and must not contain '=' or NUL");
        }
        if self.keybindings.keys().any(|key| !is_terminal_key_name(key)) {
            bail!("keybindings contains an unsupported key name");
        }
        if !self.font_size.is_finite() || !(8.0..=32.0).contains(&self.font_size) {
            bail!("font_size must be between 8 and 32");
        }
        if self.scrollback > 1_000_000 {
            bail!("scrollback must not exceed 1000000 lines");
        }
        if !self.theme.background_opacity.is_finite()
            || !(0.0..=1.0).contains(&self.theme.background_opacity)
        {
            bail!("theme.background_opacity must be between 0 and 1");
        }
        if !(1..=5000).contains(&self.theme.cursor_smear_duration_ms) {
            bail!("theme.cursor_smear_duration_ms must be between 1 and 5000");
        }
        self.terminal_colors()?;
        Ok(())
    }

    pub fn terminal_colors(&self) -> Result<TerminalColors> {
        let palette = self
            .theme
            .palette
            .each_ref()
            .map(|value| parse_color(value))
            .into_iter()
            .collect::<Result<Vec<_>>>()?
            .try_into()
            .map_err(|_| anyhow::anyhow!("terminal palette must contain exactly 16 colors"))?;

        let mut background = parse_color(&self.theme.background)?;
        background.a = self.theme.background_opacity;

        Ok(TerminalColors {
            background,
            foreground: parse_color(&self.theme.foreground)?,
            cursor: parse_color(&self.theme.cursor)?,
            palette,
        })
    }

    pub fn shell_command(&self) -> (String, &[String]) {
        if let Some(shell) = &self.shell {
            return (shell.clone(), &self.shell_args);
        }
        #[cfg(windows)]
        let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "powershell.exe".into());
        #[cfg(not(windows))]
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        (shell, &self.shell_args)
    }
}

fn is_terminal_key_name(key: &str) -> bool {
    matches!(
        key,
        "enter"
            | "backspace"
            | "delete"
            | "insert"
            | "tab"
            | "escape"
            | "up"
            | "down"
            | "right"
            | "left"
            | "ctrl+right"
            | "ctrl+left"
            | "home"
            | "end"
            | "page_up"
            | "page_down"
            | "f1"
            | "f2"
            | "f3"
            | "f4"
            | "f5"
            | "f6"
            | "f7"
            | "f8"
            | "f9"
            | "f10"
            | "f11"
            | "f12"
    ) || key
        .strip_prefix("ctrl+")
        .is_some_and(|letter| {
            letter.len() == 1
                && letter.as_bytes()[0].is_ascii_lowercase()
                && letter != "v"
        })
}

impl TerminalColors {
    pub fn from_terminal_color(self, color: vt100::Color, default: Color) -> Color {
        match color {
            vt100::Color::Default => default,
            vt100::Color::Idx(index @ 0..=15) => self.palette[index as usize],
            vt100::Color::Idx(index @ 16..=231) => {
                let index = index - 16;
                let component = |value: u8| {
                    if value == 0 {
                        0
                    } else {
                        55 + value * 40
                    }
                };
                Color::hex(
                    (u32::from(component(index / 36)) << 16)
                        | (u32::from(component((index / 6) % 6)) << 8)
                        | u32::from(component(index % 6)),
                )
            }
            vt100::Color::Idx(index) => {
                let level = 8 + (index - 232) * 10;
                Color::hex((u32::from(level) << 16) | (u32::from(level) << 8) | u32::from(level))
            }
            vt100::Color::Rgb(red, green, blue) => Color {
                r: f32::from(red) / 255.0,
                g: f32::from(green) / 255.0,
                b: f32::from(blue) / 255.0,
                a: 1.0,
            },
        }
    }
}

fn parse_color(value: &str) -> Result<Color> {
    let hex = value.strip_prefix('#').unwrap_or(value);
    if hex.len() != 6 {
        bail!("invalid color {value:?}; expected #RRGGBB");
    }
    let rgb = u32::from_str_radix(hex, 16).with_context(|| format!("invalid color {value:?}"))?;
    Ok(Color::hex(rgb))
}

fn default_config_path() -> Option<PathBuf> {
    BaseDirs::new().map(|dirs| dirs.config_dir().join("bubbletty").join("config.toml"))
}

fn ensure_default_config(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating config directory {}", parent.display()))?;
    }

    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file
            .write_all(include_bytes!("../config.example.toml"))
            .with_context(|| format!("writing default config {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).with_context(|| format!("creating config {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{Config, ensure_default_config};

    #[test]
    fn creates_default_config_without_overwriting_existing_files() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("bubbletty-config-{unique}"));
        let path = directory.join("config.toml");

        ensure_default_config(&path).expect("create default config");
        let contents = std::fs::read_to_string(&path).expect("read default config");
        assert_eq!(contents, include_str!("../config.example.toml"));

        std::fs::write(&path, "custom = true").expect("write custom config");
        ensure_default_config(&path).expect("preserve existing config");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read custom config"),
            "custom = true"
        );

        std::fs::remove_file(path).expect("remove test config");
        std::fs::remove_dir(directory).expect("remove test config directory");
    }

    #[test]
    fn background_opacity_controls_alpha_and_rejects_invalid_values() {
        let mut config = Config::default();
        config.theme.background_opacity = 0.65;

        let colors = config.terminal_colors().expect("parse terminal colors");
        assert!((colors.background.a - 0.65).abs() < f32::EPSILON);
        assert!(config.validate().is_ok());

        config.theme.background_opacity = 1.1;
        assert!(config.validate().is_err());
    }

    #[test]
    fn native_background_blur_is_disabled_by_default_and_configurable() {
        assert!(!Config::default().theme.background_blur);

        let config: Config =
            toml::from_str("[theme]\nbackground_blur = true").expect("parse background blur");
        assert!(config.theme.background_blur);
    }

    #[test]
    fn cursor_smear_is_disabled_by_default_and_can_be_enabled_in_config() {
        let default = Config::default();
        assert!(!default.theme.cursor_smear);
        assert_eq!(default.theme.cursor_smear_duration_ms, 180);

        let config: Config = toml::from_str(
            "[theme]\ncursor_smear = true\ncursor_smear_duration_ms = 350",
        )
        .expect("parse cursor smear setting");
        assert!(config.theme.cursor_smear);
        assert_eq!(config.theme.cursor_smear_duration_ms, 350);
        assert!(config.validate().is_ok());

        let mut invalid = config;
        invalid.theme.cursor_smear_duration_ms = 0;
        assert!(invalid.validate().is_err());
        invalid.theme.cursor_smear_duration_ms = 5001;
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn parses_shell_working_directory_and_environment_overrides() {
        let config: Config = toml::from_str(
            "working_directory = 'projects'\n[env]\nEDITOR = 'nvim'\nTERM_PROGRAM = 'custom'\n",
        )
        .expect("parse shell options");

        assert_eq!(
            config.working_directory.as_deref(),
            Some(std::path::Path::new("projects"))
        );
        assert_eq!(config.env.get("EDITOR").map(String::as_str), Some("nvim"));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn osc52_clipboard_writes_are_enabled_by_default_and_configurable() {
        assert!(Config::default().allow_osc52_clipboard);

        let config: Config = toml::from_str("allow_osc52_clipboard = false")
            .expect("parse OSC 52 clipboard setting");
        assert!(!config.allow_osc52_clipboard);
    }

    #[test]
    fn rejects_invalid_environment_variable_names() {
        let mut config = Config::default();
        config.env.insert("BAD=NAME".into(), "value".into());

        assert!(config.validate().is_err());
    }

    #[test]
    fn parses_and_validates_terminal_key_sequence_overrides() {
        let config: Config = toml::from_str(
            "[keybindings]\nup = \"\\u001b[A\"\n\"ctrl+left\" = \"\\u001b[1;5D\"\n",
        )
        .expect("parse keybindings");

        assert_eq!(config.keybindings.get("up").map(String::as_str), Some("\x1b[A"));
        assert!(config.validate().is_ok());

        let mut invalid = Config::default();
        invalid
            .keybindings
            .insert("unknown".into(), "\x1b[A".into());
        assert!(invalid.validate().is_err());
    }
}
