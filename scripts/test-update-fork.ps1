#requires -Version 7.2
# Offline fixture. Exercise the real release verifier against a locally built binary
# (both exe-only releases and releases bundled with fastsh_blood-windows-x86_64.dll).
param(
    [string]$ExePath = 'target/release/fastsh.exe',
    [string]$BloodDllPath = ''
)
$ErrorActionPreference = 'Stop'
$binary = (Get-Item -LiteralPath $ExePath).FullName
$ver = [version](Get-Item -LiteralPath $binary).VersionInfo.ProductVersion
$binaryHash = (Get-FileHash -LiteralPath $binary).Hash.ToLowerInvariant()

if (-not $BloodDllPath) {
    foreach ($cand in @('blood_accel/fastsh_blood.dll', 'target/release/fastsh_blood.dll')) {
        if (Test-Path -LiteralPath $cand -PathType Leaf) {
            $BloodDllPath = $cand
            break
        }
    }
}
$bloodBinary = if ($BloodDllPath -and (Test-Path -LiteralPath $BloodDllPath -PathType Leaf)) { (Get-Item -LiteralPath $BloodDllPath).FullName } else { $null }
$bloodHash = if ($bloodBinary) { (Get-FileHash -LiteralPath $bloodBinary).Hash.ToLowerInvariant() } else { $null }

$original = $env:LOCALAPPDATA
$fixture = Join-Path $env:TEMP ("fastsh-update-" + [guid]::NewGuid().ToString('N'))
$dir = Join-Path $fixture 'fastsh'
$null = New-Item -ItemType Directory -Path $dir
$installed = Join-Path $dir 'fastsh.exe'
$installedBlood = Join-Path $dir 'fastsh_blood.dll'
$manifest = Join-Path $fixture 'SHA256SUMS.txt'
$update = Join-Path $PSScriptRoot 'update-fork.ps1'
$fixtureAsset = 'fastsh-windows-x86_64.exe'
$fixtureBloodAsset = 'fastsh_blood-windows-x86_64.dll'
$mockStateFile = Join-Path $fixture 'mock-include-blood.flag'

function Get-Item($LiteralPath) {
    if ($LiteralPath -eq $installed -and (Get-FileHash -LiteralPath $installed).Hash -eq $initialHash) {
        return @{VersionInfo=@{ProductVersion='0.0.1'}}
    }
    Microsoft.PowerShell.Management\Get-Item -LiteralPath $LiteralPath
}

function Invoke-RestMethod($Uri, $TimeoutSec, [switch]$SkipHttpErrorCheck, $StatusCodeVariable) {
    if ($Uri -cne 'https://api.github.com/repos/HumanDotPy/fastsh/releases/latest') { throw "Unexpected URL $Uri" }
    Set-Variable -Scope 1 -Name $StatusCodeVariable -Value 200
    $names = if (Test-Path -LiteralPath $mockStateFile) { @('SHA256SUMS.txt', $fixtureAsset, $fixtureBloodAsset) } else { @('SHA256SUMS.txt', $fixtureAsset) }
    $assets = foreach ($name in $names) {
        $digest = switch ($name) {
            $fixtureAsset { $binaryHash }
            $fixtureBloodAsset { $bloodHash }
            default { (Get-FileHash -LiteralPath $manifest).Hash.ToLowerInvariant() }
        }
        @{ name=$name; size=100; digest="sha256:$digest"; browser_download_url="https://github.com/HumanDotPy/fastsh/releases/download/v$ver/$name" }
    }
    @{tag_name="v$ver"; draft=$false; prerelease=$false; assets=$assets}
}

function Invoke-WebRequest($Uri, $OutFile, $TimeoutSec) {
    $source = if ($Uri.EndsWith($fixtureAsset)) {
        $binary
    } elseif ($Uri.EndsWith($fixtureBloodAsset)) {
        $bloodBinary
    } else {
        $manifest
    }
    Copy-Item -LiteralPath $source -Destination $OutFile
}

function Assert-Image($expected) {
    if ((Get-FileHash -LiteralPath $installed).Hash -ne $expected) { throw 'Unexpected installed image' }
}

function Assert-BloodImage($expected) {
    if ((Get-FileHash -LiteralPath $installedBlood).Hash -ne $expected) { throw 'Unexpected installed Blood DLL' }
}

try {
    $env:LOCALAPPDATA = $fixture
    Set-Content -LiteralPath $installed -Value 'stand-in for previous release'
    $initialHash = (Get-FileHash -LiteralPath $installed).Hash

    # 1. Exe-only release path (backwards compatibility)
    Set-Content -LiteralPath $manifest -Value "$('0' * 64)  $fixtureAsset"
    try { & $update; throw 'Bad checksum accepted' } catch {
        if ($_.Exception.Message -ne 'Release checksum mismatch') { throw }
    }
    Assert-Image $initialHash
    Set-Content -LiteralPath $manifest -Value "$binaryHash  $fixtureAsset"
    & $update
    Assert-Image $binaryHash
    & $update
    & $update -Rollback
    Assert-Image $initialHash
    & $update
    Assert-Image $initialHash
    Remove-Item -LiteralPath "$dir/held-version.txt"
    & $update
    Move-Item -LiteralPath "$dir/rollback.json" -Destination "$dir/pending.json"
    & $update
    Assert-Image $initialHash

    # 2. Exe + fastsh_blood-windows-x86_64.dll release path (when Blood DLL is built)
    if ($bloodBinary) {
        Set-Content -LiteralPath $mockStateFile -Value '1'
        Remove-Item -LiteralPath "$dir/held-version.txt" -ErrorAction SilentlyContinue
        Set-Content -LiteralPath $installedBlood -Value 'stand-in for previous blood dll'
        $initialBloodHash = (Get-FileHash -LiteralPath $installedBlood).Hash

        # Bad Blood DLL checksum must abort before touching either file
        Set-Content -LiteralPath $manifest -Value @("$binaryHash  $fixtureAsset", "$('f' * 64)  $fixtureBloodAsset")
        try { & $update; throw 'Bad Blood checksum accepted' } catch {
            if ($_.Exception.Message -ne 'Blood DLL checksum mismatch') { throw }
        }
        Assert-Image $initialHash
        Assert-BloodImage $initialBloodHash

        # Valid exe + Blood DLL installs and passes verify-release.ps1 -ExpectBlood
        Set-Content -LiteralPath $manifest -Value @("$binaryHash  $fixtureAsset", "$bloodHash  $fixtureBloodAsset")
        & $update
        Assert-Image $binaryHash
        Assert-BloodImage $bloodHash

        # Rollback restores BOTH exe and previous Blood DLL
        & $update -Rollback
        Assert-Image $initialHash
        Assert-BloodImage $initialBloodHash
        Remove-Item -LiteralPath $mockStateFile -Force -ErrorAction SilentlyContinue
    }

    # 3. Force a post-activation health failure in an isolated copy of the updater.
    Remove-Item -LiteralPath "$dir/held-version.txt" -ErrorAction SilentlyContinue
    Copy-Item -LiteralPath $update -Destination "$fixture/update-fork.ps1"
    @(
        'param($ExePath, $ExpectedVersion, $ExpectedArch, [switch]$ExpectBlood)'
        'if ((Split-Path -Leaf $ExePath) -eq "fastsh.exe") { throw "simulated failure" }'
    ) | Set-Content -LiteralPath "$fixture/verify-release.ps1"
    Set-Content -LiteralPath $manifest -Value "$binaryHash  $fixtureAsset"
    try { & "$fixture/update-fork.ps1"; throw 'Failure missed' } catch {
        if ($_.Exception.Message -ne 'simulated failure') { throw }
    }
    Assert-Image $initialHash
    if (!(Test-Path -LiteralPath "$dir/held-version.txt")) { throw 'Missing hold' }
    'Offline updater checks passed.'
} finally {
    $env:LOCALAPPDATA = $original
    if ((Split-Path -Parent $fixture) -eq $env:TEMP -and (Split-Path -Leaf $fixture) -match '^fastsh-update-[a-f0-9]{32}$') {
        Remove-Item -LiteralPath $fixture -Recurse -Force
    }
}
