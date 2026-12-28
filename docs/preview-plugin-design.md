# 外部プレビュー（任意コマンド）設計

## 目的とスコープ

任意のローカルコマンドを外部プレビューアとして設定し、tmado の Preview ペインに
プレーンテキスト（シンタックスハイライト付き）または画像を表示できるようにする。

本ドキュメントは設計のみを対象とし、実装は含まない。ストレージバックエンドの
プラグイン化は対象外とする。

## 決定事項

- 外部プレビューアの受け入れ出力は **テキスト** と **画像** に限定する
- テキストのシンタックスハイライトは次の両方に対応する
  - `text_format = "plain"`: ホスト側の既存 syntect worker でハイライト
  - `text_format = "ansi"`: 外部コマンドの ANSI SGR 出力をホスト側で安全に解析して描画
- 外部プレビューアの実行は既定で **Preview ペインを能動的に選択したときのみ**
- `auto_load` は `"none"` / `"local"` / `"all"` の 3 値（既定 `"none"`）とし、
  Local のみ自動実行する `"local"` をサポートする
  - `"none"`: 常に Preview ペインの能動選択時のみ実行
  - `"local"`: Local バックエンドのときだけ Explorer 選択で自動実行（SSH / OneDrive / rclone は能動選択時のみ）
  - `"all"`: Local・リモートともに Explorer 選択で自動実行
- 各プレビューア定義でも `auto_load = "inherit" | "none" | "local" | "all"` で
  個別に切り替えられる（既定 `"inherit"` でグローバル設定に従う）
- 自動実行設定は信頼済みユーザー設定でのみ有効。プロジェクトローカル定義は常に自動実行しない
- プロジェクトローカル定義の外部プレビューアは既定で無効。
  信頼済みユーザー設定で `allow_project_previewers = true` を指定した場合のみ有効にする
- プロジェクトローカル定義はユーザーワイド設定より優先し、ユーザーワイド設定の
  同じ `match` または重複してマッチするプレビューアを置き換える場合に Notice を追加表示する
- プロジェクトローカル定義の実行前には Preview ペインに Yes/No を表示する。
  同じ設定（設定 fingerprint）は Yes 後にセッション中のみ許可し、再確認を省略する
- リモート（OneDrive / rclone / SSH）も対象に含め、入力は上限付きで一時ファイルへ
  ストリーム書き出しする
- 読み込み（入力取得）と変換（外部コマンド実行）の 2 段階で Loading の状況を表示する
- 既存のテキスト・画像・アーカイブの組み込みプレビューは維持し、外部プレビューの
  失敗・タイムアウト・上限超過時は組み込みプレビューへフォールバックする

## 設定モデル

### グローバル設定（`[preview.external]`）

```toml
[preview.external]
# 信頼済みユーザー設定でのみ有効。プロジェクトローカル設定では無視する
allow_project_previewers = false

# 自動読み込み: "none" | "local" | "all"（既定は "none"）
# 信頼済みユーザー設定でのみ有効。プロジェクトローカル設定では無視する
auto_load = "none"

# 入力・出力の安全上限
max_input_bytes = 16777216       # 16 MiB
max_text_bytes = 262144          # 256 KiB
max_text_lines = 2000
max_image_bytes = 16777216       # 16 MiB
timeout_ms = 5000
```

- `auto_load` は文字列で指定する。不正な値は設定検証エラーとする
  - `"none"`: Local でも Preview 能動選択時のみ実行
  - `"local"`: Local バックエンドのみ Explorer 選択時に自動実行。
    SSH / OneDrive / rclone などのリモートは Preview 能動選択時のみ実行
  - `"all"`: Local・リモートともに Explorer 選択時に自動実行
- 各プレビューアの `auto_load` はグローバル設定を個別に上書きする
  - `"inherit"`（既定）: グローバル `[preview.external].auto_load` に従う
  - `"none"`: グローバルが `"local"` / `"all"` でも、このプレビューアは自動実行しない
  - `"local"`: グローバルが `"none"` でも、このプレビューアは Local のみ自動実行する
  - `"all"`: グローバルが `"none"` / `"local"` でも、このプレビューアは Local・リモート両方で自動実行する
- プロジェクトローカル設定から `allow_project_previewers` / `auto_load` を
  変更できない。読み込み元を信頼区分とともに保持し、信頼済み設定値だけを使用する
- プロジェクトローカル定義のプレビューアは `auto_load` の対象外（実効値は常に
  `"none"` 相当）とし、常に能動選択 + Yes 承認後のみ実行する
  - ユーザー設定のプレビューアをプロジェクトローカル定義が上書き・隠蔽した場合も、
    自動実行設定は引き継がず、能動選択 + Yes 承認を必須とする
  - ユーザー設定で auto 対象だったファイルがプロジェクトローカル定義に隠蔽された場合も、
    自動実行は行わずプレースホルダを表示する

### プレビューア定義

```toml
[[previewers]]
name = "pdf"
match = ["*.pdf"]
backends = ["local", "onedrive", "rclone"]  # 省略時は全バックエンド
input = "path"                              # path のみ（将来 stdin を検討）
output = "image"                            # text | image
auto_load = "inherit"                       # inherit | none | local | all
# text_format = "plain"                     # output = "text" の場合: plain | ansi
# syntax = "auto"                           # plain の場合: auto | none | syntect 構文名
# max_input_bytes = 16777216               # 任意でルール別上書き
# max_text_bytes = 262144
# max_text_lines = 2000
# max_image_bytes = 16777216
# timeout_ms = 5000
command = "pdftoppm -png -singlefile -scale-to {height_px} {input} {out}"

[[previewers]]
name = "bat"
match = ["*.rs", "*.md"]
backends = ["local"]
output = "text"
text_format = "ansi"
command = "bat --style=plain --color=always {input}"
```

#### 識別とマージ規則

- 上書き判定は `name` ではなく `match` で行う
  - `match` は glob パターンの配列。前後空白除去・重複除去・順序無視で正規化した集合を比較する
  - 大文字小文字は区別する
  - 空の `match` は設定エラーとする
- 設定の読み込み元を次のように分類する
  - `Trusted`: ユーザー設定ファイル、明示的な `--config`
  - `ProjectLocal`: カレント/開始ディレクトリのプロジェクトローカル `tmado.toml`
- プロジェクトローカル定義は `Trusted` 設定に `allow_project_previewers = true` が
  ない限り読み込まない（完全に無視し、組み込みプレビューを使う）
- プロジェクトローカル定義は **ユーザーワイド設定より優先する**
  - ユーザーワイド設定の同じ `match` 集合の定義を置き換えるだけでなく、
    異なる `match` でも現在のプロジェクトではその場の上書きとしてユーザーワイド定義より先に評価する
  - これは既存の設定ファイル読み込みにおける「プロジェクトローカル設定がユーザー設定を上書きする」
    挙動と揃える
- マッチ順序:
  1. プロジェクトローカル定義（定義順）
  2. ユーザーワイド定義（定義順）
  3. どれにもマッチしなければ組み込みプレビュー
- Notice（`overrides_user`）は選択中のファイルに対する実効マッチ結果で判定する:
  - プロジェクトローカル定義が採用され、かつユーザーワイド定義だけを評価した場合に
    採用されるはずだった定義が存在し、両者の実効設定（`name`・`match`・コマンド・
    オプション・上限値を含む）が異なる場合に Notice を表示する
  - 同じ `match` 集合でも実効設定が完全に同一なら Notice は出さない
  - ユーザーワイド定義が同じファイルにマッチしない（純粋なプロジェクトローカル追加）場合は
    Notice を出さない（Yes/No 承認とソース表示は行う）
  - パターンの重複状況はファイルごとに異なるため、Notice はファイル選択ごとに判定する
    （同一 `match` 集合の上書きはルール単位で判定してもよい）
- 同じ設定ソース内で正規化した `match` 集合が重複した場合は、後勝ちにせず
  読み込み時の設定検証エラーとする
- `name` は表示・識別ラベル・承認 fingerprint に使うが、上書き判定には使わない
- 異なる `match` パターン同士の部分的な重複（例: `*.pdf` と `*`）は、
  プロジェクトローカル側を優先したうえで、ユーザーワイド定義を隠蔽する場合は Notice 対象とする

### プレースホルダ

外部プレビューアにマッチしたファイルを選択したが、まだ実行していない場合、
Preview ペインにプレースホルダを表示する（組み込みプレビューは表示しない）。

```text
External previewer: pdf
  Output : image
  Source : ~/.config/tmado/config.toml
  Match  : *.pdf
  Command: pdftoppm -png -singlefile -scale-to {height_px} {input} {out}

Press Tab to focus Preview and generate.
```

プロジェクトローカル定義のプレースホルダでは、上書きの有無にかかわらず
`Source: ./tmado.toml (project-local)` の表示を必須とする。

```text
External previewer: pdf (project-local)
[Notice] Project-local previewer 'pdf' overrides user config previewer 'pdf' (match: *.pdf)
  Output : image
  Source : ./tmado.toml (project-local)
  Match  : *.pdf
  Command: pdftoppm -png -singlefile -scale-to {height_px} {input} {out}
  This command will not run without confirmation.

Press Tab to focus Preview and review the request.
```

純粋追加（ユーザー設定を上書きしないプロジェクトローカル定義）の場合:

```text
External previewer: csv (project-local)
  Output : text
  Source : ./tmado.toml (project-local)
  Match  : *.csv
  Command: python3 ./tools/preview_csv.py {input}

Press Tab to focus Preview and review the request.
```

- コマンドテンプレートは 1 行にサニタイズし、改行・制御文字を除去して幅に応じて省略する
- コマンドに秘密情報が含まれる場合に画面へ表示される点は利用者責任とし、
  将来的に表示マスク設定を追加できる余地を残す
- プロジェクトローカル定義が許可されていない場合は、プレースホルダではなく
  通常の組み込みプレビューを表示する
- プロジェクトローカル定義が現在のファイルにマッチしている間は、
  Preview タイトルにも `[Project]` の小さなバッジを表示する
  - 例: `Preview: report.pdf [Project]`
  - 画像・テキスト・プレースホルダ・Yes/No 確認・Loading・実行結果のいずれでも、
    プロジェクトローカル previewer が選択されている間は表示する
  - 狭い画面で Preview タイトルに収まらない場合は、ステータスバーにバッジを表示する
  - No 選択や失敗により組み込みプレビューへフォールバックした場合はバッジを外す

## 実行トリガーと Yes/No 承認

### トリガー

| 条件 | 動作 |
|---|---|
| Explorer でマッチ対象を選択（実効 `auto_load = "none"`） | プレースホルダ表示のみ。コマンドは実行しない |
| Preview ペインを `Tab` / クリックで能動選択 | 実行開始（プロジェクトローカルは承認確認を先に表示） |
| Preview フォーカス中に対象が変化（検索結果の `n/p` 等） | 新しい対象について実行開始 |
| Explorer 選択 + 実効 `"local"` + バックエンドが Local | 自動実行開始 |
| Explorer 選択 + 実効 `"local"` + バックエンドがリモート | 実行しない（能動選択時に実行） |
| Explorer 選択 + 実効 `"all"` + Local / リモート | 自動実行開始 |
| プロジェクトローカル定義 | 上記の自動設定では実行しない。能動選択時のみ Yes/No 確認へ進む |

実効値は「プレビューアの `auto_load` が `"inherit"` 以外ならその値、`"inherit"` なら
グローバル `[preview.external].auto_load`」で決定する。`"local"` の判定は
`BackendKind::Local` のみを対象とし、SSH はリモート扱いとする。

- 外部プレビューアの先読み（prefetch）は禁止する
- リモートの外部プレビューアは同時実行 1 件に制限し、選択変更・画面離脱・終了時に
  入力ストリームと子プロセスをキャンセルする
- 実行結果は対象パスが変わっていなければ保持し、プレースホルダへ戻さない

### プロジェクトローカルの承認フロー

プロジェクトローカル定義が有効化されている場合、初回実行前に Preview ペイン内に
Yes/No の確認を表示する。確認画面には上書きの有無にかかわらず
`Source: ./tmado.toml (project-local)` と `Match:` の実際のパターンを必須表示する。

```text
External previewer: pdf (project-local)
[Notice] This project-local previewer overrides user config previewer 'pdf'
  Source : ./tmado.toml (project-local)
  Match  : *.pdf
  Command: pdftoppm -png -singlefile -scale-to {height_px} {input} {out}

Run this command for this session?   [ Yes ]   [ No ]
```

`match` に `*` などの広いパターンが含まれる場合も、省略せずそのまま表示する
（例: `Match: *`、`Match: *.md, docs/*`）。確認画面では `match` の行を折り返さず
幅に収まる範囲で表示し、収まらない場合は末尾を省略せず中間省略または複数行で
パターンを確認できるようにする。

- 既定フォーカスは `No`
- キー操作: `y` = Yes、`n` / `Esc` = No、`←` / `→` / `Tab` で選択、`Enter` で決定
- マウス操作: `[ Yes ]` / `[ No ]` ボタンのクリックに対応
- Yes の場合:
  - 設定 fingerprint をセッション内の許可集合へ追加して実行開始
  - 以後、同じ fingerprint のプレビューアは承認なしで実行する
- No の場合:
  - 許可集合へ追加しない
  - 今回の実行を中止し、組み込みプレビューへフォールバックする
  - 同じ選択操作で即座に再確認をループ表示しない（再度プレビューを能動選択した場合に再確認）
- 選択変更・プレビュー終了・アプリ終了で未確定の確認は破棄する
- 許可はメモリ内のみで永続化しない

#### 設定 fingerprint

承認キーは次の実効設定から BLAKE3 等で計算する。

- 設定ソース種別とパス
- `name`
- `match`
- `backends`
- `input` / `output` / `text_format` / `syntax`
- `command`
- 上書きされた上限値・タイムアウト値

対象ファイルのパスや表示サイズは含めない。プレビューア定義が変わった場合は
fingerprint が変わり、再度 Yes/No を確認する。

## 実行パイプラインと Loading 表示

外部プレビューは次の 2 段階で実行し、既存の Preview Loading プレースホルダに
段階と進捗を表示する。

```text
1. 読み込み (Loading input)
   Local  : メタデータ確認・必要なら入力パス確定（即時完了）
   Remote : バックエンドから一時ファイルへ上限付きストリーム書き出し
            "Loading input... 3.2 / 8.0 MiB (40%)"

2. 変換 (Converting)
   子プロセス実行（stdout 逐次読み取り / {out} 画像出力）
            "Converting with 'pdf'... (elapsed 0.8s)"

3. 表示準備（必要な場合）
   - text_format = "plain": syntect ハイライト worker
   - text_format = "ansi": SGR パーサ
   - image: 既存の画像デコード worker
            "Decoding image..."
```

- 既存の `PreviewLoading` 表示を拡張し、スピナーに加えて現在の段階・進捗・
  プレビューア名を表示する
- UI 更新はイベント経由で行う。例: `BackendEvent::PreviewStage { request_id, path, stage }`
  - `request_id` と `PreviewRenderKey` / 世代 ID により古いイベントを破棄する
  - リモート進捗は 100ms 程度に間引いて再描画負荷を抑える
- キャンセル（選択変更・Preview 終了・アプリ終了）は両段階に伝播させる
  - 読み込み: ストリーム読取りを中断し、一時ファイルを削除する
  - 変換: 子プロセスグループを終了し、一時ファイルを削除する
- Loading 表示中は背面の Explorer 操作を妨げない
- 既存の組み込みプレビュー Loading 表示（`Loading <path>`）は維持する

## 入出力仕様

### コマンドテンプレート

外部コマンドは既存の Shell Action と同じ安全なテンプレート展開に従う。

- 利用可能なプレースホルダ（案）:
  - `{input}`: 入力ファイルパス（Local は実パス、リモートは一時ファイル）
  - `{out}`: 画像出力先一時ファイルパス（`output = "image"` 時）
  - `{width_px}` / `{height_px}`: Preview 領域のピクセル相当サイズ
  - `{name}` / `{ext}` / `{backend}`
- プレースホルダは自動でシェルクォートし、引用符内・コマンド置換内の使用を拒否する
- 子プロセスは最小限の環境変数と専用一時 `cwd` で実行する
- stdout / stderr は並行して読み取り、パイプ詰まりを防ぐ
- タイムアウト・上限超過・キャンセル時はプロセスグループを kill する

### テキスト出力

- 子プロセスの stdout を逐次読み取り、`max_text_bytes` / `max_text_lines` /
  `timeout_ms` を強制する
- UTF-8 不正バイトは置換して表示するか、エラー表示とする
- タブ・改行以外の制御文字は除去する
- 上限到達時は `... (truncated)` を表示し、必要なら子プロセスを終了する

#### `text_format = "plain"`

- プレーンテキストとして受け取り、既存の syntect worker でハイライトする
- 構文は対象パスの拡張子から自動判定し、`syntax` 設定で明示上書きできる
  （例: PDF から抽出したテキストに `syntax = "json"`）
- ハイライトは既存のキャンセル・世代 ID・テーマに従う

#### `text_format = "ansi"`

- 外部コマンドが出力した ANSI SGR をホスト側で解析し、`ratatui::text::Line` /
  `Span` へ変換して描画する。生のエスケープ列を端末へ出力しない
- 許可する SGR:
  - reset（0）、bold（1）、dim（2）、italic（3）、underline（4）、reverse（7）
  - 対応する解除（22 / 23 / 24 / 27）
  - 標準 8/16 色、256 色、24-bit 前景/背景色（30-37 / 90-97 / 40-47 / 100-107 /
    38;5;n / 48;5;n / 38;2;r;g;b / 48;2;r;g;b / 39 / 49）
- 禁止・除去するもの:
  - OSC（タイトル、クリップボード、OSC 8 ハイパーリンク等）、DCS、APC、PM、SOS
  - カーソル移動、画面消去、スクロール、マウス制御などの SGR 以外の CSI
  - BEL などの制御文字
- 不正・過長な SGR シーケンスは除去またはプレーンテキストへフォールバックする
- 出力バイト数・行数・Span 数・1 シーケンスあたりの長さに上限を設ける
- `ansi` の場合はホスト側で二重にシンタックスハイライトしない

### 画像出力

- `output = "image"` では `{out}` に書き出されたファイルを受け取る
  - stdout にバイナリを混在させない
  - コマンドのエラー出力と画像データを分離できる
- `{out}` ファイルのサイズを `max_image_bytes` 以下に制限
- 既存の `image` デコーダでデコードし、`max_pixels` / `max_dimension` を適用
- 既存の画像キャッシュ・プロトコル描画（Sixel / Kitty / iTerm2 / Halfblocks）・
  ズーム・パンへ接続する
- 対応形式は既存のラスター画像デコーダ範囲（AVIF / SVG / HEIC 等は組み込み対象外。AVIF は外部プレビュー設定例を参照）とする

## リモートバックエンド

### 入力の一時ファイル化

任意コマンドは OneDrive / rclone / SSH の仮想パスを直接読めないため、
ホストが一時ファイルへ実体化してから `{input}` に渡す。

- 探索時に取得済みの `FileMetadata.size` を使い、`max_input_bytes` 超過なら
  ダウンロードせず組み込みプレビューへフォールバック
- サイズが不明（`None` 相当）な場合は読取りバイト上限を超えた時点で中断
- 一時ファイル:
  - XDG キャッシュ配下の専用ディレクトリ（例: `$XDG_CACHE_HOME/tmado/preview-tmp/`）
  - ディレクトリ `0700`、ファイル `0600`
  - 実行終了・キャンセル・エラー時に即削除
  - 起動時に古い残骸を掃除する
- 進捗（ダウンロード済み / 全体サイズ）を Loading の段階表示へ通知する

### バックエンド API 追加案

既存の `StorageBackend` 実装を壊さないよう、デフォルト実装付きの追加メソッドを置く。

```rust
#[async_trait]
pub trait StorageBackend {
    // 既存メソッド...

    async fn copy_to_local_file(
        &self,
        path: &PathBuf,
        dest: &std::path::Path,
        max_bytes: u64,
        cancel: &CancellationToken,
        progress: Option<ProgressSink>,
    ) -> Result<u64> {
        // デフォルト実装: get_metadata のサイズ確認 -> read_range/read_file -> dest へ書込み
    }
}
```

### バックエンド別の実装方針

| バックエンド | 入力取得 | 注意点 |
|---|---|---|
| Local | 実ファイルパスを直接渡す（コピーなし） | `max_input_bytes` はメタデータサイズで判定 |
| SSH | SFTP の範囲読み取り/ストリームで一時ファイルへ | 既存の `max_preview_download_bytes` と整合させる |
| rclone | `rclone cat <remote:path>` を起動し stdout を一時ファイルへストリームコピー | `read_file` の全メモリ読込みは使わない。上限超過・キャンセル・タイムアウト時に子プロセスを kill。stderr をエラー表示へ |
| OneDrive | Graph の content レスポンスを `bytes_stream` 等で一時ファイルへ逐次書込み | 現在の `read_file` は全体を `Vec<u8>` 化するため不使用。`resolve_operation_target`・トークンリフレッシュ・429/Retry-After を既存実装に従う |

### リモートのキャッシュ・フォールバック・制限

- 外部プレビューは画像先読み（prefetch）の対象外
- 同時実行は 1 件、選択変更で入力ストリーム・子プロセスをキャンセル
- 画像結果は既存の `ImageCacheKey`（`scope_id` / `path` / `size` / `modified`）へ投入
- テキスト結果のキャッシュはセッション内に限定し、`modified` が取得できない場合は
  永続キャッシュしない
- 次の場合は組み込みプレビューへフォールバックする:
  - サイズ上限超過、ダウンロードエラー、認証エラー、レート制限
  - コマンド未発見、非ゼロ終了、タイムアウト、出力上限超過、出力形式不正
- フォールバック時も Loading 表示とキャンセル状態を正しく終了させる

## セキュリティとリスク対策

- プロジェクトローカル previewer は信頼済みユーザー設定で明示許可された場合のみ有効
- プロジェクトローカル設定から信頼・自動実行設定を変更不可
- プロジェクトローカルは Yes/No 承認なしに実行しない。承認は fingerprint 単位・
  セッション内のみ
- プレースホルダと Yes/No 確認画面に `Source: ./tmado.toml (project-local)` を必須表示する
- Yes/No 確認画面に `Match:` の実際のパターンを必須表示し、`*` などの広いルールを
  確認できるようにする
- プロジェクトローカル previewer が選択されている間は Preview タイトルに
  `[Project]` バッジを表示し、収まらない場合はステータスバーへ表示する
- プロジェクトローカルがユーザーワイド設定を上書き・隠蔽する場合は Notice を表示する
- プレースホルダのコマンドテンプレートは制御文字を除去して表示（秘密情報の
  画面表示リスクは残るため、将来的なマスク設定を検討）
- プレースホルダ展開は既存 Shell Action と同じ自動クォート・引用符内禁止に従う
- 子プロセスの stdout / stderr はホストで上限付き処理し、生データを端末へ流さない
- ANSI は許可した SGR のみ解析し、OSC/CSI 制御・制御文字を拒否する
- 一時ファイルは権限制限・即削除・起動時掃除を行う
- リモートの自動実行は信頼済み設定の実効 `auto_load = "all"` がない限り行わない
  （`"local"` は Local バックエンドのみが対象）

## テスト計画（実装時）

- 設定読み込み:
  - プロジェクトローカル previewer が既定で無効
  - `allow_project_previewers = true` で有効化
  - プロジェクトローカルから `allow_project_previewers` / auto 設定を変更できない
  - プロジェクトローカル優先のマッチ順序
  - 同じ `match` 集合・別 `name` でも上書き、異なる `match` でもユーザー定義を隠蔽すれば Notice
  - 純粋な追加（ユーザー定義が同じファイルにマッチしない）は Notice なし
  - 同一内容では Notice なし、`match` の正規化と同一ソース内重複検証
  - auto 対象のユーザー定義を隠蔽しても自動実行されない
- トリガー:
  - 既定は Preview 能動選択時のみ実行
  - グローバル `"none"` / `"local"` / `"all"` の制御（`"local"` は Local のみ自動）
  - プレビューア単位の `"inherit"` / `"none"` / `"local"` / `"all"` 上書き
  - プロジェクトローカルは auto 設定でも自動実行・即時実行しない
- 承認:
  - Yes/No のキー・マウス操作、既定 No
  - プロジェクトローカル定義のプレースホルダと Yes/No 確認画面に
    `Source: ./tmado.toml (project-local)` と `Match:` が必須表示される
  - 上書きしない純粋追加でも Source とバッジが表示される
  - Preview タイトル（または狭い画面ではステータスバー）に `[Project]` バッジが表示される
  - Yes 後は同一 fingerprint をセッション中再確認しない
  - 設定変更・再起動で再確認
  - No 後のフォールバックと再確認条件、フォールバック時にバッジが外れる
- 出力:
  - plain テキストのホストハイライトと `syntax` 上書き
  - ANSI SGR の許可/拒否（OSC・CSI・制御文字・過長シーケンス）
  - テキスト/画像のサイズ・行数・タイムアウト・キャンセル
  - 画像デコードの `max_pixels` / `max_dimension`
- リモート:
  - サイズ超過時の未ダウンロード
  - 一時ファイルの権限・削除・キャンセル時のクリーンアップ
  - rclone/OneDrive のストリーム読取り（モック/ローカルリモート）
  - 失敗時の組み込みフォールバックと Loading 終了
- Loading:
  - 読み込み→変換の段階表示と進捗更新
  - 古い世代のイベント破棄
  - 段階ごとのキャンセルと子プロセス終了
- E2E:
  - ダミーの previewer コマンドでプレースホルダ→承認→テキスト/画像表示→キャンセル
  - プロジェクトローカル Notice と Yes/No の表示・操作

## 未確定・実装前に確認したい点

1. Notice は選択ファイルごとの実効マッチ結果で判定する想定でよいか
   （`*.pdf` のような部分重複で、あるファイルだけユーザー定義を隠蔽するケースに対応）
2. プロジェクトローカルで No を選んだ際の表示は「組み込みプレビューへフォールバック」でよいか
3. 外部プレビューアにマッチしたファイルの未実行時、組み込みプレビューを表示せず
   プレースホルダを表示する仕様でよいか
4. プレースホルダへのコマンドテンプレート表示について、秘密情報マスク設定を
   初期実装から入れるか、後回しにするか
5. `auto_load = "local"` の判定は `BackendKind::Local` のみ（SSH はリモート扱い）でよいか
