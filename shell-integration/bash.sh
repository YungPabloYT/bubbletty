__bubbletty_capture_status() {
    __bubbletty_last_status=$?
}

__bubbletty_precmd() {
    local path=${PWD//%/%25}
    path=${path// /%20}
    printf '\e]7;file:///%s\a' "${path#/}"
    printf '\e]133;D;%s\a\e]133;A\a' "${__bubbletty_last_status:-0}"
    __bubbletty_prompt_ready=1
}

if [[ -z ${__bubbletty_integration_loaded:-} ]]; then
    __bubbletty_integration_loaded=1
    if [[ -z $(trap -p DEBUG) ]]; then
        __bubbletty_prompt_ready=0
        __bubbletty_preexec() {
            if [[ ${__bubbletty_prompt_ready:-0} == 1 ]]; then
                __bubbletty_prompt_ready=0
                printf '\e]133;B\a\e]133;C\a'
            fi
        }
        trap '__bubbletty_preexec' DEBUG
    fi

    if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then
        PROMPT_COMMAND=(__bubbletty_capture_status "${PROMPT_COMMAND[@]}" __bubbletty_precmd)
    else
        PROMPT_COMMAND="__bubbletty_capture_status${PROMPT_COMMAND:+; $PROMPT_COMMAND}; __bubbletty_precmd"
    fi
fi
