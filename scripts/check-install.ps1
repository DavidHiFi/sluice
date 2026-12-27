# This test owns the user profile of a fresh GitHub-hosted Windows runner.
$ErrorActionPreference = 'Stop'
$dir = Join-Path $env:LOCALAPPDATA Sluice
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or (Test-Path $dir)) {
    throw 'Run this only on a clean GitHub-hosted Windows runner.'
}
function Invoke-CheckedProgram([string]$Path, [string[]]$Arguments) {
    $child = Start-Process -FilePath $Path -ArgumentList $Arguments -WindowStyle Hidden -PassThru
    if (!$child.WaitForExit(45000)) { $child.Kill($true); throw "$Path timed out" }
    if ($child.ExitCode) {
        Get-Content "$env:TEMP/sluice-setup-log.txt" -Tail 5 -ErrorAction SilentlyContinue
        throw "$Path exited with $($child.ExitCode)"
    }
}
$setup = (Resolve-Path ./dist/sluice-setup.exe).Path
$app = "$dir/bin/sluice.exe"
$marker = "$dir/keep.txt"
foreach ($pass in 1, 2) {
    Invoke-CheckedProgram $setup @('--silent','--no-autostart')
    foreach ($file in 'sluice.exe','sluice-host.exe') {
        if ((Get-FileHash "$dir/bin/$file").Hash -ne (Get-FileHash "target/release/$file").Hash) {
            throw "Installed $file differs from the release build."
        }
    }
    if ($pass -eq 1) { Set-Content $marker 'keep' -Encoding utf8 }
    elseif ((Get-Content $marker) -ne 'keep') { throw 'Reinstall lost user data.' }
}
$env:SLINT_BACKEND = 'winit-software'
$process = Start-Process -FilePath $app -ArgumentList '--background' -WindowStyle Hidden -PassThru
try {
    Start-Sleep -Seconds 7
    if ($process.HasExited) { throw 'The installed app exited.' }
    Invoke-CheckedProgram $app @('list')
    if ($env:SLUICE_BUILD_TAG -notlike '*nightly*') {
        ./scripts/capture-window.ps1 $app $process
    }
    Invoke-CheckedProgram $app @('gui','exit')
    if (!$process.WaitForExit(15000)) { throw 'The app did not close.' }
} finally {
    if (!$process.HasExited) { $process.Kill($true) }
}
Invoke-CheckedProgram "$dir/bin/uninstall.exe" @('--silent','--uninstall')
if ((Test-Path $app) -or (Get-Content $marker) -ne 'keep') { throw 'Removal did not keep user data or left the app behind.' }
Write-Output 'Both payloads matched. Clean install, upgrade, launch and removal passed.'
