<#
.SYNOPSIS
    Ghostlink installer for Windows.

.DESCRIPTION
    Default mode installs the prebuilt ghost-link.exe binary published on this
    repo's GitHub Releases (built by .github/workflows/release-artifacts.yml),
    verifies it against the release's published SHA256SUMS-windows-latest
    file, and installs it to a user-writable directory. No admin rights
    required, nothing is added to PATH automatically.

    -Full installs the full stack -- ghost-link.exe, the Go control-plane
    (.exe), the built React GUI (gui\dist), and a user-level
    ghostlink-studio.ps1 start/stop launcher (logs, health check, stop).
    No admin, no services, no systemd-equivalent. A full bundle is required;
    see the "Full bundle sources" section below.

    This installs the ghost-link.exe binary only (CLI + OpenAI-compatible
    API server) by default -- it does NOT install the Go control-plane gateway
    or the built React GUI, which are not published as standalone release
    assets today (only ghost-link-<os>*, SHA256SUMS-<os>, and an SBOM are --
    see scripts/release_bundle.sh). For the full browser GUI on Windows, use
    --full with a full bundle, or clone the repo and use launch.bat or
    launch-native.ps1 -- see the README's Quick Start section.

    IMPORTANT -- release asset contract: each release publishes CLI-only assets
    (ghost-link-windows-latest.exe, SHA256SUMS-windows-latest, sbom.spdx.json)
    and full-stack assets (ghostlink-full-windows-latest.tar.gz plus
    SHA256SUMS-full-windows-latest). -Full prefers the published full bundle,
    verifies the archive against SHA256SUMS-full-windows-latest and every file
    in the bundle's SHA256SUMS; a missing asset/checksum or a mismatch exits
    non-zero instead of installing a partial stack. Releases built before this
    change are CLI-only; pass -BundleDir/-BundleFile or build one with
    scripts/release_bundle.sh (see docs/DEPLOYMENT.md).

    Full bundle sources (first match wins):
      1. -BundleDir DIR      directory produced by
                            `bash scripts/release_bundle.sh DIR unsigned`
      2. -BundleFile FILE    .zip/.tar.gz/.tar.xz of such a bundle, or
                            $env:GHOSTLINK_FULL_BUNDLE
      3. -BundleUrl URL      the same, downloaded
      4. ghostlink-full-windows-latest.tar.gz (+ .tar.xz) and
         SHA256SUMS-full-windows-latest attached to the GitHub release

    This installer does NOT download models or weights and never uses admin.

    Honesty notes, read before filing a bug:
      - Only x86_64/amd64 Windows binaries are published as of this writing
        -- there is no separate ARM64 build (check the `os:` matrix in
        .github/workflows/release-artifacts.yml in case that has since
        changed). This script refuses to install on non-AMD64 hosts rather
        than handing you a binary that won't run.
      - There is currently no code-signing certificate for these binaries,
        so Windows SmartScreen may warn on first run of the downloaded
        ghost-link.exe -- that is expected, not a sign this script did
        anything wrong.

.PARAMETER Version
    Release tag to install, e.g. "v2.3.0". Defaults to $env:VERSION, or
    the latest release if neither is set.

.PARAMETER InstallDir
    Directory to install ghost-link.exe into. Defaults to
    $env:GHOSTLINK_INSTALL_DIR, or "$env:LOCALAPPDATA\Ghostlink\bin".

.PARAMETER Full
    Install the full stack (CLI + control-plane + GUI + launcher). Prefers the
    published ghostlink-full-windows-latest.tar.gz (+ SHA256SUMS-full-...); use
    -BundleDir/-BundleFile/-BundleUrl to supply a bundle instead.

.PARAMETER BundleDir
    Full bundle directory (contains ghost-link, control-plane, gui\dist,
    SHA256SUMS).

.PARAMETER BundleFile
    Full bundle archive (.zip, .tar.gz or .tar.xz).

.PARAMETER BundleUrl
    URL to download a full bundle archive from.

.EXAMPLE
    irm https://raw.githubusercontent.com/rwilliamspbg-ops/Ghostlink/main/scripts/install.ps1 | iex

.EXAMPLE
    $env:VERSION = "v2.3.0"
    irm https://raw.githubusercontent.com/rwilliamspbg-ops/Ghostlink/main/scripts/install.ps1 | iex

.EXAMPLE
    irm https://raw.githubusercontent.com/rwilliamspbg-ops/Ghostlink/main/scripts/install.ps1 | iex -Full -BundleDir C:\build\artifacts\release
#>
[CmdletBinding()]
param(
    [string]$Version = $(if ($env:VERSION) { $env:VERSION } else { "latest" }),
    [string]$InstallDir = $(if ($env:GHOSTLINK_INSTALL_DIR) { $env:GHOSTLINK_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Ghostlink\bin" }),
    [switch]$Full,
    [string]$BundleDir = "",
    [string]$BundleFile = "",
    [string]$BundleUrl = ""
)

$ErrorActionPreference = "Stop"

$Repo   = "rwilliamspbg-ops/Ghostlink"
$GitHub = "https://github.com/$Repo"
$Api    = "https://api.github.com/repos/$Repo"

function Write-Info([string]$Message) { Write-Host $Message }
function Write-InstallWarning([string]$Message) { Write-Host "warning: $Message" -ForegroundColor Yellow }
function Fail([string]$Message) {
    Write-Host "error: $Message" -ForegroundColor Red
    if (Test-Path -LiteralPath $TmpDir) {
        Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    exit 1
}

# --- Arch check --------------------------------------------------------
# No ARM64 Windows build exists today (single-arch matrix, no
# cross-compilation step) -- refuse rather than install a binary that will
# not execute. PROCESSOR_ARCHITECTURE reflects the current process's
# architecture, so this is best-effort under x64 emulation on ARM64 Windows.
$Arch = $env:PROCESSOR_ARCHITECTURE
if ($Arch -ne "AMD64") {
    Fail "unsupported architecture '$Arch'. Ghostlink release binaries are x86_64/amd64-only as of this writing -- there is no ARM64 build for Windows (check .github/workflows/release-artifacts.yml's build matrix in case this has changed since). Refusing to install a binary that won't run on this machine. Build from source instead: $GitHub#quick-start"
}

$BinAsset  = "ghost-link-windows-latest.exe"
$SumsAsset = "SHA256SUMS-windows-latest"
$FullBasename = "ghostlink-full-windows-latest"
$FullSumsName = "SHA256SUMS-full-windows-latest"

# --- Resolve version -----------------------------------------------------
if ($Version -eq "latest") {
    Write-Info "Looking up the latest Ghostlink release..."
    try {
        $Release = Invoke-RestMethod -UseBasicParsing -Uri "$Api/releases/latest" -Headers @{ "User-Agent" = "ghostlink-install.ps1" }
    } catch {
        Fail "failed to query $Api/releases/latest -- check your network connection ($($_.Exception.Message))"
    }
    $Tag = $Release.tag_name
    if (-not $Tag) { Fail "could not determine the latest release tag from the GitHub API response" }
} else {
    $Tag = $Version
}
Write-Info "Installing Ghostlink $Tag (windows-latest, $Arch)"

$DownloadBase = if ($env:GHOSTLINK_RELEASE_BASE) { $env:GHOSTLINK_RELEASE_BASE } else { "$GitHub/releases/download/$Tag" }
$BinUrl  = "$DownloadBase/$BinAsset"
$SumsUrl = "$DownloadBase/$SumsAsset"
$FullSumsUrl = "$DownloadBase/$FullSumsName"

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("ghostlink-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

# --- Full-stack install ----------------------------------------------------
function Get-BundleRoot {
    param([string]$Root)
    $candidates = @($Root)
    $candidates += @(Get-ChildItem -LiteralPath $Root -Directory -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName })
    foreach ($candidate in $candidates) {
        $cp = @(
            (Join-Path $candidate "control-plane.exe"),
            (Join-Path $candidate "control-plane")
        ) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
        $gui = Join-Path $candidate "gui\dist\index.html"
        if ($cp -and (Test-Path -LiteralPath $gui)) {
            return $candidate
        }
    }
    return $null
}

function Resolve-FullBundle {
    param([string]$Dir, [string]$File, [string]$Url)

    $tmp = Join-Path $env:TEMP ("ghostlink-full-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmp -Force | Out-Null

    if ($Dir) {
        if (-not (Test-Path -LiteralPath $Dir -PathType Container)) { Fail "bundle directory not found: $Dir" }
        return (Get-BundleRoot -Root (Resolve-Path -LiteralPath $Dir).Path)
    }

    $archive = $File
    if (-not $archive -and $env:GHOSTLINK_FULL_BUNDLE) { $archive = $env:GHOSTLINK_FULL_BUNDLE }

    if ($archive) {
        if (Test-Path -LiteralPath $archive -PathType Container) {
            return (Get-BundleRoot -Root (Resolve-Path -LiteralPath $archive).Path)
        }
        if (-not (Test-Path -LiteralPath $archive -PathType Leaf)) { Fail "bundle file not found: $archive" }
        Write-Info "Using local full bundle $archive..."
        Expand-BundleArchive -Path $archive -Destination $tmp
    } elseif ($Url) {
        Write-Info "Downloading full bundle $Url..."
        $local = Join-Path $tmp "bundle.download"
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $local
        } catch {
            Fail "failed to download full bundle $Url ($($_.Exception.Message))"
        }
        Expand-BundleArchive -Path $local -Destination $tmp
    } else {
        # Prefer the published full-stack tar.gz, then tar.xz, and require the
        # matching SHA256SUMS-full file before extracting.
        $tarGzUrl = "$DownloadBase/$FullBasename.tar.gz"
        $tarXzUrl = "$DownloadBase/$FullBasename.tar.xz"
        $downloaded = $null
        foreach ($candidate in @($tarGzUrl, $tarXzUrl)) {
            $ext = "tar.gz"
            if ($candidate -like "*.tar.xz") { $ext = "tar.xz" }
            try {
                $local = Join-Path $tmp ("$FullBasename.$ext")
                Invoke-WebRequest -UseBasicParsing -Uri $candidate -OutFile $local -ErrorAction Stop
                $downloaded = $local
                break
            } catch { }
        }
        if (-not $downloaded) {
            Fail "this release does not publish a full-stack bundle ($FullBasename.tar.gz/.tar.xz).
Published release assets are CLI-only: $BinAsset, $SumsAsset and sbom.spdx.json.
Build a full bundle with:
  bash scripts/release_bundle.sh ./artifacts/release unsigned
then install it with:
  powershell -File install.ps1 -Full -BundleDir .\artifacts\release
(or pass -BundleFile/-BundleUrl). Full mode needs Rust, Go and Node.js for that build."
        }
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $FullSumsUrl -OutFile (Join-Path $tmp "full-sums") -ErrorAction Stop
        } catch {
            Fail "the full-stack bundle is published but $FullSumsName is missing from release $Tag -- refusing to install an unverified bundle"
        }
        Verify-ExternalSums -SumsPath (Join-Path $tmp "full-sums") -Archive $downloaded
        Expand-BundleArchive -Path $downloaded -Destination $tmp
    }

    $root = Get-BundleRoot -Root $tmp
    if (-not $root) { Fail "full bundle archive does not contain ghost-link/control-plane and gui\dist" }
    if (-not (Test-Path -LiteralPath (Join-Path $root "gui/dist/index.html"))) {
        Fail "full bundle is missing gui/dist/index.html under $root"
    }
    return $root
}

function Verify-ExternalSums {
    param([string]$SumsPath, [string]$Archive)
    $name = Split-Path -Leaf $Archive
    $expected = $null
    foreach ($line in Get-Content -LiteralPath $SumsPath) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?\.?/?(.*)$') {
            if ($Matches[2] -eq $name) {
                $expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expected) {
        Fail "full checksum file $(Split-Path -Leaf $SumsPath) has no entry for $name -- refusing to install an unverified bundle"
    }
    $actual = (Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        Fail "full bundle checksum mismatch for ${name}: expected $expected, got $actual -- refusing to install"
    }
    Write-Info "Full bundle checksum verified against $(Split-Path -Leaf $SumsPath) (sha256:$actual)"
}

function Test-BundleRequiredSums {
    param([string]$SumsPath, [string]$Root)
    $required = @('ghost-link', 'control-plane', 'gui/dist/index.html')
    foreach ($req in $required) {
        $found = $false
        foreach ($line in Get-Content -LiteralPath $SumsPath) {
            if ($line -match '^([0-9a-fA-F]{64})\s+\*?\.?/?(.*)$') {
                if ($Matches[2] -eq $req) { $found = $true; break }
            }
        }
        if (-not $found) {
            Fail "SHA256SUMS does not cover required full-stack asset '$req' -- refusing to install"
        }
    }
}

function Expand-BundleArchive {
    param([string]$Path, [string]$Destination)
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    if ($Path -like "*.zip") {
        Expand-Archive -LiteralPath $Path -DestinationPath $Destination
        return
    }
    if ($Path -like "*.tar.gz" -or $Path -like "*.tgz") {
        tar -xzf $Path -C $Destination
        return
    }
    if ($Path -like "*.tar.xz") {
        tar -xJf $Path -C $Destination
        return
    }
    # Unknown extension: sniff gzip/xz/zip so --bundle-url works with either
    # archive type even when the URL has no informative extension.
    tar -tzf $Path *> $null
    if ($LASTEXITCODE -eq 0) { tar -xzf $Path -C $Destination; return }
    tar -tJf $Path *> $null
    if ($LASTEXITCODE -eq 0) { tar -xJf $Path -C $Destination; return }
    Expand-Archive -LiteralPath $Path -DestinationPath $Destination
}

function Verify-BundleSums {
    param([string]$SumsPath, [string]$Root)
    if (-not (Test-Path -LiteralPath $SumsPath)) {
        Fail "full bundle is missing SHA256SUMS under $Root -- refusing to install an unverified bundle"
    }
    $count = 0
    foreach ($line in Get-Content -LiteralPath $SumsPath) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        if ($line -notmatch '^([0-9a-fA-F]{64})\s+\*?\.?/?(.*)$') { continue }
        $expected = $Matches[1].ToLowerInvariant()
        $name = $Matches[2]
        if ([string]::IsNullOrWhiteSpace($name)) { continue }
        $path = Join-Path $Root $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { Fail "SHA256SUMS lists '$name' but it is missing from the bundle" }
        $actual = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $expected) { Fail "checksum mismatch for $name -- refusing to install an unverified bundle" }
        $count++
    }
    if ($count -eq 0) { Fail "SHA256SUMS in the bundle is empty -- refusing to install an unverified bundle" }
    Test-BundleRequiredSums -SumsPath $SumsPath -Root $Root
    Write-Info "Verified $count files against SHA256SUMS"
}

function Write-StudioLauncher {
    param([string]$Destination)
    $launcher = @'
#!/usr/bin/env pwsh
# Ghostlink Studio launcher (Windows) -- start/stop/status for a full-stack install.
# Installed by scripts/install.ps1 -Full. User-level only: no admin, no services.
#
#   .\ghostlink-studio.ps1 start [cp_port] [api_port]
#   .\ghostlink-studio.ps1 stop
#   .\ghostlink-studio.ps1 restart
#   .\ghostlink-studio.ps1 status
#   .\ghostlink-studio.ps1 logs [api|control-plane|all] [lines]
#
# Defaults: control-plane/GUI on 127.0.0.1:8000, ghost-link API on 127.0.0.1:8003.
# Override with $env:GHOSTLINK_CP_PORT / $env:GHOSTLINK_API_PORT / $env:GHOSTLINK_HOST.
param(
    [Parameter(Position = 0)][string]$Command = "start",
    [Parameter(Position = 1)][int]$CpPort = if ($env:GHOSTLINK_CP_PORT) { [int]$env:GHOSTLINK_CP_PORT } else { 8000 },
    [Parameter(Position = 2)][int]$ApiPort = if ($env:GHOSTLINK_API_PORT) { [int]$env:GHOSTLINK_API_PORT } else { 8003 }
)

$ErrorActionPreference = "Stop"
$BaseDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$StateDir = Join-Path $BaseDir ".studio"
$LogDir = Join-Path $StateDir "logs"
$PidDir = Join-Path $StateDir "pids"
New-Item -ItemType Directory -Force -Path $LogDir, $PidDir | Out-Null

$ApiBin = Join-Path $BaseDir "ghost-link.exe"
$CPBin = Join-Path $BaseDir "control-plane.exe"
$Host_ = if ($env:GHOSTLINK_HOST) { $env:GHOSTLINK_HOST } else { "127.0.0.1" }

function Test-Healthy([string]$Url) {
    try {
        $r = Invoke-WebRequest -Uri $Url -UseBasicParsing -TimeoutSec 2
        return ($r.StatusCode -eq 200)
    } catch {
        return $false
    }
}

function Read-Pid([string]$Name) {
    $f = Join-Path $PidDir "$Name.pid"
    if (Test-Path -LiteralPath $f) {
        $v = (Get-Content -LiteralPath $f -Raw).Trim()
        if ($v) { return [int]$v }
    }
    return 0
}

function Test-Running([string]$Name, [string]$Url) {
    $pid = Read-Pid $Name
    if ($pid -le 0) { return $false }
    try {
        $null = Get-Process -Id $pid -ErrorAction Stop
    } catch {
        return $false
    }
    return (Test-Healthy $Url)
}

function Start-One([string]$Name, [string]$Bin, [int]$Port, [string]$Log, [string[]]$Extra) {
    if (Test-Running $Name "http://${Host_}:$Port/health") {
        Write-Host "$Name already running (pid $(Read-Pid $Name))"
        return
    }
    if (-not (Test-Path -LiteralPath $Bin)) { throw "missing $Bin (re-run the installer)" }
    $argList = @($Extra)
    $p = Start-Process -FilePath $Bin -ArgumentList $argList -WorkingDirectory $BaseDir `
        -RedirectStandardOutput (Join-Path $LogDir "$Log.log") `
        -RedirectStandardError (Join-Path $LogDir "$Log.err") -PassThru
    Set-Content -LiteralPath (Join-Path $PidDir "$Name.pid") -Value $p.Id
    $deadline = (Get-Date).AddSeconds(40)
    while ((Get-Date) -lt $deadline) {
        if (Test-Healthy "http://${Host_}:$Port/health") { Write-Host "$Name is up (pid $($p.Id))"; return }
        Start-Sleep -Milliseconds 500
    }
    throw "$Name did not become healthy; see $(Join-Path $LogDir "$Log.log")"
}

function Stop-One([string]$Name) {
    $pid = Read-Pid $Name
    if ($pid -le 0) { Write-Host "$Name not running"; return }
    try { Stop-Process -Id $pid -ErrorAction Stop } catch { }
    Start-Sleep -Milliseconds 500
    if (Get-Process -Id $pid -ErrorAction SilentlyContinue) {
        try { Stop-Process -Id $pid -Force -ErrorAction Stop } catch { }
    }
    Remove-Item -LiteralPath (Join-Path $PidDir "$Name.pid") -Force -ErrorAction SilentlyContinue
    Write-Host "$Name stopped"
}

switch ($Command.ToLowerInvariant()) {
    "start" {
        if ((Test-Running "api" "http://${Host_}:$ApiPort/health") -and (Test-Running "control-plane" "http://${Host_}:$CpPort/health")) {
            Write-Host "Already running: GUI http://${Host_}:$CpPort/  API http://${Host_}:$ApiPort/"
            break
        }
        Start-One "api" $ApiBin $ApiPort "api" @("serve", $Host_, $ApiPort)
        Start-One "control-plane" $CPBin $CpPort "control-plane" @()
        $env:PORT = "$CpPort"
        $env:GHOSTLINK_BACKEND_URL = "http://${Host_}:$ApiPort"
        $env:GHOSTLINK_GUI_DIST_DIR = (Join-Path $BaseDir "gui\dist")
        Write-Host ""
        Write-Host "Ghostlink Studio is running."
        Write-Host "  GUI / control plane:   http://${Host_}:$CpPort/"
        Write-Host "  OpenAI-compatible API: http://${Host_}:$ApiPort/v1/models"
        Write-Host "  Logs: $LogDir"
        Write-Host "Stop with: $PSCommandPath stop"
    }
    "stop" {
        Stop-One "control-plane"
        Stop-One "api"
    }
    "restart" {
        Stop-One "control-plane"
        Stop-One "api"
        Start-One "api" $ApiBin $ApiPort "api" @("serve", $Host_, $ApiPort)
        Start-One "control-plane" $CPBin $CpPort "control-plane" @()
        $env:PORT = "$CpPort"
        $env:GHOSTLINK_BACKEND_URL = "http://${Host_}:$ApiPort"
        $env:GHOSTLINK_GUI_DIST_DIR = (Join-Path $BaseDir "gui\dist")
    }
    "status" {
        $api = if (Test-Running "api" "http://${Host_}:$ApiPort/health") { "running" } else { "stopped" }
        $cp = if (Test-Running "control-plane" "http://${Host_}:$CpPort/health") { "running" } else { "stopped" }
        Write-Host "API (ghost-link):   $api  http://${Host_}:$ApiPort/health"
        Write-Host "Control plane/GUI: $cp  http://${Host_}:$CpPort/health"
        if ($api -eq "running" -and $cp -eq "running") { exit 0 } else { exit 1 }
    }
    "logs" {
        $which = if ($args.Count -gt 0) { $args[0] } else { "all" }
        $lines = if ($args.Count -gt 1) { [int]$args[1] } else { 40 }
        $files = @()
        if ($which -eq "api") { $files = @("api.log") }
        elseif ($which -eq "control-plane" -or $which -eq "cp") { $files = @("control-plane.log") }
        else { $files = @("api.log", "control-plane.log") }
        foreach ($f in $files) {
            $p = Join-Path $LogDir $f
            if (Test-Path -LiteralPath $p) { Get-Content -LiteralPath $p -Tail $lines }
        }
    }
    default {
        Write-Host "Unknown command '$Command'. Use start|stop|restart|status|logs."
        exit 2
    }
}
'@
    Set-Content -LiteralPath $Destination -Value $launcher -Encoding UTF8
}

function Install-Full {
    $root = Resolve-FullBundle -Dir $BundleDir -File $BundleFile -Url $BundleUrl

    if (-not (Test-Path -LiteralPath (Join-Path $root "gui/dist/index.html"))) {
        Fail "full bundle is missing gui/dist/index.html under $root"
    }
    Verify-BundleSums -SumsPath (Join-Path $root "SHA256SUMS") -Root $root

    if (-not (Test-Path -LiteralPath $InstallDir)) {
        New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    }
    if (-not (Test-Path -LiteralPath $InstallDir -PathType Container)) {
        Fail "install path exists but is not a directory: $InstallDir"
    }

    $cli = @(
        (Join-Path $root "ghost-link.exe"),
        (Join-Path $root "ghost-link")
    ) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
    $cp = @(
        (Join-Path $root "control-plane.exe"),
        (Join-Path $root "control-plane")
    ) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
    if (-not $cli) { Fail "full bundle is missing ghost-link(.exe) under $root" }
    if (-not $cp) { Fail "full bundle is missing control-plane(.exe) under $root (is this a CLI-only release asset?)" }

    Copy-Item -LiteralPath $cli -Destination (Join-Path $InstallDir "ghost-link.exe") -Force
    Copy-Item -LiteralPath $cp -Destination (Join-Path $InstallDir "control-plane.exe") -Force
    if (Test-Path -LiteralPath (Join-Path $root "gui")) {
        Copy-Item -LiteralPath (Join-Path $root "gui") -Destination (Join-Path $InstallDir "gui") -Recurse -Force
    }

    $launcher = Join-Path $InstallDir "ghostlink-studio.ps1"
    Write-StudioLauncher -Destination $launcher
    Write-Info ""
    Write-Info "Full stack installed to ${InstallDir}:"
    Write-Info "  CLI + API server : $(Join-Path $InstallDir 'ghost-link.exe')"
    Write-Info "  Control plane    : $(Join-Path $InstallDir 'control-plane.exe')"
    Write-Info "  GUI              : $(Join-Path $InstallDir 'gui\dist')"
    Write-Info "  Launcher         : $launcher"
    Write-Info ""
    Write-Info "Start (user-level, no admin/services):"
    Write-Info "  & '$launcher' start"
    Write-Info "Stop:   & '$launcher' stop"
    Write-Info "Status: & '$launcher' status"
    Write-Info ""
    Write-Info "Defaults: GUI/control-plane http://127.0.0.1:8000/  |  API http://127.0.0.1:8003/health"
    Write-Info "Override with GHOSTLINK_CP_PORT / GHOSTLINK_API_PORT (or start args)."
    Write-Info ""
    Write-Info "No models or weights were downloaded. Point ghost-link.exe at a model you"
    Write-Info "already have before expecting inference; this installer never fetches weights."
    Write-Info ""
    Write-Info "Docs: $GitHub/blob/main/docs/QUICKSTART.md and docs/DEPLOYMENT.md"
}

if ($Full) {
    try {
        Install-Full
    } finally {
        Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    exit 0
}

# --- Download --------------------------------------------------------------
$TmpBin  = Join-Path $TmpDir $BinAsset
$TmpSums = Join-Path $TmpDir $SumsAsset

Write-Info "Downloading $BinAsset..."
try {
    Invoke-WebRequest -UseBasicParsing -Uri $BinUrl -OutFile $TmpBin
} catch {
    Fail "failed to download $BinUrl -- does release $Tag exist and include a windows-latest build? ($($_.Exception.Message))"
}

Write-Info "Downloading $SumsAsset for verification..."
try {
    Invoke-WebRequest -UseBasicParsing -Uri $SumsUrl -OutFile $TmpSums
} catch {
    Fail "failed to download $SumsUrl ($($_.Exception.Message))"
}

# --- Verify checksum -----------------------------------------------
# SHA256SUMS-windows-latest lines look like
# "<hash> *./ghost-link-windows-latest.exe" (binary mode -- what the
# windows-latest runner's sha256sum actually emits) but handle the
# "<hash>  ./name" text-mode format too (seen on ubuntu-latest /
# macos-latest) in case a future runner image changes this.
$ExpectedHash = $null
foreach ($line in Get-Content -Path $TmpSums) {
    if ($line -match '^([0-9a-fA-F]{64})\s+\*?\.?\/?(.+)$') {
        if ($Matches[2] -eq $BinAsset) {
            $ExpectedHash = $Matches[1].ToLowerInvariant()
            break
        }
    }
}
if (-not $ExpectedHash) {
    Fail "could not find a checksum entry for $BinAsset in $SumsAsset -- refusing to install an unverified binary"
}

$ActualHash = (Get-FileHash -Path $TmpBin -Algorithm SHA256).Hash.ToLowerInvariant()
if ($ActualHash -ne $ExpectedHash) {
    Fail "checksum mismatch for ${BinAsset}: expected $ExpectedHash, got $ActualHash. The download may be corrupted or tampered with -- not installing."
}
Write-Info "Checksum verified (sha256:$ActualHash)"

# --- Install ---------------------------------------------------------
New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
$Dest = Join-Path $InstallDir "ghost-link.exe"
Move-Item -Path $TmpBin -Destination $Dest -Force

Write-Host ""
Write-Host "Ghostlink $Tag installed to $Dest"
Write-Host ""

$PathDirs = $env:PATH -split ";"
$OnPath = $PathDirs | Where-Object { $_.TrimEnd("\") -eq $InstallDir.TrimEnd("\") }
if (-not $OnPath) {
    Write-InstallWarning "$InstallDir is not on your PATH."
    Write-Host "Add it permanently (current-user scope, no admin required), then open a new terminal:"
    Write-Host "  [Environment]::SetEnvironmentVariable('Path', `$env:Path + ';$InstallDir', 'User')"
    Write-Host ""
}

Write-Host "Next steps:"
Write-Host "  & `"$Dest`" --help"
Write-Host "  & `"$Dest`" doctor --strict         # sanity-check your setup"
Write-Host "  & `"$Dest`" serve 127.0.0.1 8003    # start the OpenAI-compatible API server"
Write-Host ""
Write-Host "This installs the ghost-link.exe binary only (CLI + OpenAI-compatible"
Write-Host "API server) -- it does not include the Go control-plane gateway or the"
Write-Host "React GUI. For the full stack, use the published full bundle with:"
Write-Host "  powershell -File install.ps1 -Full"
Write-Host "or point it at a bundle you built or received:"
Write-Host "  powershell -File install.ps1 -Full -BundleDir <dir>"
Write-Host "Build one with (Rust, Go and Node.js required):"
Write-Host "  bash scripts/release_bundle.sh ./artifacts/release unsigned"
Write-Host "For the full browser GUI, clone the repo and run 'launch.bat' or 'docker compose"
Write-Host "up': $GitHub#quick-start"
Write-Host ""
Write-Host "Models load from a 'models\' directory relative to wherever you run"
Write-Host "ghost-link.exe from. This installer downloads no models or weights."
Write-Host "More: $GitHub/blob/main/docs/QUICKSTART.md"

Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue