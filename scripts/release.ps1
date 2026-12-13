# Makes a release: raises the version, tests, builds the installer and portable
# copy, and optionally publishes them.
#
#   powershell -ExecutionPolicy Bypass -File scripts\release.ps1 -Version 1.0.1 -Notes "What is new"
#   ... the same with -Publish: commits, tags, pushes and puts it on GitHub
#
# For -Publish, the GitHub CLI (gh) must be signed in.
param(
    [Parameter(Mandatory = $true)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version,
    [string]$Notes = '',
    [string]$Gh = 'gh',
    [switch]$Publish
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
# The owner's Rust; elsewhere the usual one is used.
if (Test-Path 'E:\Rust\cargo\bin') {
    $env:RUSTUP_HOME = 'E:\Rust\rustup'; $env:CARGO_HOME = 'E:\Rust\cargo'
    $env:Path = "E:\Rust\cargo\bin;$env:Path"
    $env:TEMP = Join-Path $root '.tmp'; $env:TMP = $env:TEMP
    $env:CARGO_TARGET_DIR = 'E:\Rust\PixelPerch-target'
}
function Step([string]$what, [scriptblock]$do) {
    Write-Host "== $what"
    & $do
    if ($LASTEXITCODE -ne 0) { throw "$what failed" }
}
Push-Location $root
try {
    if ($Publish) {
        if (git status --porcelain) { throw 'There are changes that are not committed' }
        if (git tag --list "v$Version") { throw "v$Version is there already" }
        Step 'GitHub' { & $Gh auth status }
    }
    # Only the package's own version, the first in the file.
    $toml = [IO.File]::ReadAllText("$root\Cargo.toml")
    $new = ([regex]'(?m)^version = "[^"]*"').Replace($toml, "version = `"$Version`"", 1)
    if ($new -ne $toml) { [IO.File]::WriteAllText("$root\Cargo.toml", $new) }
    Step 'Tests' { cargo test --locked --quiet }
    Step 'Store tests' { cargo test --locked --quiet --features store }
    Step 'Build' { cargo build --locked --release }

    $dist = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force $dist | Out-Null
    $setup = Join-Path $dist 'PixelPerch-Setup.exe'
    $release = if ($env:CARGO_TARGET_DIR) {
        Join-Path $env:CARGO_TARGET_DIR 'release\pixelperch.exe'
    } else {
        Join-Path $root 'target\release\pixelperch.exe'
    }
    Copy-Item $release $setup -Force
    # The portable copy: the app in a folder of its own with data beside it.
    $zip = Join-Path $dist 'PixelPerch-portable-x64.zip'
    $box = Join-Path $dist 'portable'
    Remove-Item -Recurse -Force $box -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force "$box\PixelPerch" | Out-Null
    Copy-Item $release "$box\PixelPerch\pixelperch.exe"
    Compress-Archive -Path "$box\PixelPerch" -DestinationPath $zip -Force
    Remove-Item -Recurse -Force $box
    Write-Host "Ready: $setup, $zip"

    if (-not $Publish) { return }
    if (git status --porcelain) {
        Step 'Commit' { git commit -q -m "chore: release $Version" -- Cargo.toml Cargo.lock }
    }
    Step 'Tag' { git tag "v$Version" }
    Step 'Push' { git push origin HEAD "v$Version" }
    $text = Join-Path $dist 'notes.md'
    [IO.File]::WriteAllText($text, $(if ($Notes) { $Notes } else { "PixelPerch $Version" }))
    Step 'Release' { & $Gh release create "v$Version" $setup $zip --title "PixelPerch $Version" --notes-file $text --latest }
} finally { Pop-Location }
