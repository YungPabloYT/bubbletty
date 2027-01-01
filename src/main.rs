#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

mod backdrop;
mod config;
mod terminal;

use std::path::PathBuf;

use anyhow::{Context, Result};
use config::Config;
use cpui::{Appearance, Bitmap, FontSpec, Options};
use terminal::TerminalApp;

fn application_icon() -> Result<Bitmap> {
    Bitmap::from_png(include_bytes!("../assets/bubbletty-window.png"))
        .context("decoding the application icon")
}

fn main() -> Result<()> {
    let mut config_path = None;
    let mut debug = false;
    for argument in std::env::args_os().skip(1) {
        if argument.to_str() == Some("--debug") {
            debug = true;
        } else if config_path.is_none() {
            config_path = Some(PathBuf::from(argument));
        }
    }
    let config = Config::load(config_path.as_deref()).context("loading configuration")?;
    let config_path = config_path.or_else(Config::default_path);
    let borderless = cfg!(any(target_os = "linux", target_os = "windows"));
    let mut options = Options::new("bubbletty")
        .size(960, 600)
        .appearance(Appearance::Dark)
        .decorations(!borderless)
        .icon(application_icon()?)
        .transparent(true);
    if let Some(font_family) = &config.font_family {
        options
            .fonts
            .mono
            .insert(0, FontSpec::Name(font_family.clone()));
    }
    let app = TerminalApp::new(config, debug, borderless, config_path)?;

    cpui::run(options, app).context("running bubbletty")
}

#[cfg(test)]
mod tests {
    use super::application_icon;

    #[test]
    fn bundled_application_icon_is_a_valid_bitmap() {
        let icon = application_icon().unwrap();
        let (width, height) = icon.size();

        assert_eq!((width, height), (256, 256));
    }
}
