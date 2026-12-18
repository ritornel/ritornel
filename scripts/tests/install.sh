#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# shellcheck source=../install.sh
source "$script_dir/../install.sh"

system=$(uname -s)
name=Ritornel.app
[[ $system == Darwin ]] || name=ritornel

make_bundle() {
    mkdir -p "$1"
    printf '%s\n' "$2" >"$1/version"
}

built_v1=$tmp/built-v1/$name
built_v2=$tmp/built-v2/$name
make_bundle "$built_v1" v1
printf 'stale\n' >"$built_v1/stale"
make_bundle "$built_v2" v2

# 1. Pre-existing .new and .old siblings survive an install, with no temp folders left behind.
(
    app_dir=$tmp/siblings
    mkdir -p "$app_dir/$name.new" "$app_dir/$name.old"
    printf 'keep-new\n' >"$app_dir/$name.new/sentinel"
    printf 'keep-old\n' >"$app_dir/$name.old/sentinel"
    cp -R "$built_v1" "$app_dir/$name"

    install_app "$built_v2" "$name" >/dev/null

    [[ $(<"$app_dir/$name/version") == v2 ]]
    [[ ! -e "$app_dir/$name/stale" ]]
    [[ $(<"$app_dir/$name.new/sentinel") == keep-new ]]
    [[ $(<"$app_dir/$name.old/sentinel") == keep-old ]]
    [[ -z $(find "$app_dir" -maxdepth 1 -mindepth 1 -name '.*') ]]
)

# 2. A failed publish restores the previous app and leaves siblings and temp folders clean.
(
    app_dir=$tmp/fail-publish
    hit=$tmp/publish.hit
    mkdir -p "$app_dir/$name.new" "$app_dir/$name.old"
    printf 'keep-new\n' >"$app_dir/$name.new/sentinel"
    printf 'keep-old\n' >"$app_dir/$name.old/sentinel"
    cp -R "$built_v1" "$app_dir/$name"

    # shellcheck disable=SC2329 # invoked indirectly by install_app
    mv() {
        if [[ $1 == */new && $2 == "$app_dir/$name" ]]; then
            echo hit >"$hit"
            return 42
        fi
        command mv "$@"
    }

    rc=0
    install_app "$built_v2" "$name" >/dev/null 2>&1 || rc=$?
    [[ $rc -eq 42 && -f "$hit" ]]
    [[ $(<"$app_dir/$name/version") == v1 ]]
    [[ $(<"$app_dir/$name/stale") == stale ]]
    [[ $(<"$app_dir/$name.new/sentinel") == keep-new ]]
    [[ $(<"$app_dir/$name.old/sentinel") == keep-old ]]
    [[ -z $(find "$app_dir" -maxdepth 1 -mindepth 1 -name '.*') ]]
)

# A minimal installation can still ask a compatible server for its status.
(
    bin_dir=$tmp/tools
    mkdir "$bin_dir"
    printf '%s\n' '#!/bin/sh' 'test "$1" = status' >"$bin_dir/ritornelctl"
    chmod +x "$bin_dir/ritornelctl"
    PATH=$bin_dir server_running
)

# 3. Linux icon install populates hicolor, upgrades cleanly from the old
# single-file layout, keeps other apps' icons, and refreshes an existing
# icon-theme.cache.
(
    id=dev.ritornel.desktop
    src=$tmp/hicolor-src
    dst=$tmp/hicolor-dst
    cache_log=$tmp/cache.log
    fake_bin=$tmp/fake-bin
    mkdir -p "$src/scalable/apps" "$src/symbolic/apps" "$src/48x48/apps" "$src/512x512/apps" "$fake_bin"
    printf 'scalable-new\n' >"$src/scalable/apps/$id.svg"
    printf 'symbolic-new\n' >"$src/symbolic/apps/$id-symbolic.svg"
    printf 'png48-new\n' >"$src/48x48/apps/$id.png"
    printf 'png512-new\n' >"$src/512x512/apps/$id.png"

    # Seed an old single-file 512px icon, an unrelated app's icon, and an
    # existing icon-theme.cache.
    mkdir -p "$dst/512x512/apps"
    printf 'png512-old\n' >"$dst/512x512/apps/$id.png"
    printf 'other-512\n' >"$dst/512x512/apps/other.app.png"
    : >"$dst/icon-theme.cache"

    printf '#!/bin/sh\nprintf "%%s\\n" "$*" >"%s"\n' "$cache_log" >"$fake_bin/gtk-update-icon-cache"
    chmod +x "$fake_bin/gtk-update-icon-cache"

    PATH="$fake_bin:$PATH" install_linux_icons "$src" "$dst"

    [[ $(<"$dst/scalable/apps/$id.svg") == scalable-new ]]
    [[ $(<"$dst/symbolic/apps/$id-symbolic.svg") == symbolic-new ]]
    [[ $(<"$dst/48x48/apps/$id.png") == png48-new ]]
    [[ $(<"$dst/512x512/apps/$id.png") == png512-new ]]
    [[ $(<"$dst/512x512/apps/other.app.png") == other-512 ]]
    [[ $(<"$cache_log") == "--force --ignore-theme-index --quiet $dst" ]]
)
