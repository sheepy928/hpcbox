#!/usr/bin/env bash
# Bootstrap a standalone hpcbox from the latest private Linux release.
set -euo pipefail
umask 077

fail() {
    printf 'hpcbox install: %s\n' "$*" >&2
    exit 1
}

[[ $(uname -sm) == 'Linux x86_64' ]] || fail 'This installer requires Linux x86-64.'
[[ ${HOME:-} == /* ]] || fail 'Set HOME to an absolute directory.'
command -v gh >/dev/null || fail 'Install GitHub CLI (gh) and sign in to github.com first.'
dir="$HOME/.local/bin"
dest="$dir/hpcbox"
mkdir -p -- "$dir"
[[ -d $dir && -O $dir && ! -L $dir ]] || fail "Expected an owned directory at $dir."
mode=$(stat -c %a -- "$dir")
(( (8#$mode & 0022) == 0 )) || fail "$dir must not be writable by group or others."

export GH_PROMPT_DISABLED=1
unset GH_DEBUG
api='repos/sheepy928/hpcbox/releases'
metadata=$(gh api --hostname github.com "$api/latest" --jq '
    select(.draft == false and .prerelease == false) |
    .tag_name as $tag | .assets[] |
    select(.name == "hpcbox-linux-x86_64" and .state == "uploaded") |
    [$tag, .id, .size, .digest] | @tsv
') || fail 'Check gh auth status and read access to sheepy928/hpcbox.'
[[ -n $metadata && $metadata != *$'\n'* ]] || fail 'Expected one Linux x86-64 release asset.'
IFS=$'\t' read -r tag id size digest <<< "$metadata"
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ && $id =~ ^[1-9][0-9]*$ &&
   $size =~ ^[1-9][0-9]{0,7}$ && $size -le 67108864 &&
   $digest =~ ^sha256:[0-9a-f]{64}$ ]] || fail 'Invalid GitHub release metadata.'

# Use the same directory lock as hpcbox update. Keep the old file until all checks pass.
exec 9< "$dir"
flock -n 9 || fail "Cannot lock $dir. Another installation may be running."
[[ ! -L $dest ]] || fail "Refusing to replace a symbolic link at $dest."
if [[ -e $dest ]]; then
    [[ -f $dest && -O $dest && -x $dest ]] || fail "Unexpected file at $dest."
    mode=$(stat -c %a -- "$dest")
    (( (8#$mode & 06022) == 0 )) || fail "Unsafe executable permissions at $dest."
    current=$(env -i "$dest" --version) || fail "Cannot identify the executable at $dest."
    [[ $current =~ ^hpcbox\ [0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "Unexpected executable at $dest."
    if ! printf '%s\n' "${current#hpcbox }" "${tag#v}" | sort -VCu; then
        printf '%s is already installed at %s. Skipping replacement.\n' "$current" "$dest"
        exit 0
    fi
fi

tmp=$(mktemp -- "$dir/.hpcbox-install.XXXXXXXX")
trap 'rm -f -- "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
gh api --hostname github.com "$api/assets/$id" -H 'Accept: application/octet-stream' > "$tmp"
[[ $(stat -c %s -- "$tmp") == "$size" ]] || fail 'Incomplete download.'
actual=$(sha256sum < "$tmp")
[[ ${actual%% *} == "${digest#sha256:}" ]] || fail 'SHA-256 mismatch.'
chmod 755 -- "$tmp"
version=$(env -i "$tmp" --version) || fail 'Cannot run this release on this host.'
[[ $version == "hpcbox ${tag#v}" ]] || fail 'Release version mismatch.'
mv -T -- "$tmp" "$dest"
trap - EXIT
printf 'Installed %s at %s\n' "$version" "$dest"
if [[ :$PATH: != *":$dir:"* ]]; then
    printf 'Add the installation directory to your PATH with\n  export PATH="$HOME/.local/bin:$PATH"\n'
fi
