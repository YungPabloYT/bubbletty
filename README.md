<img src="assets/icon.svg" width="64" height="64" alt="">

# procterm

A native terminal emulator built with [CPUI](https://github.com/DEEIX-AI/cpui), a CPU-rendered Rust desktop UI framework. The terminal session uses a cross-platform pseudoterminal and an ANSI/VT screen parser.

## Current features

- Windows and Linux PTY-backed shells
- CPU-rendered, resizable monospace terminal with ANSI colors and common keyboard input
- Mouse-wheel scrollback navigation
- Mouse drag text selection with `Ctrl+Shift+C` to copy (plain `Ctrl+C` sends an interrupt)
- Optional fading cursor smear, disabled by default
- Draggable top strip for borderless Linux and Windows windows
- TOML configuration for the shell, font family and size, scrollback capacity, background opacity, cursor smear, and terminal palette
- No GPU rendering dependency

Tabs and broader terminal protocol support are not implemented yet.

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

Set `[theme].background_opacity` between `0.0` and `1.0` to control terminal background transparency (`1.0` is opaque). Transparency requires desktop compositor support on Linux. Windows and Linux windows are borderless at every opacity.

Set `[theme].cursor_smear = true` to enable a short fading trail behind the cursor. It is disabled by default. The active config file is watched for changes. Font size and theme settings are applied live. Changes to the shell, font family, or scrollback capacity take effect after restarting Procterm.

Scroll up over the terminal to browse its configured scrollback history; scroll back down to return to the live prompt.
