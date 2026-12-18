#!/usr/bin/env bash
# Checks, builds and runs the desktop app (apps/desktop), in GPUI, on macOS
# and Linux. `mise run check` calls `check`, and so does CI's desktop job on
# each of them; on Windows the task runs scripts/desktop.ps1 instead.
#
#   scripts/desktop.sh check          check formatting, run clippy with
#                                          warnings denied, run the tests,
#                                          verify the macOS app icon on Darwin,
#                                          and check that the patched GPUI
#                                          backend is used
#   scripts/desktop.sh release        build the desktop app in release
#   scripts/desktop.sh app            build Ritornel.app, with the release
#                                          ritornel-server inside it, as
#                                          `mise run build` does, in
#                                          apps/desktop/target/release/bundle;
#                                          on Linux a folder, `ritornel`
#                                          there, of the app, that server
#                                          and the icon. Prints the bundle path
#                                          on stdout, or nothing when skipped.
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
            echo "$needs: skipped." >&2
            exit 0
        fi
        ;;
    *)
        needs="This script runs on macOS and Linux; on Windows, scripts/desktop.ps1 does what it does"
        [[ -z ${CI:-} ]] || { echo "$needs, and CI must not skip it." >&2; exit 1; }
        echo "$needs: skipped." >&2
        exit 0
        ;;
esac

# Cargo, in the app's own workspace.
gpui() {
    cargo "$1" --manifest-path "$app/Cargo.toml" "${@:2}"
}

build_server() {
    python3 "$root/scripts/build-bin.py" apps/server/Cargo.toml ritornel-server "$@"
}

build_desktop() {
    python3 "$root/scripts/build-bin.py" apps/desktop/Cargo.toml ritornel-gpui "$@"
}

# On macOS, precompile GPUI's Metal shaders when the Metal toolchain is
# installed so release bundles skip runtime shader compilation at launch.
build_desktop_release() {
    if [[ $system == Darwin ]]; then
        local sdk=${SDKROOT:-macosx}
        if xcrun -sdk "$sdk" metal --version >/dev/null 2>&1 \
            && xcrun -sdk "$sdk" metallib --version >/dev/null 2>&1; then
            echo "Building desktop with precompiled Metal shaders." >&2
            build_desktop --release --no-default-features "$@"
            return
        fi
        echo "Metal toolchain unavailable; building desktop with runtime-shaders." >&2
    fi
    build_desktop --release "$@"
}

# On Linux the desktop tests can run a headless server without ALSA dev files.
build_test_server() {
    if [[ $system == Linux ]] && ! pkg-config --exists alsa 2>/dev/null; then
        build_server --no-default-features --features musicbrainz,portable-sync,extra-image-formats
    else
        build_server
    fi
}

build_run() {
    local arg dev_tools=${RITORNEL_TEST_DISPLAY:-}
    for arg in "$@"; do
        [[ $arg != --script ]] || dev_tools=1
    done
    if [[ -n $dev_tools ]]; then
        build_desktop_release --features dev-tools
    else
        build_desktop_release
    fi
}

# Starts a silent server and waits until it can be found. Only `run` needs invent.
serve() {
    data=${data:-$app/.invented/data}
    server=$(build_server --release "$@")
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
        python3 "$root/scripts/tests/macos-icon.py"
        if [[ $system == Darwin ]]; then
            python3 "$root/scripts/macos-icon.py" check
        fi
        gpui fmt --all -- --check
        gpui clippy --locked --workspace --all-targets -- -D warnings
        gpui clippy --locked --package ritornel-desktop-gpui --features dev-tools --all-targets -- -D warnings
        gpui clippy --locked --package ritornel-ui-gallery --features capture --all-targets -- -D warnings
        RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" gpui doc --locked --workspace --no-deps --document-private-items
        desktop=$(build_desktop)
        test_server=$(build_test_server)
        python3 "$root/scripts/check-shipped-server.py" "$test_server" --desktop "$desktop"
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
        desktop=$(build_desktop_release)
        python3 "$root/scripts/check-shipped-server.py" --desktop "$desktop"
        ;;
    run)
        hide
        desktop=$(build_run "${@:2}")
        serve --features invent
        "$desktop" --data-dir "$data" "${@:2}"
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
        desktop=$(build_run "${@:2}")
        serve
        if [[ ! -f $data/.scanned ]]; then
            ctl=$(python3 "$root/scripts/build-bin.py" apps/ritornelctl/Cargo.toml ritornelctl --release)
            "$ctl" library create --data-dir "$data" >/dev/null
            "$ctl" scan "$app/.tones/root" --data-dir "$data" >/dev/null
            touch "$data/.scanned"
        fi
        "$desktop" --data-dir "$data" "${@:2}"
        ;;
    app)
        # The app and the server it starts, side by side in one bundle, as
        # the launcher looks for them (`ritornel_client::launch`).
        # A build cache can reclaim the server target while Cargo builds the desktop.
        saved=$(mktemp -d)
        trap 'rm -rf "$saved"' EXIT
        server=$(build_server --release)
        cp "$server" "$saved/ritornel-server"
        desktop=$(build_desktop_release)
        bundles=$app/target/release/bundle
        mkdir -p "$bundles"
        stage=$(mktemp -d "$bundles/.ritornel.XXXXXX")
        trap 'rm -rf "$saved" "$stage"' EXIT
        if [[ $system == Linux ]]; then
            bundle=$stage/ritornel
            mkdir -p "$bundle"
            cp "$app/bundle/icon.png" "$bundle/icon.png"
            cp "$app/fonts/OFL.txt" "$bundle/InterTight-OFL.txt"
            payload=$bundle
        else
            bundle=$stage/Ritornel.app
            version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$app/Cargo.toml" | head -1)
            mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
            sed "s/VERSION/$version/" "$app/bundle/Info.plist" >"$bundle/Contents/Info.plist"
            python3 "$root/scripts/macos-icon.py" bundle --bundle "$bundle"
            cp "$app/fonts/OFL.txt" "$bundle/Contents/Resources/InterTight-OFL.txt"
            payload=$bundle/Contents/MacOS
        fi
        cp "$desktop" "$payload/ritornel-desktop"
        mv "$saved/ritornel-server" "$payload/ritornel-server"
        if [[ $system == Darwin ]]; then
            codesign --force --sign - "$payload/ritornel-server"
            codesign --force --sign - "$bundle"
        fi
        python3 "$root/scripts/check-shipped-server.py" "$payload/ritornel-server" \
            --desktop "$payload/ritornel-desktop" >&2
        dest=$bundles/${bundle##*/}
        rm -rf "$dest"
        mv "$bundle" "$dest"
        printf '%s\n' "$dest"
        ;;
    *)
        echo "usage: $0 check | release | app | run [args] | tones [args]" >&2
        exit 2
        ;;
esac
