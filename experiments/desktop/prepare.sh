#!/bin/sh
# Offline only: builds a synthetic bare-layout repo and a prompt deck.
set -eu
if [ "$#" -ne 0 ]; then
    printf '%s\n' 'Usage: sh experiments/desktop/prepare.sh' >&2
    exit 2
fi

umask 077
temp=$(mktemp -d /tmp/pi-routines-desktop.XXXXXXXX)
trap 'rm -rf -- "$temp"' EXIT
root=$(cd "$temp" && pwd -P)
token=${root##*.}
mkdir "$root/git-home" "$root/prompts"

fixture_git() {
    env -i PATH=/usr/bin:/bin HOME="$root/git-home" GIT_CONFIG_NOSYSTEM=1 \
        GIT_CONFIG_GLOBAL=/dev/null /usr/bin/git -c core.hooksPath=/dev/null \
        -c user.name='Desktop Probe' -c user.email=desktop-probe@example.invalid \
        -c commit.gpgsign=false "$@"
}

fixture_git init --bare --template= --initial-branch=main "$root/.git" >&2
fixture_git --git-dir="$root/.git" config core.hooksPath /dev/null
fixture_git --git-dir="$root/.git" worktree add --orphan -b main "$root/main" >&2
mkdir -p "$root/main/.pi/skills/desktop-fixture"
printf 'Synthetic Desktop fixture %s. No external repositories or data.\n' "$token" > "$root/main/README.md"
cat > "$root/main/.pi/skills/desktop-fixture/SKILL.md" <<'EOF'
---
name: desktop-fixture
description: Report a synthetic marker for the Herdr Desktop probe.
disable-model-invocation: true
---

Without calling tools or editing files, reply with `DESKTOP-SKILL-LOADED`
and the execution marker from your arguments.
EOF
fixture_git -C "$root/main" add README.md .pi/skills/desktop-fixture/SKILL.md
fixture_git -C "$root/main" commit -m 'Seed Desktop-only synthetic fixture' >&2

for route in argv task task-boundary; do
    printf '%s\n%s\n%s' \
        "--desktop-$token-$route" \
        'This synthetic text includes "double quotes", a '\''single quote'\'', and literal $HOME.' \
        'Do not call tools. Reply with the execution marker on line one.' > "$root/prompts/$route.txt"
done
for route in argv task; do
    printf '/skill:desktop-fixture desktop-%s-%s-skill' "$token" "$route" > "$root/prompts/$route-skill.txt"
done

for branch in move-a move-b; do
    printf '%s\n' "Execution marker: desktop-$token-$branch" \
        "Only if cwd is main in the synthetic Desktop fixture marked $token in its README:" \
        "use Worktrunk to create the sibling worktree on branch $branch from this checkout" \
        "with wt switch --no-cd --no-hooks --create $branch --path ../$branch. Invoke move_to_worktree for $branch." \
        'Do not switch the branch in main, inspect private files, edit files, use the network, or touch other repositories.' \
        'After the handoff reply with the same execution marker and the new cwd basename.' \
        'If a prerequisite is missing or the move fails, report it and stop; do not retry.' > "$root/prompts/$branch.txt"
done

printf 'desktop-%s-question: without calling tools, ask me to choose red or blue.' "$token" \
    > "$root/prompts/question.txt"
for case_name in close abort; do
    printf 'desktop-%s-%s: without calling tools, spell out the integers one through five hundred with one per line.' \
        "$token" "$case_name" > "$root/prompts/$case_name.txt"
done
for invalid in slot resource; do
    printf 'desktop-%s-bad-%s: without calling tools, reply with this execution marker.' \
        "$token" "$invalid" > "$root/prompts/bad-$invalid.txt"
done
printf '%s\n' "$root"
trap - EXIT
