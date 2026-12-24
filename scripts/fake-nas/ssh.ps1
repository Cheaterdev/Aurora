<#
Stand-in for ssh, used by deploy-nas-test.ps1 so no NAS is needed. It logs
every command to $env:FAKE_NAS_LOG and answers the commands deploy-nas.ps1
sends the way the NAS would, inside the folder $env:FAKE_NAS_ROOT. The answers
are steered by environment variables:

  FAKE_NAS_IMAGE   image of the running container (localhost/aurora:1111111)
  FAKE_NAS_DATA    source of the container's /data (/mnt/cache/appdata/aurora)
  FAKE_NAS_BACKUP  ok, or anything else for a backup without "verified"
  FAKE_NAS_HEALTH  the /health answer, or "none" for no answer
  FAKE_NAS_TAGS    image tags, newest first, separated by commas
#>
$ErrorActionPreference = 'Stop'

$root = $env:FAKE_NAS_ROOT
$command = ($args | Select-Object -Skip 1) -join ' '
Add-Content -LiteralPath $env:FAKE_NAS_LOG -Value "ssh $command"

function Get-Or([string]$Value, [string]$Default) {
    if ($Value) { return $Value } else { return $Default }
}

function Get-LocalPath([string]$NasPath) {
    return Join-Path $root ($NasPath.TrimStart('/') -replace '/', '\')
}

$stateFile = Join-Path $root 'running-image.txt'

switch -regex ($command) {
    "^docker inspect --format '\{\{\.Config\.Image\}\}\|" {
        $image = Get-Or $env:FAKE_NAS_IMAGE 'localhost/aurora:1111111'
        $data = Get-Or $env:FAKE_NAS_DATA '/mnt/cache/appdata/aurora'
        '{0}|true|[{{"Type":"bind","Source":"{1}","Destination":"/data"}},{{"Type":"bind","Source":"/mnt/user/backups/aurora","Destination":"/backups"}}]' -f $image, $data
        exit 0
    }
    "^docker inspect --format '\{\{\.Config\.Image\}\}' " {
        Get-Content -LiteralPath $stateFile -Raw | ForEach-Object { $_.Trim() }
        exit 0
    }
    '^docker container inspect ' { 'absent'; exit 0 }
    "^mkdir -p '([^']+)'$" {
        New-Item -ItemType Directory -Force -Path (Get-LocalPath $Matches[1]) | Out-Null
        exit 0
    }
    "^cd '([^']+)' && sha256sum -c '([^']+)' && cp '([^']+)' aurora && sha256sum -c '([^']+)' && cp '([^']+)' aurora-worker\.exe && docker build -t '([^']+)' \.$" {
        $dir = Get-LocalPath $Matches[1]
        foreach ($list in @($Matches[2], $Matches[4])) {
            $line = (Get-Content -LiteralPath (Join-Path $dir $list) -Raw).Trim()
            $expected, $name = $line -split '\s+', 2
            $actual = (Get-FileHash -LiteralPath (Join-Path $dir $name) -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actual -ne $expected) { "${name}: FAILED"; exit 1 }
            "${name}: OK"
        }
        Copy-Item -LiteralPath (Join-Path $dir $Matches[3]) -Destination (Join-Path $dir 'aurora') -Force
        Copy-Item -LiteralPath (Join-Path $dir $Matches[5]) -Destination (Join-Path $dir 'aurora-worker.exe') -Force
        "Successfully tagged $($Matches[6])"
        exit 0
    }
    '^docker exec .+ aurora backup ' {
        if ((Get-Or $env:FAKE_NAS_BACKUP 'ok') -eq 'ok') {
            'Backup written to /backups/aurora-backup-20261217T120000Z and verified (1 database, 0 files)'
            exit 0
        }
        'Backup written to /backups/aurora-backup-20261217T120000Z'
        exit 0
    }
    '^docker stop ' { exit 0 }
    '^docker run -d ' {
        $image = ($command -split ' ')[-1].Trim("'")
        Set-Content -LiteralPath $stateFile -Value $image
        'f00dfeed'
        exit 0
    }
    '^end=' {
        $answer = Get-Or $env:FAKE_NAS_HEALTH 'none'
        if ($answer -eq 'none') { exit 1 }
        $answer
        exit 0
    }
    '^docker logs ' { 'fake container log line'; exit 0 }
    '^docker (rm|rename|start|tag|rmi) ' { exit 0 }
    '^docker images ' {
        (Get-Or $env:FAKE_NAS_TAGS '') -split ','
        exit 0
    }
    default {
        "fake ssh: unknown command: $command"
        exit 99
    }
}
