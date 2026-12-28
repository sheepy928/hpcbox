#!/usr/bin/env bash
# Exercise the README command from a project outside the checkout, without network access.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
export root
line=$(grep -F '(installer=$(gh api ' "$root/README.md")
[[ -n $line && $line != *$'\n'* ]]
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
export HOME="$fixture/test home" PATH="$fixture:/usr/bin:/bin"
mkdir -p "$HOME" "$fixture/project"
cd "$fixture/project"
cat > "$fixture/gh" <<'STUB'
#!/usr/bin/env bash
set -eu
[[ $1 == api && $2 == --hostname && $3 == github.com ]]
case "$*" in
    *repos/sheepy928/hpcbox/contents/install.sh?ref=main*)
        cat "$root/install.sh"
        [[ ${problem:-} != bootstrap ]]
        ;;
    *repos/sheepy928/hpcbox/releases/latest*)
        hash=$(sha256sum < payload)
        if [[ ${problem:-} == digest ]]; then hash=$(printf '%064d' 0); fi
        printf 'v0.4.0\t123\t%s\tsha256:%s\n' "$(stat -c %s payload)" "${hash%% *}"
        ;;
    *repos/sheepy928/hpcbox/releases/assets/123*)
        [[ "$*" == *'Accept: application/octet-stream'* ]]
        if [[ ${problem:-} == partial ]]; then head -c 5 payload; else cat payload; fi
        ;;
    *) exit 2 ;;
esac
STUB
chmod 700 "$fixture/gh"
dest="$HOME/.local/bin/hpcbox"
write_binary() {
    printf '#!/bin/sh\necho "hpcbox %s"\n' "$1" > "$2"
    chmod 755 "$2"
}
reject() {
    if problem="$1" bash -c "$line" > log 2>&1; then
        echo "Unexpected success for $1" >&2
        exit 1
    fi
    ! compgen -G "$HOME/.local/bin/.hpcbox-install.*" >/dev/null || exit 1
}
write_binary 0.4.0 payload
reject bootstrap
[[ ! -e $dest ]]
bash -c "$line"
cmp payload "$dest"
original=$(stat -c %i "$dest")
bash -c "$line"
[[ $(stat -c %i "$dest") == "$original" ]]
write_binary 0.3.0 "$dest"
reject digest
reject partial
write_binary 0.5.0 payload
reject version
[[ $("$dest" --version) == 'hpcbox 0.3.0' ]]
write_binary 0.4.0 payload
bash -c "$line"
cmp payload "$dest"
write_binary 0.5.0 "$dest"
bash -c "$line"
[[ $("$dest" --version) == 'hpcbox 0.5.0' ]]
ln -sfn "$fixture/project/payload" "$dest"
reject symlink
[[ -L $dest ]]
echo 'Offline installer tests passed.'
