#!/bin/sh
# Applies the GitHub settings this repository's workflow relies on:
#   - squash merge only, with the pull-request title as the commit subject and
#     an empty commit body (the title is the Conventional Commit that
#     release-please reads; the pr-title check validates it);
#   - head branches deleted after merge, auto-merge allowed, "Update branch"
#     offered on pull requests;
#   - private vulnerability reporting and Dependabot alerts turned on;
#   - workflow token read-only by default, and GitHub Actions allowed to create
#     pull requests (release-please opens its release pull request this way;
#     GitHub has one switch for creating and approving them, so the workflow
#     token may approve too, which changes nothing while the ruleset asks for
#     no approving review);
#   - workflow runs of every outside contributor's pull request wait for a
#     maintainer's approval, because such a pull request runs its own version
#     of the workflow files;
#   - the default-branch ruleset in .github/rulesets/main.json, created or,
#     when a ruleset with the same name exists, replaced.
#
# Usage:  sh scripts/github-setup.sh [--dry-run] OWNER/REPO
#
# Needs the GitHub CLI (gh), logged in with an account that administers the
# repository. Runs in POSIX sh: Git Bash on Windows, Linux and macOS.
# With --dry-run it only prints the changes and sends no change to GitHub.
# Every change sets a value or replaces an object, so a second run is harmless.
#
# Run it twice. Once right after creating the repository, before the first
# push: the settings are applied and the ruleset is skipped, so the release
# workflow that the first push starts may already open pull requests. Once
# again after the first commit is on the default branch, to create the ruleset:
# it blocks direct pushes, so with it in place the branch could not be created.

set -eu

usage() {
    echo "usage: sh scripts/github-setup.sh [--dry-run] OWNER/REPO" >&2
    exit 2
}

dry_run=0
repo=""
for arg in "$@"; do
    case "$arg" in
        --dry-run) dry_run=1 ;;
        -h|--help) usage ;;
        -*) echo "unknown option: $arg" >&2; usage ;;
        *)
            if [ -n "$repo" ]; then usage; fi
            repo=$arg
            ;;
    esac
done
[ -n "$repo" ] || usage
case "$repo" in
    */*/*|/*|*/) echo "the repository must be written OWNER/REPO, got: $repo" >&2; exit 2 ;;
    */*) ;;
    *) echo "the repository must be written OWNER/REPO, got: $repo" >&2; exit 2 ;;
esac

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
ruleset_file="$script_dir/../.github/rulesets/main.json"
if [ ! -f "$ruleset_file" ]; then
    echo "ruleset file not found: $ruleset_file" >&2
    exit 1
fi
# The first "name" key of the file is the ruleset's own name.
ruleset_name=$(sed -n 's/^  "name": *"\([^"]*\)".*/\1/p' "$ruleset_file" | head -n 1)
if [ -z "$ruleset_name" ]; then
    echo "no top-level \"name\" found in $ruleset_file" >&2
    exit 1
fi

if ! command -v gh >/dev/null 2>&1; then
    echo "the GitHub CLI (gh) is required: https://cli.github.com/" >&2
    exit 1
fi

# Runs a gh command that changes something, or only shows it with --dry-run.
apply() {
    printf '  + gh'
    printf ' %s' "$@"
    printf '\n'
    if [ "$dry_run" -eq 0 ]; then
        gh "$@" >/dev/null
    fi
}

echo "Repository: $repo"
if [ "$dry_run" -eq 1 ]; then
    echo "Dry run: nothing will be changed."
fi
echo "Planned changes:"
echo "  1. merge settings: squash only, PR title as commit subject, empty body,"
echo "     delete branches after merge, allow auto-merge, offer branch updates"
echo "  2. private vulnerability reporting: on"
echo "  3. Dependabot alerts: on"
echo "  4. Actions: read-only default token, allowed to create and approve pull requests"
echo "  5. Actions: outside contributors' pull request runs need approval"
echo "  6. ruleset \"$ruleset_name\" from .github/rulesets/main.json"
echo "     (skipped while the default branch has no commit)"
echo

if ! gh auth status >/dev/null 2>&1; then
    if [ "$dry_run" -eq 1 ]; then
        echo "note: gh is not logged in; the lookups below are skipped." >&2
        logged_in=0
    else
        echo "gh is not logged in: run 'gh auth login' first." >&2
        exit 1
    fi
else
    logged_in=1
fi

default_branch=""
has_commit=1
if [ "$logged_in" -eq 1 ]; then
    if ! default_branch=$(gh api "repos/$repo" --jq '.default_branch'); then
        echo "cannot read repository $repo (does it exist, and can this account see it?)" >&2
        exit 1
    fi
    # Checked before any change, so that a run without the rights stops here
    # instead of failing halfway with part of the settings applied.
    is_admin=$(gh api "repos/$repo" --jq '.permissions.admin')
    if [ "$is_admin" != "true" ]; then
        echo "the account gh is logged in with is not an administrator of $repo." >&2
        exit 1
    fi
    if ! gh api "repos/$repo/commits/$default_branch" --jq '.sha' >/dev/null 2>&1; then
        has_commit=0
        echo "The default branch '$default_branch' has no commit yet: the ruleset is skipped."
        echo "Push the first commit, then run this script again to create it."
    fi
    echo "Default branch: $default_branch"
fi

echo "1. Merge settings"
apply api --method PATCH "repos/$repo" \
    -F allow_squash_merge=true \
    -F allow_merge_commit=false \
    -F allow_rebase_merge=false \
    -f squash_merge_commit_title=PR_TITLE \
    -f squash_merge_commit_message=BLANK \
    -F delete_branch_on_merge=true \
    -F allow_auto_merge=true \
    -F allow_update_branch=true

echo "2. Private vulnerability reporting"
apply api --method PUT "repos/$repo/private-vulnerability-reporting"

echo "3. Dependabot alerts"
apply api --method PUT "repos/$repo/vulnerability-alerts"

echo "4. Workflow token permissions"
apply api --method PUT "repos/$repo/actions/permissions/workflow" \
    -f default_workflow_permissions=read \
    -F can_approve_pull_request_reviews=true

echo "5. Approval of outside contributors' workflow runs"
apply api --method PUT "repos/$repo/actions/permissions/fork-pr-contributor-approval" \
    -f approval_policy=all_external_contributors

echo "6. Ruleset \"$ruleset_name\""
if [ "$has_commit" -eq 0 ]; then
    echo "  skipped: the default branch has no commit yet"
    echo
    if [ "$dry_run" -eq 1 ]; then
        echo "Dry run finished: nothing was changed."
    else
        echo "Settings applied. Push the first commit, then run this script again."
    fi
    exit 0
fi
ruleset_id=""
if [ "$logged_in" -eq 1 ]; then
    matching_ids=$(gh api "repos/$repo/rulesets?includes_parents=false" --paginate \
        --jq ".[] | select(.name == \"$ruleset_name\") | .id")
    ruleset_id=$(printf '%s\n' "$matching_ids" | head -n 1)
fi
if [ -n "$ruleset_id" ]; then
    echo "  replacing ruleset $ruleset_id"
    printf '  + gh api --method PUT repos/%s/rulesets/%s --input - < %s\n' "$repo" "$ruleset_id" "$ruleset_file"
    if [ "$dry_run" -eq 0 ]; then
        gh api --method PUT "repos/$repo/rulesets/$ruleset_id" --input - < "$ruleset_file" >/dev/null
    fi
else
    if [ "$logged_in" -eq 1 ]; then
        echo "  creating the ruleset"
    else
        echo "  creating the ruleset (or replacing it, if one with this name exists)"
    fi
    printf '  + gh api --method POST repos/%s/rulesets --input - < %s\n' "$repo" "$ruleset_file"
    if [ "$dry_run" -eq 0 ]; then
        gh api --method POST "repos/$repo/rulesets" --input - < "$ruleset_file" >/dev/null
    fi
fi

echo
if [ "$dry_run" -eq 1 ]; then
    echo "Dry run finished: nothing was changed."
else
    echo "Done. Settings: https://github.com/$repo/settings"
fi
