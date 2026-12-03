lint:
    cargo clippy --all-features --all-targets -- -D warnings

lint-fix:
    cargo clippy --all-features --all-targets --fix

install:
    cargo install --path . --locked

test:
    cargo nextest run

# Prepare and commit a release from origin/main: just release <user_name> (requires toml-cli, curl, jq).
[positional-arguments]
release user_name:
    #!/usr/bin/env bash
    set -euo pipefail

    user_name="$1"
    git check-ref-format --branch "$user_name/release" > /dev/null
    if [[ -n "$(git status --porcelain)" ]]; then
        echo "error: working tree must be clean before preparing a release" >&2
        exit 1
    fi

    latest_version() {
        curl --fail --silent --show-error \
            --user-agent 'zoo-cli-release (https://zoo.dev)' \
            "https://crates.io/api/v1/crates/$1" \
            | jq --exit-status --raw-output '.crate.max_stable_version | select(type == "string" and length > 0)'
    }
    kcl_lib_version=$(latest_version kcl-lib)
    modeling_cmds_version=$(latest_version kittycad-modeling-cmds)

    current_version=$(git show origin/main:Cargo.toml | toml get --raw /dev/stdin package.version)
    IFS=. read -r major minor patch <<< "$current_version"
    new_version="$major.$minor.$((patch + 1))"
    git switch -c "$user_name/release-$new_version" origin/main

    set_toml() {
        local new_cargo_toml
        new_cargo_toml=$(toml set Cargo.toml "$1" "$2")
        printf '%s\n' "$new_cargo_toml" > Cargo.toml
    }
    set_toml package.version "$new_version"
    set_toml dependencies.kcl-error "=$kcl_lib_version"
    set_toml dependencies.kcl-lib.version "=$kcl_lib_version"
    set_toml dependencies.kcl-test-server "=$kcl_lib_version"
    set_toml dependencies.kittycad-modeling-cmds.version "$modeling_cmds_version"

    cargo check
    git add -- Cargo.toml Cargo.lock
    git commit -m "Release ${new_version} and bump kcl to ${kcl_lib_version} and kittycad-modeling-cmds to ${modeling_cmds_version}"
    printf '%s\n' "After merging this branch, pull main, check out the merge commit, and run 'make tag'"
