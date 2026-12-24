#Requires -Version 7.2
# Exercise the release binary through one persistent MCP process. All writes
# (including global and worktree Git configuration) stay inside the fixture.
param([Parameter(Mandatory)][string]$ExePath)
$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path -LiteralPath $ExePath).Path
$fixture = (New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) "fastsh-profile-$([guid]::NewGuid())")).FullName
$repo = (New-Item -ItemType Directory -Path "$fixture/repo").FullName
$server = [Diagnostics.Process]::new()

function New-FixtureProcess([string]$File) {
    $info = [Diagnostics.ProcessStartInfo]::new($File)
    $info.WorkingDirectory = $repo
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.StandardOutputEncoding = [Text.Encoding]::UTF8
    foreach ($key in @($info.Environment.Keys)) {
        if ($key -like 'GIT_*') { $info.Environment.Remove($key) | Out-Null }
    }
    $info.Environment['HOME'] = $fixture
    $info.Environment['USERPROFILE'] = $fixture
    $info.Environment['XDG_CONFIG_HOME'] = "$fixture/xdg"
    $info.Environment['FASTSH_NO_METRICS'] = '1'
    return $info
}

function Invoke-FixtureGit([string]$Command) {
    $info = New-FixtureProcess 'git.exe'
    $info.Arguments = $Command
    $git = [Diagnostics.Process]::Start($info)
    try {
        $output = $git.StandardOutput.ReadToEndAsync()
        if (!$git.WaitForExit(15000)) { $git.Kill($true); throw "Git timeout on $Command" }
        if ($git.ExitCode) { throw "Git failed on $Command" }
        return $output.Result.Replace([string][char]13, '').TrimEnd([char]10)
    } finally { $git.Dispose() }
}

function Invoke-FixtureRpc([string]$Method, [hashtable]$Params) {
    $script:sequence++
    $msg = @{ jsonrpc = '2.0'; method = $Method; params = $Params }
    if ($Method -ne 'notifications/initialized') { $msg.id = $script:sequence }
    $server.StandardInput.WriteLine(($msg | ConvertTo-Json -Compress -Depth 8))
    if (!$msg.id) { return }
    $line = $server.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(15)).GetAwaiter().GetResult()
    $reply = $line | ConvertFrom-Json
    if ($reply.id -ne $msg.id -or $reply.error -or $reply.result.isError) { throw "MCP request $($msg.id) failed" }
    return $reply.result
}

function Test-FixturePhase([string]$Phase) {
    foreach ($command in 'status --porcelain','log -1 --oneline','rev-parse --short HEAD','ls-files','branch --show-current') {
        $expected = Invoke-FixtureGit $command
        foreach ($sample in 1..2) {
            $reply = Invoke-FixtureRpc 'tools/call' @{name='run'; arguments=@{cmd="git $command"; cwd=$repo; max_output_bytes=0}}
            $lines = $reply.content[0].text.Replace([string][char]13, '').TrimEnd([char]10).Split([char]10)
            if ($lines[-1] -notmatch '^\[.*ms.*\]$') { throw "Missing timing footer for $command" }
            $actual = ($lines | Select-Object -SkipLast 1) -join [char]10
            if ($actual.TrimEnd([char]10) -cne $expected) { throw "$Phase sample $sample disagreed with Git for $command" }
        }
    }
}

try {
    foreach ($cmd in 'init -q -b main','config user.name Test','config user.email test@example.invalid') {
        Invoke-FixtureGit $cmd | Out-Null
    }
    [IO.File]::WriteAllText("$repo/a", 'tracked')
    Invoke-FixtureGit 'add a' | Out-Null
    Invoke-FixtureGit 'commit -qm fixture' | Out-Null
    [IO.File]::WriteAllText("$repo/b", 'untracked')
    $server.StartInfo = New-FixtureProcess $exe
    $server.StartInfo.Arguments = 'mcp'
    $server.StartInfo.RedirectStandardInput = $true
    $server.StartInfo.StandardInputEncoding = [Text.UTF8Encoding]::new($false)
    $started = $server.Start()
    $script:sequence = 0
    Invoke-FixtureRpc 'initialize' @{protocolVersion='2024-11-05'; capabilities=@{}; clientInfo=@{name='profile';version='1'}} | Out-Null
    Invoke-FixtureRpc 'notifications/initialized' @{}
    Test-FixturePhase 'baseline'
    $config = "$fixture/.gitconfig"
    [IO.File]::WriteAllLines($config, [string[]]@('[status]', 'showUntrackedFiles=no', '[core]', 'abbrev=12', '[log]', 'decorate=always'))
    Test-FixturePhase 'global config created'
    [IO.File]::WriteAllLines($config, [string[]]@('[include]', 'path=optional'))
    Test-FixturePhase 'missing include'
    [IO.File]::WriteAllLines("$fixture/optional", [string[]]@('[core]', 'abbrev=11'))
    Test-FixturePhase 'include created'
    Remove-Item -LiteralPath $config
    Test-FixturePhase 'global config removed'
    Invoke-FixtureGit 'config extensions.worktreeConfig true' | Out-Null
    Invoke-FixtureGit 'config --worktree status.showUntrackedFiles no' | Out-Null
    Test-FixturePhase 'worktree config created'
    Invoke-FixtureGit 'config --worktree --unset status.showUntrackedFiles' | Out-Null
    Invoke-FixtureGit 'config --unset extensions.worktreeConfig' | Out-Null
    Test-FixturePhase 'worktree config removed'
    Write-Host '[OK] 70 MCP responses matched Git across seven configuration states'
} finally {
    try {
        if ($started -and !$server.HasExited) {
            $server.StandardInput.Close()
            if (!$server.WaitForExit(3000)) { $server.Kill($true); $server.WaitForExit() }
        }
    } finally {
        $server.Dispose()
        $path = Get-Item -LiteralPath $fixture
        if ($path.Parent.FullName -eq [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetTempPath()) -and $path.Name -like 'fastsh-profile-*') {
            Remove-Item -LiteralPath $path.FullName -Recurse -Force
        }
    }
}
