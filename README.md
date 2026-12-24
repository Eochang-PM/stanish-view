# StAnish View

アニメ・映像制作スタジオ向けの超軽量 Rust 製メディアビューアです。静止画・多レイヤー PSD・動画を 1 つのアプリで高速閲覧でき、簡易リテイク書き込み（ペン／テキスト）、非破壊 PSD 書き出し、外部アプリ連携、クイックスクリーンショットを備えます。UI スレッドは完全非ブロッキング（イベント駆動再描画）で、アイドル時の CPU/GPU 使用率はほぼ 0% を維持します。

## 主な機能

- **画像ビューア**: PNG / JPEG / WebP / GIF / BMP / TGA / TIFF に対応。ICC カラーマネジメント（BT.709/601/2020・TV/PC Range・Straight/Premultiplied Alpha）、自然順フォルダ巡回、ネイティブ拡大補間切替（Smooth / Nearest / 自動 ≥200% Nearest）、背景透過切替（チェッカー／白／黒／グレー）。
- **PSD ビューア**: 2 段階非同期ロード（統合プレビュー即表示 → レイヤー並列展開）、レイヤー階層・表示切替・不透明度・ブレンドモード、`lfx2` / `lrFX` 4 種エフェクト合成。
- **動画ビューア**: FFmpeg 連携（MP4 / MOV / MKV / WebM / AVI 等）。整数 `frame_index` による高精度コマ送り／コマ戻し、2 段階高速スクラブ＆シークバーホバーサムネイル、タイムコード表示切替（SMPTE / Frame # / 24fps シート `秒+コマ`）、ループ再生、速度・音量 UI、連番／注釈付きフレーム一括 PNG 書き出し。
- **簡易アノテーション（リテイク書き込み）**: ベジェ補間ペン、Photoshop/クリスタ風の透明インラインテキスト入力（ドラッグ移動・再編集・Delete 削除・ウィンドウ／全画面・ズーム連動スケーリング）。書き込みはセッション内限定（再オープン時は常にクリア）。PNG 書き出しに加え、元 PSD のレイヤー構造・効果をビット単位で保持したまま `Pen` / `Text` レイヤーを上に追加保存する非破壊 PSD 書き出しに対応。
- **クイックスクリーンショット (`Alt+I`)**: 現在の表示状態（PSD 合成・動画フレーム・注釈込み）をダイアログなしで既定フォルダ（初期設定: OS のピクチャフォルダ、設定画面から変更可）へ即時 PNG 保存。
- **外部アプリ連携 & Windows 統合**: 拡張子別の外部アプリ登録＆トップバーからのワンクリック起動、画像／ファイルパスのクリップボードコピー、Windows HKCU 拡張子関連付け（拡張子別カスタムアイコン付き）、アプリ内自動アップデート確認、ポータブル設定対応（実行ファイル横の `config.toml` を優先）。

## 主な操作・ショートカットキー

| 操作 / キー | 動作 |
| --- | --- |
| `ホイール` | フォルダ内の前／次のメディアへ移動 |
| `Alt + ホイール` | 拡大／縮小（ズーム） |
| `Space` | 再生／一時停止（動画） |
| `Ctrl+Right` / `Ctrl+Left`（`,` / `.`） | +1f / -1f コマ送り・コマ戻し（動画） |
| `Right` / `Left` | 動画時は ±5 秒シーク、静止画／PSD 時は前後ファイル移動 |
| `PageDown` / `PageUp` | フォルダ内の次／前のメディアへ移動（動画表示中も有効） |
| `Ctrl+Up` / `Ctrl+Down` / `Ctrl+R` | 再生速度変更・リセット（動画） |
| `Up` / `Down` / `M` | 音量調整・ミュート（動画） |
| `Alt+I` | クイック PNG スクリーンショット保存（既定フォルダへ即時保存） |
| `P` / `T` | ペン／テキストアノテーション切替 |
| `Ctrl+Z` / `Ctrl+Y`（`Ctrl+Shift+Z`） | Undo / Redo |
| `L` | PSD レイヤーパネル表示切替 |
| `N` | 補間モード切替（Smooth / Nearest / 自動 ≥200%） |
| `Tab` | 詳細パネル切替 |
| `Alt+Enter` | フルスクリーン |
| `E` | 外部アプリ起動 |
| `Ctrl+C` / `Ctrl+Shift+C` | 画像／ファイルパスをクリップボードへコピー |

## インストール（Windows）

GitHub の **Releases** ページから以下のいずれかをダウンロードしてください。

- **インストーラー版**: `StAnishView-Setup-v<version>.exe`
- **ポータブル版**: `StAnishView-v<version>-win64-portable.zip`

※動画再生に必要な FFmpeg（LGPL ビルド）は、初回動画再生時または設定画面からアプリ内で自動セットアップできます。

## ビルド・テスト・実行（開発者向け）

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin stanish-view
```

## クレート構成（Layer 0〜3 DAG）

依存は一方通行の階層のみを許可します（循環依存禁止）:

```text
Layer 0: viewer-core          契約・コマンド登録・設定・エラー型
Layer 1: external-bridge      外部アプリ起動・クリップボード・HKCU 関連付け
         media-image          画像デコード・ICC・非同期ロード
         media-annotate       ペン/テキスト注釈・ラスタライズ・PNG 書き出し
Layer 2: media-psd            PSD 2 段階ロード・レイヤー合成・非破壊 PSD 書き出し
         media-video          FFmpeg 連携デコード・2 段階スクラブ・ホバーサムネイル・タイムコード
Layer 3: viewer-app           egui/eframe UI（バイナリ: stanish-view.exe）
```

## ライセンス

MIT OR Apache-2.0。詳細は [NOTICE](NOTICE) を参照してください。PSD 実装は `storytold/photocraft`（MIT / Apache-2.0）を参照しています。動画デコード連携の FFmpeg は LGPL v2.1+ ランタイムとして動的に利用します。
