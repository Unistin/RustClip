# Baut RustClip und legt rustclip.exe neben dieses Skript.
# Funktioniert mit der schlanken Rust-GNU-Toolchain (ohne Visual Studio) und mit MSVC.
# Aufruf:  powershell -ExecutionPolicy Bypass -File .\build.ps1
$ErrorActionPreference = 'Stop'

function Find-Tool($name) {
    $p = Join-Path $env:USERPROFILE ".cargo\bin\$name.exe"
    if (Test-Path $p) { return $p }
    return $name
}
$cargo = Find-Tool 'cargo'
$rustc = Find-Tool 'rustc'
$rustup = Find-Tool 'rustup'

$sysroot = (& $rustc --print sysroot).Trim()
$hostTriple = ((& $rustc -vV) | Select-String '^host: ').ToString().Substring(6).Trim()

# Kurzer Build-Ordner: tief verschachtelte Projektordner sprengen sonst
# die 260-Zeichen-Grenze von Windows ("Das System kann den Pfad nicht finden").
$target = Join-Path $env:TEMP 'rustclip-build'
New-Item -ItemType Directory -Force $target | Out-Null
$env:CARGO_TARGET_DIR = $target

# Keine Pfade dieses PCs in die Exe: Der Compiler baut Quellpfade fuer Fehlermeldungen ein,
# und die enthalten sonst den Windows-Benutzernamen (C:\Users\<name>\.cargo\...).
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$flags = @('--remap-path-prefix', "$cargoHome=cargo",
           '--remap-path-prefix', "$sysroot=rustc",
           '--remap-path-prefix', "$PSScriptRoot=rustclip",
           '--remap-path-prefix', "$target=target")

if ($hostTriple -like '*windows-gnu') {
    # Viele Windows-Crates nutzen "raw-dylib". Die GNU-Toolchain braucht dafür ein dlltool;
    # das mitgelieferte GNU-dlltool verlangt einen Assembler, der fehlt. llvm-ar aus dem
    # offiziellen Paket llvm-tools arbeitet als llvm-dlltool, wenn die Datei so heißt.
    $bin = Join-Path $sysroot "lib\rustlib\$hostTriple\bin"
    $llvmAr = Join-Path $bin 'llvm-ar.exe'
    if (-not (Test-Path $llvmAr)) {
        & $rustup component add llvm-tools
        if ($LASTEXITCODE -ne 0) { throw 'rustup component add llvm-tools fehlgeschlagen' }
    }
    $dlltool = Join-Path $target 'llvm-dlltool.exe'
    Copy-Item $llvmAr $dlltool -Force
    # LLVM-Importbibliotheken + GNU ld ergeben eine Exe, die schon vor main() abstürzt.
    # Deshalb auch mit LLVMs Linker (rust-lld, liegt der Toolchain bei) linken.
    $flags += @('-C', "dlltool=$dlltool", '-C', 'linker=rust-lld', '-C', 'linker-flavor=ld.lld',
                '-C', 'link-arg=-m', '-C', 'link-arg=i386pep')
}
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f

Push-Location $PSScriptRoot
try {
    & $cargo build --release
    if ($LASTEXITCODE -ne 0) { throw 'Build fehlgeschlagen' }
} finally {
    Pop-Location
}

$built = Join-Path $target 'release\rustclip.exe'
$exe = Join-Path $PSScriptRoot 'rustclip.exe'
$old = Join-Path $PSScriptRoot 'rustclip.old.exe'
# Reste eines frueheren Updates wegraeumen (klappt nicht, solange diese alte Version noch laeuft).
Remove-Item $old -Force -ErrorAction SilentlyContinue
$stillRunning = $false
try {
    Copy-Item $built $exe -Force -ErrorAction Stop
} catch {
    # Eine laufende Exe laesst sich unter Windows nicht ueberschreiben, aber umbenennen.
    if (Test-Path $old) { throw 'rustclip.exe ist in Benutzung. Bitte RustClip schliessen und noch einmal bauen.' }
    Rename-Item $exe 'rustclip.old.exe' -ErrorAction Stop
    Copy-Item $built $exe -Force -ErrorAction Stop
    $stillRunning = $true
}
Write-Host "Fertig: $exe"
if ($stillRunning) { Write-Host 'RustClip laeuft noch mit der alten Version: einmal schliessen und neu starten.' }
