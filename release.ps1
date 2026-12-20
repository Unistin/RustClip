# Packt das Download-Paket fuer ein GitHub-Release: release\RustClip-<version>-windows-x64.zip
# mit RustClip.exe, README, LICENSE und THIRD_PARTY_LICENSES.md. Vorher build.ps1 laufen lassen.
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
$exe = Join-Path $root 'rustclip.exe'
if (-not (Test-Path $exe)) { throw 'rustclip.exe fehlt: erst build.ps1 laufen lassen.' }
$name = "RustClip-$version-windows-x64"
$out = Join-Path $root 'release'
$stage = Join-Path $out $name
Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item $exe (Join-Path $stage 'RustClip.exe')
foreach ($f in 'README.md', 'LICENSE', 'THIRD_PARTY_LICENSES.md') { Copy-Item (Join-Path $root $f) $stage }
$zip = Join-Path $out "$name.zip"
Remove-Item $zip -Force -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
Remove-Item $stage -Recurse -Force
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
Write-Host "Fertig: $zip"
Write-Host "SHA-256: $hash"
