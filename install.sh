#!/bin/bash
# Install LiteVM from the newest GitHub release:
#   gh api -H 'Accept: application/vnd.github.raw' repos/afif1400/litevm/contents/install.sh | bash
# Options (after `bash -s --`):
#   --version TAG    install this release tag instead of the newest one
#   --prefix DIR     install under DIR (default: ~/.local)
#   --no-modify-path leave shell profiles alone
#   --uninstall      remove LiteVM from the prefix
set -euo pipefail

REPO=afif1400/litevm
prefix=$HOME/.local
tag=
action=install
modify_path=true

say() { printf 'litevm: %s\n' "$*" >&2; }
die() { say "$*"; exit 1; }

# Wrapped in a function so a download cut short by the pipe runs nothing.
main() {
while [ $# -gt 0 ]; do
    case $1 in
        --version) tag=${2:?--version needs a tag}; shift 2 ;;
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --no-modify-path) modify_path=false; shift ;;
        --uninstall) action=uninstall; shift ;;
        *) die "unknown option: $1" ;;
    esac
done

[ "$(uname -s)/$(uname -m)" = Darwin/arm64 ] || die "LiteVM needs an Apple Silicon Mac"
python3 -c 'import sys; sys.exit(sys.version_info < (3, 11))' < /dev/null 2> /dev/null \
    || die "LiteVM needs Python 3.11 or newer as python3"
command -v gh > /dev/null || die "the repository is private; install the GitHub CLI (https://cli.github.com) and run: gh auth login"
gh auth status > /dev/null 2>&1 < /dev/null || die "run: gh auth login"

# GitHub's "latest release" skips pre-releases, so take the newest published release of any kind.
[ -n "$tag" ] || tag=$(gh api "repos/$REPO/releases?per_page=20" \
    --jq '[.[] | select(.draft | not)][0].tag_name // empty' < /dev/null)
[ -n "$tag" ] || die "no release found in $REPO"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if [ "$action" = uninstall ]; then
    gh release download "$tag" --repo "$REPO" -p install.py -D "$work" < /dev/null
    python3 "$work/install.py" --prefix "$prefix" uninstall < /dev/null
    exit
fi

prefix=${prefix/#\~/$HOME}
prefix=$(mkdir -p "$prefix" && cd "$prefix" && pwd)
say "downloading $tag"
gh release download "$tag" --repo "$REPO" -D "$work" \
    -p runtime.zip -p 'rootfs.ext4*' -p install.py -p SHA256SUMS < /dev/null
(cd "$work" && shasum -a 256 -c SHA256SUMS > /dev/null) || die "checksum mismatch in $tag"
sha=$(awk '$2 == "runtime.zip" {print $1}' "$work/SHA256SUMS")
python3 "$work/install.py" --prefix "$prefix" install "$work" --sha256 "$sha" < /dev/null

bin=$prefix/bin
case ":$PATH:" in
    *":$bin:"*) ;;
    *)
        line="export PATH=\"$bin:\$PATH\""
        case ${SHELL##*/} in
            zsh) profile=$HOME/.zshrc ;;
            bash) profile=$HOME/.bash_profile ;;
            *) profile= ;;
        esac
        if $modify_path && [ -n "$profile" ]; then
            grep -qxF "$line" "$profile" 2> /dev/null || {
                printf '\n%s\n' "$line" >> "$profile"
                say "added $bin to PATH in $profile"
            }
            say "open a new terminal or run: $line"
        else
            say "add $bin to PATH: $line"
        fi
        ;;
esac
say "installed $tag; try: litevm run --repo . --patch /tmp/job.patch -- sh -ec 'echo hi > hello.txt'"
}

main "$@"
