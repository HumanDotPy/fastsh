#Requires -Version 7.2
# Build directly from the Blood compiler's LLVM output. No Cargo, Rust host
# executable or accelerator DLL participates in the link.
param([string]$OutputDirectory = 'target/blood')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$package = Join-Path $root 'blood_accel'
$out = Join-Path $root $OutputDirectory
New-Item -ItemType Directory -Path $out -Force | Out-Null
$ir = Join-Path $out ("ir-" + [guid]::NewGuid().ToString('N'))
$spec = Get-Content -Raw -LiteralPath (Join-Path $package 'package.blood')
if ($spec -notmatch 'version:\s*"(\d+\.\d+\.\d+)"') { throw 'Missing Blood package version' }
$version = $Matches[1]
$tuple = $version.Replace('.', ',')
Push-Location $package
try {
    & "$PSScriptRoot/Assert-Blood.ps1"
    blood build fastsh_blood.main --release --emit ir -o $ir
    if ($LASTEXITCODE) { throw 'Blood compilation failed' }
    Set-Location -LiteralPath $ir
    # Blood 0.0.25 emits a parallel bootstrap script and a compiler manifest.
    # Both select the DLL CRT by default. Use the static set for all objects.
    $bootstrap = Get-Content -LiteralPath bootstrap.ps1 -Raw
    if (!$bootstrap.Contains('-Wl,/NODEFAULTLIB:libcmt') -or !$bootstrap.Contains('-lmsvcrt')) {
        throw 'Unrecognized Blood linker settings. Check the static CRT flags.'
    }
    # The 0.0.25 IR bootstrap omits package-specific Windows import libraries.
    $bootstrap = $bootstrap.Replace('-fms-runtime-lib=dll', '-fms-runtime-lib=static').
        Replace('-Wl,/NODEFAULTLIB:libcmt', '-Wl,/NODEFAULTLIB:msvcrt,/DEFAULTLIB:advapi32.lib,/DEFAULTLIB:winhttp.lib,/DEFAULTLIB:shell32.lib').
        Replace('-lmsvcrt', '-llibcmt').Replace('-lucrt', '-llibucrt').Replace('-lvcruntime', '-llibvcruntime')
    Set-Content -LiteralPath bootstrap-static.ps1 -Value $bootstrap -Encoding utf8NoBOM
    $manifest = (Get-Content -LiteralPath MANIFEST.txt -Raw).Replace('-fms-runtime-lib=dll','-fms-runtime-lib=static')
    Set-Content -LiteralPath MANIFEST.txt -Value $manifest -Encoding utf8NoBOM
    Copy-Item -LiteralPath (Join-Path $root 'assets/fastsh.ico') -Destination .
    Copy-Item -LiteralPath (Join-Path $root 'assets/ui.html') -Destination .
    @"
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
 <assemblyIdentity version="$version.0" processorArchitecture="amd64" name="fastsh" type="win32"/>
 <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges>
 <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
 </requestedPrivileges></security></trustInfo>
 <application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">
 <longPathAware>true</longPathAware>
 </windowsSettings></application>
</assembly>
"@ | Set-Content -LiteralPath app.manifest -Encoding utf8NoBOM
    @"
1 ICON "fastsh.ico"
101 RCDATA "ui.html"
1 24 "app.manifest"
1 VERSIONINFO
FILEVERSION $tuple,0
PRODUCTVERSION $tuple,0
FILEOS 0x40004
FILETYPE 1
BEGIN
 BLOCK "StringFileInfo"
 BEGIN
  BLOCK "040904B0"
  BEGIN
   VALUE "FileDescription", "Fastsh command runner and MCP server\0"
   VALUE "FileVersion", "$version\0"
   VALUE "OriginalFilename", "fastsh.exe\0"
   VALUE "ProductName", "fastsh\0"
   VALUE "ProductVersion", "$version\0"
  END
 END
 BLOCK "VarFileInfo"
 BEGIN
  VALUE "Translation", 0x409, 1200
 END
END
"@ | Set-Content -LiteralPath app.rc -Encoding ascii
    llvm-rc /fo blood0.res app.rc
    if ($LASTEXITCODE) { throw 'Windows resource compilation failed' }
    & ./bootstrap-static.ps1
    if ($LASTEXITCODE) { throw 'LLVM compilation failed' }
    Copy-Item -LiteralPath blood0.exe -Destination (Join-Path $out 'fastsh.exe') -Force
} finally {
    Pop-Location
    if ((Test-Path -LiteralPath $ir) -and (Split-Path -Parent (Resolve-Path -LiteralPath $ir).Path) -eq (Resolve-Path -LiteralPath $out).Path) {
        Remove-Item -LiteralPath $ir -Recurse -Force
    }
}
