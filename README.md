<img src="assets/icon.svg" width="64" height="64" alt="">

# procterm

A native terminal emulator built with [CPUI](https://github.com/DEEIX-AI/cpui), a CPU-rendered Rust desktop UI framework. The terminal session uses a cross-platform pseudoterminal and an ANSI/VT screen parser.

## Current features

- Windows and Linux PTY-backed shells
- CPU-rendered, resizable monospace terminal with ANSI colors and common keyboard input
- VT behavior provided by the `vt100` parser: cursor movement, screen/line erase, SGR 16/256/truecolor, alternate screen, application cursor mode, and status/cursor-position queries
- Mouse-wheel scrollback navigation
- Searchable scrollback with `Ctrl+Shift+F`, `Enter`/`F3` for next match, `Shift+Enter`/`Shift+F3` for previous, and `Escape` to close
- Underlined HTTP/HTTPS URLs open in the default browser with `Ctrl`-click
- Optional native backdrop blur where supported by Windows and Linux compositors
- Mouse drag text selection with `Ctrl+Shift+C` to copy (plain `Ctrl+C` sends an interrupt)
- Optional fading cursor smear, disabled by default
- Draggable top strip for borderless Linux and Windows windows
- TOML configuration for the shell, working directory, environment, key sequences, font, scrollback, and theme
- No GPU rendering dependency

Procterm is a single-terminal window; use tmux or zellij for tabs and splits. Mouse reporting, OSC 8 hyperlinks, terminal graphics protocols, kitty keyboard extensions, and shell integration are not implemented. Bracketed-paste mode is parsed, but Procterm does not yet wrap pasted text in bracketed-paste markers. The protocol list above is the behavior currently covered by the parser integration tests, not a claim of complete xterm compatibility.

## Build and run

Requires Rust 1.89 or newer.

Version-tagged [GitHub releases](https://github.com/YungPabloYT/procterm/releases) automatically build downloadable Windows and Linux x86_64 packages.

```sh
cargo run --release
```

On Windows, release builds open only the Procterm window, without native title-bar decorations; debug builds retain their console for diagnostics. Linux and Windows windows are borderless; drag the top strip to move the window, whether transparency is enabled or not. Linux desktop compositors may have their own limitations around undecorated windows.

Pass a config file path as the first argument to use a non-default location:

```sh
cargo run --release -- ./config.toml
```

PTY byte counters are hidden by default. Pass `--debug` to show them:

```sh
cargo run --release -- --debug
cargo run --release -- ./config.toml --debug
```

By default, configuration is read from `$XDG_CONFIG_HOME/procterm/config.toml` on Linux (usually `~/.config/procterm/config.toml`) and `%APPDATA%\procterm\config.toml` on Windows. On first run, Procterm creates the config directory and copies the bundled example config there; existing files are never overwritten. See [`config.example.toml`](config.example.toml) for the available settings.

Set `working_directory` to choose the shell's starting directory, use `[env]` to add or override environment variables, and use `[keybindings]` to override terminal key escape sequences by key name (for example, `up = "\u001b[A"`). These settings, like shell selection, take effect after restarting Procterm.

Set `[theme].background_opacity` between `0.0` and `1.0` to control terminal background transparency (`1.0` is opaque). Set `[theme].background_blur = true` to request native backdrop blur. Blur strength is controlled by the operating system or compositor; `background_opacity` controls how much of it shows through. This is supported by Windows 11 22H2+ and KDE/KWin compositors on Linux; other Linux compositors may ignore the request. Windows and Linux windows are borderless at every opacity.

Set `[theme].cursor_smear = true` to enable a fading trail behind the cursor. Adjust `[theme].cursor_smear_duration_ms` from `1` to `5000` to control its duration; it defaults to `180` ms. Smear settings take effect live. The active config file is watched for changes. Font size and theme settings are applied live. Changes to the shell, font family, or scrollback capacity take effect after restarting Procterm.

Scroll up over the terminal to browse its configured scrollback history; scroll back down to return to the live prompt.
