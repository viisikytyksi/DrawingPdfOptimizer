param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$InputPdf
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

$appRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
# 本体は Rust 実装（native/dpo）を配布フォルダー直下の dpo.exe として同梱する。
# Python ランタイムは不要。開発時はビルド成果物へフォールバックする。
$engineExe = Join-Path $appRoot "dpo.exe"
if (-not (Test-Path -LiteralPath $engineExe -PathType Leaf)) {
    $devExe = Join-Path $appRoot "native\dpo\target\release\dpo.exe"
    if (Test-Path -LiteralPath $devExe -PathType Leaf) { $engineExe = $devExe }
}
$script:process = $null
$script:stderrBuffer = [System.Text.StringBuilder]::new()

# Read version from the engine itself (dpo --version)
$appVersion = "0.0.0"
try {
    $appVersion = (& $engineExe --version 2>$null | Select-Object -First 1)
    if ([string]::IsNullOrWhiteSpace($appVersion)) { $appVersion = "0.0.0" }
} catch {
    $appVersion = "0.0.0"
}

# NAS log directory (same as 202604端末調査.vbs strNAS)
$script:logDir = "\\10.1.4.110\総室0000\0060 電算関係\★３課PC管理リスト"

# Resolve user full name via WMI (same as 202604端末調査.vbs)
$script:userName = $env:USERNAME
$script:userFullname = ""
try {
    $wmiUser = Get-CimInstance Win32_UserAccount -Filter "Name='$($env:USERNAME)'" -ErrorAction Stop
    if ($wmiUser.FullName) { $script:userFullname = $wmiUser.FullName }
} catch {
    try {
        $netOut = & cmd /c "net user $env:USERNAME /domain" 2>$null
        foreach ($line in $netOut) {
            if ($line -match '全 域  \s*(.+)$') {
                $script:userFullname = $Matches[1].Trim()
                break
            }
        }
    } catch {}
}

# Check NAS accessibility; fall back to app folder if unreachable.
# Re-run before every job so a NAS that dropped after startup is detected.
function Resolve-LogDest {
    try {
        if (-not (Test-Path -LiteralPath $script:logDir -PathType Container -ErrorAction Stop)) {
            throw "NAS not accessible"
        }
        $testFile = Join-Path $script:logDir "_.logtest"
        [System.IO.File]::WriteAllText($testFile, "test", [System.Text.Encoding]::UTF8)
        Remove-Item $testFile -Force
        return $script:logDir
    } catch {
        return $appRoot
    }
}
$script:logDest = Resolve-LogDest

function Quote-Argument([string]$value) {
    return '"' + $value.Replace('\', '\').Replace('"', '\"') + '"'
}

function Format-Size([double]$bytes) {
    if ($bytes -ge 1MB) { return "{0:N1} MB" -f ($bytes / 1MB) }
    if ($bytes -ge 1KB) { return "{0:N1} KB" -f ($bytes / 1KB) }
    return "$([int]$bytes) B"
}

function Format-Percent([double]$before, [double]$after) {
    if ($before -gt 0) { return [Math]::Round((1 - $after / $before) * 100) }
    return 0
}

# ---------------------------------------------------------------------------
# Form / layout
# ---------------------------------------------------------------------------
$form = New-Object System.Windows.Forms.Form
$form.Text = "PDF 軽量化・2値化 v$appVersion"
$form.Size = New-Object System.Drawing.Size(880, 720)
$form.MinimumSize = New-Object System.Drawing.Size(760, 600)
$form.StartPosition = "CenterScreen"
$form.Font = New-Object System.Drawing.Font("Yu Gothic UI", 9)
$form.AllowDrop = $true

$addButton = New-Object System.Windows.Forms.Button
$addButton.Text = "PDFを追加..."
$addButton.Location = New-Object System.Drawing.Point(12, 12)
$addButton.Size = New-Object System.Drawing.Size(110, 30)
$addButton.Anchor = "Top,Left"
$form.Controls.Add($addButton)

$removeButton = New-Object System.Windows.Forms.Button
$removeButton.Text = "選択を削除"
$removeButton.Location = New-Object System.Drawing.Point(128, 12)
$removeButton.Size = New-Object System.Drawing.Size(100, 30)
$removeButton.Anchor = "Top,Left"
$form.Controls.Add($removeButton)

$clearButton = New-Object System.Windows.Forms.Button
$clearButton.Text = "すべて消去"
$clearButton.Location = New-Object System.Drawing.Point(234, 12)
$clearButton.Size = New-Object System.Drawing.Size(95, 30)
$clearButton.Anchor = "Top,Left"
$form.Controls.Add($clearButton)

$fileList = New-Object System.Windows.Forms.ListView
$fileList.Location = New-Object System.Drawing.Point(12, 50)
$fileList.Size = New-Object System.Drawing.Size(856, 300)
$fileList.Anchor = "Top,Bottom,Left,Right"
$fileList.View = "Details"
$fileList.FullRowSelect = $true
$fileList.MultiSelect = $true
$fileList.GridLines = $true
$fileList.HeaderStyle = "Nonclickable"
$fileList.AllowDrop = $true
[void]$fileList.Columns.Add("ファイル名", 280)
[void]$fileList.Columns.Add("元サイズ", 85)
$fileList.Columns[1].TextAlign = "Right"
[void]$fileList.Columns.Add("処理後", 85)
$fileList.Columns[2].TextAlign = "Right"
[void]$fileList.Columns.Add("削減率", 75)
$fileList.Columns[3].TextAlign = "Right"
[void]$fileList.Columns.Add("内訳 / 状態", 300)
$form.Controls.Add($fileList)

$outputGroup = New-Object System.Windows.Forms.GroupBox
$outputGroup.Text = "保存先"
$outputGroup.Location = New-Object System.Drawing.Point(12, 360)
$outputGroup.Size = New-Object System.Drawing.Size(856, 82)
$outputGroup.Anchor = "Bottom,Left,Right"
$form.Controls.Add($outputGroup)

$outputText = New-Object System.Windows.Forms.TextBox
$outputText.Location = New-Object System.Drawing.Point(12, 24)
$outputText.Size = New-Object System.Drawing.Size(730, 25)
$outputText.Anchor = "Top,Left,Right"
$outputGroup.Controls.Add($outputText)

$browseButton = New-Object System.Windows.Forms.Button
$browseButton.Text = "参照..."
$browseButton.Location = New-Object System.Drawing.Point(750, 21)
$browseButton.Size = New-Object System.Drawing.Size(82, 28)
$browseButton.Anchor = "Top,Right"
$outputGroup.Controls.Add($browseButton)

$outputHint = New-Object System.Windows.Forms.Label
$outputHint.Text = "空欄なら元PDFと同じフォルダーへ別名保存"
$outputHint.Location = New-Object System.Drawing.Point(12, 54)
$outputHint.AutoSize = $true
$outputGroup.Controls.Add($outputHint)

$openOutputButton = New-Object System.Windows.Forms.Button
$openOutputButton.Text = "保存先を開く"
$openOutputButton.Location = New-Object System.Drawing.Point(12, 452)
$openOutputButton.Size = New-Object System.Drawing.Size(110, 30)
$openOutputButton.Anchor = "Bottom,Left"
$openOutputButton.Enabled = $false
$form.Controls.Add($openOutputButton)

$settings = New-Object System.Windows.Forms.GroupBox
$settings.Text = "最適化設定"
$settings.Location = New-Object System.Drawing.Point(12, 492)
$settings.Size = New-Object System.Drawing.Size(856, 110)
$settings.Anchor = "Bottom,Left,Right"
$form.Controls.Add($settings)

$modeLabel = New-Object System.Windows.Forms.Label
$modeLabel.Text = "処理モード"
$modeLabel.Location = New-Object System.Drawing.Point(12, 28)
$modeLabel.AutoSize = $true
$settings.Controls.Add($modeLabel)

$modeCombo = New-Object System.Windows.Forms.ComboBox
$modeCombo.Location = New-Object System.Drawing.Point(115, 24)
$modeCombo.Size = New-Object System.Drawing.Size(220, 25)
$modeCombo.DropDownStyle = "DropDownList"
[void]$modeCombo.Items.AddRange(@("自動判定（おすすめ）", "図面2値化（白黒1bit）", "カラー軽量化（JPEG）", "無劣化（メタデータ削除のみ）"))
$modeCombo.SelectedIndex = 0
$settings.Controls.Add($modeCombo)

$pageSizeLabel = New-Object System.Windows.Forms.Label
$pageSizeLabel.Text = "用紙サイズ統一"
$pageSizeLabel.Location = New-Object System.Drawing.Point(350, 28)
$pageSizeLabel.AutoSize = $true
$settings.Controls.Add($pageSizeLabel)

$pageSizeCombo = New-Object System.Windows.Forms.ComboBox
$pageSizeCombo.Location = New-Object System.Drawing.Point(445, 24)
$pageSizeCombo.Size = New-Object System.Drawing.Size(170, 25)
$pageSizeCombo.DropDownStyle = "DropDownList"
[void]$pageSizeCombo.Items.AddRange(@("変更しない", "A3 に統一", "A4 に統一", "A2 に統一", "最多サイズに統一"))
$pageSizeCombo.SelectedIndex = 0
$settings.Controls.Add($pageSizeCombo)

$colorDpiLabel = New-Object System.Windows.Forms.Label
$colorDpiLabel.Text = "カラー解像度"
$colorDpiLabel.Location = New-Object System.Drawing.Point(12, 68)
$colorDpiLabel.AutoSize = $true
$settings.Controls.Add($colorDpiLabel)

$colorDpiCombo = New-Object System.Windows.Forms.ComboBox
$colorDpiCombo.Location = New-Object System.Drawing.Point(115, 64)
$colorDpiCombo.Size = New-Object System.Drawing.Size(80, 25)
$colorDpiCombo.DropDownStyle = "DropDownList"
[void]$colorDpiCombo.Items.AddRange(@("150", "200", "300"))
$colorDpiCombo.SelectedItem = "150"
$settings.Controls.Add($colorDpiCombo)

$jpegLabel = New-Object System.Windows.Forms.Label
$jpegLabel.Text = "JPEG画質"
$jpegLabel.Location = New-Object System.Drawing.Point(210, 68)
$jpegLabel.AutoSize = $true
$settings.Controls.Add($jpegLabel)

$jpegQualityCombo = New-Object System.Windows.Forms.ComboBox
$jpegQualityCombo.Location = New-Object System.Drawing.Point(300, 64)
$jpegQualityCombo.Size = New-Object System.Drawing.Size(130, 25)
$jpegQualityCombo.DropDownStyle = "DropDownList"
[void]$jpegQualityCombo.Items.AddRange(@("標準 (80)", "高画質 (85)", "高圧縮 (65)"))
$jpegQualityCombo.SelectedIndex = 0
$settings.Controls.Add($jpegQualityCombo)

$dpiLabel = New-Object System.Windows.Forms.Label
$dpiLabel.Text = "図面解像度"
$dpiLabel.Location = New-Object System.Drawing.Point(445, 68)
$dpiLabel.AutoSize = $true
$settings.Controls.Add($dpiLabel)

$dpiCombo = New-Object System.Windows.Forms.ComboBox
$dpiCombo.Location = New-Object System.Drawing.Point(540, 64)
$dpiCombo.Size = New-Object System.Drawing.Size(80, 25)
$dpiCombo.DropDownStyle = "DropDownList"
[void]$dpiCombo.Items.AddRange(@("200", "300", "400"))
$dpiCombo.SelectedItem = "300"
$settings.Controls.Add($dpiCombo)

$stripMetadata = New-Object System.Windows.Forms.CheckBox
$stripMetadata.Text = "PDFメタデータを削除（公告掲載向け）"
$stripMetadata.Location = New-Object System.Drawing.Point(635, 66)
$stripMetadata.AutoSize = $true
$stripMetadata.Checked = $true
$settings.Controls.Add($stripMetadata)

$detailToggleButton = New-Object System.Windows.Forms.Button
$detailToggleButton.Text = "2値化の詳細設定 ▼"
$detailToggleButton.Location = New-Object System.Drawing.Point(12, 612)
$detailToggleButton.Size = New-Object System.Drawing.Size(200, 28)
$detailToggleButton.Anchor = "Bottom,Left"
$form.Controls.Add($detailToggleButton)

$detailGroup = New-Object System.Windows.Forms.GroupBox
$detailGroup.Text = "2値化の詳細設定"
$detailGroup.Location = New-Object System.Drawing.Point(12, 648)
$detailGroup.Size = New-Object System.Drawing.Size(856, 170)
$detailGroup.Anchor = "Bottom,Left,Right"
$detailGroup.Visible = $false
$form.Controls.Add($detailGroup)

$autoContrast = New-Object System.Windows.Forms.CheckBox
$autoContrast.Text = "自動コントラスト"
$autoContrast.Location = New-Object System.Drawing.Point(12, 25)
$autoContrast.AutoSize = $true
$autoContrast.Checked = $true
$detailGroup.Controls.Add($autoContrast)

$sharpen = New-Object System.Windows.Forms.CheckBox
$sharpen.Text = "線を明瞭化"
$sharpen.Location = New-Object System.Drawing.Point(260, 25)
$sharpen.AutoSize = $true
$sharpen.Checked = $false
$detailGroup.Controls.Add($sharpen)

$denoise = New-Object System.Windows.Forms.CheckBox
$denoise.Text = "ノイズ除去（薄いスキャン向け）"
$denoise.Location = New-Object System.Drawing.Point(480, 25)
$denoise.AutoSize = $true
$denoise.Checked = $true
$detailGroup.Controls.Add($denoise)

$includeSmall = New-Object System.Windows.Forms.CheckBox
$includeSmall.Text = "小さい画像（ロゴ・印影など）も対象にする"
$includeSmall.Location = New-Object System.Drawing.Point(12, 55)
$includeSmall.AutoSize = $true
$detailGroup.Controls.Add($includeSmall)

$contrastLabel = New-Object System.Windows.Forms.Label
$contrastLabel.Text = "コントラスト"
$contrastLabel.Location = New-Object System.Drawing.Point(12, 95)
$contrastLabel.AutoSize = $true
$detailGroup.Controls.Add($contrastLabel)

$contrastTrack = New-Object System.Windows.Forms.TrackBar
$contrastTrack.Location = New-Object System.Drawing.Point(105, 83)
$contrastTrack.Size = New-Object System.Drawing.Size(210, 45)
$contrastTrack.Minimum = 100
$contrastTrack.Maximum = 150
$contrastTrack.Value = 115
$contrastTrack.TickFrequency = 10
$detailGroup.Controls.Add($contrastTrack)

$contrastValueLabel = New-Object System.Windows.Forms.Label
$contrastValueLabel.Text = "1.15"
$contrastValueLabel.Location = New-Object System.Drawing.Point(325, 95)
$contrastValueLabel.AutoSize = $true
$detailGroup.Controls.Add($contrastValueLabel)

$thresholdLabel = New-Object System.Windows.Forms.Label
$thresholdLabel.Text = "黒を増減"
$thresholdLabel.Location = New-Object System.Drawing.Point(350, 95)
$thresholdLabel.AutoSize = $true
$detailGroup.Controls.Add($thresholdLabel)

$thresholdTrack = New-Object System.Windows.Forms.TrackBar
$thresholdTrack.Location = New-Object System.Drawing.Point(425, 83)
$thresholdTrack.Size = New-Object System.Drawing.Size(240, 45)
$thresholdTrack.Minimum = -30
$thresholdTrack.Maximum = 30
$thresholdTrack.Value = 0
$thresholdTrack.TickFrequency = 10
$detailGroup.Controls.Add($thresholdTrack)

$thresholdValueLabel = New-Object System.Windows.Forms.Label
$thresholdValueLabel.Text = "0"
$thresholdValueLabel.Location = New-Object System.Drawing.Point(675, 95)
$thresholdValueLabel.AutoSize = $true
$detailGroup.Controls.Add($thresholdValueLabel)

$progress = New-Object System.Windows.Forms.ProgressBar
$progress.Location = New-Object System.Drawing.Point(12, 660)
$progress.Size = New-Object System.Drawing.Size(430, 25)
$progress.Anchor = "Bottom,Left,Right"
$form.Controls.Add($progress)

$startButton = New-Object System.Windows.Forms.Button
$startButton.Text = "最適化を開始"
$startButton.Location = New-Object System.Drawing.Point(452, 656)
$startButton.Size = New-Object System.Drawing.Size(125, 32)
$startButton.Anchor = "Bottom,Right"
$form.Controls.Add($startButton)

$estimateButton = New-Object System.Windows.Forms.Button
$estimateButton.Text = "サイズ見積もり"
$estimateButton.Location = New-Object System.Drawing.Point(583, 656)
$estimateButton.Size = New-Object System.Drawing.Size(125, 32)
$estimateButton.Anchor = "Bottom,Right"
$form.Controls.Add($estimateButton)

$cancelButton = New-Object System.Windows.Forms.Button
$cancelButton.Text = "中止"
$cancelButton.Location = New-Object System.Drawing.Point(714, 656)
$cancelButton.Size = New-Object System.Drawing.Size(82, 32)
$cancelButton.Anchor = "Bottom,Right"
$cancelButton.Enabled = $false
$form.Controls.Add($cancelButton)

$statusLabel = New-Object System.Windows.Forms.Label
$statusLabel.Text = "PDFを追加してください。"
$statusLabel.Location = New-Object System.Drawing.Point(12, 695)
$statusLabel.Size = New-Object System.Drawing.Size(856, 20)
$statusLabel.Anchor = "Bottom,Left,Right"
$form.Controls.Add($statusLabel)

$openDialog = New-Object System.Windows.Forms.OpenFileDialog
$openDialog.Filter = "PDF (*.pdf)|*.pdf"
$openDialog.Multiselect = $true

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
function Get-ModeValue {
    switch ($modeCombo.SelectedIndex) {
        1 { return "binarize" }
        2 { return "color" }
        3 { return "lossless" }
        default { return "auto" }
    }
}

function Get-PageSizeValue {
    switch ($pageSizeCombo.SelectedIndex) {
        1 { return "a3" }
        2 { return "a4" }
        3 { return "a2" }
        4 { return "auto" }
        default { return "none" }
    }
}

function Get-JpegQuality {
    switch ($jpegQualityCombo.SelectedIndex) {
        1 { return "85" }
        2 { return "65" }
        default { return "80" }
    }
}

function Update-ModeControls {
    $idx = $modeCombo.SelectedIndex
    $colorEnabled = ($idx -eq 0 -or $idx -eq 2)
    $binEnabled = ($idx -eq 0 -or $idx -eq 1)
    $colorDpiCombo.Enabled = $colorEnabled
    $colorDpiLabel.Enabled = $colorEnabled
    $jpegQualityCombo.Enabled = $colorEnabled
    $jpegLabel.Enabled = $colorEnabled
    $dpiCombo.Enabled = $binEnabled
    $dpiLabel.Enabled = $binEnabled
}

function Set-RunningState([bool]$busy) {
    $addButton.Enabled = -not $busy
    $removeButton.Enabled = -not $busy
    $clearButton.Enabled = -not $busy
    $browseButton.Enabled = -not $busy
    $startButton.Enabled = -not $busy
    $estimateButton.Enabled = -not $busy
    $modeCombo.Enabled = -not $busy
    $pageSizeCombo.Enabled = -not $busy
    $colorDpiCombo.Enabled = -not $busy
    $jpegQualityCombo.Enabled = -not $busy
    $dpiCombo.Enabled = -not $busy
    $stripMetadata.Enabled = -not $busy
    $detailToggleButton.Enabled = -not $busy
    $detailGroup.Enabled = -not $busy
    $cancelButton.Enabled = $busy
    if ($busy) { $openOutputButton.Enabled = $false }
    if (-not $busy) { Update-ModeControls }
}

function Find-ListItem([string]$fullPath) {
    foreach ($item in $fileList.Items) {
        if ($item.Tag -eq $fullPath) { return $item }
    }
    return $null
}

function Find-ListItemByName([string]$name) {
    foreach ($item in $fileList.Items) {
        if ($item.Text -eq $name) { return $item }
    }
    return $null
}

function Reset-ResultColumns {
    foreach ($item in $fileList.Items) {
        $item.SubItems[2].Text = ""
        $item.SubItems[3].Text = ""
        $item.SubItems[4].Text = ""
    }
}

function Build-CommonArguments {
    $arguments = @("--progress",
        "--log-dir", (Quote-Argument $script:logDest),
        "--log-fallback-dir", (Quote-Argument $appRoot),
        "--fullname", (Quote-Argument $script:userFullname),
        "--mode", (Get-ModeValue),
        "--page-size", (Get-PageSizeValue),
        "--dpi", $dpiCombo.SelectedItem,
        "--color-dpi", $colorDpiCombo.SelectedItem,
        "--jpeg-quality", (Get-JpegQuality),
        "--contrast", ($contrastTrack.Value / 100.0), "--threshold", $thresholdTrack.Value)
    if (-not $autoContrast.Checked) { $arguments += "--no-auto-contrast" }
    if ($sharpen.Checked) { $arguments += "--sharpen" }
    if ($includeSmall.Checked) { $arguments += "--include-small" }
    if ($denoise.Checked) { $arguments += "--denoise" }
    if (-not $stripMetadata.Checked) { $arguments += "--keep-metadata" }
    return $arguments
}

function Start-EngineProcess([string[]]$arguments) {
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName = $engineExe
    $info.Arguments = $arguments -join " "
    $info.WorkingDirectory = $appRoot
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $info.StandardErrorEncoding = [System.Text.Encoding]::UTF8
    $script:process = New-Object System.Diagnostics.Process
    $script:process.StartInfo = $info
    [void]$script:process.Start()
    Set-RunningState $true
    $script:setBusy.Invoke($true)
    $script:runWatch = [System.Diagnostics.Stopwatch]::StartNew()
    $script:asyncPending = $null
    $script:asyncCarry = ""
    $timer.Start()
}

function Show-EstimateDialog($estimates) {
    $dialog = New-Object System.Windows.Forms.Form
    $dialog.Text = "見積もり結果"
    $dialog.Size = New-Object System.Drawing.Size(640, 520)
    $dialog.MinimumSize = New-Object System.Drawing.Size(520, 420)
    $dialog.StartPosition = "CenterParent"
    $dialog.Font = New-Object System.Drawing.Font("Yu Gothic UI", 9)

    $textBox = New-Object System.Windows.Forms.TextBox
    $textBox.Location = New-Object System.Drawing.Point(12, 12)
    $textBox.Size = New-Object System.Drawing.Size(616, 280)
    $textBox.Anchor = "Top,Bottom,Left,Right"
    $textBox.Multiline = $true
    $textBox.ReadOnly = $true
    $textBox.ScrollBars = "Vertical"
    $textBox.Font = New-Object System.Drawing.Font("Consolas", 9)
    $dialog.Controls.Add($textBox)

    $lines = @()
    $totalBefore = 0.0; $totalLossless = 0.0; $totalColor = 0.0; $totalAuto = 0.0; $totalBin = 0.0
    $sumBin = 0; $sumColor = 0; $sumKept = 0; $anySampled = $false
    foreach ($e in $estimates) {
        $totalBefore += [double]$e.bytes_before
        $totalLossless += [double]$e.lossless_bytes
        $totalColor += [double]$e.color_bytes
        $totalAuto += [double]$e.auto_bytes
        $totalBin += [double]$e.binarize_bytes
        $sumBin += [int]$e.auto_binarized
        $sumColor += [int]$e.auto_color
        $sumKept += [int]$e.auto_kept
        if ($e.sampled) { $anySampled = $true }
    }
    if ($estimates.Count -gt 1) {
        foreach ($e in $estimates) {
            $lines += "【$([System.IO.Path]::GetFileName([string]$e.input))】"
            $lines += "  無劣化: 約 $(Format-Size $e.lossless_bytes)（-$(Format-Percent $e.bytes_before $e.lossless_bytes)%）"
            $lines += "  カラー軽量化: 約 $(Format-Size $e.color_bytes)（-$(Format-Percent $e.bytes_before $e.color_bytes)%）"
            $lines += "  自動判定: 約 $(Format-Size $e.auto_bytes)（-$(Format-Percent $e.bytes_before $e.auto_bytes)%） [2値化 $($e.auto_binarized) / カラー $($e.auto_color) / 維持 $($e.auto_kept)]"
            $lines += "  図面2値化: 約 $(Format-Size $e.binarize_bytes)（-$(Format-Percent $e.bytes_before $e.binarize_bytes)%）"
            $lines += ""
        }
        $lines += "【合計】"
    }
    $lines += "無劣化（メタデータ削除のみ）: 約 $(Format-Size $totalLossless)（-$(Format-Percent $totalBefore $totalLossless)%）"
    $lines += "カラー軽量化: 約 $(Format-Size $totalColor)（-$(Format-Percent $totalBefore $totalColor)%）"
    $lines += "自動判定（おすすめ）: 約 $(Format-Size $totalAuto)（-$(Format-Percent $totalBefore $totalAuto)%） [2値化 $sumBin / カラー $sumColor / 維持 $sumKept]"
    $lines += "図面2値化: 約 $(Format-Size $totalBin)（-$(Format-Percent $totalBefore $totalBin)%）"
    $lines += ""
    if ($anySampled) {
        $lines += "※ 20枚サンプリング推定・誤差±5〜10%"
    } else {
        $lines += "※ 実測ベース"
    }
    $textBox.Text = $lines -join "`r`n"

    $radioDefs = @(
        @("自動判定（おすすめ）", 0),
        @("図面2値化（白黒1bit）", 1),
        @("カラー軽量化（JPEG）", 2),
        @("無劣化（メタデータ削除のみ）", 3)
    )
    $radios = @()
    $y = 304
    foreach ($def in $radioDefs) {
        $radio = New-Object System.Windows.Forms.RadioButton
        $radio.Text = $def[0]
        $radio.Location = New-Object System.Drawing.Point(12, $y)
        $radio.AutoSize = $true
        $radio.Tag = $def[1]
        $dialog.Controls.Add($radio)
        $radios += $radio
        $y += 28
    }
    $radios[0].Checked = $true

    $applyButton = New-Object System.Windows.Forms.Button
    $applyButton.Text = "選択したモードを適用"
    $applyButton.Location = New-Object System.Drawing.Point(12, 424)
    $applyButton.Size = New-Object System.Drawing.Size(200, 32)
    $applyButton.Anchor = "Bottom,Left"
    $applyButton.Add_Click({
        foreach ($r in $radios) {
            if ($r.Checked) { $modeCombo.SelectedIndex = [int]$r.Tag; break }
        }
        $dialog.DialogResult = "OK"
        $dialog.Close()
    })
    $dialog.Controls.Add($applyButton)

    $closeButton = New-Object System.Windows.Forms.Button
    $closeButton.Text = "閉じる"
    $closeButton.Location = New-Object System.Drawing.Point(228, 424)
    $closeButton.Size = New-Object System.Drawing.Size(110, 32)
    $closeButton.Anchor = "Bottom,Left"
    $closeButton.Add_Click({ $dialog.DialogResult = "Cancel"; $dialog.Close() })
    $dialog.Controls.Add($closeButton)

    [void]$dialog.ShowDialog($form)
}

# ---------------------------------------------------------------------------
# File list handling
# ---------------------------------------------------------------------------
function Add-PdfFiles([string[]]$paths) {
    foreach ($file in $paths) {
        if ([string]::IsNullOrWhiteSpace($file)) { continue }
        if ((Test-Path -LiteralPath $file -PathType Leaf) -and ([System.IO.Path]::GetExtension($file) -ieq ".pdf")) {
            $fullPath = [System.IO.Path]::GetFullPath($file)
            if (-not (Find-ListItem $fullPath)) {
                $item = New-Object System.Windows.Forms.ListViewItem([System.IO.Path]::GetFileName($fullPath))
                $sizeText = ""
                try { $sizeText = Format-Size ([double](Get-Item -LiteralPath $fullPath).Length) } catch {}
                [void]$item.SubItems.Add($sizeText)
                [void]$item.SubItems.Add("")
                [void]$item.SubItems.Add("")
                [void]$item.SubItems.Add("")
                $item.Tag = $fullPath
                [void]$fileList.Items.Add($item)
            }
        }
    }
}

$addButton.Add_Click({
    if ($openDialog.ShowDialog() -eq "OK") { Add-PdfFiles $openDialog.FileNames }
})
$removeButton.Add_Click({
    foreach ($item in @($fileList.SelectedItems)) { $fileList.Items.Remove($item) }
})
$clearButton.Add_Click({ $fileList.Items.Clear() })

$fileList.Add_KeyDown({
    if ($_.KeyCode -eq "Delete") {
        foreach ($item in @($fileList.SelectedItems)) { $fileList.Items.Remove($item) }
    }
})

$dragEnterHandler = {
    if ($_.Data.GetDataPresent([System.Windows.Forms.DataFormats]::FileDrop)) {
        $pdfFound = @($_.Data.GetData([System.Windows.Forms.DataFormats]::FileDrop)) |
            Where-Object { [System.IO.Path]::GetExtension($_) -ieq ".pdf" } |
            Select-Object -First 1
        $_.Effect = if ($pdfFound) {
            [System.Windows.Forms.DragDropEffects]::Copy
        } else {
            [System.Windows.Forms.DragDropEffects]::None
        }
    }
}
$dragDropHandler = {
    Add-PdfFiles @($_.Data.GetData([System.Windows.Forms.DataFormats]::FileDrop))
}
$fileList.Add_DragEnter($dragEnterHandler)
$fileList.Add_DragDrop($dragDropHandler)
$form.Add_DragEnter($dragEnterHandler)
$form.Add_DragDrop($dragDropHandler)

$folderDialog = New-Object System.Windows.Forms.FolderBrowserDialog
$browseButton.Add_Click({
    if ($folderDialog.ShowDialog() -eq "OK") { $outputText.Text = $folderDialog.SelectedPath }
})

$openOutputButton.Add_Click({
    $target = $outputText.Text
    if ([string]::IsNullOrWhiteSpace($target)) {
        $first = $fileList.Items | Select-Object -First 1
        if ($first) { $target = [System.IO.Path]::GetDirectoryName([string]$first.Tag) }
    }
    if ($target -and (Test-Path -LiteralPath $target -PathType Container)) {
        Start-Process explorer.exe -ArgumentList (Quote-Argument $target)
    }
})

$modeCombo.Add_SelectedIndexChanged({ Update-ModeControls })
$contrastTrack.Add_ValueChanged({
    $contrastValueLabel.Text = "{0:N2}" -f ($contrastTrack.Value / 100.0)
})
$thresholdTrack.Add_ValueChanged({
    if ($thresholdTrack.Value -gt 0) { $thresholdValueLabel.Text = "+$($thresholdTrack.Value)" }
    elseif ($thresholdTrack.Value -lt 0) { $thresholdValueLabel.Text = "$($thresholdTrack.Value)" }
    else { $thresholdValueLabel.Text = "0" }
})

$script:detailExpanded = $false
$detailToggleButton.Add_Click({
    if ($script:detailExpanded) {
        $detailGroup.Visible = $false
        $detailToggleButton.Text = "2値化の詳細設定 ▼"
        $script:detailExpanded = $false
        if ($form.Height -gt $form.MinimumSize.Height + 180) { $form.Height -= 180 }
    } else {
        $detailGroup.Visible = $true
        $detailToggleButton.Text = "2値化の詳細設定 ▲"
        $script:detailExpanded = $true
        $form.Height += 180
        $detailGroup.Location = New-Object System.Drawing.Point(12, $detailToggleButton.Top + $detailToggleButton.Height + 4)
    }
})

# ---------------------------------------------------------------------------
# Process / progress handling
# ---------------------------------------------------------------------------
$script:logWarnPath = ""
$script:logWarnError = ""
$script:logMovedPath = ""
$script:fileErrors = @()
$script:sawProgress = $false
$script:runWatch = $null
$script:asyncPending = $null
$script:asyncBuffer = New-Object byte[] 65536
$script:asyncCarry = ""
$script:runKind = "optimize"

$script:setBusy = {
    param([bool]$busy)
    if ($busy) {
        $script:sawProgress = $false
        $progress.Style = "Marquee"
        $progress.MarqueeAnimationSpeed = 40
    } else {
        $progress.MarqueeAnimationSpeed = 0
        $progress.Style = "Blocks"
        $progress.Value = 0
    }
}

$script:progressLine = { param([string]$line)
    if ([string]::IsNullOrWhiteSpace($line)) { return }
    try {
        $ev = $line | ConvertFrom-Json
        switch ($ev.type) {
            "file_start" {
                if (-not $script:sawProgress) {
                    $statusLabel.Text = "[$($ev.file)/$($ev.total_files)] $($ev.name) を読み込み中..."
                }
            }
            "progress" {
                if (-not $script:sawProgress) {
                    $script:sawProgress = $true
                    $progress.MarqueeAnimationSpeed = 0
                    $progress.Style = "Blocks"
                }
                $inner = [double]$ev.fraction / 10000.0
                $fileFrac = ($ev.file - 1 + $inner) / $ev.total_files
                $value = [int][Math]::Floor($fileFrac * 100)
                if ($value -ge 100 -and $inner -lt 1.0) { $value = 99 }
                if ($value -gt $progress.Value) { $progress.Value = $value }
                $statusLabel.Text = "[$($ev.file)/$($ev.total_files)] $($ev.name): $($ev.message)"
            }
            "file_done" {
                $fileFrac = $ev.file / $ev.total_files
                $progress.MarqueeAnimationSpeed = 0
                $progress.Style = "Blocks"
                $progress.Value = [int]($fileFrac * 100)
                $statusLabel.Text = "[$($ev.file)/$($ev.total_files)] $($ev.name) 完了"
            }
            "all_done" {
                $progress.MarqueeAnimationSpeed = 0
                $progress.Style = "Blocks"
                $progress.Value = 100
            }
            "file_error" {
                $script:fileErrors += "$($ev.name): $($ev.error)"
                $statusLabel.Text = "[$($ev.file)/$($ev.total_files)] $($ev.name) 失敗: $($ev.error)"
                $row = Find-ListItemByName ([string]$ev.name)
                if ($row) { $row.SubItems[4].Text = "失敗: $($ev.error)" }
            }
            "log_moved" {
                $script:logMovedPath = [string]$ev.path
                $statusLabel.Text = "警告: ログの保存先を変更しました（$($ev.path)）"
            }
            "log_error" {
                if (-not $script:logWarnError) {
                    $script:logWarnPath = [string]$ev.path
                    $script:logWarnError = [string]$ev.error
                }
                $statusLabel.Text = "警告: 処理ログを保存できません（$($ev.error)）"
            }
        }
    } catch {}
}

$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 200
# stderr は ReadAsync で「読める分だけ」読む。
# - ReadLine() は行が届くまでブロックし、UIスレッドが止まって「固まる」。
# - Peek() も使えない（リダイレクトされたパイプでは、実測で7秒間に1行しか読めなかった）。
# - 背景スレッド（[ThreadStart] へのスクリプトブロック変換）も使えない
#   （PowerShell 5.1 ではスレッド本体が実行されず、終了時に exit code 2 になる）。
# ReadAsync は完了していなければ待たずに戻るので、UIスレッドでも固まらない。
$timer.Add_Tick({
    if ($script:process) {
        if ($script:asyncPending -and $script:asyncPending.IsCompleted) {
            $count = 0
            try { $count = $script:asyncPending.Result } catch { $count = 0 }
            $script:asyncPending = $null
            if ($count -gt 0) {
                $text = [System.Text.Encoding]::UTF8.GetString($script:asyncBuffer, 0, $count)
                $script:asyncCarry += $text
                while ($true) {
                    $index = $script:asyncCarry.IndexOf("`n")
                    if ($index -lt 0) { break }
                    $line = $script:asyncCarry.Substring(0, $index).TrimEnd("`r")
                    $script:asyncCarry = $script:asyncCarry.Substring($index + 1)
                    if ($line) { $script:progressLine.Invoke($line) }
                }
            }
        }
        if ($script:process -and -not $script:process.HasExited -and -not $script:asyncPending) {
            try {
                $script:asyncPending = $script:process.StandardError.BaseStream.ReadAsync(
                    $script:asyncBuffer, 0, $script:asyncBuffer.Length)
            } catch {}
        }
    }
    if ($script:process -and $script:process.HasExited) {
        $timer.Stop()
        try {
            $rest = $script:process.StandardError.ReadToEnd()
        } catch { $rest = "" }
        $script:asyncCarry += $rest
        foreach ($line in ($script:asyncCarry -split "`n")) {
            $trimmed = $line.TrimEnd("`r")
            if ($trimmed) { $script:progressLine.Invoke($trimmed) }
        }
        $script:asyncCarry = ""
        $progress.Style = "Blocks"
        $progress.Value = 100
        $stdout = $script:process.StandardOutput.ReadToEnd()
        $stderr = $script:process.StandardError.ReadToEnd()
        $exitCode = $script:process.ExitCode
        $elapsedText = ""
        if ($script:runWatch) {
            $script:runWatch.Stop()
            $seconds = $script:runWatch.Elapsed.TotalSeconds
            $elapsedText = if ($seconds -ge 60) {
                "{0}分{1:N0}秒" -f [Math]::Floor($seconds / 60), ($seconds % 60)
            } else {
                "{0:N1}秒" -f $seconds
            }
        }
        $runKind = $script:runKind
        Set-RunningState $false
        $script:process.Dispose()
        $script:process = $null
        if ($runKind -eq "estimate") {
            if ($exitCode -ne 0 -and [string]::IsNullOrWhiteSpace($stdout)) {
                $progress.Value = 0
                $statusLabel.Text = "見積もりに失敗しました。"
                $errText = (($stderr -split "`r?`n") | Where-Object { $_.Trim() -ne "" -and -not $_.TrimStart().StartsWith("{") }) -join "`n"
                if (-not $errText) { $errText = if ($script:fileErrors.Count -gt 0) { $script:fileErrors -join "`n" } else { "不明なエラー" } }
                [System.Windows.Forms.MessageBox]::Show($errText, "PDF 軽量化・2値化 v$appVersion", "OK", "Error")
                return
            }
            try {
                $data = $stdout | ConvertFrom-Json
                $estimates = @($data.estimates)
                if ($estimates.Count -gt 0) {
                    $statusLabel.Text = "見積もりが完了しました。"
                    Show-EstimateDialog $estimates
                } else {
                    $statusLabel.Text = "見積もり結果がありませんでした。"
                }
            } catch {
                $statusLabel.Text = "見積もり結果を解析できませんでした。"
            }
            return
        }
        if ($exitCode -ne 0) {
            $progress.Value = 0
            $statusLabel.Text = "エラーで停止しました。"
            $errText = (($stderr -split "`r?`n") | Where-Object { $_.Trim() -ne "" -and -not $_.TrimStart().StartsWith("{") }) -join "`n"
            if (-not $errText) {
                $errText = if ($script:fileErrors.Count -gt 0) { $script:fileErrors -join "`n" } else { "不明なエラー" }
            }
            if ($elapsedText) { $errText = "$errText`n`n処理時間: $elapsedText" }
            [System.Windows.Forms.MessageBox]::Show($errText, "PDF 軽量化・2値化 v$appVersion", "OK", "Error")
            return
        }
        try {
            $data = $stdout | ConvertFrom-Json
            $results = @($data.results)
            $converted = ($results | Measure-Object -Property converted_images -Sum).Sum
            $binarized = ($results | Measure-Object -Property binarized_images -Sum).Sum
            $colorCompressed = ($results | Measure-Object -Property color_compressed_images -Sum).Sum
            $kept = ($results | Measure-Object -Property kept_images -Sum).Sum
            $resizedPages = ($results | Measure-Object -Property resized_pages -Sum).Sum
            $before = ($results | Measure-Object -Property bytes_before -Sum).Sum
            $after = ($results | Measure-Object -Property bytes_after -Sum).Sum
            $percent = Format-Percent $before $after
            foreach ($r in $results) {
                $row = Find-ListItem ([string]$r.input)
                if (-not $row) { $row = Find-ListItemByName ([System.IO.Path]::GetFileName([string]$r.input)) }
                if ($row) {
                    $row.SubItems[2].Text = Format-Size ([double]$r.bytes_after)
                    $row.SubItems[3].Text = "-$(Format-Percent $r.bytes_before $r.bytes_after)%"
                    if ($r.mode -eq "lossless") {
                        $row.SubItems[4].Text = "メタデータ削除のみ"
                    } else {
                        $detail = "2値化 $($r.binarized_images) / カラー $($r.color_compressed_images) / 維持 $($r.kept_images)"
                        if ($r.resized_pages -gt 0) { $detail = "$detail (用紙統一 $($r.resized_pages)p)" }
                        $row.SubItems[4].Text = $detail
                    }
                }
            }
            $openOutputButton.Enabled = $true
            $modeName = $modeCombo.SelectedItem
            $statusLabel.Text = "完了: $($results.Count)ファイル、2値化 $binarized / カラー $colorCompressed / 維持 $kept"
            $elapsedLine = if ($elapsedText) { "処理時間: $elapsedText" } else { "" }
            $message = "モード: $modeName`n$($results.Count)ファイルを保存しました。`n2値化した画像: $binarized`nカラー軽量化した画像: $colorCompressed`n維持した画像: $kept"
            if ($resizedPages -gt 0) { $message = "$message`n用紙サイズ統一したページ: $resizedPages" }
            $message = "$message`n容量: $(Format-Size $before) → $(Format-Size $after)（$percent%削減）"
            if ($elapsedLine) { $message = "$message`n$elapsedLine" }
            $warnings = @()
            if ($script:fileErrors.Count -gt 0) {
                $warnings += "【失敗】$($script:fileErrors.Count)件のファイルを処理できませんでした。`n" + (($script:fileErrors | ForEach-Object { "・$_" }) -join "`n")
                $statusLabel.Text = "完了（$($script:fileErrors.Count)件失敗）: $($results.Count)ファイル、2値化 $binarized / カラー $colorCompressed / 維持 $kept"
            }
            if ($script:logMovedPath) {
                $warnings += "【注意】処理ログの保存先を変更しました。`n新しい保存先: $($script:logMovedPath)"
            }
            if ($script:logWarnError) {
                $warnings += "【警告】処理ログを保存できませんでした。`n保存先: $($script:logWarnPath)`nエラー: $($script:logWarnError)`nこの処理の記録は残っていません。配布元へ連絡してください。"
            }
            if ($warnings.Count -gt 0) {
                [System.Windows.Forms.MessageBox]::Show(($warnings -join "`n`n") + "`n`n" + $message, "PDF 軽量化・2値化 v$appVersion", "OK", "Warning")
            } else {
                [System.Windows.Forms.MessageBox]::Show($message, "PDF 軽量化・2値化 v$appVersion", "OK", "Information")
            }
        } catch {
            $statusLabel.Text = "保存は完了しましたが、結果表示を解析できませんでした。"
        }
    }
})

$startAction = {
    if ($fileList.Items.Count -eq 0) {
        [System.Windows.Forms.MessageBox]::Show("処理するPDFを追加してください。", "PDF 軽量化・2値化")
        return
    }
    if ($outputText.Text -and -not (Test-Path -LiteralPath $outputText.Text -PathType Container)) {
        [System.Windows.Forms.MessageBox]::Show("保存先フォルダーが見つかりません。", "PDF 軽量化・2値化", "OK", "Error")
        return
    }
    $script:logWarnPath = ""
    $script:logWarnError = ""
    $script:logMovedPath = ""
    $script:fileErrors = @()
    $script:logDest = Resolve-LogDest
    $script:runKind = "optimize"
    Reset-ResultColumns
    $arguments = Build-CommonArguments
    if ($outputText.Text) { $arguments += @("--output-dir", (Quote-Argument $outputText.Text)) }
    foreach ($item in $fileList.Items) { $arguments += Quote-Argument ([string]$item.Tag) }
    Start-EngineProcess $arguments
    $statusLabel.Text = "PDFを読み込み中..."
}

$startButton.Add_Click($startAction)

$estimateAction = {
    if ($fileList.Items.Count -eq 0) {
        [System.Windows.Forms.MessageBox]::Show("見積もりするPDFを追加してください。", "PDF 軽量化・2値化")
        return
    }
    $script:logWarnPath = ""
    $script:logWarnError = ""
    $script:logMovedPath = ""
    $script:fileErrors = @()
    $script:logDest = Resolve-LogDest
    $script:runKind = "estimate"
    $arguments = @("--estimate") + (Build-CommonArguments)
    foreach ($item in $fileList.Items) { $arguments += Quote-Argument ([string]$item.Tag) }
    Start-EngineProcess $arguments
    $statusLabel.Text = "サイズを推定中..."
}

$estimateButton.Add_Click($estimateAction)

$cancelButton.Add_Click({
    if ($script:process -and -not $script:process.HasExited) {
        $script:process.Kill()
        $statusLabel.Text = "処理を中止しました。"
    }
})

$form.Add_FormClosing({
    if ($script:process -and -not $script:process.HasExited) {
        $answer = [System.Windows.Forms.MessageBox]::Show("処理中です。中止して終了しますか？", "PDF 軽量化・2値化", "YesNo", "Question")
        if ($answer -ne "Yes") { $_.Cancel = $true; return }
        $script:process.Kill()
    }
})

Update-ModeControls
Add-PdfFiles @($InputPdf)
$script:autoStart = $fileList.Items.Count -gt 0
if ($script:autoStart) {
    $statusLabel.Text = "ドロップされたPDFを既定設定で処理します。"
    $form.Add_Shown({ $startButton.PerformClick() })
}

if ($env:DRAWING_PDF_OPTIMIZER_SMOKE_TEST -eq "1") {
    if ($sharpen.Checked) { throw "線を明瞭化は既定オフである必要があります。" }
    if ($modeCombo.SelectedIndex -ne 0) { throw "処理モードは自動判定（おすすめ）が既定である必要があります。" }
    $smokeResult = "gui=ok files=$($fileList.Items.Count) autostart=$script:autoStart sharpen=$($sharpen.Checked) mode=$($modeCombo.SelectedIndex)"
    if ($env:DRAWING_PDF_OPTIMIZER_SMOKE_RESULT) {
        [System.IO.File]::WriteAllText(
            $env:DRAWING_PDF_OPTIMIZER_SMOKE_RESULT,
            $smokeResult,
            [System.Text.Encoding]::UTF8
        )
    }
    Write-Output $smokeResult
    exit 0
}
[void]$form.ShowDialog()
