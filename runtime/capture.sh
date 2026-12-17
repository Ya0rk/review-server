#!/usr/bin/env bash
set -euo pipefail
state=$1 id=$2 target_repo=$3 source_repo=$4 target=$5 head=$6
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 GIT_ALLOW_PROTOCOL=https
scratch=$(mktemp -d "$state/capture.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT

if [[ -f "$state/$id.bundle" ]]; then
    cd "$scratch"
    git init -q --bare --template= repo.git
    cd repo.git
    git -c protocol.file.allow=always -c core.hooksPath=/dev/null -c fetch.fsckObjects=true --no-replace-objects bundle verify "$state/$id.bundle" >&2
    GIT_ALLOW_PROTOCOL=file git fetch --no-tags --no-recurse-submodules "$state/$id.bundle" refs/heads/target:refs/heads/target refs/heads/review:refs/heads/review
    test "$(git rev-parse 'refs/heads/target^{commit}')" = "$target"
    test "$(git rev-parse 'refs/heads/review^{commit}')" = "$head"
    base=$(git merge-base --all "$target" "$head")
    [[ $base =~ ^[0-9a-f]{40}$ ]]
    printf '%s\n' "$base"
    exit 0
fi

cache="$state/git-cache/$target_repo.git"
mkdir -p "$(dirname "$cache")"
exec 9>"$cache.lock"
flock 9
[[ -d "$cache/objects" ]] || git init -q --bare --template= "$cache"

ensure_cached() {
    local repo=$1 sha=$2 mirror=$3
    git -C "$cache" --no-replace-objects cat-file -e "$sha^{commit}" 2>/dev/null && return 0
    if [[ -n $mirror ]]; then
        GIT_ALLOW_PROTOCOL=file git -C "$cache" -c core.hooksPath=/dev/null -c fetch.fsckObjects=true --no-replace-objects \
            fetch --no-tags --no-recurse-submodules "$mirror" "$sha"
        return
    fi
    local delay
    for delay in 0 3 10; do
        if (( delay > 0 )); then sleep "$delay"; fi
        if git -C "$cache" -c core.hooksPath=/dev/null -c http.version=HTTP/1.1 -c http.followRedirects=false -c fetch.fsckObjects=true --no-replace-objects \
            fetch --no-tags --no-recurse-submodules "https://github.com/$repo.git" "$sha"; then
            return 0
        fi
    done
    return 1
}

ensure_cached "$target_repo" "$target" "${7:-}"
# Advertise the base commit before fetching the PR so Git can skip shared history.
git -C "$cache" --no-replace-objects update-ref refs/heads/target "$target"
ensure_cached "$source_repo" "$head" "${8:-}"
git -C "$cache" --no-replace-objects update-ref refs/heads/review "$head"
test "$(git -C "$cache" --no-replace-objects rev-parse 'refs/heads/target^{commit}')" = "$target"
test "$(git -C "$cache" --no-replace-objects rev-parse 'refs/heads/review^{commit}')" = "$head"
base=$(git -C "$cache" --no-replace-objects merge-base --all "$target" "$head")
[[ $base =~ ^[0-9a-f]{40}$ ]]
git -C "$cache" --no-replace-objects bundle create "$scratch/snapshot" refs/heads/review refs/heads/target
git -C "$cache" --no-replace-objects bundle verify "$scratch/snapshot" >&2
mv "$scratch/snapshot" "$state/$id.bundle"
printf '%s\n' "$base"
