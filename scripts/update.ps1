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
    foreach ($name in @('flyplayer.exe', 'ffmpeg.exe', 'yt-dlp.exe', 'update.ps1', 'Update-FlyPlayer.bat', 'config.config')) {
        $required = Join-Path $stagingDir $name
        if (-not (Test-Path -LiteralPath $required -PathType Leaf) -or (Get-Item -LiteralPath $required).Length -eq 0) {
            throw "The FlyPlayer archive has a missing or empty $name."
        }
    }
    $stagedVersion = Join-Path $stagingDir 'version.txt'
    if ([string]::IsNullOrWhiteSpace($release.tag_name) -or
        ((Test-Path -LiteralPath $stagedVersion) -and [IO.File]::ReadAllText($stagedVersion).Trim() -ne $release.tag_name)) {
        throw 'The FlyPlayer release version is invalid.'
    }
    $release.tag_name | Set-Content -LiteralPath $stagedVersion -Encoding utf8

    if ($WaitPid -gt 0) { Wait-Process -Id $WaitPid -Timeout 15 -ErrorAction SilentlyContinue }
    foreach ($names in @(@('flyplayer'), @('ffmpeg', 'yt-dlp'))) {
        $processes = @(Get-Process -Name $names -ErrorAction SilentlyContinue | Where-Object {
            $_.Path -and $_.Path.StartsWith($installPrefix, [System.StringComparison]::OrdinalIgnoreCase)
        })
        if ($processes.Count -gt 0) {
            $processes | Stop-Process -Force
            $processes | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
        }
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    # Keep backups on the installation volume. A locked file fails its move
    # before it enters the rollback log, leaving the original untouched.
    $backupDir = Join-Path $InstallDir ('.flyplayer-backup-' + [guid]::NewGuid().ToString('N'))
    $changes = [Collections.Generic.Stack[object]]::new()
    $keepBackup = $false
    try {
        New-Item -ItemType Directory -Path $backupDir | Out-Null
        $files = @(Get-ChildItem -LiteralPath $stagingDir -File -Recurse -Force |
            Where-Object { $_.FullName -ne $stagedVersion } | Sort-Object FullName)
        # The version marker is the last file in the transaction.
        foreach ($file in ($files + (Get-Item -LiteralPath $stagedVersion))) {
            $relative = $file.FullName.Substring($stagingDir.Length + 1)
            $destination = Join-Path $InstallDir $relative
            if ($relative -eq 'config.config' -and (Test-Path -LiteralPath $destination)) { continue }
            if ([IO.Directory]::Exists($destination)) { throw "A directory blocks replacement of $relative." }
            [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($destination)) | Out-Null
            $backup = $null
            if ([IO.File]::Exists($destination)) {
                $backup = Join-Path $backupDir ($changes.Count.ToString())
                [IO.File]::Move($destination, $backup)
            }
            $changes.Push(@{ Target = $destination; Backup = $backup })
            [IO.File]::Copy($file.FullName, $destination)
        }
    } catch {
        $failure = $_
        while ($changes.Count -gt 0) {
            $change = $changes.Pop()
            try {
                [IO.File]::Delete($change.Target)
                if ($change.Backup) { [IO.File]::Move($change.Backup, $change.Target) }
            } catch {
                $keepBackup = $true
                Write-Warning "Could not restore $($change.Target). Backups retained in $backupDir. $_"
            }
        }
        throw $failure
    } finally {
        if (-not $keepBackup) { Remove-Item -LiteralPath $backupDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
    Remove-Item -LiteralPath (Join-Path $InstallDir 'libmpv-2.dll') -Force -ErrorAction SilentlyContinue
} finally {
    Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "FlyPlayer updated to $($release.tag_name)."
if ($Relaunch -or ($WaitPid -eq 0 -and [Environment]::UserInteractive -and -not [Console]::IsInputRedirected)) {
    Start-Process -FilePath (Join-Path $InstallDir 'flyplayer.exe') -WorkingDirectory $InstallDir
}
