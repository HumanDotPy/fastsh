#requires -Version 7.2
# Offline fixture. Exercise the real release verifier against the standalone Blood binary.
param(
    [string]$ExePath = 'target/blood/fastsh.exe'
)
$ErrorActionPreference = 'Stop'
$binary = (Get-Item -LiteralPath $ExePath).FullName
$ver = [version](Get-Item -LiteralPath $binary).VersionInfo.ProductVersion
$binaryHash = (Get-FileHash -LiteralPath $binary).Hash.ToLowerInvariant()

$original = $env:LOCALAPPDATA
$fixture = Join-Path $env:TEMP ("fastsh-update-" + [guid]::NewGuid().ToString('N'))
$dir = Join-Path $fixture 'fastsh'
$null = New-Item -ItemType Directory -Path $dir
$installed = Join-Path $dir 'fastsh.exe'
$manifest = Join-Path $fixture 'SHA256SUMS.txt'
$update = Join-Path $PSScriptRoot 'update-fork.ps1'
$fixtureAsset = 'fastsh-windows-x86_64.exe'

function Get-Item($LiteralPath) {
    if ($LiteralPath -eq $installed -and (Get-FileHash -LiteralPath $installed).Hash -eq $initialHash) {
        return @{VersionInfo=@{ProductVersion='0.0.1'}}
    }
    Microsoft.PowerShell.Management\Get-Item -LiteralPath $LiteralPath
}

function Invoke-RestMethod($Uri, $TimeoutSec, [switch]$SkipHttpErrorCheck, $StatusCodeVariable) {
    if ($Uri -cne 'https://api.github.com/repos/HumanDotPy/fastsh/releases/latest') { throw "Unexpected URL $Uri" }
    Set-Variable -Scope 1 -Name $StatusCodeVariable -Value 200
    $assets = foreach ($name in @('SHA256SUMS.txt', $fixtureAsset)) {
        $digest = if ($name -eq $fixtureAsset) { $binaryHash } else { (Get-FileHash -LiteralPath $manifest).Hash.ToLowerInvariant() }
        @{ name=$name; size=100; digest="sha256:$digest"; browser_download_url="https://github.com/HumanDotPy/fastsh/releases/download/v$ver/$name" }
    }
    @{tag_name="v$ver"; draft=$false; prerelease=$false; assets=$assets}
}

function Invoke-WebRequest($Uri, $OutFile, $TimeoutSec) {
    $source = if ($Uri.EndsWith($fixtureAsset)) { $binary } else { $manifest }
    Copy-Item -LiteralPath $source -Destination $OutFile
}

function Assert-Image($expected) {
    if ((Get-FileHash -LiteralPath $installed).Hash -ne $expected) { throw 'Unexpected installed image' }
}

try {
    $env:LOCALAPPDATA = $fixture
    Set-Content -LiteralPath $installed -Value 'stand-in for previous release'
    $initialHash = (Get-FileHash -LiteralPath $installed).Hash

    # 1. Bad checksum must abort before touching the installed executable
    Set-Content -LiteralPath $manifest -Value "$('0' * 64)  $fixtureAsset"
    try { & $update; throw 'Bad checksum accepted' } catch {
        if ($_.Exception.Message -ne 'Release checksum mismatch') { throw }
    }
    Assert-Image $initialHash

    # 2. Valid update, idempotency, rollback, hold, and pending crash recovery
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

    # 3. Force a post-activation health failure in an isolated copy of the updater
    Remove-Item -LiteralPath "$dir/held-version.txt" -ErrorAction SilentlyContinue
    Copy-Item -LiteralPath $update -Destination "$fixture/update-fork.ps1"
    @(
        'param($ExePath, $ExpectedVersion, $ExpectedArch)'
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
