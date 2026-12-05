pub(crate) const MARKER_URI: &str = "wu-terminal://command-block";

pub(crate) fn marker_metadata(uri: &str) -> Option<&str> {
    let suffix = uri.strip_prefix(MARKER_URI)?;
    if suffix.is_empty() {
        return Some(suffix);
    }
    suffix.strip_prefix('/')
}

#[cfg(unix)]
pub(crate) fn prepare_zsh(
    environment: &mut collections::HashMap<String, String>,
) -> std::io::Result<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join(".zshenv"), ZSH_STARTUP)?;
    if let Some(original) = environment
        .get("ZDOTDIR")
        .cloned()
        .or_else(|| std::env::var("ZDOTDIR").ok())
    {
        environment.insert("WU_ORIGINAL_ZDOTDIR".into(), original);
    } else {
        environment.remove("WU_ORIGINAL_ZDOTDIR");
    }
    environment.insert(
        "ZDOTDIR".into(),
        directory.path().to_string_lossy().into_owned(),
    );
    Ok(directory)
}

#[cfg(unix)]
const ZSH_STARTUP: &str = concat!(
    r#"
if (( ${+WU_ORIGINAL_ZDOTDIR} )); then
    export ZDOTDIR="$WU_ORIGINAL_ZDOTDIR"
else
    unset ZDOTDIR
fi
unset WU_ORIGINAL_ZDOTDIR
if [[ -r "${ZDOTDIR-$HOME}/.zshenv" ]]; then
    source "${ZDOTDIR-$HOME}/.zshenv"
fi

if [[ -o interactive ]]; then
    zmodload zsh/datetime
    autoload -Uz add-zsh-hook add-zle-hook-widget
    typeset -gi _wu_block_number=0 _wu_block_pending=1
    typeset -gF _wu_block_started=0

    _wu_block_preexec() {
        _wu_block_pending=1
        _wu_block_started=$EPOCHREALTIME
    }

    _wu_block_clear_prompt() {
        PROMPT=
        RPROMPT=
    }

    _wu_block_line_init() {
        # Some prompt themes set the prompt in a later precmd hook.
        if [[ -n "$PROMPT" || -n "$RPROMPT" ]]; then
            _wu_block_clear_prompt
            zle .reset-prompt
        fi
    }

    _wu_block_precmd() {
        local -i exit_status=$?
        emulate -L zsh
        _wu_block_clear_prompt
        if (( _wu_block_pending )); then
            _wu_block_pending=0
            (( ++_wu_block_number ))
            local LC_ALL=C elapsed=0 directory="$PWD" encoded= character escaped
            local -i index
            if (( _wu_block_started > 0 )); then
                builtin printf -v elapsed '%.0f' "$(( (EPOCHREALTIME - _wu_block_started) * 1000000 ))"
                _wu_block_started=0
            fi
            if [[ "$directory" == "$HOME" || "$directory" == "$HOME/"* ]]; then
                directory="~${directory#"$HOME"}"
            fi
            for (( index=1; index <= ${#directory} && index <= 1024; ++index )); do
                character=${directory[index]}
                if [[ "$character" == [a-zA-Z0-9/_.~\ -] ]]; then
                    encoded+=$character
                else
                    builtin printf -v escaped '%%%02X' "'$character"
                    encoded+=$escaped
                fi
            done
            if (( _wu_block_number > 1 )); then
                builtin printf '\n'
            fi
            # Store the boundary on a blank grid cell so it scrolls and reflows with output.
            builtin printf '\033]8;id=%d;"#,
    "wu-terminal://command-block",
    r#"/%s/%s\033\\\033[4m \033[24m\033]8;;\033\\\n' "$_wu_block_number" "$elapsed" "$encoded"
        fi
        return $exit_status
    }

    add-zsh-hook preexec _wu_block_preexec
    add-zsh-hook precmd _wu_block_precmd
    add-zle-hook-widget line-init _wu_block_line_init
fi
"#,
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_marker_metadata_parsing() {
        assert_eq!(marker_metadata(MARKER_URI), Some(""));
        assert_eq!(
            marker_metadata("wu-terminal://command-block/42000/~/project"),
            Some("42000/~/project")
        );
        assert_eq!(marker_metadata("wu-terminal://command-block-other"), None);
        assert_eq!(marker_metadata("https://example.com"), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_zsh_startup_references_marker_uri() {
        assert!(ZSH_STARTUP.contains(MARKER_URI));
    }
}
