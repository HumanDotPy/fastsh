#requires -Version 7.2
[CmdletBinding()]
param([switch]$Rollback)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$homeDir = Join-Path $env:LOCALAPPDATA 'fastsh'
$live = Join-Path $homeDir 'fastsh.exe'
$backup = Join-Path $homeDir 'previous.exe'
$liveBlood = Join-Path $homeDir 'fastsh_blood.dll'
$backupBlood = Join-Path $homeDir 'previous_blood.dll'
$pending = Join-Path $homeDir 'pending.json'
$blocked = Join-Path $homeDir 'held-version.txt'
$asset = 'fastsh-windows-x86_64.exe'
$bloodAsset = 'fastsh_blood-windows-x86_64.dll'
$verify = Join-Path $PSScriptRoot 'verify-release.ps1'
$api = 'https://api.github.com/repos/HumanDotPy/fastsh/releases'
$stage = Join-Path $homeDir ("staging-" + [guid]::NewGuid().ToString('N'))
$log = Join-Path $homeDir 'update.log'

function Get-FastshVersion([string]$Path) {
    $v = (Get-Item -LiteralPath $Path).VersionInfo.ProductVersion
    if ($v -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid executable version' }
    return [version]$v
}

function Test-FastshBuild([string]$Path, [version]$Version, [switch]$ExpectBlood) {
    $vArgs = @{ ExePath = $Path; ExpectedVersion = $Version.ToString(); ExpectedArch = 'amd64' }
    if ($ExpectBlood) { $vArgs['ExpectBlood'] = $true }
    & $verify @vArgs | Out-Null
}

function Write-FastshStatus([string]$Message) {
    $line = "$(Get-Date -Format o) $Message"
    Add-Content -LiteralPath $log -Value $line
    Write-Output $line
}

function Get-OptionalProp($Obj, [string]$Name) {
    $p = $Obj.PSObject.Properties[$Name]
    if ($null -eq $p) { return $null }
    return $p.Value
}

function Restore-FastshBuild {
    $record = Get-Content -LiteralPath $pending -Raw | ConvertFrom-Json
    if ((Get-FileHash -LiteralPath $live).Hash -ne $record.previousHash) {
        if ((Get-FileHash -LiteralPath $backup).Hash -ne $record.previousHash) {
            throw 'Rollback image checksum mismatch'
        }
        [IO.File]::Replace($backup, $live, "$stage/rejected.exe")
    }
    $bloodHash = Get-OptionalProp $record 'bloodHash'
    $prevBloodHash = Get-OptionalProp $record 'previousBloodHash'
    if ($bloodHash) {
        if ($prevBloodHash) {
            if (!(Test-Path -LiteralPath $liveBlood) -or (Get-FileHash -LiteralPath $liveBlood).Hash -ne $prevBloodHash) {
                if (!(Test-Path -LiteralPath $backupBlood) -or (Get-FileHash -LiteralPath $backupBlood).Hash -ne $prevBloodHash) {
                    throw 'Rollback Blood DLL checksum mismatch'
                }
                if (Test-Path -LiteralPath $liveBlood) {
                    [IO.File]::Replace($backupBlood, $liveBlood, "$stage/rejected_blood.dll")
                } else {
                    [IO.File]::Move($backupBlood, $liveBlood)
                }
            }
        } elseif (Test-Path -LiteralPath $liveBlood) {
            Remove-Item -LiteralPath $liveBlood -Force -ErrorAction SilentlyContinue
        }
    }
    Set-Content -LiteralPath $blocked -Value $record.version
    Remove-Item -LiteralPath $pending
    Write-FastshStatus "Restored previous binary. Holding v$($record.version) until superseded."
}

$lock = [IO.File]::Open("$homeDir/update.lock", 'OpenOrCreate', 'ReadWrite', 'None')
try {
    $null = New-Item -ItemType Directory -Path $stage
    $known = Join-Path $homeDir 'rollback.json'
    if (Test-Path -LiteralPath $pending) {
        Restore-FastshBuild
        return
    }
    if ($Rollback) {
        if (!(Test-Path -LiteralPath $known)) { throw 'No verified rollback snapshot' }
        $record = Get-Content -LiteralPath $known -Raw | ConvertFrom-Json
        if ((Get-FileHash -LiteralPath $live).Hash -ne $record.hash) { throw 'Installed image changed since update' }
        if ((Get-FileHash -LiteralPath $backup).Hash -ne $record.previousHash) { throw 'Invalid backup' }
        $bloodHash = Get-OptionalProp $record 'bloodHash'
        $prevBloodHash = Get-OptionalProp $record 'previousBloodHash'
        if ($bloodHash) {
            if (!(Test-Path -LiteralPath $liveBlood) -or (Get-FileHash -LiteralPath $liveBlood).Hash -ne $bloodHash) {
                throw 'Installed Blood DLL changed since update'
            }
            if ($prevBloodHash -and (!(Test-Path -LiteralPath $backupBlood) -or (Get-FileHash -LiteralPath $backupBlood).Hash -ne $prevBloodHash)) {
                throw 'Invalid Blood DLL backup'
            }
        }
        Move-Item -LiteralPath $known -Destination $pending
        Restore-FastshBuild
        return
    }
    $current = Get-FastshVersion $live
    $release = Invoke-RestMethod -Uri "$api/latest" -TimeoutSec 30 -SkipHttpErrorCheck -StatusCodeVariable status
    if ($status -eq 404) {
        $releases = Invoke-RestMethod -Uri "$($api)?per_page=1" -TimeoutSec 30
        if (@($releases | Where-Object { !$_.draft -and !$_.prerelease }).Count) { throw 'Latest release lookup failed' }
        Write-FastshStatus "No stable fork release. Keeping v$current."
        return
    }
    if ($status -ne 200 -or $release.draft -or $release.prerelease -or
        $release.tag_name -cnotmatch '^v(\d+\.\d+\.\d+)$') { throw "Invalid release response ($status)" }
    $version = [version]$Matches[1]
    if ($version -le $current) { Write-FastshStatus "Current v$current."; return }
    if ((Test-Path -LiteralPath $blocked) -and $version -le [version](Get-Content -LiteralPath $blocked)) {
        Write-FastshStatus "Holding v$version after rollback."
        return
    }
    $hasBloodAsset = @($release.assets | Where-Object name -CEQ $bloodAsset).Count -eq 1
    $downloadList = if ($hasBloodAsset) { @('SHA256SUMS.txt', $asset, $bloodAsset) } else { @('SHA256SUMS.txt', $asset) }
    $hashes = @{}
    foreach ($name in $downloadList) {
        $entry = @($release.assets | Where-Object name -CEQ $name)
        $url = "https://github.com/HumanDotPy/fastsh/releases/download/v$version/$name"
        if ($entry.Count -ne 1 -or $entry[0].browser_download_url -cne $url -or
            $entry[0].size -gt 100MB -or $entry[0].digest -cnotmatch '^sha256:[a-f0-9]{64}$') {
            throw "Invalid release asset $name"
        }
        $file = Join-Path $stage $name
        Invoke-WebRequest -Uri $url -OutFile $file -TimeoutSec 120
        $h = (Get-FileHash -LiteralPath $file).Hash
        if ("sha256:$h" -ne $entry[0].digest) { throw "GitHub digest mismatch for $name" }
        $hashes[$name] = $h
    }
    $shaLines = @(Get-Content -LiteralPath "$stage/SHA256SUMS.txt")
    $rows = @($shaLines | Where-Object {
        $_ -cmatch ('^[a-fA-F0-9]{64} +\*?' + [regex]::Escape($asset) + '$')
    })
    $hash = $hashes[$asset]
    if ($rows.Count -ne 1 -or $rows[0].Substring(0,64) -ne $hash) { throw 'Release checksum mismatch' }

    $bloodHash = $null
    $stageBlood = Join-Path $stage 'fastsh_blood.dll'
    if ($hasBloodAsset) {
        $bloodHash = $hashes[$bloodAsset]
        $bRows = @($shaLines | Where-Object {
            $_ -cmatch ('^[a-fA-F0-9]{64} +\*?' + [regex]::Escape($bloodAsset) + '$')
        })
        if ($bRows.Count -ne 1 -or $bRows[0].Substring(0,64) -ne $bloodHash) { throw 'Blood DLL checksum mismatch' }
        Copy-Item -LiteralPath (Join-Path $stage $bloodAsset) -Destination $stageBlood
    }

    $candidate = Join-Path $stage $asset
    Test-FastshBuild $candidate $version -ExpectBlood:$hasBloodAsset
    $prevBloodHash = if ($hasBloodAsset -and (Test-Path -LiteralPath $liveBlood)) { (Get-FileHash -LiteralPath $liveBlood).Hash } else { $null }
    $record = [ordered]@{
        version = "$version"
        hash = $hash
        previousHash = (Get-FileHash -LiteralPath $live).Hash
    }
    if ($hasBloodAsset) {
        $record['bloodHash'] = $bloodHash
        $record['previousBloodHash'] = $prevBloodHash
    }
    $record | ConvertTo-Json | Set-Content -LiteralPath "$stage/record.json"
    Move-Item -LiteralPath "$stage/record.json" -Destination $pending
    try {
        [IO.File]::Replace($candidate, $live, $backup)
        if ($hasBloodAsset) {
            if (Test-Path -LiteralPath $liveBlood) {
                [IO.File]::Replace($stageBlood, $liveBlood, $backupBlood)
            } else {
                [IO.File]::Move($stageBlood, $liveBlood)
            }
        }
        Test-FastshBuild $live $version -ExpectBlood:$hasBloodAsset
        [IO.File]::Move($pending, $known, $true)
    } catch {
        Restore-FastshBuild
        throw
    }
    $extra = if ($hasBloodAsset) { ' (with fastsh_blood.dll)' } else { '' }
    Write-FastshStatus "Verified and installed v$version over v$current$extra."
} catch {
    Write-FastshStatus "Update failed. $($_.Exception.Message)"
    throw
} finally {
    $lock.Dispose()
    if (Test-Path -LiteralPath $stage) {
        foreach ($name in @('SHA256SUMS.txt', $asset, $bloodAsset, 'fastsh_blood.dll', 'record.json', 'rejected.exe', 'rejected_blood.dll')) {
            Remove-Item -LiteralPath (Join-Path $stage $name) -ErrorAction SilentlyContinue
        }
        if (!(Get-ChildItem -LiteralPath $stage -Force)) { Remove-Item -LiteralPath $stage }
    }
}
