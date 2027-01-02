# Shell integration

Source the file for your shell from inside bubbletty. These scripts are opt-in
and do not edit shell startup files.

| Shell | Command |
| --- | --- |
| Bash | `source /path/to/bubbletty/shell-integration/bash.sh` |
| Zsh | `source /path/to/bubbletty/shell-integration/zsh.sh` |
| Fish | `source /path/to/bubbletty/shell-integration/fish.fish` |
| PowerShell | `. "C:\path\to\bubbletty\shell-integration\powershell.ps1"` |

The hooks report the current working directory using OSC 7 and prompt/command
state using OSC 133. The PowerShell script adds an Enter-key handler through
PSReadLine so it can mark command start; sourcing it replaces PSReadLine's
current Enter handler, while preserving the existing prompt text. Bash preserves
any existing `DEBUG` trap; if one exists, its command-start markers are not
installed.

The shell prompt and command text are not sent to bubbletty by these hooks.
