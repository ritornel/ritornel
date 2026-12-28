# Fails if a dependency points the wrong way: contract <- domain <- {audio, store} <-
# {catalog, history, transcode, playback} <- engine <- server, and contract <- client <- each
# client program. See "Workspace and tooling" in docs/internals/server.md.
#
# A rule covers what a package is built with: its normal dependencies, direct
# and transitive, on every platform and with every feature on. Dev and build
# dependencies are checked separately where noted below.
#
# The desktop app, in GPUI, is a workspace of its own (apps/desktop), and its
# rule is asked of its own manifest. Asking builds nothing, so it needs no
# desktop library and runs on Linux and Windows as it does on a Mac.

import json
import os
import pathlib
import subprocess
import sys
import tomllib
from concurrent.futures import ThreadPoolExecutor

os.chdir(pathlib.Path(__file__).resolve().parent.parent)

failed = False


def cargo(*args: str) -> str:
    """Cargo's output. If Cargo fails, the script ends with its exit code."""
    done = subprocess.run(["cargo", *args], stdout=subprocess.PIPE, encoding="utf-8")
    if done.returncode != 0:
        sys.exit(done.returncode)
    return done.stdout


def names(listing: str) -> list[str]:
    """The package names a `--prefix none --format {p}` listing holds."""
    return [line.split()[0] for line in listing.splitlines() if line.strip()]


def tree_args(manifest: str, *args: str) -> list[str]:
    """The arguments of `cargo tree` over what a package is built with."""
    return ["tree", "--manifest-path", manifest, "--edges", "normal", "--target", "all", "--all-features", *args]


# What a rule asks Cargo: the package, its manifest, and whether only direct
# dependencies count.
Query = tuple[str, str, bool]

# Every `forbid`, in order, with its crates. `check_rules` checks them together.
rules: list[tuple[Query, tuple[str, ...]]] = []


def forbid(package: str, *crates: str, manifest: str = "Cargo.toml", direct: bool = False) -> None:
    """The package is never built with these crates."""
    rules.append(((package, manifest, direct), crates))


def built_with(query: Query) -> list[str]:
    """What a package is built with, itself left out."""
    package, manifest, direct = query
    depth = ["--depth", "1"] if direct else []
    # Quiet, or each query that waits for Cargo's package lock says so. The
    # first line is the package itself.
    return names(cargo("--quiet", *tree_args(manifest, "--package", package, "--prefix", "none", "--format", "{p}", *depth)))[1:]


def check_rules() -> None:
    """Ask Cargo once for each tree the rules need, several at a time, then check them in order."""
    global failed
    with ThreadPoolExecutor(4) as pool:
        trees = {query: pool.submit(built_with, query) for query in dict.fromkeys(query for query, _ in rules)}
        try:
            for query, crates in rules:
                package, manifest, _ = query
                # If Cargo failed here, the script ends, with the rules before this one reported.
                tree = trees[query].result()
                for crate in crates:
                    if crate in tree:
                        print(f"error: {package} must not depend on {crate}. The path, from {crate} back to {package}:", file=sys.stderr)
                        sys.stderr.flush()
                        subprocess.run(["cargo", *tree_args(manifest, "--package", package, "--invert", crate)], stdout=sys.stderr)
                        failed = True
        finally:
            # After a failure, start no more queries.
            pool.shutdown(wait=False, cancel_futures=True)


# The main workspace's crates.
packages = json.loads(cargo("metadata", "--no-deps", "--format-version", "1"))["packages"]
members = [package["name"] for package in packages]

# Hakari's generate --diff checks the helper's contents, but misses a member
# that dropped it. Keep it out of normal, build and target-specific tables.
for package in packages:
    if package["name"] == "workspace-hack":
        continue
    edges = [dep for dep in package["dependencies"] if dep["name"] == "workspace-hack"]
    if len(edges) != 1 or edges[0]["kind"] != "dev" or edges[0]["target"] is not None:
        print(
            f"error: {package['name']} needs workspace-hack.workspace = true only in [dev-dependencies]",
            file=sys.stderr,
        )
        failed = True


def only(package: str, *allowed: str, direct: bool = False) -> None:
    """Of the workspace's crates, the package is built with these and no others."""
    forbid(package, *(member for member in members if member != package and member not in allowed), direct=direct)


# Clients do not link the engine, playback, history layer, transcode layer, storage layer, audio reader, face detector, or SQLite.
forbid("ritornelctl", "ritornel-engine", "ritornel-playback", "ritornel-catalog", "ritornel-history", "ritornel-transcode", "ritornel-store", "ritornel-audio", "ritornel-crop", "rusqlite")
forbid("ritornel-client", "ritornel-engine", "ritornel-playback", "ritornel-catalog", "ritornel-history", "ritornel-transcode", "ritornel-store", "ritornel-audio", "ritornel-crop", "rusqlite")
forbid("ritornel-desktop-gpui", "ritornel-engine", "ritornel-playback", "ritornel-catalog", "ritornel-history", "ritornel-transcode", "ritornel-store", "ritornel-audio", "ritornel-crop", "rusqlite", manifest="apps/desktop/Cargo.toml")
# Neither shared controls nor their gallery may pull in application crates.
forbid("ritornel-ui-gallery", *members, "ritornel-desktop-gpui", manifest="apps/desktop/Cargo.toml")
forbid("ritornel-desktop-gpui", "ritornel-ui-gallery", manifest="apps/desktop/Cargo.toml")
forbid("ritornel-ui", "ritornel-engine", "ritornel-playback", "ritornel-catalog", "ritornel-history", "ritornel-transcode", "ritornel-store", "ritornel-audio", "ritornel-crop", "rusqlite", "ritornel-client", "ritornel-contract", "ritornel-domain", manifest="apps/desktop/Cargo.toml")

# Domain itself reaches contract. Audio must only reach contract through domain.
# Store is pure SQLite over domain and contract; history sits on store with no
# dependency on engine, catalog, async runtime, audio, or network stack.
only("ritornel-audio", "ritornel-domain", "ritornel-windows", direct=True)
forbid("ritornel-audio", "rusqlite", "tokio", "cpal", "alsa", "alsa-sys", "coreaudio", "coreaudio-rs", "coreaudio-sys", "objc2-core-audio", "souvlaki", "zbus", "windows")
only("ritornel-store", "ritornel-domain", "ritornel-contract")
forbid("ritornel-store", "tokio", "ritornel-audio", "symphonia", "cpal", "alsa", "alsa-sys", "coreaudio", "coreaudio-rs", "coreaudio-sys", "objc2-core-audio", "souvlaki", "zbus", "windows", "reqwest", "scrobl")
only("ritornel-catalog", "ritornel-store", "ritornel-domain", "ritornel-contract", "ritornel-audio", "ritornel-windows")
forbid("ritornel-catalog", "tokio", "cpal", "alsa", "alsa-sys", "coreaudio", "coreaudio-rs", "coreaudio-sys", "objc2-core-audio", "souvlaki", "zbus", "windows", "reqwest", "scrobl")
only("ritornel-history", "ritornel-store", "ritornel-domain", "ritornel-contract", "ritornel-source", "ritornel-device", "ritornel-windows")
forbid("ritornel-history", "ritornel-engine", "ritornel-audio", "tokio", "symphonia", "cpal", "alsa", "alsa-sys", "coreaudio", "coreaudio-rs", "coreaudio-sys", "objc2-core-audio", "souvlaki", "zbus", "windows", "reqwest", "scrobl")
only("ritornel-transcode", "ritornel-store", "ritornel-audio", "ritornel-domain", "ritornel-contract")
forbid("ritornel-transcode", "ritornel-engine", "ritornel-playback", "ritornel-catalog", "ritornel-history", "ritornel-device", "ritornel-device-rockbox", "ritornel-device-zune", "cpal", "alsa", "alsa-sys", "coreaudio", "coreaudio-rs", "coreaudio-sys", "objc2-core-audio", "souvlaki", "zbus", "windows", "reqwest", "scrobl")
only("ritornel-playback", "ritornel-audio", "ritornel-contract", "ritornel-domain", "ritornel-store", "ritornel-windows")
forbid("ritornel-playback", "ritornel-engine", "ritornel-catalog", "ritornel-history", "ritornel-source", "ritornel-transcode", "ritornel-device", "ritornel-device-rockbox", "ritornel-device-zune", "ritornel-sync", "hyper", "axum", "reqwest", "scrobl", "souvlaki", "zbus", "mdns-sd")
# The helper also builds in headless tests without platform audio libraries.
only("workspace-hack")
forbid("workspace-hack", "alsa", "alsa-sys", "cpal", "souvlaki")
only("ritornel-build")
only("ritornel-crop")
only("ritornel-contract")
only("ritornel-domain", "ritornel-contract")
forbid("ritornel-domain", "rusqlite")

# A plugin builds on the traits and on nothing of the core's, and the core
# builds on no plugin.
only("ritornel-source")
only("ritornel-lastfm", "ritornel-source")
forbid("ritornel-lastfm", "rusqlite")
forbid("ritornel-engine", "ritornel-lastfm", "scrobl")
only("ritornel-musicbrainz", "ritornel-source")
forbid("ritornel-musicbrainz", "rusqlite")
forbid("ritornel-engine", "ritornel-musicbrainz", "reqwest")
only("ritornel-discogs", "ritornel-source")
forbid("ritornel-discogs", "rusqlite")
forbid("ritornel-engine", "ritornel-discogs")
only("ritornel-itunes", "ritornel-source")
forbid("ritornel-itunes", "rusqlite")
forbid("ritornel-engine", "ritornel-itunes")
only("ritornel-fanarttv", "ritornel-source")
forbid("ritornel-fanarttv", "rusqlite")
forbid("ritornel-engine", "ritornel-fanarttv")
only("ritornel-theaudiodb", "ritornel-source")
forbid("ritornel-theaudiodb", "rusqlite")
forbid("ritornel-engine", "ritornel-theaudiodb")
only("ritornel-wikimedia", "ritornel-source")
forbid("ritornel-wikimedia", "rusqlite")
forbid("ritornel-engine", "ritornel-wikimedia")

# The faces are found in the server alone, so that the catalog, which the iOS player
# is built with, has no model.
forbid("ritornel-engine", "ritornel-crop")

# Nor does a client build on a source of pictures.
PICTURE_SOURCES = ("ritornel-itunes", "ritornel-fanarttv", "ritornel-theaudiodb", "ritornel-wikimedia")
forbid("ritornelctl", *PICTURE_SOURCES)
forbid("ritornel-client", *PICTURE_SOURCES)
forbid("ritornel-desktop-gpui", *PICTURE_SOURCES, manifest="apps/desktop/Cargo.toml")

# A device family builds on these traits and on nothing of the core's, and
# the core builds on no family but the folder, which it holds itself.
only("ritornel-device", "ritornel-windows")
only("ritornel-device-rockbox", "ritornel-device", "ritornel-windows")
forbid("ritornel-device-rockbox", "rusqlite")
forbid("ritornel-engine", "ritornel-device-rockbox")
only("ritornel-device-zune", "ritornel-device", "ritornel-windows")
forbid("ritornel-device-zune", "rusqlite")
forbid("ritornel-engine", "ritornel-device-zune")

# Sync registers the families, and the server reaches them through it alone.
only("ritornel-sync", "ritornel-device", "ritornel-device-rockbox", "ritornel-device-zune", "ritornel-windows")
forbid("ritornel-engine", "ritornel-sync")
forbid("ritornel-server", "ritornel-device", "ritornel-device-rockbox", "ritornel-device-zune", direct=True)

# Nor does it declare a family, or the traits, in any of its tables, even for
# tests or builds, which the trees above do not count.
server = tomllib.loads(pathlib.Path("apps/server/Cargo.toml").read_text(encoding="utf-8"))
kinds = ("dependencies", "dev-dependencies", "build-dependencies", "dev_dependencies", "build_dependencies")
tables = [server, *server.get("target", {}).values()]
for kind, deps in ((kind, table.get(kind, {})) for table in tables for kind in kinds):
    for key, spec in deps.items():
        package = spec.get("package", key) if isinstance(spec, dict) else key
        if package == "ritornel-device" or package.startswith("ritornel-device-"):
            print(f"error: apps/server/Cargo.toml declares {package} in {kind}", file=sys.stderr)
            failed = True

# What Windows asks for that takes unsafe code stands beside the core: it
# builds on no crate of the workspace, and the engine, the server and the
# tests build on it.
only("ritornel-windows")

# Nor does what reads the machine's CD drives, which takes unsafe code too. The
# ripper alone builds on it, and the server on the ripper.
only("ritornel-cdrom")
only("ritornel-rip", "ritornel-cdrom", "ritornel-domain", "ritornel-contract", "ritornel-musicbrainz", "ritornel-source")
forbid("ritornel-rip", "rusqlite")
forbid("ritornel-server", "ritornel-cdrom", direct=True)
forbid("ritornel-engine", "ritornel-rip", "ritornel-cdrom")

# Unshipped conformance and mixed-version test harness: never linked by shipped crates.
forbid("ritornel-server", "ritornel-conformance-server")
forbid("ritornel-engine", "ritornel-conformance-server")
forbid("ritornelctl", "ritornel-conformance-server")
forbid("ritornel-client", "ritornel-conformance-server")
forbid("ritornel-desktop-gpui", "ritornel-conformance-server", manifest="apps/desktop/Cargo.toml")
forbid("ritornel-ui", "ritornel-conformance-server", manifest="apps/desktop/Cargo.toml")

# The offline restore verifier stands on the store alone and nothing ships with it.
only("ritornel-diff", "ritornel-store", "ritornel-domain", "ritornel-contract")
forbid("ritornel-server", "ritornel-diff")
forbid("ritornel-engine", "ritornel-diff")
forbid("ritornelctl", "ritornel-diff")
forbid("ritornel-client", "ritornel-diff")
forbid("ritornel-desktop-gpui", "ritornel-diff", manifest="apps/desktop/Cargo.toml")
forbid("ritornel-ui", "ritornel-diff", manifest="apps/desktop/Cargo.toml")

check_rules()


def server_built_with(*features: str) -> list[str]:
    return names(
        cargo(
            "tree", "--manifest-path", "Cargo.toml", "--package", "ritornel-server", "--no-default-features",
            *features, "--edges", "normal", "--target", "all", "--prefix", "none", "--format", "{p}",
        )
    )


# The headless hub has no Last.fm code, no media session and no audio output, so
# on Linux it builds with no ALSA or D-Bus library installed.
hub = server_built_with("--features", "artist-pictures,musicbrainz,discogs,itunes,portable-sync,extra-image-formats")
for crate in ("ritornel-lastfm", "scrobl", "ritornel-device-zune", "mtp-rs", "souvlaki", "zbus", "windows", "cpal", "alsa", "alsa-sys", "mdns-sd"):
    if crate in hub:
        print(f"error: ritornel-server, built as the hub is, is built with {crate}", file=sys.stderr)
        failed = True

for crate in ("ritornel-sync", "ritornel-device", "ritornel-device-rockbox", "ritornel-transcode", "ritornel-crop", *PICTURE_SOURCES, "gif", "image-webp"):
    if crate not in hub:
        print(f"error: the headless hub is missing {crate}", file=sys.stderr)
        failed = True

# Built without any feature, it has no plugin, and no reqwest, which only the
# plugins that ask a web service bring.
bare = server_built_with()
for crate in ("ritornel-lastfm", "ritornel-musicbrainz", "ritornel-discogs", *PICTURE_SOURCES, "ritornel-sync", "ritornel-device-zune", "mtp-rs", "reqwest", "ritornel-device", "ritornel-device-rockbox", "ritornel-transcode", "ritornel-crop", "ritornel-rip", "ritornel-cdrom", "gif", "image-webp"):
    if crate in bare:
        print(f"error: ritornel-server without any feature is built with {crate}", file=sys.stderr)
        failed = True

# iOS builds (aarch64-apple-ios with audio-output only) never link transcode, portable sync, a source of pictures or the face detector.
ios = names(
    cargo(
        "tree", "--manifest-path", "Cargo.toml", "--package", "ritornel-server",
        "--target", "aarch64-apple-ios", "--no-default-features", "--features", "audio-output",
        "--edges", "normal", "--prefix", "none", "--format", "{p}",
    )
)
for crate in ("ritornel-transcode", "ritornel-sync", "ritornel-device", "ritornel-device-rockbox", "ritornel-device-zune", "ritornel-crop", "ritornel-rip", "ritornel-cdrom", "mdns-sd", *PICTURE_SOURCES):
    if crate in ios:
        print(f"error: aarch64-apple-ios ritornel-server must not depend on {crate}", file=sys.stderr)
        failed = True

# A server with the test hooks sends no plugin's request beyond this machine:
# the hooks turn on the `fake` feature that holds it back. A test build has it
# from its dev-dependencies as well, which this does not count.
hooked = cargo(
    "tree", "--manifest-path", "Cargo.toml", "--package", "ritornel-server",
    "--features", "test-hooks", "--edges", "normal", "--prefix", "none", "--format", "{p} {f}",
)
if not any(line.startswith("ritornel-source ") and "fake" in line.split()[-1].split(",") for line in hooked.splitlines()):
    print("error: ritornel-server with test-hooks is built without ritornel-source/fake", file=sys.stderr)
    failed = True

if failed:
    sys.exit(1)
print("Dependency direction: ok.")
