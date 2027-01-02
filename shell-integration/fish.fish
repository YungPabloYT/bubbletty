function __bubbletty_cwd --on-event fish_prompt
    set -l path (string replace -a '%' '%25' -- $PWD)
    set path (string replace -a ' ' '%20' -- $path)
    printf '\e]7;file:///%s\a\e]133;A\a' (string replace -r '^/' '' -- $path)
end

function __bubbletty_exit --on-event fish_postexec
    set -l exit_code $status
    printf '\e]133;D;%s\a' $exit_code
end

function __bubbletty_preexec --on-event fish_preexec
    printf '\e]133;B\a\e]133;C\a'
end
