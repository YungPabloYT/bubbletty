autoload -Uz add-zsh-hook

__bubbletty_precmd() {
    local exit_code=$?
    local path=${PWD//%/%25}
    path=${path// /%20}
    printf '\e]7;file:///%s\a' "${path#/}"
    printf '\e]133;D;%s\a\e]133;A\a' "$exit_code"
}

__bubbletty_preexec() {
    printf '\e]133;B\a\e]133;C\a'
}

add-zsh-hook precmd __bubbletty_precmd
add-zsh-hook preexec __bubbletty_preexec
