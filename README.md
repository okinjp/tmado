# tmado File Manager

tmadoは、Rustで書かれた高性能かつモジュール式のファイルマネージャーです。ローカルストレージとOneDriveのサポート、メタデータキャッシュによる重複ファイル検出、画像・テキスト・アーカイブのリッチなプレビュー、そしてモダンなTUI（Terminal UI）を特徴としています。

## 主な機能

- **マルチバックエンド対応**: ローカルディスク、OneDrive、rclone、SSHリモートサーバーを操作可能。
- **SSHリモートファイラーモード**: OpenSSH + SFTPでリモートサーバーをtmadoのインストールなしで閲覧・プレビュー・編集・検索可能。
- **重複ファイル検出**: ファイルサイズによるグルーピングとBLAKE3ハッシュを用いた高速検索。
- **メタデータキャッシュ**: SQLiteベースのキャッシュにより、2回目以降の重複検索を高速化。
- **並列タスク**: 重複検索・キーワード検索の同時実行、上限キュー、タスク単位キャンセル、履歴。
- **リッチプレビュー**:
  - 画像: Sixel / Kitty graphics / iTerm2 / Halfblocks フォールバック、ズーム・パン・スケールモード・背景切替・スライドショー
  - テキスト: シンタックスハイライト
  - アーカイブ: zip / tar / tar.gz の内容一覧
- **モダンなTUI**: `ratatui` によるコンポーネント分割されたインターフェース。マウス操作、ガイドオーバーレイ、ホットリロード対応。
- **ローカル JSON-RPC**: `127.0.0.1:5000` で改行区切り JSON の JSON-RPC サーバーを提供。
- **OneDrive 認証**: CLI からデバイスフロー認証を実行可能。

## インストール

### 必須環境

- Rust (最新のstable)
- SQLite3 開発用ヘッダー (bundled機能を使用しない場合)
- アーカイブプレビュー・通知機能は通常のクレートビルドで導入される

### ビルド

```bash
git clone https://github.com/youruser/tmado.git
cd tmado
cargo build --release
```

## 使い方

TUIを起動する:

```bash
cargo run
```

### OneDrive 認証

OneDrive を `od://` で利用する前に、デバイスフローで認証してトークンを保存します。

```bash
cargo run -- --onedrive-auth
# またはインストール後:
tmado --onedrive-auth
```

`tmado.toml`（またはユーザーワイド設定）の `[storage.onedrive]` に `client_id` / `tenant_id` を設定してから実行してください。認証情報は `$XDG_STATE_HOME/tmado/onedrive_token.json`（未設定時は `~/.local/state/tmado/onedrive_token.json`）に `0600` 権限で保存されます。

### SSH リモートファイラーモード

OpenSSHの鍵/ssh-agent/`~/.ssh/config`を使ってリモートサーバーを直接操作します。サーバー側にtmadoは不要で、SFTPサブシステムとシェルがあれば動作します。パスワードはtmado内で入力しないため、事前に `ssh <host>` で接続確認するかssh-agentを利用してください。

```bash
# URI形式
tmado ssh://user@host/home/user
tmado ssh://user@host:2222/var/log

# --ssh 指定（パス省略時は設定の default_path、既定はリモートホーム）
tmado --ssh user@host
tmado --ssh user@host --path /var/log
tmado --ssh host-alias          # ~/.ssh/config の Host エイリアス

# SSHオプションを追加
tmado --ssh server --ssh-option ProxyJump=bastion \
  --ssh-option IdentityFile=~/.ssh/id_ed25519 --path /srv
tmado ssh://server/srv --ssh-arg -4
tmado --ssh server --ssh-jump bastion --ssh-identity ~/.ssh/id_ed25519
```

- `--ssh-option KEY=VALUE`（複数可）: `ssh -o KEY=VALUE`
- `--ssh-arg ARG`（複数可）: `ssh` の追加argv（`-`始まりのみ。attached形式推奨）
- `--ssh-config PATH` / `--ssh-identity PATH` / `--ssh-jump DEST`: `-F` / `-i` / `-J`
- 優先順位は CLI → `[storage.ssh].options` → tmado既定値（`BatchMode=yes`、タイムアウト、keepalive）
- ControlMasterは必須ではなく自動管理しません。`~/.ssh/config` や `--ssh-option` で設定したものはそのまま利用します
- ファイル操作は永続SFTP、編集・端末・アクションは `ssh -tt` でリモート実行されます
- リモート監視は既定で無効です。必要なら `[storage.ssh] watch_mode = "auto"` などで現在ディレクトリを監視できます（`inotify` / `python` / `poll`、既定 `off`）
- SSHモード中の `Go to Path` は同じ接続先のリモートパスのみ。別ホスト/別バックエンドへは新しいtmadoを起動してください

### キー操作

#### エクスプローラー画面
- **矢印キー**: ファイルリストの移動。
- **Enter / 右矢印**: ディレクトリを開く / ファイルを開く（アーカイブはプレビューへ移動）。
- **Backspace / 左矢印**: 親ディレクトリへ移動。
- **Space**: ファイルを選択（マーク）。
- **Tab**: フォーカスの切り替え（リスト ↔ プレビュー）。
- **s**: ファイル内容の検索。
- **d**: 現在のディレクトリで重複ファイル検索を開始。
- **e**: 外部エディタで開く。
- **i**: 選択項目のファイル情報（サイズ・権限・owner/group・timestamps等）を表示。
- **a**: アクションメニューを表示。
- **g**: 指定したパスへ移動。
- **t**: タスク一覧を表示。
- **r**: 最後の検索結果にジャンプ。
- **x**: 選択（マーク）したファイルを削除。
- **n / z / D**: 名前順 / サイズ順 / 日付順でソート。
- **h / ?**: ガイドの表示切替。
- **Esc**: ステータス/エラーバナーをクリア。
- **q**: 終了。

#### プレビュー画面
- **矢印キー**: テキストスクロール / 画像パン。
- **+ / = / z / x / -**: 画像のズームイン・ズームアウト。
- **m**: 画像スケールモード切替（FitAll / FitWidth / FitHeight / ActualSize）。
- **b**: 画像背景切替（Checkerboard / Gray / None）。
- **n / p**: 次の画像 / 前の画像。
- **s**: スライドショー開始・停止。
- **e**: 編集 / ターミナルを開く。
- **i**: 現在の Preview 対象のファイル情報を表示。
- **h / ?**: ガイド表示。
- **Tab / Esc**: エクスプローラーへ戻る。
- **Previewペインのダブルクリック** (`double_click_to_edit = true`): テキスト/通常ファイルをEditへ（画像表示中は無効）。Filesフォーカスからはフォーカス切替後さらに2クリック（実質トリプルクリック）で発動。

#### エディタ / ターミナル画面
- **Esc**: そのままエディタ/アプリへ送信（Vimのモード切替などに利用）。
- **Esc を500ms以内に2回**: 子プロセスを残したままエクスプローラーへデタッチ。
- **Ctrl+]**: どの画面からでも1段階戻る / ターミナルからデタッチ。
- **Ctrl+A** など通常の制御キー: 子プロセスへそのまま送信。
- 子プロセスがマウス入力を有効にしている場合、Terminalペイン内のクリック/ホイール等を転送します。

#### Guide / Help
- **h / ?**: ヘルプを開く。`[1 Files]` / `[2 Preview/Edit]` / `[3 Information]` の3セクション。
- **Tab / Shift-Tab / 左 / 右 / 1・2・3 / タブクリック**: セクション切り替え。
- **Up / Down / PageUp / PageDown / ホイール**: 現在セクションのスクロール。
- Informationセクションで **p / Shift-p**: 画像プロトコルを一時切り替え、**Backspace / Reset**: 起動時の検出値へ戻す（セッション限定、設定ファイルへは保存しない）。

#### Search Results 画面
- **Up / Down / Shift+Up・Down / PageUp・PageDown**: 結果選択（Previewが追従）。
- **Enter / 右矢印 / ダブルクリック**: 結果のファイル位置へジャンプ。
- **e**: 選択結果をEditで開く（画像表示中は不可）。
- **Tab**: 一覧 ↔ Preview のフォーカス切替。Previewの **Esc** は一覧へ戻る。
- **Esc（一覧）**: Explorerへ戻る。
- Previewは通常のPreviewと同じ操作（テキストスクロール、画像ズーム/パン、`n/p`でSearch Results内の前後画像、ダブルクリックEdit、`e` Edit）。

#### タスク画面
- **Up / Down / Shift+Up・Down / PageUp・PageDown**: タスク選択（右Detailsが追従）。
- **x / c**: 選択中タスクをキャンセル。
- **Enter / 右矢印 / ダブルクリック**: 結果へジャンプ / 実行中ターミナルを開く。
- **Tab**: 一覧 ↔ Details のフォーカス切替。Detailsでは **Up/Down/PageUp/PageDown/Home/End** でスクロール、**Ctrl-C** で選択タスクをキャンセル。
- **Esc**: Details → 一覧 → Explorer の順に戻る。
- **Ctrl-C**: タスク画面では選択中タスク、それ以外では最新の実行中タスクをキャンセル。
- タスク追加・進捗・完了に追従し、選択中タスクはTask IDで保持されます。
- 失敗したタスクはStatusBarにエラー通知され、Task Detailsに終了コードと端末出力末尾が表示されます。
- 対話タスクは一覧に `[TTY]` と表示され、選択して Enter で Terminal へ再アタッチできます。`sudo` 等のパスワードプロンプトは Terminal 上で直接入力します。

#### マウス操作
- **左クリック**: ファイル選択、フォーカス切替、ダブルクリックでディレクトリを開く（Search Results / Tasksでは開く/位置へジャンプ）。
- **右クリック**: ファイル上でコンテキストメニュー（Open / Edit / Preview / Info / Mark / Refresh / Search / Duplicates / Go to Path / Task History / 設定Action）。
- **ホイール**: 一覧は1ノッチ1行、Preview/Detailsはスクロール/パン（3ステップ）。ホバー中のペインをスクロールし、フォーカスは奪いません。
- **ステータスバーの `[h] Guide` / `[R/F5] Refresh`**: クリックでGuide表示 / 再取得。

### ファイル情報ポップアップ
- Explorer / Search Results / Duplicates / Preview で `i`、または右クリックメニューの `Info` で表示します。
- サイズ（bytes + IEC 単位）、パーミッション（`-rw-r--r-- (0644)`）、owner/group（名前 + uid/gid）、リンク数、inode/blocks、modified/accessed/changed、symlink target、取得済みハッシュを表示します。
- バックエンドにより取得できない項目は省略されます（例: OneDrive は POSIX 権限/owner なし、SSH は SFTP attrs から取得できる範囲 + owner/group 名は best-effort）。
- `Up/Down` / `PageUp/PageDown` / `Home/End` / ホイールでスクロール、`R` で再取得、`Esc` / `q` / `i` で閉じます。

## 設定

tmadoは以下の優先順位で設定ファイルを参照します。

1. `--config` で指定したファイル
2. カレントディレクトリの `tmado.toml`
3. ユーザーワイド設定: `$XDG_CONFIG_HOME/tmado/config.toml`（未設定時は `~/.config/tmado/config.toml`）

### 設定例 (`tmado.toml`)

```toml
theme_color = "Yellow"
confirm_quit = true
reverse_scroll = false
show_hidden = false
show_dotdot = true
show_current = true
duplicate_preview = true
image_scale_mode = "FitAll"
image_background = "Checkerboard"

[storage.local]
default_path = "/home/user/Documents"

[storage.onedrive]
client_id = "your-microsoft-client-id"
tenant_id = "common"
redirect_uri = "http://localhost:8080"

[storage.ssh]
default_path = "."
connect_timeout_ms = 10000
keepalive_interval_sec = 15
keepalive_count_max = 3
pool_size = 2
max_preview_download_bytes = 33554432
search_max_file_bytes = 1048576
# options = ["ProxyJump=bastion", "IdentitiesOnly=yes"]
# editor_command = "vim"
# shell_command = "$SHELL"
# off | auto | inotify | python | poll
watch_mode = "off"
watch_interval_ms = 1000

[preview]
max_size = 1048576
protocol = "auto"
delay_ms = 100
loading_animation = true
loading_animation_ms = 120
prefetch_neighbors = 1
prefetch_idle_delay_ms = 100
max_pixels = 67108864
max_dimension = 4096
cache_bytes = 67108864
encode_cache_entries = 4
encode_delay_ms = 20

[preview.remote]
delay_ms = 350
prefetch_neighbors = 0
max_pixels = 16777216
max_dimension = 2560
cache_bytes = 33554432
encode_cache_entries = 2

[tasks]
max_concurrent = 2
max_terminals = 4
history_limit = 100
deduplicate = true

[cache]
max_entries = 100000
max_age_days = 90
```

### プレビュー設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `preview.max_size` | `1048576` | テキストプレビュー対象の最大ファイルサイズ（バイト） |
| `preview.protocol` | `"auto"` | 画像プロトコル。`auto` / `halfblocks` / `sixel` / `kitty` / `iterm2`。WezTerm は自動判定で iTerm2 を選びますが、明示指定も可能です |
| `preview.delay_ms` | Local `100` / Remote `350` | 選択確定からプレビュー読み込みを開始するまでの遅延（ミリ秒） |
| `preview.loading_animation` | `true` | 読み込み中のパス表示にスピナーアニメーションを付けるか |
| `preview.loading_animation_ms` | `120` | スピナーの更新間隔（ミリ秒） |
| `preview.prefetch_neighbors` | Local `1` / Remote `0` | 同一ディレクトリで前後に先読みする画像枚数 |
| `preview.prefetch_idle_delay_ms` | `100` | アイドル後に先読みを開始するまでの待機（ミリ秒） |
| `preview.max_pixels` | Local `67108864` / Remote `16777216` | デコード許容画素数（Localは48MP写真/8K向け、Remoteは省リソース優先）。超過時はエラー表示 |
| `preview.max_dimension` | Local `4096` / Remote `2560` | デコード後の最大辺（`0` で無効） |
| `preview.cache_bytes` | Local `67108864` / Remote `33554432` | デコード画像キャッシュの上限バイト数 |
| `preview.encode_cache_entries` | Local `4` / Remote `2` | エンコード結果キャッシュの件数 |
| `preview.encode_delay_ms` | `20` | ズーム/パン/リサイズ連続操作をまとめてからエンコードを開始する trailing delay（`0` で無効） |
| `preview.double_click_to_edit` | `true` | PreviewペインのダブルクリックでEditへ入るか（画像表示時は常に無効） |
| `preview.remote.*` | 上記 Remote 値 | リモートバックエンド（OneDrive / rclone / SSH）用の上書き |
| `preview_debounce_ms` | なし | 旧設定。指定時は `preview.delay_ms` のエイリアス（Local）として優先 |
| `input.refresh_alt_key` | `"F5"` | `R`に加える代替リフレッシュキー。`"none"`で無効、不正値はF5へフォールバック |
| `image_scale_mode` | `"FitAll"` | 画像の初期スケールモード |
| `image_background` | `"Checkerboard"` | 画像背景（`None` / `Gray` / `Checkerboard`） |

狭い端末ではポップアップを全画面化せず、ステータスバーを残した利用可能領域へクランプし、内部スクロール・ラベル/タブ短縮・ボタン縦配置で適応します。

画像読み込み中はプレビュー領域をブランクにし、対象パスとスピナーを表示します。デコード・エンコード・構文ハイライトはバックグラウンドworkerで行い、UIスレッドをブロックしません。同一ディレクトリの前後画像はローカル時のみメモリへ先読みされ、リモートバックエンドでは既定で無効です。

大きな画像は `max_pixels` でデコード上限を守りつつ、`max_dimension` へ高速縮小してからメモリキャッシュへ保持するため、常駐メモリを抑えて表示できます（Localは64MPまで対応、Remoteは16MPまで）。上限超過時は設定変更を促すメッセージを表示します。8MiBを超える画像ファイルは自動先読みの対象外です。

### タスク設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `tasks.max_concurrent` | `2` | 重複検索・キーワード検索・一括アクションの同時実行数上限 |
| `tasks.max_terminals` | `4` | ターミナル/エディタ/アクションの同時実行数上限 |
| `tasks.history_limit` | `100` | 完了タスク履歴の保持件数 |
| `tasks.deduplicate` | `true` | 同じ検索・重複探索の実行中タスクの重複起動を抑止 |

### キャッシュと状態データ

- ハッシュキャッシュは `$XDG_CACHE_HOME/tmado/cache.db`（未設定時は `~/.cache/tmado/cache.db`）の単一 SQLite DB に保存します。削除しても次回起動時に自動再生成されます。
- キャッシュを開けない場合は警告を出し、永続キャッシュなしで起動・処理を継続します。
- 起動時に期限切れ削除・上限超過分の LRU 削除・`VACUUM` を実行し、実行中は1024回書き込みごとに期限切れと件数上限を整理します。`last_used` はキャッシュヒット時にも更新されます。
- OneDrive トークンはキャッシュではなく状態データとして `$XDG_STATE_HOME/tmado/onedrive_token.json`（未設定時は `~/.local/state/tmado/onedrive_token.json`）に `0600` で保存します。
- 公開前のため旧 `metadata.db` やカレントディレクトリの旧 DB は読み込みません。

| キー | 既定値 | 説明 |
|---|---:|---|
| `cache.max_entries` | `100000` | キャッシュするハッシュ件数の上限。`0` で無制限 |
| `cache.max_age_days` | `90` | 未使用のキャッシュを削除するまでの日数。`0` で期限なし |

### ステータスバー・通知・自動スクロール

- ステータスバーは主表示（通知 / ローディング / タスク進捗 / 選択情報）と
  `Dir: <現在ディレクトリ>` を1行内に共存表示します。
- 幅72列未満ではタスク詳細を `Tasks: N` のみに短縮し、ディレクトリ表示へ幅を回します。
- 収まらないディレクトリパスと Files の選択中ファイル名は自動スクロールします。
- 通知ラベルは `Info` / `OK` / `Warn` / `Err`。Success と Warning の表示時間は6秒、
  Infoは4秒、Errorは永続です。Infoはシアン、OKは緑、Warnは黄、Errは赤で表示します。
- Edit/Terminal を `Esc Esc` または `Ctrl+]` で明示デタッチすると Warning は出ず、
  シアンの `Info` 通知でバックグラウンド継続を表示します。
- Search Results / Duplicates から `t` で Task History へ移動でき、Tasks から
  検索/重複結果を開いた場合は `Esc` で元のタスク選択へ戻ります。
- リモートでの Tasks → Files、位置ジャンプ、履歴復帰は Directory Loader で非同期に
  再取得するため、一覧取得中も画面が固まりません。

```toml
[ui]
marquee_enabled = true
marquee_start_delay_ms = 1500
marquee_step_interval_ms = 200
marquee_end_pause_ms = 1500
marquee_gap_columns = 4
marquee_max_cycles = 2
```

### Action: Backend Operation / Shell Action / 初回サンプル

既定 Action はバックエンド非依存の **Backend Operation** と、Local/SSH 向けの
**Shell Action** に分かれています。

- Backend Operation（全バックエンド、capability に応じて有効化）:
  `Copy` / `Move` / `Delete` / `Chmod` / `Chown`。`operation` で設定します。
- Shell Action（Local / SSH のみ）: `command` テンプレートで任意コマンドを実行します。
  既定例は `Archive (tar.gz)` と `Create symlink`。OneDrive/rclone では
  無効理由付きで ActionMenu に表示されます。

```toml
# 既定 Action を残したまま追加する
[[extra_actions]]
name = "Convert to WebP"
command = "magick {0} {0}.webp"
confirm = false
bulk = false
backends = ["local", "ssh"]

# 共通操作を同じ定義から通常実行/sudo実行できる
[[extra_actions]]
name = "Copy overwrite"
operation = "copy"
overwrite = true
backends = ["local", "ssh", "rclone", "onedrive"]
```

- `operation = "copy" | "move" | "rename" | "mkdir" | "delete" | "chmod" | "chown"`
  はバックエンド API を使い、`TaskKind::FileOperation` として進捗・キャンセル・
  失敗詳細を管理します。`backends` で対象バックエンドを限定できます。
- `elevation = "none" | "sudo" | "optional"` は Shell Action と Backend Operation で
  共通です。`optional` は ActionForm に `Run with sudo` トグル（既定OFF）を表示し、
  Local/SSH の通常実行ではネイティブ API、ON時は固定 POSIX コマンドを PTY 上の
  `sudo` で実行します。パスワードは保存せず通常の端末プロンプトを使います。
- `[[actions]]` は従来どおり Action 一覧を置き換えます。既定 Action を残して
  追加する場合は `[[extra_actions]]` を使ってください。
- 初回起動時（`--config` 未指定・プロジェクト `tmado.toml` なし・ユーザー設定なし）に
  `$XDG_CONFIG_HOME/tmado/config.toml`（未設定時は `~/.config/tmado/config.toml`）へ
  コメント化された設定サンプルを自動生成します。既存ファイルは上書きしません。
  `TMADO_NO_CONFIG_SAMPLE=1` で無効化できます。

`[[actions]]` / `[[extra_actions]]` に指定できる Shell Action のフィールド:

```toml
[[actions]]
name = "Deploy"
command = "systemctl restart myapp"
confirm = true
bulk = false
elevation = "optional"   # none (既定) | sudo | optional
interactive = true       # 複数コマンドでも PTY で対話実行
```

- `elevation = "optional"`: 実行のたびに ActionForm の `Run with sudo` トグル（既定OFF）で通常実行/`sudo`実行を選択します。
- `elevation = "sudo"`: 常に `sudo -- sh -c '<command>'` で実行します（ローカル/SSH共通）。
- パスワードは tmado に保存せず、`sudo` の通常の端末プロンプトを Terminal ペインで入力します。`sudo` の認証キャッシュは OS/リモート側の sudoers 設定に従います。
- `interactive = true`（または sudo 選択時）の複数コマンドは、1つの PTY で順次実行し、途中失敗で停止します。通常の BulkAction は非対話で stdout/stderr を捕捉します。
- 端末終了時は raw mode / alternate screen / マウスモードを復元し、終了時の未読キー入力は破棄します。SIGKILL 等の捕捉不能な終了時のみ `reset` が必要です。

## 開発

### テストの実行

```bash
cargo test
```

### アーキテクチャ

- `src/core`: ストレージトレイト、Local / OneDrive / rclone / SSH バックエンド、重複検出、検索、アクション、アーカイブ、キャッシュ、設定、ターミナル。
- `src/tui`: TUI状態 (`app.rs`)、コンポーネント (`components/`)、イベント/ホットリロード (`events.rs`, `handler.rs`)、並列タスク (`tasks.rs`)、プレビューworker (`preview_service.rs`)。
- `src/rpc`: JSON-RPC インターフェース（`ping`, `get_version`, `list_directory`, `get_metadata`, `read_file`）。
- `GEMINI.md`: 開発者向けの設計・実装メモ。
- `tests/fixtures/visual/`: 画像プレビュー検証用フィクスチャ（出典・ライセンスは同ディレクトリの README を参照）。
