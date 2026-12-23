#!/bin/sh
# Installs or updates achat. Set ACHAT_BIN to choose the folder (default ~/.local/bin).
set -eu

main() {
    repo=https://github.com/MoonGoblinDev/achat
    bin=${ACHAT_BIN:-$HOME/.local/bin}

    case $(uname -m) in
        arm64 | aarch64) arch=aarch64 ;;
        x86_64 | amd64) arch=x86_64 ;;
        *) fail "no build for $(uname -m); use: cargo install --git $repo" ;;
    esac
    case $(uname -s) in
        Darwin)
            # A terminal under Rosetta says x86_64 on an Apple silicon Mac.
            [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ] && arch=aarch64
            target=$arch-apple-darwin ;;
        Linux) target=$arch-unknown-linux-musl ;;
        *) fail "on Windows, use install.ps1" ;;
    esac

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    file=achat-$target.tar.gz
    echo "Downloading $file"
    curl -fsSL "$repo/releases/latest/download/$file" -o "$tmp/$file"
    curl -fsSL "$repo/releases/latest/download/SHA256SUMS" -o "$tmp/SHA256SUMS"

    want=$(awk -v f="$file" '$2 == f { print $1 }' "$tmp/SHA256SUMS")
    if command -v sha256sum >/dev/null; then
        got=$(sha256sum "$tmp/$file" | cut -d' ' -f1)
    else
        got=$(shasum -a 256 "$tmp/$file" | cut -d' ' -f1)
    fi
    if [ -z "$want" ] || [ "$want" != "$got" ]; then
        fail "the download is damaged (SHA-256 does not match)"
    fi

    tar -xzf "$tmp/$file" -C "$tmp"
    mkdir -p "$bin"
    # Agents running the old version must restart on the new one.
    running=
    if [ -x "$bin/achat" ] && "$bin/achat" status 2>/dev/null | grep -q running; then
        running=1
        "$bin/achat" down || true
    fi
    mv -f "$tmp/achat" "$bin/achat"
    [ -z "$running" ] || "$bin/achat" up || true

    echo "Installed $("$bin/achat" --version) in $bin"
    case :$PATH: in
        *:"$bin":*) ;;
        *) echo "Add it to your PATH, for example in ~/.profile or ~/.zshrc:"
           echo "  export PATH=\"$bin:\$PATH\"" ;;
    esac
}

fail() {
    echo "achat: $1" >&2
    exit 1
}

main
