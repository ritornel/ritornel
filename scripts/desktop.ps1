#requires -Version 7.0
# Checks, builds and runs the desktop app (apps/desktop), in GPUI, on
# Windows, as scripts/desktop.sh does on macOS and Linux. `run`, `tones` and
# `app` build the server too, from the main workspace.
#
#   pwsh -File .\scripts\desktop.ps1 check          check formatting, run clippy with
#                                        warnings denied, run the tests and
#                                        check that the patched GPUI backend
#                                        is used, as `mise run desktop:check`
#                                        and CI do
#   pwsh -File .\scripts\desktop.ps1 release        build the desktop app in release,
#                                        as `mise run desktop:release` does
#   pwsh -File .\scripts\desktop.ps1 run [args]     run it against an invented library
#                                        of 8,600 albums, never a real one:
#                                        made once in apps\desktop\.invented,
#                                        served silently on a port of its
#                                        own, stopped on quit (-DataDir runs
#                                        it on another data directory)
#   pwsh -File .\scripts\desktop.ps1 tones [args]   run it against a library that plays:
#                                        one invented album of four tones a
#                                        minute and a half long, made once
#                                        with the pinned ffmpeg in
#                                        apps\desktop\.tones, played into
#                                        nothing
#   pwsh -File .\scripts\desktop.ps1 app            build the app with the release
#                                        ritornel-server.exe beside it, as
#                                        the launcher looks for it, in
#                                        apps\desktop\target\release\bundle\Ritornel
#
# Other arguments go to the app:
#   pwsh -File .\scripts\desktop.ps1 run --size 1400x900
#   pwsh -File .\scripts\desktop.ps1 run --measure 25 --out report.json
param(
    [Parameter(Position = 0)][ValidateSet('check', 'release', 'run', 'tones', 'app')][string]$Command = 'run',
    [string]$DataDir,
    [Parameter(ValueFromRemainingArguments = $true)][string[]]$Rest
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$app = Join-Path $root 'apps\desktop'
# Stops the script when the program it just ran failed.
function Assert-Exit {
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

function Build-Bin([string]$Manifest, [string]$Binary, [string[]]$Options = @()) {
    python "$root\scripts\build-bin.py" $Manifest $Binary @Options
    Assert-Exit
}

function Build-App([switch]$DevTools) {
    $options = @('--release')
    if ($DevTools) { $options += '--features', 'dev-tools' }
    Build-Bin apps/desktop/Cargo.toml ritornel-gpui $options
}

# Starts a silent server on $Data, with no media keys and a port of its
# own, and waits for its ready line. It stops when its standard input
# closes, which Stop-Served does and which happens anyway when this script
# ends.
function Start-Served([string]$Data) {
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName = $server
    foreach ($arg in @('serve', '--owned', '--data-dir', $Data, '--listen', '127.0.0.1:0',
            '--output', 'null', '--log-level', 'warn', '--no-media-session', '--no-lookups')) {
        $info.ArgumentList.Add($arg)
    }
    $info.UseShellExecute = $false
    $info.RedirectStandardInput = $true
    $info.RedirectStandardOutput = $true
    $served = [System.Diagnostics.Process]::Start($info)
    $line = $served.StandardOutput.ReadLine()
    if ($null -eq $line -or -not $line.StartsWith('ready')) {
        throw "the server did not start: $line"
    }
    $served
}

function Stop-Served($Served) {
    $Served.StandardInput.Close()
    if (-not $Served.WaitForExit(5000)) { $Served.Kill() }
}

# Runs the app on $Data until it quits. A release build is a windowed
# program, which PowerShell waits for only when its output is piped.
function Invoke-App([string]$Data) {
    $served = Start-Served $Data
    try {
        & $gpui --data-dir $Data @Rest | Out-Host
    } finally {
        Stop-Served $served
    }
}

if ($MyInvocation.InvocationName -eq '.') { return }

switch ($Command) {
    'check' {
        # As scripts/desktop.sh check does. The quoted '--' reaches cargo
        # whatever PowerShell makes of a bare one.
        cargo fmt --manifest-path "$app\Cargo.toml" --all '--' --check
        Assert-Exit
        cargo clippy --locked --workspace --manifest-path "$app\Cargo.toml" --all-targets '--' -D warnings
        Assert-Exit
        cargo clippy --locked --package ritornel-desktop-gpui --manifest-path "$app\Cargo.toml" --features dev-tools --all-targets '--' -D warnings
        Assert-Exit
        cargo clippy --locked --package ritornel-ui-gallery --manifest-path "$app\Cargo.toml" --features capture --all-targets '--' -D warnings
        Assert-Exit
        $prevRustdocFlags = $env:RUSTDOCFLAGS
        try {
            $env:RUSTDOCFLAGS = '-D rustdoc::broken_intra_doc_links'
            cargo doc --locked --workspace --manifest-path "$app\Cargo.toml" --no-deps --document-private-items
            Assert-Exit
        } finally {
            $env:RUSTDOCFLAGS = $prevRustdocFlags
        }
        $gpui = Build-Bin apps/desktop/Cargo.toml ritornel-gpui
        $testServer = Build-Bin apps/server/Cargo.toml ritornel-server
        python "$root\scripts\check-shipped-server.py" $testServer --desktop $gpui
        Assert-Exit
        $nextestProfile = if ($env:NEXTEST_PROFILE) { $env:NEXTEST_PROFILE } else { 'ci' }
        $prevTestServerBin = $env:RITORNEL_TEST_SERVER_BIN
        try {
            $env:RITORNEL_TEST_SERVER_BIN = $testServer
            cargo nextest run --locked --workspace --manifest-path "$app\Cargo.toml" --config-file "$root\.config\nextest.toml" --profile $nextestProfile
            Assert-Exit
        } finally {
            $env:RITORNEL_TEST_SERVER_BIN = $prevTestServerBin
        }
        cargo nextest run --locked --package ritornel-desktop-gpui --features dev-tools --manifest-path "$app\Cargo.toml" --config-file "$root\.config\nextest.toml" --profile $nextestProfile -E 'test(capture::) | test(parse_args_gates_script) | test(sandbox) | test(scripted_search)'
        Assert-Exit
        $tree = cargo tree --locked --manifest-path "$app\Cargo.toml" --target x86_64-unknown-linux-gnu --edges normal --invert gpui-pre-linux --depth 0
        Assert-Exit
        if (-not ($tree | Select-String -SimpleMatch 'github.com/ritornel/gpui' -Quiet)) {
            [Console]::Error.WriteLine('The desktop app no longer takes gpui-pre-linux from ritornel/gpui: move its [patch] with the GPUI pins.')
            exit 1
        }
    }
    'release' {
        $gpui = Build-App
        python "$root\scripts\check-shipped-server.py" --desktop $gpui
        Assert-Exit
    }
    'run' {
        $gpui = Build-App -DevTools:(($Rest -contains '--script') -or $env:RITORNEL_TEST_DISPLAY)
        $server = Build-Bin apps/server/Cargo.toml ritornel-server @('--release', '--features', 'invent')
        if (-not $DataDir) {
            $DataDir = Join-Path $app '.invented\data'
            if (-not (Test-Path (Join-Path $DataDir '.invented'))) {
                $inventedRoot = Join-Path $app '.invented\root'
                New-Item -ItemType Directory -Force $DataDir, $inventedRoot | Out-Null
                & $server invent --data-dir $DataDir --root $inventedRoot --albums 8600 --showcase
                Assert-Exit
                New-Item -ItemType File (Join-Path $DataDir '.invented') | Out-Null
            }
        }
        Invoke-App $DataDir
    }
    'tones' {
        # The invented library has no audio, so nothing on it plays.
        $data = Join-Path $app '.tones\data'
        $tonesRoot = Join-Path $app '.tones\root'
        $folder = Join-Path $tonesRoot 'The Test Tones\Long Tones'
        if (-not (Test-Path $folder)) {
            New-Item -ItemType Directory -Force $folder | Out-Null
            Push-Location $root
            try {
                foreach ($track in 1..4) {
                    $hz = 110 * ($track + 1)
                    mise exec -- ffmpeg -loglevel error -y `
                        -f lavfi -i "sine=frequency=${hz}:duration=90" `
                        -metadata artist='The Test Tones' -metadata album_artist='The Test Tones' `
                        -metadata album='Long Tones' -metadata title="Tone of $hz" `
                        -metadata track=$track -metadata date=2020 `
                        (Join-Path $folder "0$track Tone of $hz.flac")
                    Assert-Exit
                }
            } finally {
                Pop-Location
            }
        }
        $gpui = Build-App -DevTools:(($Rest -contains '--script') -or $env:RITORNEL_TEST_DISPLAY)
        $server = Build-Bin apps/server/Cargo.toml ritornel-server @('--release')
        New-Item -ItemType Directory -Force $data | Out-Null
        if (-not (Test-Path (Join-Path $data '.scanned'))) {
            $ctl = Build-Bin apps/ritornelctl/Cargo.toml ritornelctl @('--release')
            $served = Start-Served $data
            try {
                & $ctl library create --data-dir $data | Out-Null
                Assert-Exit
                & $ctl scan $tonesRoot --data-dir $data | Out-Null
                Assert-Exit
            } finally {
                Stop-Served $served
            }
            New-Item -ItemType File (Join-Path $data '.scanned') | Out-Null
        }
        Invoke-App $data
    }
    'app' {
        # The app and the server it starts, side by side, as the launcher
        # looks for them (`ritornel_client::launch`).
        $bundles = Join-Path $app 'target\release\bundle'
        $bundle = Join-Path $bundles 'Ritornel'
        $stage = Join-Path $bundles ([Guid]::NewGuid())
        $saved = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
        try {
            $server = Build-Bin apps/server/Cargo.toml ritornel-server @('--release')
            Copy-Item -LiteralPath $server -Destination $saved
            $gpui = Build-App
            New-Item -ItemType Directory -Force $stage | Out-Null
            $desktopPayload = Join-Path $stage 'Ritornel.exe'
            $serverPayload = Join-Path $stage 'ritornel-server.exe'
            Copy-Item -LiteralPath "$app\fonts\OFL.txt" -Destination (Join-Path $stage 'InterTight-OFL.txt')
            Copy-Item -LiteralPath $gpui -Destination $desktopPayload
            Move-Item -LiteralPath $saved -Destination $serverPayload
            python "$root\scripts\check-shipped-server.py" $serverPayload --desktop $desktopPayload
            Assert-Exit
            if (Test-Path -LiteralPath $bundle) { Remove-Item -Recurse -Force -LiteralPath $bundle }
            Move-Item -LiteralPath $stage -Destination $bundle
        } finally {
            if (Test-Path -LiteralPath $saved) { Remove-Item -LiteralPath $saved }
            if (Test-Path -LiteralPath $stage) { Remove-Item -Recurse -Force -LiteralPath $stage }
        }
        "built $bundle"
    }
}
