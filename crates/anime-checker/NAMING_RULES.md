# Anime Checker カスタム命名規則・プリセット仕様 (`.stanish-preset.toml`)

StAnish View の **Anime Checker** モードがカットフォルダ内の素材（セル画像・修正レイヤ・LO/BG/BOOK・タイムシート）を自動分類するためのプリセット仕様書です。  
人間（制作進行・アニメーター・撮影・開発者）および AI エージェントが、各スタジオ独自のファイル命名規則に合わせた `.stanish-preset.toml` を作成・共有できるように設計されています。

---

## 1. プリセットの適用方法

- **アプリ内から読み込む**: チェッカーモード左上のファイルメニュー（フォルダアイコン）→「プリセットを読込」から `.stanish-preset.toml` を読み込み、上部プリセット選択から切り替えます。
- **カットフォルダに同梱する（自動検出）**: カットフォルダ直下に `*.stanish-preset.toml` を置いておくと、`PresetStore::discover_project_preset` でプロジェクト用プリセットとして検出できます。
- **既存フォーマットとの互換性**: カスタム規則フィールド（`cel_patterns`, `bg_patterns`, `timesheet_patterns`, `ignore_patterns`）を省略または空配列 `[]` にした場合、組み込みの標準パーサが一切変更なく動作します。

---

## 2. 解析・判定の優先順位

### LO / 原画（フラットフォルダ）モード
各ファイルは拡張子を除いたファイル名（`file_stem`）に対し、**上から順に**評価されます。

1. **除外判定 (`ignore_patterns`)**: 一致したファイルはスキップされます。
2. **タイムシート判定 (`timesheet_patterns` → `timesheet_pattern`)**: 拡張子が `psd / png / jpg / jpeg / tga` で一致した場合、タイムシート画像として登録されます。
3. **セル / BG 画像フィルタ**: 拡張子が `png / jpg / jpeg` 以外はスキップされます。
4. **LO / BG / BOOK 判定 (`bg_patterns`)**: 一致したファイルは `LO / BG / BOOK` グループ（最背面ピン留め素材）として登録されます。
5. **カスタムセル規則 (`cel_patterns`)**: 配列の上から順に評価し、**最初に一致したテンプレート**からセル名・番号・枝番・役職を抽出します（抽出されたセル名が `bg_prefixes` に一致した場合は BG 扱い）。
6. **組み込み標準パーサ（フォールバック）**: `cel_patterns` が空、またはどのカスタム規則にも一致しなかった場合、標準ルール（例: `A_1.png`, `A_1a.png`, `BG_1.png`）で解析します。

### TP（仕上げ・サブフォルダ）モード
1. **除外フォルダ判定 (`ignore_dirs` + `ignore_patterns`)**: 一致したサブフォルダ（例: `pool`, `old`, `tmp`）はスキップされます。
2. **タイムシートフォルダ (`tp_timesheet_dir`)**: 既定は `ts`。内部の画像をタイムシートとして読み込みます。
3. **セルサブフォルダ**:
   - フォルダ名からセル名とリテイク番号を抽出します。
   - `A` → セル `A`、`A_R` → セル `A (R1)`、`A_R1` → セル `A (R1)`、`C_R2` → セル `C (R2)` として認識され、タイムラインの対応列（`A`, `B`, `C`…）へ自動割り当てされます。
   - フォルダ内の画像（`tga / png / jpg / jpeg`）は `ignore_patterns` に一致するものを除き、末尾の数字＋任意の枝番英字（例: `a0001.tga`, `A0002a.png`）からセル番号を抽出します。
   - ※ TP の抜き白 `RGB(255, 255, 255)` のみを透過したい場合は、チェッカー左パネルの **`255白抜き`（`W255` / `BlendMode::PureWhiteKey`）** を使用してください（`RGB(254, 254, 254)` 以下は不透明のまま保持されます）。

---

## 3. ワイルドカード＆トークン文法

外部の正規表現エンジンを使わない純 Rust マッチャー（大文字・小文字を区別しない）で評価されます。

### 共通ワイルドカード（`bg_patterns` / `ignore_patterns` / 各種テンプレート共通）
| 記号 | 意味 | 備考 |
| --- | --- | --- |
| `*` または `{*}` | 0文字以上の任意の文字列 | **最長一致（greedy）**。話数・カット番号などの読み飛ばしに使用 |
| `?` | 任意の1文字 | |
| その他の文字 | リテラル文字一致 | ASCII 大文字・小文字は無視（`_`, `-` などはそのまま区切り文字として機能） |

### 名前付きトークン（`cel_patterns` / `timesheet_patterns` で使用）
| トークン | 抽出対象 | マッチ条件・挙動 |
| --- | --- | --- |
| `{cel}` | セル名（必須） | 1文字以上の ASCII 英数字。**区切り文字 `_` は跨がない**。直後に `{num}` が連続する場合（例: `{cel}{num}`）は英字のみに制限されるため、`A001` を `cel="A"`, `num=1` へ分離できる |
| `{num}` | セル番号（必須） | 1桁以上の ASCII 数字。ゼロ埋め（`0001` → `1`）は自動で数値化される |
| `{branch}` | 枝番（省略可） | 0文字以上の ASCII 英字（例: `a`, `b`）。空でも一致する |
| `{role}` | 修正役職コード（省略可） | 0文字以上の ASCII 英字（例: `e`, `s`, `k`）。空でも一致する。`roles` 配列の順（下→上）で合成される |
| `{page}` | タイムシート頁番号 | `timesheet_patterns` で使用。1桁以上の ASCII 数字。省略時はファイル名末尾の数字（なければ `1`）を採用 |

---

## 4. `[naming]` セクション全フィールド定義

実装ソース: `crates/anime-checker/src/preset.rs` (`NamingRules`)

| フィールド | 型 | デフォルト値 | 説明 |
| --- | --- | --- | --- |
| `roles` | `string[]` | `[]` | 修正役職コードの合成順（下→上）。スタジオごとに必要なコードを指定 |
| `bg_prefixes` | `string[]` | `["BG", "BOOK", "LO"]` | 組み込みパーサで BG/LO 扱いする先頭プレフィックス |
| `timesheet_pattern` | `string` | `"_ts(?P<page>\\d+)"` | 従来のタイムシート判定プレフィックス |
| `tp_timesheet_dir` | `string` | `"ts"` | TP モードでタイムシートを格納するサブフォルダ名（相対名のみ。絶対パス・`..` 禁止） |
| `ignore_dirs` | `string[]` | `["pool", "old", "bak", "backup", "tmp", "trash"]` | スキップするサブフォルダ名（完全一致・大文字小文字無視） |
| `cel_patterns` | `string[]` | `[]` | カスタムセル画像テンプレート配列（優先順）。空なら組み込みパーサのみ使用 |
| `bg_patterns` | `string[]` | `[]` | BG / LO / BOOK 素材を判定するワイルドカード配列 |
| `timesheet_patterns` | `string[]` | `[]` | タイムシート画像を判定するワイルドカード／`{page}` テンプレート配列 |
| `ignore_patterns` | `string[]` | `[]` | 除外するファイル名（拡張子なし）・フォルダ名のワイルドカード配列 |

---

## 5. コピペ用プリセット実例（`.stanish-preset.toml`）

命名規則のみを差し替える場合は `[preset]` と `[naming]` だけの最小構成（`NamingOnly`）で読み込めます。

### 例 1: 話数・カット番号プレフィックス付きフラット形式
対象ファイル例: `ep01_c012_A_0001.png`, `ep01_c012_A_0002e.png`, `c012_B003a.png`, `c012_BG_sky.png`, `c012_sheet_02.jpg`, `ep01_c012_A_0001_bak.png`

```toml
schema_version = 1

[preset]
name = "ExternalStudio_EpCut"
author = "Pipeline"
mode = "auto"
default_anchor = "top_center"

[naming]
roles = ["e", "s", "k"]
bg_prefixes = ["BG", "BOOK", "LO"]
timesheet_pattern = "_ts(?P<page>\\d+)"
tp_timesheet_dir = "ts"
ignore_dirs = ["pool", "old", "bak", "backup", "tmp", "trash"]
cel_patterns = [
    "{*}_{cel}_{num}{role}",
    "{*}_{cel}{num}{branch}",
]
bg_patterns = ["*BG*", "*BOOK*", "*_LO*"]
timesheet_patterns = ["*sheet*{page}*", "*_ts{page}*"]
ignore_patterns = ["*_bak*", "*rough*"]
```

### 例 2: セル名＋番号連結型（アンダースコアなし）
対象ファイル例: `A001.png`, `A001a.png`, `B012_e.png`, `BG01.jpg`, `TS_01.png`

```toml
schema_version = 1

[preset]
name = "CompactCel_NoUnderscore"
author = "Pipeline"
mode = "lo_genga"
default_anchor = "top_center"

[naming]
roles = ["e", "s", "k"]
bg_prefixes = ["BG", "BOOK"]
timesheet_pattern = "TS_"
tp_timesheet_dir = "ts"
ignore_dirs = ["old", "tmp"]
cel_patterns = [
    "{cel}{num}_{role}",
    "{cel}{num}{branch}",
]
bg_patterns = ["BG*", "BOOK*"]
timesheet_patterns = ["TS_{page}*", "*timesheet*{page}*"]
ignore_patterns = ["*_memo*", "*_old*"]
```

---

## 6. AI エージェント向けプリセット生成チェックリスト

未知のスタジオのファイル一覧から `.stanish-preset.toml` を自動生成する際は、以下のルールを守ってください。

1. **必須ヘッダ**: `schema_version = 1` と `[preset]`（`name` は空不可）を必ず含める。
2. **セキュリティ制約（バリデーション）**: `tp_timesheet_dir` などのパス系フィールドに絶対パス（`C:\...`, `/...`）や親ディレクトリ参照（`..`）を含めない（バリデーションで拒否されます）。
3. **パターンの並び順**: より具体的なパターン（例: `{*}_{cel}_{num}_{role}`）を先頭に、汎用的なパターン（例: `{*}_{cel}{num}{branch}`）を後ろに並べる。
4. **BG・シート・除外の分離**: `BG_01` や `sheet_01` が誤って `{cel}_{num}` に吸われないよう、必ず `bg_patterns` / `timesheet_patterns` / `ignore_patterns` を明示する（これらは `cel_patterns` より先に評価されます）。
5. **拡張子は書かない**: パターンは `file_stem`（拡張子を除いた名前）に対してマッチするため、`.png` や `.tga` はパターン内に含めない。
