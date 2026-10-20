# 配布zip作成: DrawingPdfOptimizer
#
# 使い方:
#   .\build-dist.ps1
#
# 成果物: dist\DrawingPdfOptimizer-<version>.zip
#
# 配布物は dpo.exe（Rust本体）と PowerShell のGUIだけで動く。
# Python ランタイムも Ghostscript も同梱しない。
$ErrorActionPreference = "Stop"

$appRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$engine = Join-Path $appRoot "dpo.exe"
$distDir = Join-Path $appRoot "dist"

if (-not (Test-Path -LiteralPath $engine -PathType Leaf)) {
    throw "dpo.exe が見つかりません。native\dpo で 'cargo build --release' を実行し、target\release\dpo.exe を直下へコピーしてください。"
}

# 版数はエンジン自身から取る（version.py は廃止済み）
$version = (& $engine --version 2>$null | Select-Object -First 1)
if ([string]::IsNullOrWhiteSpace($version)) { throw "dpo.exe --version から版数を取得できません。" }

$stageName = "DrawingPdfOptimizer-$version"
$stage = Join-Path $distDir $stageName
if (Test-Path -LiteralPath $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Path $stage -Force | Out-Null

# 配布するファイル（これ以外は入れない）
$files = @(
    "dpo.exe",
    "gui.ps1",
    "rasterize_gui.ps1",
    "Start.cmd",
    "Rasterize.cmd",
    "Start.exe",
    "Rasterize.exe",
    "使い方.html",
    "README.md",
    "LICENSE"
)

foreach ($name in $files) {
    $source = Join-Path $appRoot $name
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
        throw "配布物に必要なファイルがありません: $name"
    }
    Copy-Item -LiteralPath $source -Destination (Join-Path $stage $name)
}

# .cmd は CRLF を保つ（メモ帳でも壊れないように）
foreach ($cmd in @("Start.cmd", "Rasterize.cmd")) {
    $path = Join-Path $stage $cmd
    $content = Get-Content -LiteralPath $path -Raw
    $content = $content -replace "`r`n", "`n" -replace "`n", "`r`n"
    [System.IO.File]::WriteAllText($path, $content, [System.Text.Encoding]::ASCII)
}

# PowerShell スクリプトは UTF-8 BOM 必須。
# Windows PowerShell 5.1 は BOM が無いと日本語をANSIとして読み、構文エラーで起動しない。
$utf8Bom = New-Object System.Text.UTF8Encoding($true)
foreach ($ps in @("gui.ps1", "rasterize_gui.ps1")) {
    $path = Join-Path $stage $ps
    $text = [System.IO.File]::ReadAllText($path, [System.Text.Encoding]::UTF8)
    [System.IO.File]::WriteAllText($path, $text, $utf8Bom)
}

# 同梱物の確認: Python と Ghostscript が紛れ込んでいないこと
$forbidden = Get-ChildItem $stage -Recurse -File |
    Where-Object { $_.Name -match "python|gswin|Ghostscript" -or $_.Extension -eq ".py" }
if ($forbidden) {
    $names = ($forbidden | ForEach-Object { $_.Name }) -join ", "
    throw "配布物に不要なファイルが含まれています: $names"
}

$zipPath = Join-Path $distDir "$stageName.zip"
if (Test-Path -LiteralPath $zipPath) { Remove-Item $zipPath -Force }
Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zipPath -CompressionLevel Optimal

$size = (Get-Item $zipPath).Length
$fileCount = (Get-ChildItem $stage -Recurse -File | Measure-Object).Count
Write-Output "作成: $zipPath"
Write-Output "版数: $version"
Write-Output "ファイル数: $fileCount"
Write-Output ("サイズ: {0:N1} MB" -f ($size / 1MB))
