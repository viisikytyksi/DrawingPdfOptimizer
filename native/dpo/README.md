# dpo — DrawingPdfOptimizer native engine (Rust)

Python 実装（`app/cli.py` / `app/engine.py` / `app/rasterize.py`）の置き換え。
引数・stdout のJSON・stderr の進捗イベント・Shift_JIS の処理ログを Python 版と同じ形にしてある。

## 状態（2026-10-20 時点）

- **バージョン 0.9.2**。0.9.1 との差: 縮小の重み表を平坦な `f32` 配列へ変更（高速化）、
  `rasterize` の処理ログ対応、GUIの進捗表示修正（進捗が0%で固まる不具合）。
- **Python ランタイムは完全撤去済み**。`app/` は空、`runtime/`（約71MB）と
  `runtime-requirements.txt` も削除した。Ghostscript の同梱も不要。
- `gui.ps1`（画像2値化）と `rasterize_gui.ps1`（全ページ画像化）は `dpo.exe` を呼ぶ。
  `app/cli.py` 相当が既定動作、`app/rasterize.py` 相当が `dpo rasterize` サブコマンド。
- シャープ化は既定でオフ。`--sharpen` で明示的に有効化できる。
- 実装済み: PDF読み書き(lopdf) / 画像XObjectの1bit CCITT G4化 / JPEG・Flate・CCITT デコード /
  SMask合成 / A3上限への縮小 / Pillow互換の2値化パイプライン / 孤立点除去 /
  メタデータ削除 / 未参照オブジェクトの掃除 / 重複画像の統合 /
  処理ログ(Shift_JIS, 実行開始・完了行, 退避先切替) / 進捗イベント /
  縮小方式切替(lanczos・bilinear・bicubic・nearest) /
  全ページ1bit画像化(hayro, PNG/TIFF, タイル分割+manifest.json)
- **Rust 0.9.1 の速度比較**（Windows 11 / i5-8400T / x86-64-v3、実図面84ページ・515画像・322,335,990B、`--denoise --resize nearest --jobs 6`、シャープ化オフ、各5回）:

  | ビルド | 所要時間（中央値・範囲） | 出力 |
  |---|---:|---:|
  | 0.9.0（`--no-sharpen`） | 8.166秒（8.001–8.695） | 14,573,186B |
  | 0.9.1（既定オフ・最適化後） | **6.845秒（6.694–9.240）** | **14,573,186B** |

  中央値で **1.321秒（16.2%）短縮**。両ビルドの出力SHA256は
  `59b731098dc7780c248f230f5b1016793fb2e63bd573f933422d08272e742046` で一致。
- 検証: 84ページすべてのページ内容ストリームが元PDFと一致し、515/515画像を1bit CCITT G4へ変換。
  単体テストは `cargo test --release`（16 tests）。
- **ボトルネック計測（2026-10-20、`--timing`）**: 実図面（84ページ・515画像・902.57 Mpx）を
  6コアで処理したときの全スレッド合計は次のとおり。

  | 工程 | 時間 | 構成比 |
  |---|---:|---:|
  | 縮小（resize） | 約21〜23秒 | 約45% |
  | 背景ぼかし（blur） | 約17秒 | 約35% |
  | JPEG展開（decode） | 約10〜13秒 | 15% |
  | 減算・トーン補正 | 約3秒 | 4% |
  | G4圧縮 | 約2秒 | 3% |

  原画像は最大9511px幅で、A3・300dpiの目標（4961px）に対して実比1.5〜1.9倍。
  **0.9.2 の改善**: 重み表を `Vec<Vec<f64>>` から平坦な `f32`（`WeightTable`）へ変え、
  出力画素ごとのポインタ追跡を無くした。1チャネル専用の内側ループも追加。
  インターリーブA/B（`--jobs 1`）で resize **44.3秒 → 38.0秒（−14.3%）**、
  全体 **92.9秒 → 85.3秒（−8.2%）**。
  さらに既定を bilinear にしたことで、マルチスレッド全体で **14.0秒**（lanczos は 16.4〜17.2秒）。

  **blur の役割**: ノイズ除去の一部ではなく、**2値化の前提処理**。紙の地色を半径25pxで
  ぼかして推定し、元画像から引くことで紙のムラを平坦化する。そのため `--denoise` の
  有無にかかわらず必ず実行される（実測でも blur の時間は変わらない）。

  **blur の高速化（box 3パス → 2パス）**: Pillowはガウスぼかしを3回のボックスぼかしで
  近似するが、ここでのぼかしは「紙の地色の推定」であり、減算してOtsuで2値化されるため
  3パス目の精度はほとんど寄与しない。blur **24.5秒 → 17.2秒（−30%）**、全体 **11.5秒**。
  画素の差は画像データ合計で 14,060,404B → 14,060,584B（+180B = 0.001%）、
  1ストリームあたり中央値4バイト。

  なお `box_blur_h` / `transpose` は単一スレッドだが、これは意図的。呼び出し側
  （`process_image`）が画像単位で既に並列化しており、515枚が同時に流れているため、
  内側で行並列にしても取り分がない（実測で 28.0秒 → 28.4秒と逆効果）。
  `transpose` はキャッシュ効率のため64x64ブロック単位にした。

  **画素への影響**: 丸め境界でごく僅かに変わる。848本中8本の画像ストリームが最大3バイト変化（515画像すべて変換は成功）。
  目視での差はない（見た目重視の方針で許容）。

  **注意**: 整数倍のボックス縮小（`reduce_plane`）は実比が2倍以上のときしか動かない。
  この図面は実比1.915なので `resize_reduce=0ms` のままで、これは正常動作。
- **画素の一致（2026-10-19 修正）**: Python版と段ごとに突き合わせて2件のずれを修正した。
  いずれも Python 版の方が正しく、Rust版が実図面で劣化していた。

  1. **縮小カーネルの半画素ずれ** — `build_weights` が Pillow `Resample.c` の
     `+0.5` サンプル中心オフセットを落としていた。修正で max_diff 164 → 1。
  2. **ぼかしの1/4解像度近似** — 背景抽出を縮小解像度で行っていたため Otsu 閾値が動き、
     実図面で黒画素が約10倍になる画像があった（page6: Python 28,779 に対し 278,756）。
     全解像度化で解消。

  現在、blur・subtract・autocontrast・contrast・despeckle は Pillow と**完全一致**
  （max_diff=0）、縮小は max_diff=1。
- **既定の縮小方式は bilinear（0.9.2 で lanczos から変更）**。実測（マルチスレッド、2回ずつ交互）で
  全体 14.0秒 vs 16.4〜17.2秒、resize 22.8〜24.6秒 vs 43.6〜45.3秒、出力 14,454,396B vs 14,851,169B。
  2値化して1bitに落とす用途では縮小方式の差が最終画質にほぼ現れないことを目視確認済み（2026-10-20）。
  Pillow版 `engine.py` は `thumbnail(..., LANCZOS)` 固定だったため、画素を最大限近づけたい場合は
  `--resize lanczos` を明示する（lanczos は Pillow と max_diff=1 まで一致する）。
- **画質比較ツール `dpo diff`（2026-10-20 追加）**: 2つのPDFを描画して画素差を数え、
  差分の大きいページを上下2段の比較パネルにする。Python版 `tools/diff_render.py`
  （pypdfium2 + Pillow）の置き換えで、Pythonランタイムを必要としない。

  ```
  dpo diff [--out DIR] [--stats-dpi 150] [--panel-dpi 600] [--top 4] [--crop 400] A.pdf B.pdf
  ```

  出力: `page_diff_stats.txt`（ページ別の差分画素数＋二値の黒画素と孤立点）、
  `pageNNN_panel.png`（上段=薄い赤帯がA、下段=薄い青帯がB）、
  `pageNNN_diffmap.png`（差の大きい画素ほど赤）、`legend.txt`。
  切り出し位置は外接矩形の中心ではなく**差分の重心**を使う（離れた差分の「間」を
  切り出してしまうのを避けるため）。

- **縮小の更なる高速化は試して破棄（2026-10-20）**: 3案を実装して計測し、いずれも
  **採用しなかった**。記録として残す（同じ実験を繰り返さないため）。

  | 案 | 結果 | 判定 |
  |---|---|---|
  | 半分解像度化（2x2面積平均の前置） | 9511/2=4755 < 目標4961 となり拡大になる。条件が成立せず発動しない | 破棄 |
  | 横パスの行バンド化（BAND=32） | インターリーブA/Bで 12.97秒 → 13.47秒（**悪化**） | 破棄 |
  | タップ数を定数化して4タップ手展開（横・縦） | `--jobs 1` で resize 18,480ms → 20,395ms、h 12,051 → 12,688、v 5,346 → 6,605（**全フェーズ悪化**） | 破棄 |

  手展開が負けるのは、LLVM が元のループを既に十分ベクトル化しており、
  手で展開すると却ってその最適化を妨げるため。行バンド化が効かないのは、
  呼び出し側が既に515画像を並列に流しており、内側の並列粒度を変えても
  取り分がないため（`box_blur_h` の行並列を見送ったのと同じ理由）。

  **計測上の注意**: この環境は背景負荷が17〜32%変動する。**同一セッション内で
  交互にA/Bを取らないと比較が成立しない**。上記の「BAND=32が9%改善」は
  負荷変動を誤って効果と読んだもので、交互計測で反転した。
  位相別の内訳は `--jobs 1 --timing` が最も安定して読める。

- **JPEGクロマ補間の差（2026-10-19 目視確認済み・許容）**: 515画像中509画像がJPEGで、
  zune-jpeg と libjpeg のクロマ補間が異なる。グレースケールJPEGはほぼ一致（max_diff=1）
  だが、カラーJPEGでは max_diff 105〜125・平均6〜9階調ずれる。Otsu 閾値が敏感な画像では
  黒画素が最大 −33% 変わり得る。

  **goichi が実図面で目視確認し「視認性は劣らない。むしろ黒点ノイズが減って視認性が上がっている」
  と判断（2026-10-19）。** 黒点ノイズ減は上記2の全解像度blur（背景推定の精度向上）による。
  このため mozjpeg による libjpeg 互換化は**不要と判断し、実施しない**。
  将来カラー図面で問題が出た場合の選択肢として mozjpeg 有効化を記録しておく
  （Windows では dlltool/nasm を含む C ツールチェーンが必要で、現環境では未整備）。
- 未完了: 職場PC（配布先）での実機確認。上記の目視確認は開発機での実施。

## ビルド

`.cargo/config.toml` で `-C target-cpu=x86-64-v3`（AVX2/FMA他）を固定してある。
**配布先・実行環境は x86-64-v3 対応CPU（2013年以降のIntel/AMD）が前提**。
AVX2を持たないCPUでは起動時に「AVX2(x86-64-v3)対応CPUが必要」で停止する。

```bash
export PATH=$HOME/.cargo/bin:$PATH
cargo build --release                 # Linux (m720q などの v3 CPU で実行)
cargo test --release                  # 7 library tests + 9 binary tests
cargo build --release --target x86_64-pc-windows-gnu   # Windows exe（要 ~/win-cross）
```

Windows(自己完結GNUツールチェイン)での初回ビルドは, dlltool がgas(as)を併用するため,
`binutilsの bin/ld` もしくは `w64devkit/bin` と `rustlib/<target>/bin` に dlltool.exe と
`x86_64-w64-mingw32-as.exe`(実体の as.exe と同義, binutilsのasと) を置くだけでビルドが通る。
その詳細は `drawing-pdf-optimizer.md`(サーバー側 vault) を参照。

## 主なオプション

### 画像2値化（既定動作、`gui.ps1` が使う）

`--output-dir` `--dpi` `--contrast` `--threshold` `--no-auto-contrast` `--sharpen` `--no-sharpen`
`--denoise` `--include-small` `--keep-metadata` `--progress` `--log-dir` `--log-fallback-dir`
`--fullname` `--jobs` `--resize bilinear|lanczos|bicubic|nearest`（既定bilinear） `--timing` `--version`
`--sharpen` だけがアンシャープを有効にする（既定オフ）。

### 全ページ画像化（`dpo rasterize`、`rasterize_gui.ps1` が使う）

```
dpo rasterize [--output-dir DIR] [--dpi 200|300|400] [--workers 1|2|4]
              [--format png|tif] [--tiles PX] FILE.pdf...
```

- 純Rust（hayro）で描画するので **Ghostscript は不要**。
- `--tiles PX` で1bit PNGを正方形タイルへ分割し `manifest.json` を出力する。
- stdout は Python版と同じ `{"results": [...]}` をASCIIエスケープして返す。

### 画質比較（`dpo diff`、開発時の確認用）

```
dpo diff [--out DIR] [--stats-dpi N] [--panel-dpi N] [--top N] [--crop N] [--width N] A.pdf B.pdf
```

2つのPDF（例: `--resize bilinear` と `--resize lanczos` の出力）を描画して画素差を数え、
差分の大きいページの比較パネルPNGを出す。`tools/diff_render.py` の置き換え。
パネルは上段がA、下段がBで、切り出し中心は差分の重心なので差分が必ず画に入る。
差分があっても終了コードは 0（異常時のみ 1）。判定は stdout のJSONを読むこと。

### 実験用の環境変数

| 変数 | 既定 | 内容 |
|---|---|---|
| `DPO_BLUR_PASSES` | 2 | 背景ぼかしのボックスパス数（1〜4）。画質と速度のトレードオフを測るための実験用。 |

`DPO_BLUR_PASSES=1` にすると blur が約41%速くなる（実測 14,590ms → 8,601ms、`--jobs 1`）が、
2→1パスは画素の変化が 3→2パスの3.4倍あり、背景の点描が増える方向に効く
（黒画素 +134,862）。既定は 2 のまま。比較サンプルは `out-rust/比較画像/blur_v2_vs_v1/`。

