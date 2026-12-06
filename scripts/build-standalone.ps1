<#
.SYNOPSIS
    Builds ReLarpory from source and assembles a completely self-contained,
    ready-to-run folder with zero dependency on any other Larp package.

.DESCRIPTION
    0. Verifies that Rust (rustup / cargo) is installed, prompting to install
       from https://rustup.rs/ if missing (skipped with -SkipBuild).
    1. Ensures dxc.exe is available (Windows SDK, PATH, or auto-fetched from
       Microsoft DirectXShaderCompiler) so cargo compiles shaders\replace\*.hlsl.
    2. Builds `ReLarpory.exe` in release mode (`cargo build --locked --release -p larp`).
    3. Downloads and caches official public runtime redistributables into
       `target\runtime-deps\`:
       - Microsoft DirectX 12 Agility SDK 1.620.2 (NuGet)
       - SDL3 3.4.20 (libsdl-org/SDL)
       - AMD FidelityFX SDK v2.3.0 / FSR 4.1.2 (GPUOpen-LibrariesAndSDKs/FidelityFX-SDK)
       - Optional NVIDIA DLSS (-WithDlss, NVIDIA/DLSS)
    4. Stages launchers (`scripts\package\*`), `ReLarpory.exe`, `shader-replace\*`,
       and runtime DLLs into `..\ReLarpory-Play\` (a sibling folder outside
       the git repository so `ReLarpory.exe`'s `.larp-root` guard allows `cache\`
       and `data\`), or `-OutDir`. Existing user `options.ini`, `game-dir.txt`,
       `cache\`, `data\`, and `logs\` are preserved.

.EXAMPLE
    .\scripts\build-standalone.ps1
    .\scripts\build-standalone.ps1 -Zip
    .\scripts\build-standalone.ps1 -WithDlss -OutDir D:\ReLarpory
#>
param(
    [string]$OutDir = '',
    [switch]$WithDlss,
    [switch]$Zip,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
Add-Type -AssemblyName System.IO.Compression.FileSystem

$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not $OutDir) {
    # Place outside the git repo (.larp-root refuses caches/data inside the source tree).
    $OutDir = Join-Path (Split-Path -Parent $repoRoot) 'ReLarpory-Play'
}
$depsCache = Join-Path $repoRoot 'target\runtime-deps'
$toolsDir  = Join-Path $repoRoot 'target\tools'
New-Item -ItemType Directory -Force $depsCache, $toolsDir, $OutDir | Out-Null

function Get-FileCached {
    param([string]$Url, [string]$Dest, [string]$Label)
    if (Test-Path $Dest) {
        return
    }
    $tmp = "$Dest.part"
    Write-Host "  downloading $Label..."
    Invoke-WebRequest -Uri $Url -OutFile $tmp -UseBasicParsing -Headers @{ 'User-Agent' = 'ReLarpory-Builder' }
    Move-Item -Force $tmp $Dest
}

function Expand-ZipEntry {
    param([string]$ZipPath, [string]$EntrySuffix, [string]$DestPath)
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        $entry = $zip.Entries | Where-Object { $_.FullName -like "*$EntrySuffix" } | Select-Object -First 1
        if (-not $entry) {
            throw "Entry '*$EntrySuffix' not found in $ZipPath"
        }
        $destDir = Split-Path -Parent $DestPath
        New-Item -ItemType Directory -Force $destDir | Out-Null
        [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $DestPath, $true)
    } finally {
        $zip.Dispose()
    }
}

# ---------------------------------------------------------------------------
# 0. Verify Rust (rustup / cargo) is installed before starting a source build
# ---------------------------------------------------------------------------
if (-not $SkipBuild) {
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    if ((Test-Path $cargoBin) -and ($env:PATH -notlike "*$cargoBin*")) {
        $env:PATH = "$cargoBin;$env:PATH"
    }
    $hasRustup = [bool](Get-Command rustup -ErrorAction SilentlyContinue)
    $hasCargo  = [bool](Get-Command cargo  -ErrorAction SilentlyContinue)
    if (-not $hasRustup -or -not $hasCargo) {
        Write-Host ''
        Write-Host 'ERROR: Rust (rustup / cargo) is not installed or not on PATH.' -ForegroundColor Red
        Write-Host 'ReLarpory requires the Rust toolchain to build from source.'
        Write-Host ''
        Write-Host 'Please install Rust via rustup from:'
        Write-Host '  https://rustup.rs/' -ForegroundColor Cyan
        Write-Host ''
        Write-Host 'After installing, close and reopen your terminal, then run build.cmd again.'
        if ([Environment]::UserInteractive -and -not [Console]::IsInputRedirected) {
            try {
                $ans = Read-Host 'Open https://rustup.rs/ in your browser now? [Y/n]'
                if ([string]::IsNullOrWhiteSpace($ans) -or $ans -match '^[Yy]') {
                    Start-Process 'https://rustup.rs/'
                }
            } catch {
                # Non-interactive host; exit cleanly with the URL printed above.
            }
        }
        exit 1
    }
}

# ---------------------------------------------------------------------------
# 1. Locate or fetch dxc.exe (required by apps\larp\build.rs for shader-replace)
# ---------------------------------------------------------------------------
function Find-Dxc {
    if ($env:DXC -and (Test-Path $env:DXC)) { return $env:DXC }
    $kits = 'C:\Program Files (x86)\Windows Kits\10\bin'
    if (Test-Path $kits) {
        $found = Get-ChildItem $kits -Directory |
            Sort-Object Name -Descending |
            ForEach-Object { Join-Path $_.FullName 'x64\dxc.exe' } |
            Where-Object { Test-Path $_ } |
            Select-Object -First 1
        if ($found) { return $found }
    }
    $cmd = Get-Command dxc.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $cachedDxc = Join-Path $toolsDir 'dxc\bin\x64\dxc.exe'
    if (Test-Path $cachedDxc) { return $cachedDxc }
    return $null
}

$dxcPath = Find-Dxc
if (-not $dxcPath) {
    Write-Host '[1/4] Fetching Microsoft DirectXShaderCompiler (dxc.exe)...'
    $dxcZip = Join-Path $depsCache 'dxc-2025_07_14.zip'
    Get-FileCached `
        -Url 'https://github.com/microsoft/DirectXShaderCompiler/releases/download/v1.8.2505.1/dxc_2025_07_14.zip' `
        -Dest $dxcZip `
        -Label 'DirectXShaderCompiler (dxc.exe)'
    $dxcDir = Join-Path $toolsDir 'dxc'
    if (Test-Path $dxcDir) { Remove-Item -Recurse -Force $dxcDir }
    [System.IO.Compression.ZipFile]::ExtractToDirectory($dxcZip, $dxcDir)
    $dxcPath = Join-Path $dxcDir 'bin\x64\dxc.exe'
    if (-not (Test-Path $dxcPath)) {
        throw "dxc.exe not found after extracting $dxcZip"
    }
} else {
    Write-Host "[1/4] Using dxc.exe: $dxcPath"
}
$env:DXC = $dxcPath

# ---------------------------------------------------------------------------
# 2. Build ReLarpory.exe + replacement shaders
# ---------------------------------------------------------------------------
if (-not $SkipBuild) {
    Write-Host '[2/4] Building ReLarpory.exe (release) and compiling replacement shaders...'
    Push-Location $repoRoot
    try {
        & cargo build --locked --release -p larp
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit $LASTEXITCODE)" }
    } finally {
        Pop-Location
    }
} else {
    Write-Host '[2/4] Skipping cargo build (-SkipBuild).'
}

$builtExe = Join-Path $repoRoot 'target\release\ReLarpory.exe'
$builtShaders = Join-Path $repoRoot 'target\shader-replace'
if (-not (Test-Path $builtExe)) { throw "Missing $builtExe" }
if (-not (Test-Path $builtShaders)) { throw "Missing $builtShaders" }

# ---------------------------------------------------------------------------
# 3. Fetch official runtime redistributables (cached in target\runtime-deps\)
# ---------------------------------------------------------------------------
Write-Host '[3/4] Preparing official runtime DLLs (Agility SDK 1.620.2, SDL3 3.4.20, FSR 4.1.2)...'

# 3a. DirectX 12 Agility SDK 1.620.2 (must match apps\larp\src\agility.rs D3D12SDKVersion = 620)
$agilityNupkg = Join-Path $depsCache 'microsoft.direct3d.d3d12.1.620.2.nupkg'
Get-FileCached `
    -Url 'https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/1.620.2/microsoft.direct3d.d3d12.1.620.2.nupkg' `
    -Dest $agilityNupkg `
    -Label 'Microsoft DirectX 12 Agility SDK 1.620.2'

# 3b. SDL3 3.4.20 (controller support beyond XInput)
$sdlZip = Join-Path $depsCache 'SDL3-3.4.20-win32-x64.zip'
Get-FileCached `
    -Url 'https://github.com/libsdl-org/SDL/releases/download/release-3.4.20/SDL3-3.4.20-win32-x64.zip' `
    -Dest $sdlZip `
    -Label 'SDL3 3.4.20 (win32-x64)'

# 3c. AMD FidelityFX SDK v2.3.0 (FSR 4.1.2 upscaler + frame generation + loader)
$fsrCacheDir = Join-Path $depsCache 'fsr-2.3.0'
New-Item -ItemType Directory -Force $fsrCacheDir | Out-Null
$fsrBase = 'https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v2.3.0/Kits/FidelityFX/signedbin'
foreach ($dll in @(
    'amd_fidelityfx_loader_dx12.dll',
    'amd_fidelityfx_upscaler_dx12.dll',
    'amd_fidelityfx_framegeneration_dx12.dll'
)) {
    Get-FileCached -Url "$fsrBase/$dll" -Dest (Join-Path $fsrCacheDir $dll) -Label "AMD FidelityFX $dll"
}

# 3d. Optional NVIDIA DLSS (opt-in via -WithDlss)
$dlssCacheDir = Join-Path $depsCache 'dlss'
if ($WithDlss) {
    New-Item -ItemType Directory -Force $dlssCacheDir | Out-Null
    $dlssBase = 'https://raw.githubusercontent.com/NVIDIA/DLSS/main/lib/Windows_x86_64/rel'
    foreach ($dll in @('nvngx_dlss.dll', 'nvngx_dlssd.dll')) {
        Get-FileCached -Url "$dlssBase/$dll" -Dest (Join-Path $dlssCacheDir $dll) -Label "NVIDIA $dll"
    }
}

# ---------------------------------------------------------------------------
# 4. Stage standalone runnable package into $OutDir
# ---------------------------------------------------------------------------
Write-Host "[4/4] Staging standalone build into $OutDir..."

$binDir       = Join-Path $OutDir 'bin'
$d3d12Dir     = Join-Path $binDir 'D3D12'
$fsrDir       = Join-Path $binDir 'fsr'
$dlssDir      = Join-Path $binDir 'dlss'
$shaderDstDir = Join-Path $binDir 'shader-replace'
New-Item -ItemType Directory -Force $binDir, $d3d12Dir, $fsrDir, $dlssDir, $shaderDstDir | Out-Null

# Launchers from scripts\package\ (preserve user's existing options.ini if present)
$pkgSrc = Join-Path $repoRoot 'scripts\package'
foreach ($f in @('configure.cmd', 'series-x.cmd', 'series-s.cmd')) {
    Copy-Item -Force (Join-Path $pkgSrc $f) (Join-Path $OutDir $f)
}
$optDst = Join-Path $OutDir 'options.ini'
if (-not (Test-Path $optDst)) {
    Copy-Item (Join-Path $pkgSrc 'options.ini') $optDst
}
foreach ($f in @('configure.ps1', 'launch.ps1')) {
    Copy-Item -Force (Join-Path $pkgSrc "bin\$f") (Join-Path $binDir $f)
}

# Executable + compiled replacement shaders
Copy-Item -Force $builtExe (Join-Path $binDir 'ReLarpory.exe')
Copy-Item -Force (Join-Path $builtShaders '*') $shaderDstDir

# DirectX 12 Agility SDK DLLs
Expand-ZipEntry -ZipPath $agilityNupkg -EntrySuffix 'build/native/bin/x64/D3D12Core.dll'      -DestPath (Join-Path $d3d12Dir 'D3D12Core.dll')
Expand-ZipEntry -ZipPath $agilityNupkg -EntrySuffix 'build/native/bin/x64/d3d12SDKLayers.dll' -DestPath (Join-Path $d3d12Dir 'd3d12SDKLayers.dll')

# SDL3.dll
Expand-ZipEntry -ZipPath $sdlZip -EntrySuffix 'SDL3.dll' -DestPath (Join-Path $binDir 'SDL3.dll')

# AMD FSR DLLs
Copy-Item -Force (Join-Path $fsrCacheDir '*.dll') $fsrDir

# Optional DLSS DLLs
if ($WithDlss) {
    Copy-Item -Force (Join-Path $dlssCacheDir '*.dll') $dlssDir
}

# Sanity check
$shaderCount = (Get-ChildItem $shaderDstDir -Filter '*.dxil').Count
foreach ($req in @(
    (Join-Path $binDir 'ReLarpory.exe'),
    (Join-Path $d3d12Dir 'D3D12Core.dll'),
    (Join-Path $binDir 'SDL3.dll'),
    (Join-Path $fsrDir 'amd_fidelityfx_loader_dx12.dll'),
    (Join-Path $OutDir 'configure.cmd'),
    (Join-Path $OutDir 'series-x.cmd')
)) {
    if (-not (Test-Path $req)) { throw "Staging check failed: missing $req" }
}
if ($shaderCount -lt 50) {
    throw "Staging check failed: expected compiled replacement shaders in $shaderDstDir, found $shaderCount .dxil files"
}

if ($Zip) {
    $zipPath = Join-Path (Split-Path -Parent $OutDir) ((Split-Path -Leaf $OutDir) + '-standalone.zip')
    if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
    Write-Host "Creating $zipPath..."
    [System.IO.Compression.ZipFile]::CreateFromDirectory($OutDir, $zipPath)
    Write-Host "ZIP ready: $zipPath"
}

Write-Host ''
Write-Host "Standalone ReLarpory ready in: $OutDir ($shaderCount replacement shaders)"
Write-Host 'Next steps:'
Write-Host "  1. Run $(Join-Path $OutDir 'configure.cmd') and select your game folder."
Write-Host "  2. Launch $(Join-Path $OutDir 'series-x.cmd') (or series-s.cmd)."
