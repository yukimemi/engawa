#!/bin/sh
# Install the latest release without Rust or a package manager.
set -eu

main() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$os/$arch" in
        Darwin/arm64 | Darwin/aarch64) target=aarch64-apple-darwin ;;
        Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-musl ;;
        *)
            printf 'Unsupported platform: %s/%s\nSee https://github.com/yukimemi/engawa/releases or build with cargo install --locked engawa-chat.\n' "$os" "$arch" >&2
            exit 1
            ;;
    esac

    for cmd in curl tar mktemp; do
        if ! command -v "$cmd" >/dev/null 2>&1; then
            printf 'Required command not found: %s\n' "$cmd" >&2
            exit 1
        fi
    done

    install_dir="$HOME/.local/bin"
    tmp=$(mktemp -d)
    staged=
    trap 'rm -rf "$tmp"; if [ -n "$staged" ]; then rm -f "$staged"; fi' EXIT
    trap 'exit 1' HUP INT TERM

    url="https://github.com/yukimemi/engawa/releases/latest/download/engawa-$target.tar.gz"
    printf 'Downloading the latest engawa for %s...\n' "$target"
    curl -fsSL "$url" -o "$tmp/engawa.tar.gz"
    tar -xzf "$tmp/engawa.tar.gz" -C "$tmp" engawa
    chmod 755 "$tmp/engawa"
    "$tmp/engawa" --version

    mkdir -p "$install_dir"
    staged=$(mktemp "$install_dir/.engawa.XXXXXXXX")
    cp "$tmp/engawa" "$staged"
    chmod 755 "$staged"
    mv -f "$staged" "$install_dir/engawa"
    staged=

    printf 'Installed to %s/engawa\n' "$install_dir"
    case ":${PATH:-}:" in
        *":$install_dir:"*) ;;
        *)
            printf '\nAdd ~/.local/bin to your shell PATH, then run engawa:\n'
            printf '  sh/bash/zsh: export PATH="$HOME/.local/bin:$PATH"\n'
            printf '  fish: fish_add_path "$HOME/.local/bin"\n'
            ;;
    esac
}

# Do not start a piped installation until the complete script is received.
main
