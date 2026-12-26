#!/usr/bin/env bash
# Checks, builds and runs the desktop app (apps/desktop), in GPUI, on macOS
# and Linux. `mise run check` calls `check`, and so does CI's desktop job on
# each of them; on Windows the task runs scripts/desktop.ps1 instead.
#
#   scripts/desktop.sh check          check formatting, run clippy with
#                                          warnings denied, run the tests,
#                                          verify the macOS app icon,
#                                          and check that the patched GPUI
#                                          backend is used
#   scripts/desktop.sh release        build the desktop app in release
#   scripts/desktop.sh app            build Ritornel.app, with the release
#                                          ritornel-server inside it, as
#                                          `mise run build` does, in
#                                          apps/desktop/target/release/bundle;
#                                          on Linux a folder, `ritornel`
#                                          there, of the app, that server
#                                          and the icons. Prints the bundle path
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
#   scripts/desktop.sh sandbox --dir <dir> [--name <label>] [--port <port>]
#                      [--music <folder>] [--reset] [--no-lookups]
#                      [--discogs-token <file>] [--config <toml>]
#                                          run it, marked in amber, on a
#                                          silent server with a data and a home
#                                          directory of its own in <dir>, which
#                                          is kept for the next run. --music
#                                          scans a folder into a new library and
#                                          only reads it; without it the app
#                                          opens as on a first run. --reset
#                                          empties <dir> first. Prints the
#                                          server's address and ID and its data
#                                          directory
#
# With RITORNEL_OFFSCREEN=1, `run`, `tones` and `sandbox` open their windows on a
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
        build_server --no-default-features --features artist-pictures,musicbrainz,discogs,itunes,portable-sync,extra-image-formats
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

# Starts the server this command runs, and waits until it can be found.
start() {
    # The server stops when its standard input closes: when this script ends.
    exec 3< <(while kill -0 $$ 2>/dev/null; do sleep 1; done)
    log=$(mktemp)
    "$@" <&3 >>"$log" 2> >(tee -a "$log" >&2) &
    served=$!
    trap 'kill $served 2>/dev/null; rm -f "$log"' EXIT
    wait_for_server "$served" "$log" 100
}

# Starts a silent server on a demo library. Only `run` needs invent.
serve() {
    data=${data:-$app/.invented/data}
    server=$(build_server --release "$@")
    if [[ $data == "$app/.invented/data" && ! -f $data/.invented ]]; then
        mkdir -p "$data" "$app/.invented/root"
        "$server" invent --data-dir "$data" --root "$app/.invented/root" --albums 8600 --showcase
        touch "$data/.invented"
    fi
    start "$server" serve --owned --data-dir "$data" --no-media-session --no-lookups \
        --listen 127.0.0.1:0 --output null --log-level warn ${RITORNEL_GPUI_SERVE_ARGS:-}
}

die() {
    echo "$1" >&2
    exit 1
}

port_free() {
    # Asked here because macOS lets one address of a port that is taken on all
    # of them be taken again.
    ! (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null || die "Port $1 is taken: choose another with --port."
}

# A server probes the speakers its config.toml names even on loopback, and no
# flag turns that off. A file that cannot be read is refused too.
names_no_speakers() {
    python3 -c 'import sys, tomllib
if tomllib.load(open(sys.argv[1], "rb")).get("external_players"):
    sys.exit("It names external_players, which a sandbox must not reach: remove them.")' "$1" \
        || die "A sandbox cannot use $1."
}

sandbox() {
    local dir='' label=Sandbox port=4791 music='' token='' config='' reset='' no_lookups=''
    local path name desktop server ctl clean
    while (($#)); do
        case $1 in
            --reset) reset=1 && shift && continue ;;
            --no-lookups) no_lookups=1 && shift && continue ;;
            --dir | --name | --port | --music | --discogs-token | --config) ;;
            *) die "unknown argument $1" ;;
        esac
        [[ ${2:-} == *[![:space:]]* ]] || die "$1 needs a value"
        case $1 in
            --dir) dir=$2 ;;
            --name) label=$2 ;;
            --port) port=$2 ;;
            --music) music=$(cd -- "$2" && pwd -P) ;;
            --discogs-token) token=$2 ;;
            --config) config=$2 ;;
        esac
        shift 2
    done
    [[ -n $dir ]] || die "sandbox needs --dir"
    [[ $port =~ ^[1-9][0-9]{0,4}$ ]] && ((port <= 65535)) || die "--port needs a port number, up to 65535"
    for path in "$token" "$config"; do
        [[ -z $path || -f $path ]] || die "no file at $path"
    done
    # The files themselves, since --reset may delete a link to one.
    [[ -z $token ]] || token=$(realpath -- "$token")
    [[ -z $config ]] || config=$(realpath -- "$config")
    [[ -z $config ]] || names_no_speakers "$config"
    hide

    # Only a new folder, an empty one or an earlier sandbox is ever written to.
    mkdir -p -- "$dir"
    dir=$(cd -- "$dir" && pwd -P)
    if [[ -L $dir/.ritornel-sandbox || ! -f $dir/.ritornel-sandbox ]]; then
        [[ -z $(ls -A -- "$dir") ]] || die "$dir is not empty and is not a sandbox: nothing was changed."
        touch "$dir/.ritornel-sandbox"
    fi
    data=$dir/data
    [[ ! -L $data && ! -L $dir/home && ! -L $dir/bin && ! -L $dir/backups ]] \
        || die "$dir holds a link out of the sandbox."
    # The server holds this lock for as long as it runs.
    if [[ -e $data/server.lock ]] && ! python3 -c 'import fcntl, sys
fcntl.flock(open(sys.argv[1]), fcntl.LOCK_SH | fcntl.LOCK_NB)' "$data/server.lock" 2>/dev/null; then
        die "A server is running on $data: quit it first."
    fi
    port_free "$port"
    if [[ -n $reset ]]; then
        for path in "$music" "${token:+$(dirname -- "$token")}" "${config:+$(dirname -- "$config")}"; do
            [[ -z $path || $(cd -- "$path" && pwd -P)/ != "$dir"/* ]] \
                || die "--reset would delete $path: keep it outside $dir."
        done
        # A copy of a read-only folder cannot be removed until it is writable.
        chmod -R -- u+rwX "$dir"
        find "$dir" -mindepth 1 -maxdepth 1 ! -name .ritornel-sandbox -exec rm -rf -- {} +
    fi

    # The app is copied to a folder with no server beside it, so that it never
    # starts one of its own. Replaced, not written over: macOS kills a signed
    # program that is changed in place.
    desktop=$(build_desktop_release --features dev-tools)
    rm -rf -- "$dir/bin"
    mkdir -p -- "$dir/bin" "$dir/home" "$dir/backups"
    mkdir -p -m 700 -- "$data"
    cp "$desktop" "$dir/bin/ritornel-desktop"
    ctl=$(python3 "$root/scripts/build-bin.py" apps/ritornelctl/Cargo.toml ritornelctl --release)
    server=$(build_server --release)
    [[ -z $config ]] || install -m 600 "$config" "$data/config.toml"
    [[ -z $token ]] || install -m 600 "$token" "$data/discogs.token"
    # Also one kept from an earlier run, or changed since it was asked about.
    [[ ! -e $data/config.toml ]] || names_no_speakers "$data/config.toml"

    # Nothing of the caller's environment but this reaches the programs. The app
    # also gets what a window on Linux needs, and what a developer set for it.
    clean=(env -i "PATH=$PATH" "TMPDIR=${TMPDIR:-/tmp}" "LANG=${LANG:-en_US.UTF-8}" "HOME=$dir/home")
    # The builds may have taken minutes.
    port_free "$port"
    # A backup folder that config.toml names may be a real one.
    start "${clean[@]}" "$server" serve --owned --data-dir "$data" --listen "127.0.0.1:$port" \
        --output null --no-volumes --no-media-session --no-watch --backup-dir "$dir/backups" \
        --name "$label" --log-level warn ${no_lookups:+--no-lookups}
    echo "url=http://127.0.0.1:$port"
    # As its descriptor writes it: the ready line has it as a UUID.
    echo "serverId=server_$(sed -n 's/^ready .*server_id=//p' "$log" | tr -d -)"
    echo "dataDir=$data"
    if [[ -n $music ]]; then
        if "${clean[@]}" "$ctl" library stats --data-dir "$data" >/dev/null 2>&1; then
            echo "The sandbox has a library already, so --music is not scanned: --reset starts again." >&2
        else
            "${clean[@]}" "$ctl" library create --data-dir "$data" >&2
            "${clean[@]}" "$ctl" scan "$music" --no-wait --data-dir "$data" >&2
        fi
    fi
    for name in DISPLAY WAYLAND_DISPLAY XAUTHORITY XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS \
        RITORNEL_OFFSCREEN RITORNEL_TEST_DISPLAY RITORNEL_GPUI_ACCENT RITORNEL_GPUI_APPEARANCE; do
        [[ -z ${!name:-} ]] || clean+=("$name=${!name}")
    done
    "${clean[@]}" "$dir/bin/ritornel-desktop" --data-dir "$data" --sandbox "$label"
}

case "${1:-}" in
    check)
        bash "$root/scripts/tests/wait-for-server.sh"
        bash "$root/scripts/tests/hidden-display.sh"
        bash "$root/scripts/tests/install.sh"
        python3 "$root/scripts/tests/macos-icon.py"
        python3 "$root/scripts/macos-icon.py" check
        gpui fmt --all -- --check
        gpui clippy --locked --workspace --all-targets -- -D warnings
        gpui clippy --locked --package ritornel-desktop-gpui --features dev-tools --all-targets -- -D warnings
        gpui clippy --locked --package ritornel-ui-gallery --features capture --all-targets -- -D warnings
        RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" gpui doc --locked --workspace --no-deps --document-private-items
        desktop=$(build_desktop)
        test_server=$(build_test_server)
        python3 "$root/scripts/check-shipped-server.py" "$test_server" --desktop "$desktop"
        RITORNEL_TEST_SERVER_BIN="$test_server" cargo nextest run --locked --workspace --manifest-path "$app/Cargo.toml" --config-file "$root/.config/nextest.toml" --profile "${NEXTEST_PROFILE:-ci}"
        cargo nextest run --locked --package ritornel-desktop-gpui --features dev-tools --manifest-path "$app/Cargo.toml" --config-file "$root/.config/nextest.toml" --profile "${NEXTEST_PROFILE:-ci}" -E 'test(parse_args_gates_script) | test(sandbox) | test(scripted_search)'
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
    sandbox)
        sandbox "${@:2}"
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
            cp -R "$app/bundle/hicolor" "$bundle/hicolor"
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
        echo "usage: $0 check | release | app | run [args] | tones [args] | sandbox --dir <dir> [options]" >&2
        exit 2
        ;;
esac
