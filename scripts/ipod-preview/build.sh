#!/bin/bash
# Build a separate, locally signed Mac app. Never replace an installed copy.
set -euo pipefail
cd "$(dirname "$0")/../.."
dest=${1:-"$PWD/apps/desktop/target/release/bundle/Ritornel iPod Preview.app"}
[[ ! -e $dest && $dest == *.app ]] || { echo "Choose a new .app path" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
bundle="$work/Ritornel iPod Preview.app"
bin="$bundle/Contents/MacOS"
res="$bundle/Contents/Resources"
mkdir -p "$bin" "$res" "$work/covers"
build() {
    python3 scripts/build-bin.py "$@" --release
}

features=(--features dev-tools)
if xcrun -sdk macosx metal --version >/dev/null 2>&1 &&
    xcrun -sdk macosx metallib --version >/dev/null 2>&1; then
    features+=(--no-default-features)
fi
desktop=$(build apps/desktop/Cargo.toml ritornel-gpui "${features[@]}")
server=$(build apps/server/Cargo.toml ritornel-server --no-default-features \
    --features portable-sync,invent,audio-output)
ctl=$(build apps/ritornelctl/Cargo.toml ritornelctl)
cp "$desktop" "$bin/ritornel-desktop"
cp "$server" "$bin/ritornel-server"
cp "$ctl" "$bin/ritornelctl"
cp scripts/ipod-preview/launch "$bin/preview"
cp scripts/wait-for-server.sh "$res"
cp apps/desktop/fonts/OFL.txt "$res/InterTight-OFL.txt"
version=$(python3 -c 'import tomllib; print(tomllib.load(open("apps/desktop/Cargo.toml", "rb"))["package"]["version"])')
sed -e "s/VERSION/$version/g" -e 's/dev.ritornel.desktop/dev.ritornel.ipod-preview/' \
    -e 's/>Ritornel</>Ritornel iPod Preview</g' -e 's/>ritornel-desktop</>preview</' \
    apps/desktop/bundle/Info.plist > "$bundle/Contents/Info.plist"
python3 scripts/macos-icon.py bundle --bundle "$bundle"

# Use the built-in cover generator and playable test tones, as in desktop.sh tones.
"$server" invent --data-dir "$work/data" --root "$work/covers" --albums 12 \
    --cover-min 600 --cover-max 600 >&2
album=0
for name in "Glass House" "Winter Signal" "Shorelines" "Night Garden"; do
    album=$((album+1))
    songs="$res/Samples/$name"
    mkdir -p "$songs"
    cover=$(find "$work/covers" -name cover.jpg | LC_ALL=C sort | sed -n "${album}p")
    cp "$cover" "$songs/cover.jpg"
    for track in 1 2 3; do
        hz=$((130 + 55 * album + 15 * track))
        ffmpeg -v error -f lavfi -i "sine=frequency=$hz:duration=12:sample_rate=44100" \
            -af "volume=0.3,afade=t=in:d=0.4,afade=t=out:st=11:d=1" \
            -metadata artist="Signal Study" -metadata album_artist="Signal Study" \
            -metadata album="$name" -metadata title="$hz Hz" -metadata track="$track" \
            -metadata date="$((2019+album))" "$songs/0$track $hz Hz.flac"
    done
done
for file in "$bin"/ritornel*; do codesign --force --sign - "$file"; done
codesign --force --sign - "$bundle"
codesign --verify --deep --strict "$bundle"
mkdir -p "$(dirname "$dest")"
mv "$bundle" "$dest"
echo "$dest"
