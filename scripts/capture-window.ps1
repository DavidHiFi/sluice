param($App, $Process)
$ErrorActionPreference = 'Stop'
$source = "https://raw.githubusercontent.com/$env:GITHUB_REPOSITORY/$env:GITHUB_SHA"
foreach ($file in 'docs/icon-512.png','docs/images/preview.png','docs/design.md','LICENSE','docs/engine-library.md') {
    Invoke-CheckedProgram $App @('download','add','--link',"$source/$file",'--start')
}
Start-Sleep -Seconds 6
Invoke-CheckedProgram $App @('show')
Start-Sleep -Seconds 3
$Process.Refresh()
$window = $Process.MainWindowHandle
if (!$window) { Write-Warning 'No interactive desktop.'; return }
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Capture {
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT rect);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
    public struct RECT { public int left, top, right, bottom; }
}
"@
$rect = New-Object Capture+RECT
if (![Capture]::GetClientRect($window, [ref]$rect)) { return }
$image = [Drawing.Bitmap]::new($rect.right,$rect.bottom)
$g = [Drawing.Graphics]::FromImage($image)
$dc = $g.GetHdc()
try { $ok = [Capture]::PrintWindow($window,$dc,3) }
finally { $g.ReleaseHdc($dc); $g.Dispose() }
if ($ok) { $image.Save("$PWD/preview.png", [Drawing.Imaging.ImageFormat]::Png) }
$image.Dispose()
