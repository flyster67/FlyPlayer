param(
    [int]$WaitPid = 0,
    [string]$InstallDir = $PSScriptRoot,
    [switch]$Relaunch
)

$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($InstallDir)) { $InstallDir = $PSScriptRoot }
$InstallDir = [System.IO.Path]::GetFullPath($InstallDir)
$installPrefix = $InstallDir.TrimEnd([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar
$versionPath = Join-Path $InstallDir 'version.txt'
$headers = @{ 'User-Agent' = 'FlyPlayer-Updater'; 'Accept' = 'application/vnd.github+json' }
$release = Invoke-RestMethod -Uri 'https://api.github.com/repos/flyster67/FlyPlayer/releases/latest' -Headers $headers
if ((Test-Path -LiteralPath $versionPath) -and [System.IO.File]::ReadAllText($versionPath).Trim() -eq $release.tag_name) {
    Write-Host "FlyPlayer is up to date ($($release.tag_name))."
    exit 0
}

$asset = $release.assets | Where-Object { $_.name -eq 'FlyPlayer-windows-x86_64.zip' } | Select-Object -First 1
if (-not $asset) { throw 'The latest release has no FlyPlayer-windows-x86_64.zip asset.' }

$tempDir = Join-Path $env:TEMP ('flyplayer-update-' + [guid]::NewGuid().ToString('N'))
try {
    New-Item -ItemType Directory -Path $tempDir | Out-Null
    $zipPath = Join-Path $tempDir 'FlyPlayer-windows-x86_64.zip'
    $stagingDir = Join-Path $tempDir 'staging'
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath -UseBasicParsing
    if (-not (Test-Path -LiteralPath $zipPath -PathType Leaf) -or (Get-Item -LiteralPath $zipPath).Length -le 0) {
        throw 'The FlyPlayer download is missing or empty.'
    }
    Expand-Archive -LiteralPath $zipPath -DestinationPath $stagingDir -Force
    $files = @('flyplayer.exe', 'ffmpeg.exe', 'yt-dlp.exe', 'update.ps1', 'Update-FlyPlayer.bat', 'WINDOWS_README.txt')
    foreach ($file in $files) {
        if (-not (Test-Path -LiteralPath (Join-Path $stagingDir $file) -PathType Leaf)) {
            throw "The FlyPlayer archive is missing $file."
        }
    }

    if ($WaitPid -gt 0) { Wait-Process -Id $WaitPid -Timeout 15 -ErrorAction SilentlyContinue }
    $processes = @(Get-Process -Name flyplayer -ErrorAction SilentlyContinue | Where-Object {
        $_.Path -and $_.Path.StartsWith($installPrefix, [System.StringComparison]::OrdinalIgnoreCase)
    })
    if ($processes.Count -gt 0) {
        $processes | Stop-Process -Force
        $processes | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    foreach ($file in $files) {
        Copy-Item -LiteralPath (Join-Path $stagingDir $file) -Destination $InstallDir -Force
    }
    Remove-Item -LiteralPath (Join-Path $InstallDir 'libmpv-2.dll') -Force -ErrorAction SilentlyContinue
    $configPath = Join-Path $InstallDir 'config.config'
    if (-not (Test-Path -LiteralPath $configPath)) {
        Copy-Item -LiteralPath (Join-Path $stagingDir 'config.config') -Destination $configPath -Force
    }
    $stagedVersion = Join-Path $stagingDir 'version.txt'
    if (Test-Path -LiteralPath $stagedVersion) {
        Copy-Item -LiteralPath $stagedVersion -Destination $versionPath -Force
    } else {
        $release.tag_name | Set-Content -LiteralPath $versionPath -Encoding utf8
    }
} finally {
    Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "FlyPlayer updated to $($release.tag_name)."
if ($Relaunch -or ($WaitPid -eq 0 -and [Environment]::UserInteractive -and -not [Console]::IsInputRedirected)) {
    Start-Process -FilePath (Join-Path $InstallDir 'flyplayer.exe') -WorkingDirectory $InstallDir
}
