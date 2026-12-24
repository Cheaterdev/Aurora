<#
.SYNOPSIS
Tests deploy-nas.ps1 against a fake NAS: a temporary folder and stand-ins for
ssh and scp (scripts\fake-nas). No NAS, Docker or network is needed.

.DESCRIPTION
Each case runs deploy-nas.ps1 in its own PowerShell process and checks its
exit code and the commands the stand-ins received, in order. Prints one line
per case and exits with 1 if any case failed.

.EXAMPLE
.\scripts\deploy-nas-test.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$deploy = Join-Path $PSScriptRoot 'deploy-nas.ps1'
$sshStub = Join-Path $PSScriptRoot 'fake-nas\ssh.ps1'
$scpStub = Join-Path $PSScriptRoot 'fake-nas\scp.ps1'
$powershell = (Get-Process -Id $PID).Path

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("aurora-deploy-test-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null

$binary = Join-Path $work 'aurora-abc1234-linux-x86_64'
[System.IO.File]::WriteAllText($binary, 'not really a program')
$hash = (Get-FileHash -LiteralPath $binary -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText("$binary.sha256", "$hash  aurora-abc1234-linux-x86_64`n")

$badBinary = Join-Path $work 'bad\aurora-bad1234-linux-x86_64'
New-Item -ItemType Directory -Path (Split-Path $badBinary) | Out-Null
[System.IO.File]::WriteAllText($badBinary, 'one content')
[System.IO.File]::WriteAllText("$badBinary.sha256", ('0' * 64) + "  aurora-bad1234-linux-x86_64`n")

# Each program has its Windows worker beside it.
foreach ($program in @($binary, $badBinary)) {
    $short = (Split-Path $program -Leaf) -replace '^aurora-([0-9a-f]+)-.*$', '$1'
    $workerName = "aurora-worker-$short-windows-x86_64.exe"
    $worker = Join-Path (Split-Path $program) $workerName
    [System.IO.File]::WriteAllText($worker, 'not really a worker')
    $workerHash = (Get-FileHash -LiteralPath $worker -Algorithm SHA256).Hash.ToLowerInvariant()
    [System.IO.File]::WriteAllText("$worker.sha256", "$workerHash  $workerName`n")
}

$exampleConfig = Join-Path (Split-Path $PSScriptRoot -Parent) 'deploy\nas.config.example.json'

function New-Config([string]$DataDir) {
    $c = Get-Content -LiteralPath $exampleConfig -Raw | ConvertFrom-Json
    if ($DataDir) { $c.dataDir = $DataDir }
    $path = Join-Path $work ("config-" + [guid]::NewGuid().ToString('N') + '.json')
    [System.IO.File]::WriteAllText($path, ($c | ConvertTo-Json -Depth 5))
    return $path
}

$goodHealth = '{"status":"ok","schema_version":67,"version":"9.9.9"}'
$oldHealth = '{"status":"ok","schema_version":66,"version":"0.0.1"}'
$tags = 'abc1234,latest,3333333,2222222,1111111'

function Invoke-Case([hashtable]$Fake, [string[]]$Extra, [string]$Config) {
    $root = Join-Path $work ("nas-" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $root | Out-Null
    $log = Join-Path $root 'calls.log'
    New-Item -ItemType File -Path $log | Out-Null
    $names = 'FAKE_NAS_IMAGE', 'FAKE_NAS_DATA', 'FAKE_NAS_BACKUP', 'FAKE_NAS_HEALTH', 'FAKE_NAS_TAGS'
    foreach ($n in $names) { Remove-Item "Env:$n" -ErrorAction SilentlyContinue }
    $env:FAKE_NAS_ROOT = $root
    $env:FAKE_NAS_LOG = $log
    foreach ($k in $Fake.Keys) { Set-Item "Env:$k" $Fake[$k] }
    if (-not $Config) { $Config = New-Config '' }
    $argList = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $deploy,
        '-NasHost', 'tower', '-User', 'root', '-Config', $Config, '-Version', '9.9.9',
        '-SshCommand', $sshStub, '-ScpCommand', $scpStub) + $Extra
    # Windows PowerShell turns a child's stderr into a terminating error under 'Stop'.
    $ErrorActionPreference = 'Continue'
    $output = & $powershell @argList 2>&1 | Out-String
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    return [pscustomobject]@{
        Code = $code
        Output = $output
        Calls = @(Get-Content -LiteralPath $log)
        Root = $root
    }
}

$failures = 0
function Test-Case([string]$Name, [scriptblock]$Check) {
    $problems = @(& $Check)
    if ($problems.Count -eq 0) {
        Write-Host "ok    $Name" -ForegroundColor Green
    } else {
        $script:failures++
        Write-Host "FAIL  $Name" -ForegroundColor Red
        foreach ($p in $problems) { Write-Host "      $p" }
    }
}

# Returns a problem for each pattern not found after the previous one.
function Test-Order([string[]]$Calls, [string[]]$Patterns) {
    $at = -1
    foreach ($p in $Patterns) {
        $found = -1
        for ($i = $at + 1; $i -lt $Calls.Count; $i++) {
            if ($Calls[$i] -like $p) { $found = $i; break }
        }
        if ($found -lt 0) { "missing, or out of order: $p"; return }
        $at = $found
    }
}

function Test-Absent([string[]]$Calls, [string[]]$Patterns) {
    foreach ($p in $Patterns) {
        if (@($Calls | Where-Object { $_ -like $p }).Count -gt 0) { "should not run: $p" }
    }
}

function Show-Run($Run) {
    "exit code $($Run.Code)"
    "calls:"
    $Run.Calls | ForEach-Object { "  $_" }
    "output:"
    $Run.Output -split "`n" | ForEach-Object { "  $_" }
}

$rollback = @(
    "ssh docker logs --tail 40 'aurora'",
    "ssh docker rm -f 'aurora'",
    "ssh docker rename 'aurora-previous' 'aurora'",
    "ssh docker start 'aurora'"
)
$replace = @(
    "ssh docker stop -t 60 'aurora' && docker rename 'aurora' 'aurora-previous'",
    "ssh docker run -d --name 'aurora' *-v '/mnt/cache/appdata/aurora':/data*'localhost/aurora:abc1234'",
    'ssh end=*curl -fsS*http://127.0.0.1:8787/health*'
)

try {
    $run = Invoke-Case @{ FAKE_NAS_HEALTH = $goodHealth; FAKE_NAS_TAGS = $tags } @('-Binary', $binary)
    Test-Case 'update: every step in order, latest tagged, three tags kept' {
        if ($run.Code -ne 0) { Show-Run $run; return }
        Test-Order $run.Calls (@(
            "ssh docker inspect --format '{{.Config.Image}}|*' 'aurora'",
            "ssh docker container inspect 'aurora-previous'*",
            "ssh mkdir -p '/mnt/cache/appdata/aurora-image'",
            'scp aurora-abc1234-linux-x86_64 aurora-abc1234-linux-x86_64.sha256 aurora-worker-abc1234-windows-x86_64.exe aurora-worker-abc1234-windows-x86_64.exe.sha256 Dockerfile -> root@tower:/mnt/cache/appdata/aurora-image/',
            "ssh cd '/mnt/cache/appdata/aurora-image' && sha256sum -c *docker build -t 'localhost/aurora:abc1234' .",
            "ssh docker exec 'aurora' aurora backup --db /data/aurora.db"
        ) + $replace + @(
            "ssh docker inspect --format '{{.Config.Image}}' 'aurora'",
            "ssh docker tag 'localhost/aurora:abc1234' 'localhost/aurora:latest' && docker rm 'aurora-previous'",
            "ssh docker images 'localhost/aurora'*",
            "ssh docker rmi 'localhost/aurora:1111111'"
        ))
        Test-Absent $run.Calls @("ssh docker rename 'aurora-previous' 'aurora'", "ssh docker rmi *2222222*", "ssh docker rmi *3333333*")
        if (-not (Test-Path -LiteralPath (Join-Path $run.Root 'mnt\cache\appdata\aurora-image\aurora'))) { 'the program was not copied to aurora in the build folder' }
        if (-not (Test-Path -LiteralPath (Join-Path $run.Root 'mnt\cache\appdata\aurora-image\aurora-worker.exe'))) { 'the worker was not copied to aurora-worker.exe in the build folder' }
    }

    $run = Invoke-Case @{ FAKE_NAS_HEALTH = $oldHealth; FAKE_NAS_TAGS = $tags } @('-Binary', $binary)
    Test-Case 'rollback: /health reports another version' {
        if ($run.Code -eq 0) { 'exit code was 0'; Show-Run $run; return }
        Test-Order $run.Calls ($replace + $rollback)
        Test-Absent $run.Calls @('ssh docker tag *', 'ssh docker rmi *')
        if ($run.Output -notmatch 'previous version \(localhost/aurora:1111111\) runs again') { 'the output does not say the previous version runs again' }
    }

    $run = Invoke-Case @{ FAKE_NAS_HEALTH = 'none' } @('-Binary', $binary)
    Test-Case 'rollback: /health does not answer' {
        if ($run.Code -eq 0) { 'exit code was 0'; Show-Run $run; return }
        Test-Order $run.Calls ($replace + $rollback)
        Test-Absent $run.Calls @('ssh docker tag *', "ssh docker inspect --format '{{.Config.Image}}' *")
    }

    $run = Invoke-Case @{ FAKE_NAS_HEALTH = $goodHealth; FAKE_NAS_BACKUP = 'unverified' } @('-Binary', $binary)
    Test-Case 'stops before touching the container when the backup is not verified' {
        if ($run.Code -eq 0) { 'exit code was 0'; Show-Run $run; return }
        Test-Order $run.Calls @("ssh docker exec 'aurora' aurora backup *")
        Test-Absent $run.Calls @('ssh docker stop *', 'ssh docker run *')
    }

    $run = Invoke-Case @{ FAKE_NAS_HEALTH = $goodHealth } @('-Binary', $badBinary)
    Test-Case 'stops when the checksum does not match on the NAS' {
        if ($run.Code -eq 0) { 'exit code was 0'; Show-Run $run; return }
        Test-Absent $run.Calls @('ssh docker exec *', 'ssh docker stop *', 'ssh docker run *')
    }

    $run = Invoke-Case @{} @('-Binary', $binary) (New-Config '/mnt/user/appdata/aurora')
    Test-Case 'refuses a data folder under /mnt/user in the settings, before any ssh' {
        if ($run.Code -eq 0) { 'exit code was 0'; Show-Run $run; return }
        if ($run.Calls.Count -ne 0) { "ssh or scp ran: $($run.Calls -join '; ')" }
        if ($run.Output -notmatch '/mnt/user') { 'the output does not name /mnt/user' }
    }

    $run = Invoke-Case @{ FAKE_NAS_DATA = '/mnt/user/appdata/aurora' } @('-Binary', $binary)
    Test-Case "refuses when the running container's /data is under /mnt/user" {
        if ($run.Code -eq 0) { 'exit code was 0'; Show-Run $run; return }
        Test-Absent $run.Calls @('ssh mkdir *', 'scp *', 'ssh docker stop *')
    }

    $run = Invoke-Case @{} @('-Binary', $binary, '-DryRun')
    Test-Case 'dry run prints every command and runs none' {
        if ($run.Code -ne 0) { Show-Run $run; return }
        if ($run.Calls.Count -ne 0) { "ssh or scp ran: $($run.Calls -join '; ')" }
        $expected = @(
            "docker inspect --format '{{.Config.Image}}|",
            'scp "',
            "docker build -t 'localhost/aurora:abc1234' .",
            "docker exec 'aurora' aurora backup --db /data/aurora.db",
            "docker stop -t 60 'aurora'",
            "docker run -d --name 'aurora'",
            '127.0.0.1:8787/health',
            "docker rename 'aurora-previous' 'aurora'",
            "docker tag 'localhost/aurora:abc1234' 'localhost/aurora:latest'",
            'docker rmi'
        )
        foreach ($e in $expected) {
            if (-not $run.Output.Contains($e)) { "the dry run does not print: $e" }
        }
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "$failures case(s) failed." -ForegroundColor Red
    exit 1
}
Write-Host 'All cases passed.' -ForegroundColor Green
exit 0
