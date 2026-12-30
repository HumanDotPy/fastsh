# Read the repository pin before choosing an archive. Check the actual
# executable with switching disabled so a wrong binary cannot hide behind it.
[CmdletBinding()]
param(
    [string]$Compiler = 'blood',
    [switch]$PinOnly,
    [string[]]$Manifest = @('blood_accel/package.blood')
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$pin = $null
foreach ($file in $Manifest) {
    $spec = Get-Content -LiteralPath (Join-Path $root $file) -Raw
    $pins = [regex]::Matches($spec, '(?m)^[ \t]*toolchain:\s*"(\d+\.\d+\.\d+)"[ \t]*,?[ \t]*\r?$')
    if ($pins.Count -ne 1) { throw "Expected one exact Blood pin in $file" }
    $value = $pins[0].Groups[1].Value
    if ($pin -and $value -ne $pin) { throw "Conflicting Blood pin in $file" }
    $pin = $value
}
if (!$pin) { throw 'Missing Blood manifest' }
if ($PinOnly) { return $pin }
$previous = $env:BLOOD_TOOLCHAIN
try {
    $env:BLOOD_TOOLCHAIN = 'local'
    $reported = (& $Compiler --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $reported -cnotmatch '^blood (\d+\.\d+\.\d+)(?:\s|$)' -or $Matches[1] -cne $pin) {
        throw "Expected Blood $pin from $Compiler, got '$reported'"
    }
    Write-Host $reported
} finally {
    $env:BLOOD_TOOLCHAIN = $previous
}
