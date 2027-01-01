#!/bin/sh
# Offline smoke check. No Desktop, Pi, PiVM or Worktrunk calls.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
first= second=
cleanup() {
    for fixture in "$first" "$second"; do
        case "$fixture" in
            /tmp/pi-routines-desktop.????????|/private/tmp/pi-routines-desktop.????????)
                rm -rf -- "$fixture" ;;
        esac
    done
}
trap cleanup EXIT

first=$(sh "$here/prepare.sh")
# Inherited Git environment must not redirect writes or load caller hooks/config.
second=$(GIT_DIR="$first/.git" GIT_WORK_TREE="$first/main" \
    GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=init.defaultBranch GIT_CONFIG_VALUE_0=unrelated \
    sh "$here/prepare.sh")
[ "$first" != "$second" ]
for fixture in "$first" "$second"; do
    git_read() {
        env -i PATH=/usr/bin:/bin HOME="$fixture/git-home" GIT_CONFIG_NOSYSTEM=1 \
            GIT_CONFIG_GLOBAL=/dev/null /usr/bin/git "$@"
    }
    token=${fixture##*.}
    [ "$(git_read --git-dir="$fixture/.git" rev-parse --is-bare-repository)" = true ]
    [ "$(git_read -C "$fixture/main" rev-parse --abbrev-ref HEAD)" = main ]
    [ "$(git_read -C "$fixture/main" rev-list --count HEAD)" = 1 ]
    [ "$(git_read -C "$fixture/main" status --porcelain)" = '' ]
    [ "$(git_read -C "$fixture/main" remote)" = '' ]
    [ "$(git_read --git-dir="$fixture/.git" for-each-ref --format='%(refname:short)')" = main ]
    [ "$(git_read -C "$fixture/main" config --local core.hooksPath)" = /dev/null ]
    for route in argv task task-boundary; do
        [ "$(head -n 1 "$fixture/prompts/$route.txt")" = "--desktop-$token-$route" ]
        grep -Fqx 'This synthetic text includes "double quotes", a '\''single quote'\'', and literal $HOME.' \
            "$fixture/prompts/$route.txt"
        [ "$(tail -n 1 "$fixture/prompts/$route.txt")" = 'Do not call tools. Reply with the execution marker on line one.' ]
        [ "$(wc -l < "$fixture/prompts/$route.txt" | tr -d ' ')" = 2 ]
    done
    for route in argv task; do
        [ "$(head -c 1 "$fixture/prompts/$route-skill.txt")" = / ]
        grep -Fq "/skill:desktop-fixture desktop-$token-$route-skill" "$fixture/prompts/$route-skill.txt"
    done
    for branch in move-a move-b; do
        grep -Fqx "Execution marker: desktop-$token-$branch" "$fixture/prompts/$branch.txt"
        grep -Fq "wt switch --no-cd --no-hooks --create $branch --path ../$branch. Invoke move_to_worktree for $branch." \
            "$fixture/prompts/$branch.txt"
    done
done
printf '%s\n' 'Desktop fixture smoke check passed (offline only).'
