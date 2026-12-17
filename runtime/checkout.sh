#!/usr/bin/env bash
prepare_checkout() {
    local bundle=$1 head=$2 target=$3 base=$4
    git init -q --template= .
    git -c core.hooksPath=/dev/null fetch -q --no-tags --no-recurse-submodules "$bundle" \
        refs/heads/target:refs/heads/target refs/heads/review:refs/heads/review
    printf '%s\n' '/*' '!.agents' '!.codex' '!AGENTS.md' '!AGENTS.override.md' |
        git sparse-checkout set --no-cone --stdin
    git -c core.hooksPath=/dev/null checkout -q --detach "$head"
    test "$(git rev-parse HEAD)" = "$head"
    test "$(git merge-base --all HEAD "$target")" = "$base"
}

run_review_tool() {
    local entrypoint=$1 target=$2 report=$3
    "$PWD/.agents/skills/aster-code-review/$entrypoint" diff "$target" "$report" --per-persona-context=auto
}
