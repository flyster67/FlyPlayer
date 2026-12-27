$ErrorActionPreference = 'Stop'
$installDir = Join-Path $env:LOCALAPPDATA 'FlyPlayer'
$installPrefix = $installDir.TrimEnd([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar
$headers = @{ 'User-Agent' = 'FlyPlayer-Installer'; 'Accept' = 'application/vnd.github+json' }
$release = Invoke-RestMethod -Uri 'https://api.github.com/repos/flyster67/FlyPlayer/releases/latest' -Headers $headers
$asset = $release.assets | Where-Object { $_.name -eq 'FlyPlayer-windows-x86_64.zip' } | Select-Object -First 1
if (-not $asset) { throw 'The latest release has no FlyPlayer-windows-x86_64.zip asset.' }

$tempDir = Join-Path $env:TEMP ('flyplayer-install-' + [guid]::NewGuid().ToString('N'))
try {
    New-Item -ItemType Directory -Path $tempDir | Out-Null
    $zipPath = Join-Path $tempDir 'FlyPlayer-windows-x86_64.zip'
    $stagingDir = Join-Path $tempDir 'staging'
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath -UseBasicParsing
    if (-not (Test-Path -LiteralPath $zipPath -PathType Leaf) -or (Get-Item -LiteralPath $zipPath).Length -le 0) {
        throw 'The FlyPlayer download is missing or empty.'
    }
    Expand-Archive -LiteralPath $zipPath -DestinationPath $stagingDir -Force
    if (-not (Test-Path -LiteralPath (Join-Path $stagingDir 'flyplayer.exe') -PathType Leaf)) {
        throw 'The FlyPlayer archive is missing flyplayer.exe.'
    }

    foreach ($names in @(@('flyplayer'), @('ffmpeg', 'yt-dlp'))) {
        $processes = @(Get-Process -Name $names -ErrorAction SilentlyContinue | Where-Object {
            $_.Path -and $_.Path.StartsWith($installPrefix, [System.StringComparison]::OrdinalIgnoreCase)
        })
        if ($processes.Count -gt 0) {
            $processes | Stop-Process -Force
            $processes | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
        }
    }

    New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    $configPath = Join-Path $installDir 'config.config'
    Get-ChildItem -LiteralPath $stagingDir -Force | ForEach-Object {
        if ($_.Name -ne 'config.config' -or -not (Test-Path -LiteralPath $configPath)) {
            Copy-Item -LiteralPath $_.FullName -Destination $installDir -Recurse -Force
        }
    }
    $userConfigDir = Join-Path $env:APPDATA 'flyplayer'
    $userConfig = Join-Path $userConfigDir 'config.config'
    if ((Test-Path -LiteralPath $configPath -PathType Leaf) -and -not (Test-Path -LiteralPath $userConfig)) {
        New-Item -ItemType Directory -Path $userConfigDir -Force | Out-Null
        [System.IO.File]::Copy($configPath, $userConfig, $false)
    }
    Remove-Item -LiteralPath (Join-Path $installDir 'libmpv-2.dll') -Force -ErrorAction SilentlyContinue
    if (-not (Test-Path -LiteralPath (Join-Path $stagingDir 'version.txt'))) {
        $release.tag_name | Set-Content -LiteralPath (Join-Path $installDir 'version.txt') -Encoding utf8
    }
} finally {
    Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}

$exePath = Join-Path $installDir 'flyplayer.exe'
$protocolKey = 'HKCU:\Software\Classes\flyplayer'
New-Item -Path $protocolKey -Force | Out-Null
Set-ItemProperty -Path $protocolKey -Name '(Default)' -Value 'URL:FlyPlayer Protocol'
Set-ItemProperty -Path $protocolKey -Name 'URL Protocol' -Value ''
$commandKey = Join-Path $protocolKey 'shell\open\command'
New-Item -Path $commandKey -Force | Out-Null
Set-ItemProperty -Path $commandKey -Name '(Default)' -Value "`"$exePath`" `"%1`""
$shortcutPath = Join-Path ([Environment]::GetFolderPath('Programs')) 'FlyPlayer.lnk'
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($shortcutPath)
$shortcut.TargetPath = $exePath
$shortcut.WorkingDirectory = $installDir
$shortcut.IconLocation = "$exePath,0"
$shortcut.Save()
Write-Host "FlyPlayer $($release.tag_name) installed in $installDir."
Start-Process -FilePath $exePath -WorkingDirectory $installDir
