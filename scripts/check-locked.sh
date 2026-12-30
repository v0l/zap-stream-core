#!/usr/bin/env bash
set -euo pipefail

unlocked_commands() {
    awk '
        FNR == 1 { buffer = "" }
        /^[[:space:]]*#/ { next }
        {
            if (buffer == "") start = FNR
            line = $0
            continued = sub(/\\[[:space:]]*$/, "", line)
            buffer = buffer " " line
            if (continued) next
            count = split(buffer, commands, /&&|\|\||;|\|/)
            for (i = 1; i <= count; i++) {
                command = commands[i]
                if (command ~ /cargo[[:space:]]+(\+[^[:space:]]+[[:space:]]+)?(install|build|b|run|r|test|t|check|c|clippy|rustc|chef[[:space:]]+cook)([[:space:]]|$)/ &&
                    command !~ /[[:space:]]--(locked|frozen)([[:space:]]|$)/) {
                    gsub(/[[:space:]]+/, " ", command)
                    printf "%s:%d: missing --locked:%s\n", FILENAME, start, command
                }
            }
            buffer = ""
        }
    ' "$@"
}

self_test() {
    local dir
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' RETURN
    local bad=(
        'RUN cargo install --path .'
        $'RUN --mount=type=cache,target=/x \\\n    cargo install --path .'
        'RUN cargo chef cook --release'
        'RUN cargo build --release'
        'RUN cargo +nightly build'
        'RUN cargo install a --locked && cargo install b'
    )
    local good=(
        'RUN cargo install --locked --path .'
        $'RUN cargo install \\\n    --path . \\\n    --locked'
        'RUN cargo chef cook --release --locked'
        'RUN cargo chef prepare --recipe-path recipe.json'
        '# cargo install --path .'
    )
    local text
    for text in "${bad[@]}"; do
        printf '%s\n' "$text" > "$dir/Dockerfile"
        [[ -n $(unlocked_commands "$dir/Dockerfile") ]] || { echo "self test: accepted: $text" >&2; return 1; }
    done
    for text in "${good[@]}"; do
        printf '%s\n' "$text" > "$dir/Dockerfile"
        [[ -z $(unlocked_commands "$dir/Dockerfile") ]] || { echo "self test: rejected: $text" >&2; return 1; }
    done
}

cd "$(dirname "$0")/.."
self_test

mapfile -t files < <(git ls-files | grep -iE '(^|/)[^/]*(dockerfile|containerfile)[^/]*$|^\.github/workflows/')
((${#files[@]})) || { echo "no Dockerfiles found" >&2; exit 1; }

problems=$(unlocked_commands "${files[@]}")
if [[ -n $problems ]]; then
    echo "$problems" >&2
    exit 1
fi
echo "${#files[@]} files checked, every cargo build uses --locked"
