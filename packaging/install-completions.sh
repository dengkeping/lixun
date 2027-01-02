#!/usr/bin/env bash
# Generate from the staged client so completion options match the package.
set -euo pipefail
root=${1:?Missing package directory}

generate() {
    local dest="$root/usr/share/$2"
    install -d "${dest%/*}"
    "$root/usr/bin/lixun-cli" completions "$1" > "$dest"
    test -s "$dest"
    chmod 0644 "$dest"
}

generate bash bash-completion/completions/lixun-cli
generate zsh zsh/site-functions/_lixun-cli
generate fish fish/vendor_completions.d/lixun-cli.fish
