param(
    [switch]$Rasterize,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$InputPdf
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

$appRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
# 本体は Rust 実装（native/dpo）。`dpo rasterize` サブコマンドで全ページ画像化する。
# Python ランタイムも Ghostscript も不要。開発時はビルド成果物へフォールバックする。
$engineExe = Join-Path $appRoot "dpo.exe"
if (-not (Test-Path -LiteralPath $engineExe -PathType Leaf)) {
    $devExe = Join-Path $appRoot "native\dpo\target\release\dpo.exe"
    if (Test-Path -LiteralPath $devExe -PathType Leaf) { $engineExe = $devExe }
}
$script:process = $null

# Read version from the engine itself (dpo --version)
$appVersion = "0.0.0"
try {
    $appVersion = (& $engineExe --version 2>$null | Select-Object -First 1)
    if ([string]::IsNullOrWhiteSpace($appVersion)) { $appVersion = "0.0.0" }
} catch {
    $appVersion = "0.0.0"
}

function Quote-Argument([string]$value) { return '"' + $value.Replace('"', '\"') + '"' }

$form = New-Object System.Windows.Forms.Form
$form.Text = "図面PDF 全ページ画像化 v$appVersion"
$form.Size = New-Object System.Drawing.Size(820, 550)
$form.MinimumSize = New-Object System.Drawing.Size(720, 500)
$form.StartPosition = "CenterScreen"
$form.Font = New-Object System.Drawing.Font("Yu Gothic UI", 9)

$addButton = New-Object System.Windows.Forms.Button
$addButton.Text = "PDFを追加..."
$addButton.Location = New-Object System.Drawing.Point(12, 12)
$addButton.Size = New-Object System.Drawing.Size(110, 30)
$form.Controls.Add($addButton)
$clearButton = New-Object System.Windows.Forms.Button
$clearButton.Text = "すべて消去"
$clearButton.Location = New-Object System.Drawing.Point(128, 12)
$clearButton.Size = New-Object System.Drawing.Size(100, 30)
$form.Controls.Add($clearButton)

$fileList = New-Object System.Windows.Forms.ListBox
$fileList.Location = New-Object System.Drawing.Point(12, 50)
$fileList.Size = New-Object System.Drawing.Size(776, 180)
$fileList.Anchor = "Top,Left,Right"
$fileList.SelectionMode = "MultiExtended"
$fileList.AllowDrop = $true
$form.Controls.Add($fileList)

$outputGroup = New-Object System.Windows.Forms.GroupBox
$outputGroup.Text = "保存先"
$outputGroup.Location = New-Object System.Drawing.Point(12, 240)
$outputGroup.Size = New-Object System.Drawing.Size(776, 82)
$outputGroup.Anchor = "Top,Left,Right"
$form.Controls.Add($outputGroup)
$outputText = New-Object System.Windows.Forms.TextBox
$outputText.Location = New-Object System.Drawing.Point(12, 24)
$outputText.Size = New-Object System.Drawing.Size(660, 25)
$outputText.Anchor = "Top,Left,Right"
$outputGroup.Controls.Add($outputText)
$browseButton = New-Object System.Windows.Forms.Button
$browseButton.Text = "参照..."
$browseButton.Location = New-Object System.Drawing.Point(680, 21)
$browseButton.Size = New-Object System.Drawing.Size(82, 28)
$browseButton.Anchor = "Top,Right"
$outputGroup.Controls.Add($browseButton)
$outputHint = New-Object System.Windows.Forms.Label
$outputHint.Text = "空欄なら元PDFと同じフォルダーにPDF名_画像化フォルダーを作成"
$outputHint.Location = New-Object System.Drawing.Point(12, 54)
$outputHint.AutoSize = $true
$outputGroup.Controls.Add($outputHint)

$settings = New-Object System.Windows.Forms.GroupBox
$settings.Text = "ラスタライズ設定"
$settings.Location = New-Object System.Drawing.Point(12, 332)
$settings.Size = New-Object System.Drawing.Size(776, 82)
$settings.Anchor = "Top,Left,Right"
$form.Controls.Add($settings)
$dpiLabel = New-Object System.Windows.Forms.Label
$dpiLabel.Text = "解像度"
$dpiLabel.Location = New-Object System.Drawing.Point(12, 28)
$dpiLabel.AutoSize = $true
$settings.Controls.Add($dpiLabel)
$dpiCombo = New-Object System.Windows.Forms.ComboBox
$dpiCombo.Location = New-Object System.Drawing.Point(70, 24)
$dpiCombo.Size = New-Object System.Drawing.Size(80, 25)
$dpiCombo.DropDownStyle = "DropDownList"
[void]$dpiCombo.Items.AddRange(@("200", "300", "400"))
$dpiCombo.SelectedItem = "300"
$settings.Controls.Add($dpiCombo)
$workersLabel = New-Object System.Windows.Forms.Label
$workersLabel.Text = "並列数"
$workersLabel.Location = New-Object System.Drawing.Point(250, 28)
$workersLabel.AutoSize = $true
$settings.Controls.Add($workersLabel)
$workersCombo = New-Object System.Windows.Forms.ComboBox
$workersCombo.Location = New-Object System.Drawing.Point(320, 24)
$workersCombo.Size = New-Object System.Drawing.Size(80, 25)
$workersCombo.DropDownStyle = "DropDownList"
[void]$workersCombo.Items.AddRange(@("1", "2", "4"))
$workersCombo.SelectedItem = "2"
$settings.Controls.Add($workersCombo)
$formatLabel = New-Object System.Windows.Forms.Label
$formatLabel.Text = "形式"
$formatLabel.Location = New-Object System.Drawing.Point(440, 28)
$formatLabel.AutoSize = $true
$settings.Controls.Add($formatLabel)
$formatCombo = New-Object System.Windows.Forms.ComboBox
$formatCombo.Location = New-Object System.Drawing.Point(490, 24)
$formatCombo.Size = New-Object System.Drawing.Size(90, 25)
$formatCombo.DropDownStyle = "DropDownList"
[void]$formatCombo.Items.AddRange(@("PNG", "TIFF"))
$formatCombo.SelectedItem = "PNG"
$settings.Controls.Add($formatCombo)
$tilesCheck = New-Object System.Windows.Forms.CheckBox
$tilesCheck.Text = "Slides用タイルPNG (1600px)"
$tilesCheck.Location = New-Object System.Drawing.Point(590, 25)
$tilesCheck.Size = New-Object System.Drawing.Size(175, 25)
$tilesCheck.Checked = $false
$settings.Controls.Add($tilesCheck)
$tilesCheck.Add_CheckedChanged({
    $formatCombo.Enabled = -not $tilesCheck.Checked
    if ($tilesCheck.Checked) { $formatCombo.SelectedItem = "PNG" }
})

$progress = New-Object System.Windows.Forms.ProgressBar
$progress.Location = New-Object System.Drawing.Point(12, 430)
$progress.Size = New-Object System.Drawing.Size(555, 25)
$progress.Anchor = "Top,Left,Right"
$form.Controls.Add($progress)
$startButton = New-Object System.Windows.Forms.Button
$startButton.Text = "画像化を開始"
$startButton.Location = New-Object System.Drawing.Point(575, 426)
$startButton.Size = New-Object System.Drawing.Size(125, 32)
$startButton.Anchor = "Top,Right"
$form.Controls.Add($startButton)
$cancelButton = New-Object System.Windows.Forms.Button
$cancelButton.Text = "中止"
$cancelButton.Location = New-Object System.Drawing.Point(706, 426)
$cancelButton.Size = New-Object System.Drawing.Size(82, 32)
$cancelButton.Anchor = "Top,Right"
$cancelButton.Enabled = $false
$form.Controls.Add($cancelButton)
$statusLabel = New-Object System.Windows.Forms.Label
$statusLabel.Text = "PDFを追加してください。"
$statusLabel.Location = New-Object System.Drawing.Point(12, 470)
$statusLabel.Size = New-Object System.Drawing.Size(776, 40)
$statusLabel.Anchor = "Top,Left,Right"
$form.Controls.Add($statusLabel)

function Add-PdfFiles([string[]]$paths) {
    foreach ($file in $paths) {
        if ([string]::IsNullOrWhiteSpace($file)) { continue }
        if ((Test-Path -LiteralPath $file -PathType Leaf) -and
            ([System.IO.Path]::GetExtension($file) -ieq ".pdf") -and
            (-not $fileList.Items.Contains($file))) {
            [void]$fileList.Items.Add([System.IO.Path]::GetFullPath($file))
        }
    }
}

$openDialog = New-Object System.Windows.Forms.OpenFileDialog
$openDialog.Filter = "PDF (*.pdf)|*.pdf"
$openDialog.Multiselect = $true
$addButton.Add_Click({ if ($openDialog.ShowDialog() -eq "OK") { Add-PdfFiles $openDialog.FileNames } })
$clearButton.Add_Click({ $fileList.Items.Clear() })
$fileList.Add_DragEnter({
    $_.Effect = if ($_.Data.GetDataPresent([System.Windows.Forms.DataFormats]::FileDrop)) {
        [System.Windows.Forms.DragDropEffects]::Copy
    } else { [System.Windows.Forms.DragDropEffects]::None }
})
$fileList.Add_DragDrop({ Add-PdfFiles @($_.Data.GetData([System.Windows.Forms.DataFormats]::FileDrop)) })
$folderDialog = New-Object System.Windows.Forms.FolderBrowserDialog
$browseButton.Add_Click({ if ($folderDialog.ShowDialog() -eq "OK") { $outputText.Text = $folderDialog.SelectedPath } })

$script:sawProgress = $false
$script:runWatch = $null
$script:fileErrors = @()
$script:asyncPending = $null
$script:asyncBuffer = New-Object byte[] 65536
$script:asyncCarry = ""

# 進捗が来るまでは Marquee（不確定）。最初の progress で Blocks（確定）へ。
# 画像化は1ページ目の描画が終わるまで数秒沈黙するため、0%固定は「固まった」と
# 誤解されやすい。不確定表示の方が待ち時間の過大評価を避けられる。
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
                # fraction はエンジン側で 0..10000（1万分率）で来る。
                $inner = [double]$ev.fraction / 10000.0
                $fileFrac = ($ev.file - 1 + $inner) / $ev.total_files
                # [int] は四捨五入するので切り捨てにする（実際の進み具合より先へ行かせない）。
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
            }
            "log_moved" { $statusLabel.Text = "警告: ログの保存先を変更しました（$($ev.path)）" }
            "log_error" { $statusLabel.Text = "警告: 処理ログを保存できません（$($ev.error)）" }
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
                    if ($line) { $progressLine.Invoke($line) }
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
        $timer.Stop(); $progress.Style = "Blocks"; $progress.Value = 100
        try { $rest = $script:process.StandardError.ReadToEnd() } catch { $rest = "" }
        $script:asyncCarry += $rest
        foreach ($line in ($script:asyncCarry -split "`n")) {
            $trimmed = $line.TrimEnd("`r")
            if ($trimmed) { $progressLine.Invoke($trimmed) }
        }
        $script:asyncCarry = ""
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
        $startButton.Enabled = $true; $cancelButton.Enabled = $false
        $script:process.Dispose(); $script:process = $null
        if ($exitCode -ne 0) {
            $progress.Value = 0; $statusLabel.Text = "エラーで停止しました。"
            $errText = (($stderr -split "`r?`n") | Where-Object { $_.Trim() -ne "" -and -not $_.TrimStart().StartsWith("{") }) -join "`n"
            if (-not $errText) {
                $errText = if ($script:fileErrors.Count -gt 0) { $script:fileErrors -join "`n" } else { "不明なエラー" }
            }
            if ($elapsedText) { $errText = "$errText`n`n処理時間: $elapsedText" }
            [System.Windows.Forms.MessageBox]::Show($errText, "図面PDF 全ページ画像化", "OK", "Error"); return
        }
        try {
            $results = @((ConvertFrom-Json $stdout).results)
            $pages = ($results | Measure-Object -Property pages -Sum).Sum
            $statusLabel.Text = "完了: $($results.Count)ファイル、$pagesページ"
            $folders = ($results | ForEach-Object { $_.output_dir }) -join "`n"
            $elapsedLine = if ($elapsedText) { "`n`n処理時間: $elapsedText" } else { "" }
            [System.Windows.Forms.MessageBox]::Show("$($results.Count)ファイル、$pagesページを画像化しました。$elapsedLine`n`n$folders", "図面PDF 全ページ画像化 v$appVersion", "OK", "Information")
        } catch { $statusLabel.Text = "完了しましたが、結果表示を解析できませんでした。" }
    }
})

$startButton.Add_Click({
    if ($fileList.Items.Count -eq 0) { [System.Windows.Forms.MessageBox]::Show("処理するPDFを追加してください。", "図面PDF 全ページ画像化"); return }
    if ($outputText.Text -and -not (Test-Path -LiteralPath $outputText.Text -PathType Container)) {
        [System.Windows.Forms.MessageBox]::Show("保存先フォルダーが見つかりません。", "図面PDF 全ページ画像化", "OK", "Error"); return
    }
    $format = if ($formatCombo.SelectedItem -eq "TIFF") { "tif" } else { "png" }
    # rasterize も最適化と同じ処理ログへ記録する。
    $logDest = if ($outputText.Text) { $outputText.Text } else { $appRoot }
    $arguments = @("rasterize", "--progress",
        "--log-dir", (Quote-Argument $logDest),
        "--log-fallback-dir", (Quote-Argument $appRoot),
        "--dpi", $dpiCombo.SelectedItem, "--workers", $workersCombo.SelectedItem, "--format", $format)
    if ($tilesCheck.Checked) { $arguments += @("--tiles", "1600") }
    if ($outputText.Text) { $arguments += @("--output-dir", (Quote-Argument $outputText.Text)) }
    foreach ($file in $fileList.Items) { $arguments += Quote-Argument ([string]$file) }
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $workingDirectory = if ($appRoot.StartsWith("\\")) { $env:windir } else { $appRoot }
    $info.FileName = $engineExe; $info.Arguments = $arguments -join " "; $info.WorkingDirectory = $workingDirectory
    $info.UseShellExecute = $false; $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true; $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = [System.Text.Encoding]::UTF8; $info.StandardErrorEncoding = [System.Text.Encoding]::UTF8
    $script:process = New-Object System.Diagnostics.Process; $script:process.StartInfo = $info
    $script:fileErrors = @()
    [void]$script:process.Start(); $startButton.Enabled = $false; $cancelButton.Enabled = $true
    # 1ページ目の描画が終わるまで沈黙するので、最初は Marquee（不確定）で見せる。
    $script:setBusy.Invoke($true)
    $script:runWatch = [System.Diagnostics.Stopwatch]::StartNew()
    # stderr の読み取りは $timer が ReadAsync で行う（詳細は $timer.Add_Tick のコメント）。
    $script:asyncPending = $null
    $script:asyncCarry = ""
    $statusLabel.Text = "全ページを画像化しています。低速PCでは時間がかかります。"; $timer.Start()
})
$cancelButton.Add_Click({ if ($script:process -and -not $script:process.HasExited) { $script:process.Kill(); $statusLabel.Text = "処理を中止しました。" } })
$form.Add_FormClosing({ if ($script:process -and -not $script:process.HasExited) { if ([System.Windows.Forms.MessageBox]::Show("処理中です。中止して終了しますか？", "図面PDF 全ページ画像化", "YesNo", "Question") -eq "Yes") { $script:process.Kill() } else { $_.Cancel = $true } } })
Add-PdfFiles @($InputPdf)
if ($fileList.Items.Count -gt 0) { $statusLabel.Text = "ドロップされたPDFを既定設定で処理します。"; $form.Add_Shown({ $startButton.PerformClick() }) }
if ($env:DRAWING_PDF_OPTIMIZER_SMOKE_TEST -eq "1") {
    if ($env:DRAWING_PDF_OPTIMIZER_SMOKE_RESULT) {
        [System.IO.File]::WriteAllText(
            $env:DRAWING_PDF_OPTIMIZER_SMOKE_RESULT,
            "rasterize-gui=ok files=$($fileList.Items.Count)",
            [System.Text.Encoding]::UTF8
        )
    }
    exit 0
}
[void]$form.ShowDialog()
