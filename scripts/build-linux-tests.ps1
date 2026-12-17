<#
.SYNOPSIS
Builds the workspace tests for Linux x86_64 on a Windows PC, as a folder to
copy to a Linux machine and run there.

.DESCRIPTION
Exports one commit with `git archive` into a fresh build folder and builds
every test program of the workspace, plus the programs and examples the tests
start, with `cargo zigbuild` for x86_64-unknown-linux-musl. The result is the
folder `aurora-tests-<short sha>` in the output folder:

  run-tests.sh    runs every test program and writes one report file
  tests.txt       the test programs, one per line
  needs-git.txt   the tests that need git; skipped when git is missing
  commit.txt      the commit the bundle was built from
  tests\          the test programs
  tree\           the programs, examples and data files the tests read

The tests were compiled with Windows paths in them (the folder of the server
program, the crate folders). Those paths are rewritten, byte for byte with the
same length, to /tmp/aurora-tests/..., and run-tests.sh points that link at
the bundle's tree folder. So the bundle needs no compiler, no source and no git
on the Linux machine, and it may sit in any folder there.

The build folder is deleted afterwards, also when the build fails.

.PARAMETER Commit
The commit to build. Default: HEAD.

.PARAMETER BuildDir
Scratch folder for the export and CARGO_TARGET_DIR. It must not exist yet, and
its full path must be plain ASCII and at least 17 characters long.
Default: D:\aurora-build\linux-tests.

.PARAMETER OutDir
Folder that receives the bundle folder. Default: D:\aurora-build\out.

.PARAMETER ZigDir
Folder holding zig.exe, directly or in one subfolder. Default: D:\tools\zig.

.EXAMPLE
.\scripts\build-linux-tests.ps1
#>
[CmdletBinding()]
param(
    [string]$Commit = 'HEAD',
    [string]$BuildDir = 'D:\aurora-build\linux-tests',
    [string]$OutDir = 'D:\aurora-build\out',
    [string]$ZigDir = 'D:\tools\zig'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Target = 'x86_64-unknown-linux-musl'
# run-tests.sh makes this link; keep the two in step.
$LinuxLink = '/tmp/aurora-tests'

function Stop-Build([string]$Message) {
    Write-Host "build-linux-tests: $Message" -ForegroundColor Red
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
    $executable = ($header[16] -eq 2 -or $header[16] -eq 3) -and $header[17] -eq 0
    $x86_64 = $header[18] -eq 0x3E -and $header[19] -eq 0
    return $magic -and $class64 -and $littleEndian -and $executable -and $x86_64
}

# ISO-8859-1 maps every byte to one character and back, so string replacement
# on it is byte replacement.
$Latin1 = [System.Text.Encoding]::GetEncoding(28591)

# Copies a program into the bundle with the build paths rewritten. Returns how
# many build paths were left that no rule covered.
function Copy-Rewritten([string]$From, [string]$To, $Rules, [string]$BuildRoot) {
    $text = $Latin1.GetString([System.IO.File]::ReadAllBytes($From))
    foreach ($rule in $Rules) { $text = $text.Replace($rule[0], $rule[1]) }
    $left = ([regex]::Matches($text, [regex]::Escape($BuildRoot))).Count
    # A backslash right after a rewritten folder names no file on Linux.
    foreach ($rule in $Rules) { $left += ([regex]::Matches($text, [regex]::Escape($rule[1].TrimEnd('/') + '\'))).Count }
    $tmp = "$To.partial"
    [System.IO.File]::WriteAllBytes($tmp, $Latin1.GetBytes($text))
    Move-Item -LiteralPath $tmp -Destination $To -Force
    return $left
}

function Write-LinuxText([string]$Path, [string]$Text) {
    $Text = $Text.Replace("`r`n", "`n")
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding $false))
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

$BuildDir = [System.IO.Path]::GetFullPath($BuildDir).TrimEnd('\')
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
if (Test-Path -LiteralPath $BuildDir) {
    Stop-Build "The build folder $BuildDir already exists. It is deleted after every build, so it may hold something else; remove it or pass -BuildDir <new folder>."
}
if ($BuildDir -notmatch '^[\x20-\x7E]+$') { Stop-Build "The build folder path $BuildDir must be plain ASCII." }
if ($BuildDir.Length -lt $LinuxLink.Length) {
    Stop-Build "The build folder path $BuildDir is shorter than $LinuxLink; pass a -BuildDir of at least $($LinuxLink.Length) characters."
}

$name = "aurora-tests-$shortSha"
$bundle = Join-Path $OutDir $name
if (Test-Path -LiteralPath $bundle) {
    Stop-Build "$bundle already exists. Move it away (it may hold a report) or delete it, then run again."
}

# The Linux root has the build folder's length: extra slashes are harmless on Linux.
$linuxRoot = '/tmp' + ('/' * ($BuildDir.Length - $LinuxLink.Length + 1)) + $LinuxLink.Substring(5)
# With the trailing separator: cargo joins the program name with a backslash.
$releaseWin = "$BuildDir\target\$Target\release\"
$releaseLinux = "$linuxRoot/target/$Target/release/"

Write-Host "Building $name from commit $sha"
Write-Host "  zig:          $zig"
Write-Host "  build folder: $BuildDir"

# --- Build in a clean export; the build folder goes away whatever happens. ---

$srcDir = Join-Path $BuildDir 'src'
$targetDir = Join-Path $BuildDir 'target'
$staging = "$bundle.partial"
$savedPath = $env:Path
$savedTargetDir = $env:CARGO_TARGET_DIR
$exitCode = 0
$madeStaging = $false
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

    # Test programs, plus the server and the examples the tests start.
    Push-Location $srcDir
    try {
        $messages = & $cargo zigbuild --release --target $Target --workspace --tests --bins --examples --message-format=json-render-diagnostics -j 2
        if ($LASTEXITCODE -ne 0) { throw "cargo zigbuild failed with exit code $LASTEXITCODE." }
    } finally {
        Pop-Location
    }

    $tests = @()
    $programs = @()
    foreach ($line in $messages) {
        if (-not $line.StartsWith('{')) { continue }
        $msg = $line | ConvertFrom-Json
        if ($msg.reason -ne 'compiler-artifact' -or -not $msg.executable) { continue }
        $package = Split-Path (Split-Path $msg.manifest_path) -Leaf
        $kind = $msg.target.kind[0]
        if ($msg.profile.test) {
            switch ($kind) {
                'lib' { $testName = "$package.lib" }
                'bin' { $testName = "$package.bin.$($msg.target.name)" }
                default { $testName = "$package.$($msg.target.name)" }
            }
            $tests += [pscustomobject]@{ Name = $testName; Path = $msg.executable }
        } elseif ($kind -eq 'bin' -or $kind -eq 'example') {
            $programs += [pscustomobject]@{ Kind = $kind; Path = $msg.executable }
        }
    }
    if ($tests.Count -eq 0) { throw 'The build reported no test programs.' }
    foreach ($item in @($tests) + @($programs)) {
        if (-not (Test-LinuxElf64 $item.Path)) { throw "$($item.Path) is not a 64-bit x86_64 Linux executable (ELF header check failed)." }
    }

    $rules = @()
    foreach ($crate in Get-ChildItem -LiteralPath (Join-Path $srcDir 'crates') -Directory) {
        $rules += , @("$BuildDir\src\crates\$($crate.Name)", "$linuxRoot/src/crates/$($crate.Name)")
    }
    $rules += , @($releaseWin, $releaseLinux)
    foreach ($rule in $rules) {
        if ($rule[0].Length -ne $rule[1].Length) { throw "Internal error: '$($rule[0])' and '$($rule[1])' differ in length." }
    }

    New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
    if (Test-Path -LiteralPath $staging) { throw "$staging is left from an earlier build; delete it and run again." }
    $treeRelease = Join-Path $staging "tree\target\$Target\release"
    $madeStaging = $true
    New-Item -ItemType Directory -Path (Join-Path $staging 'tests') | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $treeRelease 'examples') | Out-Null

    $unmapped = @()
    foreach ($t in $tests | Sort-Object Name) {
        $left = Copy-Rewritten $t.Path (Join-Path $staging "tests\$($t.Name)") $rules $BuildDir
        if ($left -gt 0) { $unmapped += $t.Name }
    }
    foreach ($p in $programs) {
        $leaf = Split-Path $p.Path -Leaf
        $dest = if ($p.Kind -eq 'example') { Join-Path $treeRelease "examples\$leaf" } else { Join-Path $treeRelease $leaf }
        [void](Copy-Rewritten $p.Path $dest $rules $BuildDir)
    }

    # The files the tests read at run time from their crate folder.
    foreach ($crate in Get-ChildItem -LiteralPath (Join-Path $srcDir 'crates') -Directory) {
        foreach ($sub in 'assets', 'tests\fixtures') {
            $from = Join-Path $crate.FullName $sub
            if (Test-Path -LiteralPath $from -PathType Container) {
                $to = Join-Path $staging "tree\src\crates\$($crate.Name)\$sub"
                New-Item -ItemType Directory -Path (Split-Path $to) -Force | Out-Null
                Copy-Item -LiteralPath $from -Destination $to -Recurse
            }
        }
    }

    $support = Join-Path $srcDir 'scripts\linux-tests'
    Write-LinuxText (Join-Path $staging 'run-tests.sh') ([System.IO.File]::ReadAllText((Join-Path $support 'run-tests.sh')))
    Write-LinuxText (Join-Path $staging 'needs-git.txt') ([System.IO.File]::ReadAllText((Join-Path $support 'needs-git.txt')))
    Write-LinuxText (Join-Path $staging 'tests.txt') ((($tests | Sort-Object Name | ForEach-Object { $_.Name }) -join "`n") + "`n")
    Write-LinuxText (Join-Path $staging 'commit.txt') "$sha built $((Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ'))`n"

    Move-Item -LiteralPath $staging -Destination $bundle

    $size = (Get-ChildItem -LiteralPath $bundle -Recurse -File | Measure-Object Length -Sum).Sum
    Write-Host ''
    Write-Host "Bundle:   $bundle"
    Write-Host ("Programs: {0} test programs, {1:N0} MB" -f $tests.Count, ($size / 1MB))
    if ($unmapped.Count -gt 0) {
        Write-Host "Note: these test programs still name the build folder in a form no rule rewrites: $($unmapped -join ', ')" -ForegroundColor Yellow
    }
} catch {
    Write-Host "build-linux-tests: $($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
    if ($madeStaging -and (Test-Path -LiteralPath $staging)) { Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue }
} finally {
    $env:Path = $savedPath
    $env:CARGO_TARGET_DIR = $savedTargetDir
    if (Test-Path -LiteralPath $BuildDir) {
        Remove-Item -LiteralPath $BuildDir -Recurse -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $BuildDir) {
            Write-Host "build-linux-tests: could not delete $BuildDir completely; remove it by hand." -ForegroundColor Yellow
        }
    }
}
exit $exitCode
