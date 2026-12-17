<#
Stand-in for scp, used by deploy-nas-test.ps1. Logs the call to
$env:FAKE_NAS_LOG and copies the files into $env:FAKE_NAS_ROOT, where the
remote path user@host:/some/dir/ becomes <root>\some\dir.
#>
$ErrorActionPreference = 'Stop'

$files = @($args | Select-Object -SkipLast 1)
$dest = "$($args[-1])"
Add-Content -LiteralPath $env:FAKE_NAS_LOG -Value ("scp " + ((@($files | ForEach-Object { Split-Path $_ -Leaf })) -join ' ') + " -> $dest")

if ($dest -notmatch '^[^@]+@[^:]+:(/.*)$') { 'fake scp: destination is not user@host:/path'; exit 1 }
$dir = Join-Path $env:FAKE_NAS_ROOT ($Matches[1].Trim('/') -replace '/', '\')
if (-not (Test-Path -LiteralPath $dir -PathType Container)) { "fake scp: $dir does not exist on the fake NAS"; exit 1 }
foreach ($f in $files) { Copy-Item -LiteralPath $f -Destination $dir -Force }
exit 0
