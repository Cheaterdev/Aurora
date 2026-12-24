<#
.SYNOPSIS
Updates Aurora on the NAS with one command and rolls back when the new
version does not come up.

.DESCRIPTION
Runs from a Windows PC with the OpenSSH client (ssh, scp). In order:

  1. Reads the settings file and refuses a data folder under /mnt/user.
  2. Builds the Linux program and the Windows worker with build-linux.ps1,
     unless -Binary is given.
  3. Checks the running container on the NAS: it must run, and its /data must
     be the data folder of the settings file.
  4. Copies both programs, their .sha256 files and the Dockerfile to the build
     folder on the NAS and builds the image <image>:<short sha> there.
  5. Takes a backup inside the running container and requires its
     "verified" message.
  6. Stops the container, keeps it as <name>-previous, and starts a new one
     from the new image with the settings of the settings file and the same
     /data.
  7. Polls /health for up to 60 seconds and requires the new version in the
     answer and the new image on the container.
  8. On success: tags the new image as latest, removes <name>-previous and
     keeps the newest three image tags.
     On failure: removes the new container, starts the previous one again,
     says so and exits with 1.

Nothing changes on the NAS before step 6 if an earlier step fails. No
password is stored or asked for by this script; ssh asks if no key is set up.

.PARAMETER NasHost
Name or IP address of the NAS.

.PARAMETER User
SSH user on the NAS (on Unraid: root).

.PARAMETER Config
The settings file, a copy of deploy\nas.config.example.json.
Default: deploy\nas.config.json in the repository.

.PARAMETER Binary
An already built aurora-<short sha>-linux-x86_64 with its .sha256 file
beside it, and in the same folder aurora-worker-<short sha>-windows-x86_64.exe
with its own. When given, nothing is built.

.PARAMETER Commit
The commit to build when -Binary is not given. Default: HEAD.

.PARAMETER Version
The version /health must report. Default: read from Cargo.toml at the
program's commit.

.PARAMETER OutDir
Output folder passed to build-linux.ps1. Default: D:\aurora-build\out.

.PARAMETER DryRun
Prints every command, local and on the NAS, without running any.

.PARAMETER SshCommand
The ssh program. Default: ssh. The script test passes a stub.

.PARAMETER ScpCommand
The scp program. Default: scp. The script test passes a stub.

.EXAMPLE
.\scripts\deploy-nas.ps1 -NasHost tower -User root -DryRun
.\scripts\deploy-nas.ps1 -NasHost tower -User root
.\scripts\deploy-nas.ps1 -NasHost 192.168.1.20 -User root -Binary D:\aurora-build\out\aurora-61a563a-linux-x86_64
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$NasHost,
    [Parameter(Mandatory = $true)][string]$User,
    [string]$Config = (Join-Path (Split-Path $PSScriptRoot -Parent) 'deploy\nas.config.json'),
    [string]$Binary,
    [string]$Commit = 'HEAD',
    [string]$Version,
    [string]$OutDir = 'D:\aurora-build\out',
    [switch]$DryRun,
    [string]$SshCommand = 'ssh',
    [string]$ScpCommand = 'scp'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$HealthSeconds = 60
$KeepTags = 3
$DbInContainer = '/data/aurora.db'

function Stop-Deploy([string]$Message) {
    Write-Host "deploy-nas: $Message" -ForegroundColor Red
    exit 1
}

function Write-Step([string]$Message) {
    Write-Host ''
    Write-Host "==> $Message" -ForegroundColor Cyan
}

# Remote commands are passed to ssh as one argument. Windows PowerShell mangles
# double quotes inside native arguments, so every value is single-quoted and
# values holding quotes or line breaks are refused when the settings are read.
function ConvertTo-ShArg([string]$Value) {
    return "'" + $Value + "'"
}

function Test-SafeValue([string]$Value) {
    return -not ($Value -match "['`"\r\n\\]")
}

function Test-UnderMntUser([string]$Path) {
    $p = ($Path -replace '/+', '/').TrimEnd('/')
    return $p -eq '/mnt/user' -or $p.StartsWith('/mnt/user/')
}

$Target = "$User@$NasHost"

function Invoke-Nas([string]$Command) {
    Write-Host "  ssh $Target $Command" -ForegroundColor DarkGray
    if ($DryRun) { return [pscustomobject]@{ Ok = $true; Out = '' } }
    $out = & $SshCommand $Target $Command
    $ok = $LASTEXITCODE -eq 0
    return [pscustomobject]@{ Ok = $ok; Out = (@($out) -join "`n").Trim() }
}

function Copy-ToNas([string[]]$Files, [string]$Dir) {
    $dest = "${Target}:$Dir/"
    Write-Host ("  scp " + (($Files | ForEach-Object { "`"$_`"" }) -join ' ') + " $dest") -ForegroundColor DarkGray
    if ($DryRun) { return $true }
    & $ScpCommand @Files $dest
    return $LASTEXITCODE -eq 0
}

# --- 1. Settings. ---

if (-not (Test-Path -LiteralPath $Config -PathType Leaf)) {
    Stop-Deploy "The settings file $Config was not found. Copy deploy\nas.config.example.json to deploy\nas.config.json and edit it, or pass -Config <file>."
}
try {
    $settings = Get-Content -LiteralPath $Config -Raw | ConvertFrom-Json
} catch {
    Stop-Deploy "The settings file $Config is not valid JSON: $($_.Exception.Message)"
}

function Get-Setting([string]$Name, [string]$Pattern, [bool]$Required = $true) {
    $prop = $settings.PSObject.Properties[$Name]
    if (-not $prop -or $null -eq $prop.Value -or "$($prop.Value)" -eq '') {
        if ($Required) { Stop-Deploy "The settings file has no '$Name'." }
        return ''
    }
    $value = "$($prop.Value)"
    if (-not (Test-SafeValue $value) -or $value -notmatch $Pattern) {
        Stop-Deploy "The setting '$Name' ('$value') is not allowed here."
    }
    return $value
}

$namePattern = '^[A-Za-z0-9][A-Za-z0-9_.-]*$'
$pathPattern = '^/[A-Za-z0-9_./-]*$'
$containerName = Get-Setting 'containerName' $namePattern
$image = Get-Setting 'image' '^[a-z0-9][a-z0-9._/-]*$'
$buildDir = Get-Setting 'buildDir' $pathPattern
$dataDir = Get-Setting 'dataDir' $pathPattern
$backupDir = Get-Setting 'backupDir' $pathPattern $false
$hostPort = Get-Setting 'hostPort' '^[0-9]{1,5}$'

$envPairs = @()
$envProp = $settings.PSObject.Properties['env']
if ($envProp -and $null -ne $envProp.Value) {
    foreach ($p in $envProp.Value.PSObject.Properties) {
        if ($p.Name -notmatch '^[A-Za-z_][A-Za-z0-9_]*$') { Stop-Deploy "The variable name '$($p.Name)' is not allowed." }
        $v = "$($p.Value)"
        if (-not (Test-SafeValue $v)) { Stop-Deploy "The value of $($p.Name) holds a quote, a backslash or a line break." }
        $envPairs += "$($p.Name)=$v"
    }
}

if (Test-UnderMntUser $dataDir) {
    Stop-Deploy "The data folder $dataDir is under /mnt/user. The database must not live on Unraid's user share (see docs/nas.md); use /mnt/cache/appdata/... or another pool path."
}

$previousName = "$containerName-previous"
$qName = ConvertTo-ShArg $containerName
$qPrevious = ConvertTo-ShArg $previousName
$qBuildDir = ConvertTo-ShArg $buildDir

if ($DryRun) {
    Write-Host 'Dry run: every command is printed and none is run.' -ForegroundColor Yellow
}

# --- 2. The Linux program. ---

$repo = Split-Path $PSScriptRoot -Parent

if ($Binary) {
    Write-Step "Using the program $Binary"
    if (-not $DryRun -and -not (Test-Path -LiteralPath $Binary -PathType Leaf)) { Stop-Deploy "$Binary was not found." }
    $Binary = [System.IO.Path]::GetFullPath($Binary)
} else {
    $sha = & git -C $repo rev-parse --verify --quiet "$Commit^{commit}"
    if ($LASTEXITCODE -ne 0 -or -not $sha) { Stop-Deploy "'$Commit' is not a commit in $repo." }
    $short = & git -C $repo rev-parse --short $sha
    $Binary = Join-Path ([System.IO.Path]::GetFullPath($OutDir)) "aurora-$short-linux-x86_64"
    Write-Step "Building the Linux program for $short"
    $buildScript = Join-Path $PSScriptRoot 'build-linux.ps1'
    Write-Host "  & `"$buildScript`" -Commit $sha -OutDir `"$OutDir`"" -ForegroundColor DarkGray
    if (-not $DryRun) {
        $builtWorker = Join-Path (Split-Path $Binary) "aurora-worker-$short-windows-x86_64.exe"
        if ((Test-Path -LiteralPath $Binary -PathType Leaf) -and (Test-Path -LiteralPath $builtWorker -PathType Leaf)) {
            Write-Host "  $Binary and its worker already exist; they are used as they are."
        } else {
            & $buildScript -Commit $sha -OutDir $OutDir
            if ($LASTEXITCODE -ne 0) { Stop-Deploy 'The Linux build failed; nothing on the NAS was touched.' }
        }
    }
}

$binaryName = Split-Path $Binary -Leaf
if ($binaryName -notmatch '^aurora-([0-9a-f]{7,40})-linux-x86_64$') {
    Stop-Deploy "$binaryName is not named aurora-<short sha>-linux-x86_64 as build-linux.ps1 names it."
}
$tag = $Matches[1]
$shaFile = "$Binary.sha256"
if (-not $DryRun -and -not (Test-Path -LiteralPath $shaFile -PathType Leaf)) { Stop-Deploy "$shaFile was not found beside the program." }
$workerName = "aurora-worker-$tag-windows-x86_64.exe"
$worker = Join-Path (Split-Path $Binary) $workerName
foreach ($file in @($worker, "$worker.sha256")) {
    if (-not $DryRun -and -not (Test-Path -LiteralPath $file -PathType Leaf)) { Stop-Deploy "$file was not found beside the program." }
}

if (-not $Version) {
    # Windows PowerShell turns redirected stderr of a native program into a
    # terminating error under 'Stop'; a missing commit must give our message.
    $ErrorActionPreference = 'Continue'
    $cargoToml = & git -C $repo show "${tag}:Cargo.toml" 2>$null
    $gitExit = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($gitExit -ne 0 -or -not $cargoToml) {
        Stop-Deploy "Cannot read Cargo.toml at commit $tag to learn the version; pass -Version <version>."
    }
    $text = @($cargoToml) -join "`n"
    if ($text -notmatch '(?ms)^\[workspace\.package\][^\[]*?^version\s*=\s*"([^"]+)"') {
        Stop-Deploy "No version in [workspace.package] of Cargo.toml at commit $tag; pass -Version <version>."
    }
    $Version = $Matches[1]
}

$newImage = "${image}:$tag"
$qNewImage = ConvertTo-ShArg $newImage
Write-Host "  new image: $newImage, version $Version"

# --- 3. The running container. ---

Write-Step "Checking the container $containerName on $NasHost"
$previousImage = '<the current image>'
$inspect = Invoke-Nas "docker inspect --format '{{.Config.Image}}|{{.State.Running}}|{{json .Mounts}}' $qName"
if (-not $DryRun) {
    if (-not $inspect.Ok) { Stop-Deploy "There is no container $containerName on $NasHost (or ssh failed). Install it first as docs/nas.md describes." }
    $parts = $inspect.Out.Split('|', 3)
    if ($parts.Count -ne 3) { Stop-Deploy "Unexpected answer from docker inspect: $($inspect.Out)" }
    $previousImage = $parts[0]
    if ($parts[1] -ne 'true') { Stop-Deploy "The container $containerName is not running; start it first, so the backup can be taken." }
    try { $mounts = $parts[2] | ConvertFrom-Json } catch { Stop-Deploy "Cannot read the mounts of $containerName." }
    $source = $null
    # Windows PowerShell hands a JSON array down the pipeline as one object;
    # foreach enumerates it.
    foreach ($m in $mounts) {
        if ($m.Destination -eq '/data') { $source = "$($m.Source)"; break }
    }
    if (-not $source) { Stop-Deploy "The container $containerName has no /data mount." }
    if (Test-UnderMntUser $source) { Stop-Deploy "The container's /data is $source, under /mnt/user. Move the database to /mnt/cache/appdata first (see docs/nas.md)." }
    if ($source.TrimEnd('/') -ne $dataDir.TrimEnd('/')) {
        Stop-Deploy "The container's /data is $source but the settings file says $dataDir. Make them agree before updating."
    }
}
$leftover = Invoke-Nas "docker container inspect $qPrevious >/dev/null 2>&1 && echo exists || echo absent"
if (-not $DryRun -and $leftover.Out -ne 'absent') {
    Stop-Deploy "A container $previousName exists, left by an earlier update. Check which one should run, remove the other (docker rm), then try again."
}
Write-Host "  running image: $previousImage"

# --- 4. Copy and build the image. ---

Write-Step "Copying the program to $buildDir and building $newImage"
$r = Invoke-Nas "mkdir -p $qBuildDir"
if (-not $r.Ok) { Stop-Deploy "Could not create $buildDir on the NAS." }
$dockerfile = Join-Path $repo 'deploy\Dockerfile'
if (-not (Copy-ToNas @($Binary, $shaFile, $worker, "$worker.sha256", $dockerfile) $buildDir)) { Stop-Deploy 'Copying to the NAS failed; nothing was changed there.' }
$r = Invoke-Nas "cd $qBuildDir && sha256sum -c $(ConvertTo-ShArg "$binaryName.sha256") && cp $(ConvertTo-ShArg $binaryName) aurora && sha256sum -c $(ConvertTo-ShArg "$workerName.sha256") && cp $(ConvertTo-ShArg $workerName) aurora-worker.exe && docker build -t $qNewImage ."
if (-not $r.Ok) { Stop-Deploy "The checksum check or the image build failed on the NAS; the running container was not touched." }

# --- 5. Backup. ---

Write-Step 'Taking a backup in the running container'
$r = Invoke-Nas "docker exec $qName aurora backup --db $DbInContainer"
if (-not $DryRun) {
    if ($r.Out) { Write-Host "  $($r.Out)" }
    if (-not $r.Ok -or $r.Out -notmatch 'Backup written to .+ and verified') {
        Stop-Deploy 'The backup did not report "verified"; the update stopped before touching the running container.'
    }
}

# --- 6. Replace the container. ---

$runArgs = @('docker run -d', "--name $qName", '--restart unless-stopped', '--stop-timeout 60', "-p ${hostPort}:8787", "-v $(ConvertTo-ShArg $dataDir):/data")
if ($backupDir) { $runArgs += "-v $(ConvertTo-ShArg $backupDir):/backups" }
foreach ($pair in $envPairs) { $runArgs += "-e $(ConvertTo-ShArg $pair)" }
$runArgs += $qNewImage
$runCommand = $runArgs -join ' '

function Undo-Update([string]$Reason) {
    Write-Step "Rolling back: $Reason"
    $logs = Invoke-Nas "docker logs --tail 40 $qName"
    if ($logs.Out) { Write-Host $logs.Out }
    Invoke-Nas "docker rm -f $qName" | Out-Null
    $renamed = Invoke-Nas "docker rename $qPrevious $qName"
    $started = Invoke-Nas "docker start $qName"
    if ($DryRun) { return }
    if (-not $renamed.Ok -or -not $started.Ok) {
        Stop-Deploy "Update failed ($Reason) AND the rollback failed. The previous container may still be named $previousName; start it by hand: docker rename $previousName $containerName; docker start $containerName"
    }
    Stop-Deploy "Update failed ($Reason). The previous version ($previousImage) runs again as $containerName. The new image $newImage is left on the NAS for inspection."
}

Write-Step "Replacing the container with $newImage"
$r = Invoke-Nas "docker stop -t 60 $qName && docker rename $qName $qPrevious"
if (-not $r.Ok) {
    Invoke-Nas "docker start $qName" | Out-Null
    Stop-Deploy "Stopping or renaming $containerName failed; it was started again."
}
$r = Invoke-Nas $runCommand
if (-not $r.Ok) { Undo-Update 'the new container did not start' }

# --- 7. Health. ---

Write-Step "Waiting up to $HealthSeconds seconds for /health to report version $Version"
$url = "http://127.0.0.1:$hostPort/health"
$poll = 'end=$(($(date +%s)+' + $HealthSeconds + ')); while [ $(date +%s) -lt $end ]; do curl -fsS --max-time 3 ' + $url + ' 2>/dev/null && exit 0; sleep 2; done; exit 1'
$health = Invoke-Nas $poll
$healthy = $DryRun
if (-not $DryRun) {
    if (-not $health.Ok) {
        Undo-Update "/health did not answer within $HealthSeconds seconds"
    }
    Write-Host "  $($health.Out)"
    try { $answer = $health.Out | ConvertFrom-Json } catch { $answer = $null }
    $reported = if ($answer -and $answer.PSObject.Properties['version']) { "$($answer.version)" } else { '' }
    if (-not $answer -or "$($answer.status)" -ne 'ok' -or $reported -ne $Version) {
        Undo-Update "/health answered '$($health.Out)', not status ok with version $Version"
    }
    $imageCheck = Invoke-Nas "docker inspect --format '{{.Config.Image}}' $qName"
    if (-not $imageCheck.Ok -or $imageCheck.Out -ne $newImage) {
        Undo-Update "the container runs $($imageCheck.Out), not $newImage"
    }
    $healthy = $true
}
if ($DryRun) {
    Write-Host '  If /health fails or reports another version, the rollback runs:' -ForegroundColor Yellow
    Undo-Update 'shown for the dry run only'
}

# --- 8. Tidy up. ---

Write-Step "Keeping $newImage as latest and the newest $KeepTags tags"
$r = Invoke-Nas "docker tag $qNewImage $(ConvertTo-ShArg "${image}:latest") && docker rm $qPrevious"
if (-not $DryRun -and -not $r.Ok) { Write-Host "deploy-nas: tagging latest or removing $previousName failed; the new version runs. Remove $previousName by hand." -ForegroundColor Yellow }
$list = Invoke-Nas "docker images $(ConvertTo-ShArg $image) --format '{{.Tag}}'"
if ($DryRun) {
    Write-Host "  ssh $Target docker rmi <every $image tag after the newest $KeepTags, never latest or $tag>" -ForegroundColor DarkGray
} elseif ($list.Ok) {
    # docker images lists the newest first.
    $tags = @($list.Out -split "`n" | ForEach-Object { $_.Trim() } | Where-Object { $_ -and $_ -ne 'latest' -and $_ -ne '<none>' -and $_ -ne $tag })
    $old = @($tags | Select-Object -Skip ($KeepTags - 1))
    if ($old.Count -gt 0) {
        $rm = Invoke-Nas ('docker rmi ' + (($old | ForEach-Object { ConvertTo-ShArg "${image}:$_" }) -join ' '))
        if (-not $rm.Ok) { Write-Host 'deploy-nas: removing old image tags failed; they stay on the NAS.' -ForegroundColor Yellow }
    }
}

Write-Host ''
if ($DryRun) {
    Write-Host 'Dry run finished; nothing was run.' -ForegroundColor Green
} elseif ($healthy) {
    Write-Host "Updated: $containerName runs $newImage (version $Version). Previous image: $previousImage." -ForegroundColor Green
}
exit 0
