<#
.SYNOPSIS
Builds the Linux x86_64 server program, and the Windows worker program it
offers for download, on a Windows PC.

.DESCRIPTION
Exports one commit with `git archive` into a fresh build folder, builds it with
`cargo zigbuild` for x86_64-unknown-linux-musl, checks that the result is a
64-bit Linux executable, and copies it to the output folder as
`aurora-<short sha>-linux-x86_64` with a `.sha256` file beside it. The same
export then builds `aurora-worker` for Windows, copied as
`aurora-worker-<short sha>-windows-x86_64.exe` with its own `.sha256`, so both
are of one version. The build
folder is deleted afterwards, also when the build fails.

Nothing is installed: when Zig, cargo-zigbuild or the Rust target is missing,
the script stops and says what to install.

.PARAMETER Commit
The commit to build. Default: HEAD.

.PARAMETER BuildDir
Scratch folder for the export and CARGO_TARGET_DIR. It must not exist yet.
Default: D:\aurora-build\linux.

.PARAMETER OutDir
Folder that receives the program and its checksum. Default: D:\aurora-build\out.

.PARAMETER ZigDir
Folder holding zig.exe, directly or in one subfolder. Default: D:\tools\zig.

.EXAMPLE
.\scripts\build-linux.ps1
.\scripts\build-linux.ps1 -Commit v0.2.0 -OutDir E:\releases
#>
[CmdletBinding()]
param(
    [string]$Commit = 'HEAD',
    [string]$BuildDir = 'D:\aurora-build\linux',
    [string]$OutDir = 'D:\aurora-build\out',
    [string]$ZigDir = 'D:\tools\zig'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Target = 'x86_64-unknown-linux-musl'

function Stop-Build([string]$Message) {
    Write-Host "build-linux: $Message" -ForegroundColor Red
    exit 1
}

function Find-Tool([string]$Name) {
    $cmd = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { return $cmd.Source }
    $homes = @()
    if ($env:CARGO_HOME) { $homes += $env:CARGO_HOME }
    $homes += Join-Path $env:USERPROFILE '.cargo'
    foreach ($h in $homes) {
        $candidate = Join-Path (Join-Path $h 'bin') "$Name.exe"
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
    }
    return $null
}

function Find-Zig([string]$Dir) {
    if (-not (Test-Path -LiteralPath $Dir -PathType Container)) { return $null }
    $direct = Join-Path $Dir 'zig.exe'
    if (Test-Path -LiteralPath $direct -PathType Leaf) { return $direct }
    # Zig ships as zig-<arch>-<os>-<version>\zig.exe; take the highest-sorting folder.
    $found = Get-ChildItem -LiteralPath $Dir -Directory |
        Sort-Object Name -Descending |
        ForEach-Object { Join-Path $_.FullName 'zig.exe' } |
        Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
        Select-Object -First 1
    return $found
}

function Test-LinuxElf64([string]$Path) {
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        $header = New-Object byte[] 20
        if ($stream.Read($header, 0, 20) -ne 20) { return $false }
    } finally {
        $stream.Dispose()
    }
    $magic = $header[0] -eq 0x7F -and $header[1] -eq 0x45 -and $header[2] -eq 0x4C -and $header[3] -eq 0x46
    $class64 = $header[4] -eq 2
    $littleEndian = $header[5] -eq 1
    # e_type 2 is a fixed-address executable, 3 a position-independent one (static-pie).
    $executable = ($header[16] -eq 2 -or $header[16] -eq 3) -and $header[17] -eq 0
    $x86_64 = $header[18] -eq 0x3E -and $header[19] -eq 0
    return $magic -and $class64 -and $littleEndian -and $executable -and $x86_64
}

# Copies a built file to the output folder with its checksum beside it.
function Publish-Output([string]$Source, [string]$FileName) {
    $outFile = Join-Path $OutDir $FileName
    $shaFile = "$outFile.sha256"

    # Write under temporary names and rename, so a half-copied file never carries the final name.
    $tmpFile = "$outFile.partial"
    Copy-Item -LiteralPath $Source -Destination $tmpFile -Force
    $hash = (Get-FileHash -LiteralPath $tmpFile -Algorithm SHA256).Hash.ToLowerInvariant()
    Move-Item -LiteralPath $tmpFile -Destination $outFile -Force

    $tmpSha = "$shaFile.partial"
    # sha256sum format, so `sha256sum -c` works on Linux.
    [System.IO.File]::WriteAllText($tmpSha, "$hash  $FileName`n", (New-Object System.Text.UTF8Encoding $false))
    Move-Item -LiteralPath $tmpSha -Destination $shaFile -Force

    Write-Host ''
    Write-Host "Output:   $outFile"
    Write-Host "SHA-256:  $hash"
    Write-Host "Checksum: $shaFile"
}

# --- Prerequisites: check everything before touching the disk. ---

$git = Find-Tool 'git'
if (-not $git) { Stop-Build 'git was not found on PATH. Install Git for Windows.' }

$cargo = Find-Tool 'cargo'
$rustup = Find-Tool 'rustup'
if (-not $cargo -or -not $rustup) {
    Stop-Build 'cargo or rustup was not found (looked on PATH and in the Cargo home bin folder). Install Rust from https://rustup.rs.'
}

$zigbuild = Find-Tool 'cargo-zigbuild'
if (-not $zigbuild) {
    Stop-Build 'cargo-zigbuild was not found. Install it with: cargo install --locked cargo-zigbuild'
}

$installedTargets = & $rustup target list --installed
if ($LASTEXITCODE -ne 0) { Stop-Build 'rustup target list failed.' }
if (-not ($installedTargets -contains $Target)) {
    Stop-Build "The Rust target $Target is not installed. Install it with: rustup target add $Target"
}

$zig = Find-Zig $ZigDir
if (-not $zig) {
    Stop-Build "Zig was not found in $ZigDir (looked for zig.exe there and in its subfolders). Download Zig from https://ziglang.org/download/, unpack it there, or pass -ZigDir <folder>."
}

$windowsTar = Join-Path $env:SystemRoot 'System32\tar.exe'
if (-not (Test-Path -LiteralPath $windowsTar -PathType Leaf)) {
    Stop-Build "$windowsTar was not found; it ships with Windows 10 (1803) and later."
}

$repo = & $git -C $PSScriptRoot rev-parse --show-toplevel
if ($LASTEXITCODE -ne 0) { Stop-Build "$PSScriptRoot is not inside a git repository." }

$sha = & $git -C $repo rev-parse --verify --quiet "$Commit^{commit}"
if ($LASTEXITCODE -ne 0 -or -not $sha) { Stop-Build "'$Commit' is not a commit in $repo." }
$shortSha = & $git -C $repo rev-parse --short $sha
if ($LASTEXITCODE -ne 0) { Stop-Build "Could not shorten commit $sha." }

$BuildDir = [System.IO.Path]::GetFullPath($BuildDir)
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
if (Test-Path -LiteralPath $BuildDir) {
    Stop-Build "The build folder $BuildDir already exists. It is deleted after every build, so it may hold something else; remove it or pass -BuildDir <new folder>."
}

$name = "aurora-$shortSha-linux-x86_64"
$workerName = "aurora-worker-$shortSha-windows-x86_64.exe"
Write-Host "Building $name from commit $sha"
Write-Host "  zig:          $zig"
Write-Host "  build folder: $BuildDir"

# --- Build in a clean export; the build folder goes away whatever happens. ---

$srcDir = Join-Path $BuildDir 'src'
$targetDir = Join-Path $BuildDir 'target'
$savedPath = $env:Path
$savedTargetDir = $env:CARGO_TARGET_DIR
$exitCode = 0
try {
    New-Item -ItemType Directory -Path $srcDir | Out-Null

    $tarball = Join-Path $BuildDir 'src.tar'
    & $git -C $repo archive --format=tar -o $tarball $sha
    if ($LASTEXITCODE -ne 0) { throw "git archive failed for $sha." }
    # Windows tar, not Git's GNU tar, which reads "D:" as a remote host.
    & $windowsTar -xf $tarball -C $srcDir
    if ($LASTEXITCODE -ne 0) { throw "Unpacking the export failed." }
    Remove-Item -LiteralPath $tarball

    $env:Path = (Split-Path $zig) + ';' + (Split-Path $cargo) + ';' + $env:Path
    $env:CARGO_TARGET_DIR = $targetDir

    Push-Location $srcDir
    try {
        & $cargo zigbuild --release --target $Target -p aurora --bin aurora -j 2
        if ($LASTEXITCODE -ne 0) { throw "cargo zigbuild failed with exit code $LASTEXITCODE." }
    } finally {
        Pop-Location
    }

    $built = Join-Path $targetDir "$Target\release\aurora"
    if (-not (Test-Path -LiteralPath $built -PathType Leaf)) { throw "The build finished but $built is missing." }
    if (-not (Test-LinuxElf64 $built)) { throw "$built is not a 64-bit x86_64 Linux executable (ELF header check failed)." }

    Push-Location $srcDir
    try {
        & $cargo build --release -p aurora-worker -j 2
        if ($LASTEXITCODE -ne 0) { throw "cargo build of aurora-worker failed with exit code $LASTEXITCODE." }
    } finally {
        Pop-Location
    }

    $worker = Join-Path $targetDir 'release\aurora-worker.exe'
    if (-not (Test-Path -LiteralPath $worker -PathType Leaf)) { throw "The build finished but $worker is missing." }

    New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
    # The worker first: a server program in the output folder has its worker.
    Publish-Output $worker $workerName
    Publish-Output $built $name
} catch {
    Write-Host "build-linux: $($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
} finally {
    $env:Path = $savedPath
    $env:CARGO_TARGET_DIR = $savedTargetDir
    if (Test-Path -LiteralPath $BuildDir) {
        Remove-Item -LiteralPath $BuildDir -Recurse -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $BuildDir) {
            Write-Host "build-linux: could not delete $BuildDir completely; remove it by hand." -ForegroundColor Yellow
        }
    }
}
exit $exitCode
