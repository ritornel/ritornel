#!/usr/bin/env bash
# Checks, builds and runs the desktop app (apps/desktop), in GPUI, on macOS
# and Linux. `mise run check` calls `check`, and so does CI's desktop job on
# each of them; on Windows the task runs scripts/desktop.ps1 instead.
#
#   scripts/desktop.sh check          check formatting, run clippy with
#                                          warnings denied, run the tests and
#                                          check that the patched GPUI
#                                          backend is used
#   scripts/desktop.sh release        build the desktop app in release
#   scripts/desktop.sh app            build Ritornel.app, with the release
#                                          ritornel-server inside it, as
#                                          `mise run build` does, in
#                                          apps/desktop/target/release/bundle;
#                                          on Linux a folder, `ritornel`
#                                          there, of the app, that server
#                                          and the icon
#   scripts/desktop.sh run [args]     run it against an invented library
#                                          of 8,600 albums, never a real one:
#                                          made once in apps/desktop/
#                                          .invented, served silently on a
#                                          port of its own, stopped on quit
#                                          (RITORNEL_GPUI_SERVE_ARGS adds to the
#                                          server's arguments: `--invent-churn 5`
#                                          writes to the library five times a
#                                          second)
#   scripts/desktop.sh tones [args]   run it against a library that plays:
#                                          one invented album of four tones a
#                                          minute and a half long, made once
#                                          with the pinned ffmpeg in
#                                          apps/desktop/.tones, played
#                                          into nothing
#
# With RITORNEL_OFFSCREEN=1, `run` and `tones` open their windows on a
# display no one sees, out of the Dock and never taking the keyboard, so
# that someone can go on using the Mac meanwhile. If RITORNEL_TEST_DISPLAY
# is set it is used as given; otherwise `hidden-display ensure` is called
# when available (and left running for other runs to share). A run that
# cannot be hidden does not start, so on Linux, which has no such display
# yet, nothing starts with it.
#
# It is a Cargo workspace of its own, so that GPUI reaches neither the main
# workspace's build nor its lock file. On Windows scripts/desktop.ps1 does
# what this does. On Linux it needs the
# development files of the libraries GPUI links, and without them it says
# which are missing and skips, so the hub's build never needs them; in CI
# (`CI` set) it fails instead, so a job cannot pass by skipping.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
app=$root/apps/desktop
system=$(uname -s)
source "$root/scripts/wait-for-server.sh"
source "$root/scripts/hidden-display.sh"

case $system in
    Darwin) ;;
    Linux)
        # By their pkg-config names: Arch's fontconfig, libxcb, libxkbcommon
        # and libxkbcommon-x11; Debian's and Ubuntu's libfontconfig-dev,
        # libxcb1-dev, libxkbcommon-dev and libxkbcommon-x11-dev.
        missing=()
        for library in fontconfig xcb xkbcommon xkbcommon-x11; do
            pkg-config --exists "$library" 2>/dev/null || missing+=("$library")
        done
        if ((${#missing[@]})); then
            needs="The GPUI desktop app needs the development files of ${missing[*]} (by pkg-config)"
            [[ -z ${CI:-} ]] || { echo "$needs, and CI must not skip it." >&2; exit 1; }
            echo "$needs: skipped."
            exit 0
        fi
        ;;
    *)
        needs="This script runs on macOS and Linux; on Windows, scripts/desktop.ps1 does what it does"
        [[ -z ${CI:-} ]] || { echo "$needs, and CI must not skip it." >&2; exit 1; }
        echo "$needs: skipped."
        exit 0
        ;;
esac

# Cargo, in the app's own workspace.
gpui() {
    cargo "$1" --manifest-path "$app/Cargo.toml" "${@:2}"
}

# Builds the debug `ritornel-server` binary for desktop real-server tests and
# prints its path. Uses default features (matching `mise run test` and `app`),
# falling back to headless features on Linux only when ALSA dev files are absent.
build_test_server() {
    local out bin
    local feature_args=()
    if [[ $system == Linux ]] && ! pkg-config --exists alsa 2>/dev/null; then
        feature_args=(--no-default-features --features musicbrainz,portable-sync,extra-image-formats)
    fi
    out=$(
        cd "$root" && cargo build --locked --package ritornel-server --bin ritornel-server \
            ${feature_args[@]+"${feature_args[@]}"} \
            --message-format=json-render-diagnostics
    ) || return 1
    bin=$(
        printf '%s\n' "$out" \
            | grep '"reason":"compiler-artifact"' \
            | grep '"name":"ritornel-server"' \
            | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' \
            | tail -1
    )
    if [[ -z $bin || ! -f $bin ]]; then
        echo "Could not locate built ritornel-server binary for desktop tests." >&2
        exit 1
    fi
    printf '%s\n' "$bin"
}

# Builds the release desktop app, enabling `dev-tools` only when `--script` is passed.
build_run() {
    local features=()
    local arg
    for arg in "$@"; do
        if [[ $arg == --script ]]; then
            features=(--features dev-tools)
            break
        fi
    done
    gpui build --locked --release --quiet ${features[@]+"${features[@]}"}
}

# serve: starts a silent server on the invented library, stopped when this
# script ends, and waits until it can be found. The server is built with
# `invent`, which no shipped build has, for the invented library and
# `--invent-churn`.
serve() {
    data=${data:-$app/.invented/data}
    (cd "$root" && cargo build --locked --release --quiet -p ritornel-server --features invent)
    server=$root/target/release/ritornel-server
    if [[ $data == "$app/.invented/data" && ! -f $data/.invented ]]; then
        mkdir -p "$data" "$app/.invented/root"
        "$server" invent --data-dir "$data" --root "$app/.invented/root" --albums 8600 --showcase
        touch "$data/.invented"
    fi
    # The server stops when its standard input closes: when this script ends.
    exec 3< <(while kill -0 $$ 2>/dev/null; do sleep 1; done)
    log=$(mktemp)
    "$server" serve --owned --data-dir "$data" --no-media-session \
        --listen 127.0.0.1:0 --output null --log-level warn ${RITORNEL_GPUI_SERVE_ARGS:-} <&3 >>"$log" 2> >(tee -a "$log" >&2) &
    served=$!
    trap 'kill $served 2>/dev/null; rm -f "$log"' EXIT
    wait_for_server "$served" "$log" 100
}

case "${1:-}" in
    check)
        bash "$root/scripts/tests/wait-for-server.sh"
        bash "$root/scripts/tests/hidden-display.sh"
        bash "$root/scripts/tests/install.sh"
        gpui fmt --all -- --check
        gpui clippy --locked --workspace --all-targets -- -D warnings
        gpui clippy --locked --package ritornel-desktop-gpui --features dev-tools --all-targets -- -D warnings
        RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" gpui doc --locked --workspace --no-deps --document-private-items
        test_server=$(build_test_server)
        RITORNEL_TEST_SERVER_BIN="$test_server" cargo nextest run --locked --workspace --manifest-path "$app/Cargo.toml" --config-file "$root/.config/nextest.toml" --profile "${NEXTEST_PROFILE:-ci}"
        cargo nextest run --locked --package ritornel-desktop-gpui --features dev-tools --manifest-path "$app/Cargo.toml" --config-file "$root/.config/nextest.toml" --profile "${NEXTEST_PROFILE:-ci}" -E 'test(parse_args_gates_script)'
        # GPUI's Linux backend comes from Ritornel's patched copy. A
        # [patch] that no longer matches the pins is only a warning: Cargo
        # takes the published crate and records the patch as unused. So the
        # check is what Cargo resolves for Linux, on any system.
        if ! gpui tree --locked --target x86_64-unknown-linux-gnu --edges normal \
            --invert gpui-pre-linux --depth 0 2>/dev/null | grep -q 'github.com/ritornel/gpui'; then
            echo "The desktop app no longer takes gpui-pre-linux from ritornel/gpui: move its [patch] with the GPUI pins." >&2
            exit 1
        fi
        ;;
    release)
        gpui build --locked --release
        ;;
    run)
        hide
        build_run "${@:2}"
        serve
        "$app/target/release/ritornel-gpui" --data-dir "$data" "${@:2}"
        ;;
    tones)
        hide
        # The invented library has no audio, so nothing on it plays.
        data=$app/.tones/data
        folder="$app/.tones/root/The Test Tones/Long Tones"
        if [[ ! -d $folder ]]; then
            mkdir -p "$folder"
            for track in 1 2 3 4; do
                hz=$((110 * (track + 1)))
                (cd "$root" && mise exec -- ffmpeg -loglevel error -y \
                    -f lavfi -i "sine=frequency=$hz:duration=90" \
                    -metadata artist="The Test Tones" -metadata album_artist="The Test Tones" \
                    -metadata album="Long Tones" -metadata title="Tone of $hz" \
                    -metadata track=$track -metadata date=2020 \
                    "$folder/0$track Tone of $hz.flac")
            done
        fi
        build_run "${@:2}"
        serve
        if [[ ! -f $data/.scanned ]]; then
            (cd "$root" && cargo build --locked --release --quiet -p ritornelctl)
            "$root/target/release/ritornelctl" library create --data-dir "$data" >/dev/null
            "$root/target/release/ritornelctl" scan "$app/.tones/root" --data-dir "$data" >/dev/null
            touch "$data/.scanned"
        fi
        "$app/target/release/ritornel-gpui" --data-dir "$data" "${@:2}"
        ;;
    app)
        # The app and the server it starts, side by side in one bundle, as
        # the launcher looks for them (`ritornel_client::launch`).
        (cd "$root" && cargo build --locked --release --quiet -p ritornel-server)
        gpui build --locked --release
        if [[ $system == Linux ]]; then
            # A folder to put anywhere, the app and its server side by side.
            folder=$app/target/release/bundle/ritornel
            rm -rf "$folder"
            mkdir -p "$folder"
            cp "$app/target/release/ritornel-gpui" "$folder/ritornel-desktop"
            cp "$root/target/release/ritornel-server" "$folder/ritornel-server"
            cp "$app/bundle/icon.png" "$folder/icon.png"
            echo "built $folder"
            exit 0
        fi
        bundle=$app/target/release/bundle/Ritornel.app
        version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$app/Cargo.toml" | head -1)
        rm -rf "$bundle"
        mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
        sed "s/VERSION/$version/" "$app/bundle/Info.plist" >"$bundle/Contents/Info.plist"
        cp "$app/bundle/icon.icns" "$bundle/Contents/Resources/icon.icns"
        cp "$app/target/release/ritornel-gpui" "$bundle/Contents/MacOS/ritornel-desktop"
        cp "$root/target/release/ritornel-server" "$bundle/Contents/MacOS/ritornel-server"
        codesign --force --sign - "$bundle/Contents/MacOS/ritornel-server"
        codesign --force --sign - "$bundle"
        echo "built $bundle"
        ;;
    *)
        echo "usage: $0 check | release | app | run [args] | tones [args]" >&2
        exit 2
        ;;
esac
