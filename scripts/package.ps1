$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
if (!$env:SLUICE_BUILD_TAG) {
    $version = (Get-Content Cargo.toml | Select-String '^version = "([0-9.]+)"$').Matches[0].Groups[1].Value
    $env:SLUICE_BUILD_TAG = "v$version"
}
cargo build --locked --release -p sluice -p sluice-host
if ($LASTEXITCODE) { throw 'The app or browser helper failed to build.' }

$env:SLUICE_PAYLOAD_DIR = (Resolve-Path target/release).Path
$env:SLUICE_SETUP_REQUIRE_PAYLOAD = '1'
cargo build --locked --release -p sluice-setup
if ($LASTEXITCODE) { throw 'The installer failed to build.' }

./extension/build.ps1
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target/release/sluice-setup.exe dist/sluice-setup.exe
Copy-Item extension/dist/sluice-chromium.zip dist/extension-chromium.zip
Copy-Item extension/dist/sluice.xpi dist/sluice.xpi
$files = 'sluice-setup.exe', 'extension-chromium.zip', 'sluice.xpi'
$lines = foreach ($name in $files) {
    $digest = (Get-FileHash "dist/$name" -Algorithm SHA256).Hash.ToLowerInvariant()
    "$digest *$name"
}
[IO.File]::WriteAllText("$root/dist/sluice-setup.exe.sha256", $lines[0] + "`n", [Text.UTF8Encoding]::new($false))
[IO.File]::WriteAllLines("$root/dist/SHA256SUMS", $lines, [Text.UTF8Encoding]::new($false))
Write-Output "Packaged $env:SLUICE_BUILD_TAG"
