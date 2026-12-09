# Kodagen installer for Windows.
# Installs the MSVC C++ Build Tools (winget) and Rust (rustup-init) if missing,
# then builds Kodagen and installs it to %USERPROFILE%\.cargo\bin with Start Menu and desktop shortcuts.
# Run:  powershell -ExecutionPolicy Bypass -File install.ps1
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

function Say($m) { Write-Host "==> $m" -ForegroundColor Magenta }
function Fail($m) { Write-Host "Gagal: $m" -ForegroundColor Red; exit 1 }

$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path (Join-Path $cargoBin 'cargo.exe')) { $env:Path = "$cargoBin;$env:Path" }

# 1. MSVC C++ build tools (the linker Rust uses on Windows)
function Test-Msvc {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path $vswhere)) { return $false }
    $path = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    return [bool]$path
}
if (-not (Test-Msvc)) {
    if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
        Fail "Visual Studio C++ Build Tools belum terpasang dan winget tidak tersedia. Install 'Build Tools for Visual Studio' (centang 'Desktop development with C++') dari https://visualstudio.microsoft.com/downloads/ lalu jalankan script ini lagi."
    }
    Say "Menginstall Visual Studio C++ Build Tools lewat winget. Bisa 5-15 menit, mungkin muncul jendela izin admin..."
    $override = '--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended'
    foreach ($id in 'Microsoft.VisualStudio.BuildTools', 'Microsoft.VisualStudio.2022.BuildTools') {
        winget install --id $id -e --accept-package-agreements --accept-source-agreements --override $override
        if (Test-Msvc) { break }
    }
    if (-not (Test-Msvc)) {
        Fail "Build Tools belum terdeteksi. Jika instalasi masih berjalan atau perlu restart, tunggu/restart lalu jalankan script ini lagi."
    }
}

# 2. Rust / cargo
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Say "Rust (cargo) belum ada. Menginstall lewat rustup..."
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'aarch64' } else { 'x86_64' }
    $exe = Join-Path $env:TEMP 'rustup-init.exe'
    Invoke-WebRequest "https://static.rust-lang.org/rustup/dist/$arch-pc-windows-msvc/rustup-init.exe" -OutFile $exe -UseBasicParsing
    & $exe -y --profile minimal
    if ($LASTEXITCODE -ne 0) { Fail "rustup-init gagal (kode $LASTEXITCODE)." }
    $env:Path = "$cargoBin;$env:Path"
}
Say "Memakai $(cargo --version)"

# 3. Build + install
Say "Build Kodagen (release). Pertama kali bisa beberapa menit..."
cargo install --path . --locked --force
if ($LASTEXITCODE -ne 0) { Fail "build gagal." }
$bin = Join-Path $cargoBin 'kodagen.exe'
if (-not (Test-Path $bin)) { Fail "binary tidak ditemukan di $bin" }

# 4. Shortcuts
$shell = New-Object -ComObject WScript.Shell
$targets = @(
    (Join-Path ([Environment]::GetFolderPath('Programs')) 'Kodagen.lnk'),
    (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Kodagen.lnk')
)
foreach ($lnkPath in $targets) {
    $lnk = $shell.CreateShortcut($lnkPath)
    $lnk.TargetPath = $bin
    $lnk.WorkingDirectory = $env:USERPROFILE
    $lnk.Description = 'Kodagen coding agent'
    $lnk.Save()
}
Say "Shortcut dibuat di Start Menu dan Desktop."
Say "Selesai! Buka Kodagen dari Start Menu, atau ketik 'kodagen' di terminal baru."
