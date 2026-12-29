# tmado Developer Notes

tmado は Rust で実装されたモジュール式ファイルマネージャーです。この文書は v0.1.4 の実装範囲に合わせた開発者向けの詳細な実装メモです。開発の入口は `AGENTS.md`、利用者向けの機能・設定方法は `README.md` を参照してください。将来実装の設計（複数タブ、共有選択・プレビュー UI、ActionForm ソースヘッダ）は `docs/` の各機能設計を参照してください。

## アーキテクチャ

Rust 製の単一バイナリ (`tmado`) で、TUI とコアを分離し、非同期処理には `tokio` を使用します。

### モジュール構成

- `src/main.rs`: CLI (`clap`) 引数解析（`--ssh`, `--ssh-option`, `--ssh-arg`, `--ssh-config`, `--ssh-identity`, `--ssh-jump` を含む）、OneDrive 認証 (`--onedrive-auth`)、デバッグロガー初期化、TUI 起動。
- `src/core/mod.rs`: `StorageBackend` trait（`BackendCapabilities` / `BackendKind` / `BackendOperationKind`、高レベル操作 `create_dir` / `rename_entry` / `delete_entry` / `copy_entry` / `move_entry` / `set_mode` / `set_owner`、`OperationContext` / `CopyOptions` / `MoveOptions`、`StorageLocation`、`TransferSession` / `TransferWriteSession` / `TransferOverwriteTarget`）、`TaskData` / `ProgressUpdate`、`FileMetadata`、パス展開。
- `src/core/transfer.rs`: URI（`ssh://` / `od://` / `rc://`）宛て転送コーディネーター（事前走査、ディレクトリマージ、衝突プロンプト、バックエンド別ファイル名検証、排他作成 / no-follow 上書き、bounded chunk 読み書き、Move のコピー後削除、skip された移動元の保持）。`tab://` 宛ては将来のタブ実装で有効化する。
- `src/core/local.rs`: ローカルファイルシステム用 `StorageBackend`（`openat` ベースの転送書き込み、symlink 親を辿る `transfer_parent` と上書き時の親 dev/ino・ファイル snapshot 再検証、`renameat2(RENAME_NOREPLACE)` による単一項目 Move、chmod/chown、自己・子孫コピー拒否）。
- `src/core/cache.rs`: SQLite によるメタデータ・ハッシュキャッシュ（単一 `cache.db`、起動時・定期の TTL/LRU 整理、障害時の無効化フォールバック）。
- `src/core/paths.rs`: XDG キャッシュ/状態ディレクトリの解決（`cache.db`、OneDrive トークン）。
- `src/core/onedrive.rs`: Microsoft Graph API 用 `StorageBackend`（`od://` 仮想ルート、OneDrive for Business、`od://sites/<slug>/<library>` の複数 SharePoint サイト、`od://shared` 共有アイテム、ページング、drive 単位 scope、drive 間 copy / copy+delete move のキャンセル対応と range 応答の長さ検証、OAuth2 デバイスフロー、トークン保存/読み込み）。転送先として upload session（`conflictBehavior=fail`、上書きは eTag/`If-Match`、`deferCommit` 後の明示コミット、中止時 `DELETE`、空ファイル対応）を実装する。期限ベースの refresh と失敗抑止は token path ごとの共有 token store で行う。
- `src/core/rclone.rs`: `rclone` CLI 経由の `StorageBackend`（`rc://remote/path`、シェル非経由の `mkdir` / `copyto` / `moveto` / `deletefile` / `rmdir` / `purge`）。転送元はタスク単位の持続 `rclone cat` 子プロセスで範囲読み取りし、転送先は一時ファイルへの `rcat` と完了時の `moveto`、中止時の子プロセス kill と一時ファイル削除 best-effort を実装する。子プロセスは `ChildGuard` + `kill_on_drop` で失敗・ドロップ・キャンセル時に終了し、キャンセル可能な一覧取得・プレビュー入力転送に対応。
- `src/core/ssh.rs` / `src/core/ssh_pty.rs`: OpenSSH + SFTP v3 の `SshBackend`（`ssh://user@host[:port]/path` / `--ssh`）、SFTP MKDIR/RMDIR/RENAME/SETSTAT と転送 session、タスク単位で閉じる持続 read handle / writer 接続、排他作成と trusted-directory 制約付き上書き、中止時の partial 削除 / 接続 kill、SSHオプション解決・認証 PTY・リモートコマンド組み立て・監視ヘルパー生成。
- `src/core/file_ref.rs`: `FileRef` / `FileLocationId` / `ContentHash` / `HashAlgorithm` / `FileIdentity` / `LocationRegistry`（バックエンド非依存のファイル参照と location 解決）。
- `src/core/walk.rs`: `PathFilter` / `FileVisitor` / `walk_files`（hidden・size・extension・glob フィルタと symlink を辿らない共通ファイル走査）。
- `src/core/duplicate.rs`: `DuplicateDetector`（サイズグルーピング + BLAKE3 並列ハッシュ + キャッシュ + ハードリンク折りたたみ）、`DuplicateEntry` / `DuplicateGroup` / `DuplicateValidation`、`validate_delete_target`、SmartMark キーパー選択。
- `src/core/search.rs`: `SearchEngine`（キーワード検索。`walk_files` と `PathFilter::allow_all()` を共有）。
- `src/core/action.rs`: `ActionRunner`（Shell Action のプレースホルダ置換、`{source.uri}` / `{source.path}` / `{destination.uri}` / `{destination.path}` の location 展開、一括/個別コマンド生成）。
- `src/core/archive.rs`: zip / tar / tar.gz / tar.zst / tar.xz / tar.bz2 の内容一覧（`StorageBackend::read_range` を使用）。
- `src/core/config.rs`: `Config`、`PreviewConfig`、`DuplicateConfig`、`TaskConfig`、`CacheConfig`、画像スケール/背景設定、設定ファイル探索、`extra_actions` の既定 Action への追記、初回起動サンプル生成 (`config_template.toml` を `include_str!`、`TMADO_NO_CONFIG_SAMPLE=1` で無効化)。
- `src/core/terminal.rs`: `portable-pty` + `vt100` による TUI 内ターミナルセッション（サイズ変更・終了監視・kill 対応）。
- `src/tui/mod.rs`: 端末初期化、TUI イベントループ、コンポーネントへの配送、ターミナル入力変換。
- `src/tui/app.rs`: `App` 状態、将来の複数タブ用 `WorkspaceTab` スケルトン（v0.1.4 では `WORKSPACE_TABS_ENABLED = false` でタブ UI / `tab://` を無効化し単一ワークスペース固定）、宛先補完（`ssh://` / `od://` / `rc://`）、転送衝突の待機状態と SaveAs 再入力復元、プレビュー処理、画像ズーム/パン、タスク管理、ファイル操作、マウス処理。
- `src/tui/components/`: Explorer / Preview / StatusBar / Duplicate / Search / ActionMenu / ActionForm / InputBox / GuideOverlay / TransferConflicts（衝突の選択・別名編集・一括操作、バックエンド別 basename 検証）。
- `src/tui/tasks.rs`: 並列タスク管理 (`TaskManager`、`TaskKind` (`FileOperation` を含む)、`TaskStatus`、`TaskEvent`、`spawn_core_task`)。
- `src/tui/marquee.rs`: `MarqueeState` / `visible_marquee_slice`（表示幅対応の自動スクロール、開始待ち・周回上限）。
- `src/tui/task_display.rs`: ステータスバー/タスク一覧向けの短縮タイトル・進捗・コマンドサマリ。
- `src/tui/events.rs` / `src/tui/handler.rs`: TUI イベント定義、入力スレッド、`notify` によるディレクトリ監視（デバウンス付き）。
- `src/tui/ssh_watch.rs`: SSHモードの任意リモート監視ヘルパー（`watch_mode`、現在ディレクトリのみ、デバウンスして `FileChanged` を発行）。

### 設計方針

- ストレージ固有の処理は `src/core/` の `StorageBackend` 実装に閉じ込め、TUI 側にバックエンド固有処理を追加しない。
- TUI は `TaskManager` のイベントと状態のみを参照する。ワーカーは `StorageBackend` とコア機能を使い、結果を `TaskData` として返す。
- 非同期処理は `tokio` を使い、UI スレッドを長時間ブロックしない。ブロッキング入力（crossterm のポーリング）は専用スレッドで扱う。
- エラーは `anyhow::Result` で伝播し、握りつぶさない。ユーザーに影響するエラーはステータスバーやタスク状態に反映する。
- ファイル走査ではシンボリックリンクによるループを避ける（重複検出・検索では symlink ディレクトリを辿らない）。

### 新しい StorageBackend の追加

1. `src/core/` に構造体を作り `StorageBackend` を実装する:
   - `list_directory`: ディレクトリ一覧と `FileMetadata` を返す。
   - `get_metadata`: 1 ファイル/ディレクトリのメタデータを返す。
   - `calculate_hash`: コンテンツの一意ハッシュを返す（ローカルは BLAKE3、クラウドはバックエンド提供ハッシュを利用可）。
   - `read_file` / `read_range`: 全内容読み込み・部分読み込み（アーカイブプレビュー等で使用）。
   - `write_file` / `delete_file`: 書き込み・削除。HTTP や CLI の失敗ステータスは必ずエラーにする。
   - `kind` / `capabilities`: バックエンド種別と対応操作（shell / posix_metadata / create_dir / rename / copy / move_items / recursive_delete / chmod / chown / elevation）を返す。
   - `create_dir` / `rename_entry` / `delete_entry` / `copy_entry` / `move_entry` / `set_mode` / `set_owner`: 高レベル操作。`OperationContext` で進捗・キャンセルを通知し、未対応は明示エラーにする。
2. `src/core/config.rs` に必要な設定を追加する。
3. TUI のパススキーム解析・ナビゲーション（例: `od://`, `rc://`）とバックエンド生成箇所を更新する。バックエンドは `Send + Sync` であること。
4. クラウドバックエンドでは並列タスクから共有される前提で、認証トークン更新などの共有状態を競合しないよう保護する。
5. `wiremock` などで外部 API をモックしテストを追加する。

## 設定

読み込み優先順位（先勝ち）:

1. `--config` で明示指定されたファイル
2. カレントディレクトリの `tmado.toml`
3. ユーザーワイド設定: `$XDG_CONFIG_HOME/tmado/config.toml`（未設定時は `~/.config/tmado/config.toml`）
4. デフォルト値

- `--config` で明示指定されたファイルの I/O・構文エラーは fail-fast する。自動探索で見つかった設定の失敗は警告ログを出して次の候補へフォールバックする。

- `serde` の `#[serde(default = "...")]` により部分指定を可能にする。新しいキーには必ずデフォルト値を用意する。
- `tmado.toml.sample` にサンプルを追記する。
- 互換性のため旧トップレベル `preview_max_size` も受け付ける（`[preview] max_size` を推奨）。

### プレビュー設定（既定値）

```toml
[preview]
max_size = 1048576   # テキストプレビュー対象の最大サイズ（バイト）
protocol = "auto"    # "auto", "halfblocks", "sixel", "kitty", "iterm2"
delay_ms = 100       # 選択確定から読み込み開始までの遅延（Remote 既定 350）
loading_animation = true
loading_animation_ms = 120
prefetch_neighbors = 1       # Remote 既定 0
prefetch_idle_delay_ms = 100
max_pixels = 67108864        # Remote 既定 16777216（Localは48MP/8K向け）
max_dimension = 4096         # Remote 既定 2560
cache_bytes = 67108864       # Remote 既定 33554432
encode_cache_entries = 4     # Remote 既定 2
encode_delay_ms = 20         # 連続ズーム/パンをまとめる trailing delay
double_click_to_edit = true  # PreviewダブルクリックでEdit（画像は常に無効）

[preview.remote]             # OneDrive / rclone 用の上書き
delay_ms = 350
prefetch_neighbors = 0
max_pixels = 16777216
max_dimension = 2560
cache_bytes = 33554432
encode_cache_entries = 2
```

旧トップレベル `preview_debounce_ms` は `preview.delay_ms` の互換エイリアスとして受け付ける（指定時は Local の遅延として優先）。
その他の関連設定: `image_scale_mode`（既定 `FitAll`）、`image_background`（既定 `Checkerboard`）、`duplicate_preview`（既定 true）。

### 重複検索設定（既定値）

```toml
[duplicates]
include_hidden = false
min_size = 1          # 0 includes empty files
max_size = 0          # 0 disables the upper size limit
include_extensions = []
exclude_extensions = []
include_globs = []
exclude_globs = []
hash_concurrency = 2  # parallel canonical hash workers
verify_hash = true    # re-hash duplicates before deletion
```

`PathFilter::from_duplicate_config` は `max_size > 0 && min_size > max_size` と不正 glob をエラーにする。拡張子は大文字小文字・先頭 `.` を無視し、glob はルート相対パス全体または各パス要素境界からのサフィックスに一致させる。詳細は `docs/duplicates-extension-design.md`。
プレビューは遅延後にバックグラウンドworkerでデコード/エンコード/構文ハイライトし、読み込み中はブランク領域に対象パスと任意のスピナーを表示する。エンコードは `encode_delay_ms` で連続操作をまとめて開始する。大きな画像は `max_pixels` で上限を守り、`max_dimension` へ縮小してからキャッシュするため常駐メモリを抑える。8MiB超のファイルは先読みしない。

### タスク設定（既定値）

```toml
[input]
refresh_alt_key = "F5"       # Rに加える代替リフレッシュキー（noneで無効）

[tasks]
max_concurrent = 2   # 重複検索・キーワード検索・一括アクションの同時実行数
max_terminals = 4    # ターミナル/エディタ/アクションの同時実行数
history_limit = 100  # 完了タスク履歴の保持数
deduplicate = true   # 同一スキャンの実行中重複を抑止

[cache]
max_entries = 100000 # ハッシュキャッシュ件数上限（0で無制限）
max_age_days = 90    # 未使用エントリの期限（0で期限なし）
```

## ステータスバー・通知・ビュー遷移

- `NotificationLevel::label()` は `Info` / `OK` / `Warn` / `Err`。TTL は Info=4秒、Success/Warning=6秒、Error=永続。色は Info=シアン、Success=緑、Warning=黄、Error=赤。
- ステータスバーは左領域を primary（通知 > Activity > Task > View）と `Dir:` セグメントに分割。幅100以上 Wide / 72以上 Medium / 72未満 Narrow。Narrow のタスク実行中は `Tasks: N` のみを表示し、残り幅でディレクトリパスをマーキー表示する。
- `[ui]` 設定: `marquee_enabled=true`, `marquee_start_delay_ms=1500`, `marquee_step_interval_ms=200`, `marquee_end_pause_ms=1500`, `marquee_gap_columns=4`, `marquee_max_cycles=2`。収まらないディレクトリパスと Explorer 選択中ファイル名だけをスクロールし、画面外・モーダル中・周回上限後は tick を止める。
- `App` に `view_history`（上限8）と `terminal_origin` を追加。ビュー遷移前に `push_view_snapshot`、Esc は通知消去を消費したうえで `navigate_back`。`t` はグローバルに Tasks へ移動（Terminal/Edit では転送）。
- Tasks の検索/重複結果から Esc/`t` で Tasks へ復帰、Tasks から開いた Terminal/Action はデタッチ/終了で Tasks へ復帰。Duplicates の `Enter/Right` は選択パス位置へジャンプ。
- 明示デタッチ（Esc Esc / Ctrl+]）は現在の `TerminalSession::version()` を `terminal_output_versions` に記録して直後の背景 interactive Warning を抑止し、シアンの `Info: Detached; ...` を出す。デタッチ後に新規出力が出た場合だけ `Warn` を一度出す。
- `BackendEvent::DirectoryLoaded` / `PendingDirectoryLoad` / `ActivityState` を追加。Tasks→Files、位置ジャンプ、Terminal アタッチ、履歴復帰は表示を即時切り替え、`begin_directory_load` で `list_directory` を `tokio::spawn` し、`request_id` 照合で結果適用・古い結果破棄・失敗時は元の一覧/ディレクトリ維持を行う。Explorer タイトルは `[Refreshing...]` / `[Loading...]` を表示する。

## SSH リモートファイラーモード

- tmado はローカルで動作し、OpenSSH の `ssh` バイナリと SFTP サブシステム経由でリモートを操作する。リモートに tmado は不要。
- 起動: `tmado ssh://[user@]host[:port]/path` または `tmado --ssh [user@]host[:port] [--path PATH]`。`run_tui` は接続検証を行い、必要な認証中だけ alternate screen の入力画面を開いて復元する。
- ファイル操作 (`SshBackend`): `ssh -T ... -s <dest> sftp` 上の最小 SFTP v3 クライアント。`SftpPool` は `pool_size`（既定2）の永続セッションを持ち、冪等操作は transport error 時に1回再接続、write/delete は自動再試行しない。attrs から `FileMetadata` を生成し、symlink のみ `stat` を追加。`preview_policy=Remote`, `supports_local_watch=false`, `scope_id=ssh://user@host:port`。
- SSH 認証: SFTP の stdin/stdout は pipe、OpenSSH の制御端末は別 PTY。共有 `SshAuthBroker` が起動時・Go to Path・プール追加・再接続時の認証を直列化し、画面終了の確認後に次の接続を進める。PTY 出力は VT100 として表示し、入力はログや履歴に残さない。Esc / Ctrl+C / Ctrl+] / 閉じるボタンでキャンセルし、PageUp / PageDown でスクロールする。補助 SSH 名前解決・監視・非対話一括 Action は制御端末と askpass を切り離して実行する。
- SSHオプション: `--ssh-option KEY=VALUE`（`-o`）、`--ssh-arg ARG`（`-`始まりの1トークン）、`--ssh-config`/`--ssh-identity`/`--ssh-jump`（`-F`/`-i`/`-J`）。優先順位は CLI → `[storage.ssh].options` → 既定値（OpenSSHの先勝ちを利用）。`connect_timeout_ms` は秒単位に切り上げ、0 は1秒、2147483647000ms 超はエラー。全サブプロセスで同じ解決済み引数を使う。ControlMasterは必須・自動管理せず、ユーザー設定を尊重。
- パス: SSHモードでは相対/`~`/絶対をリモート基準で解決し `std::fs` を使わない。`Go to Path` は同一接続先のリモートパスのみ許可（別ホスト/別スキームはエラー）。ローカルモードから `ssh://` への切替は可。Go to Path は候補一覧・カーソル編集・ブラケットペースト・Local/現バックエンド（SSH等）の非同期補完・`ssh://` Host 補完・ファイルパス指定時の親ディレクトリ選択に対応する。Host 候補は `ssh://host`（リモート初期ディレクトリ）で、明示された `ssh://host/` はルートを表す（`docs/path-jump-design.md`）。
- Preview: `[preview.remote]` を使用。画像は `[storage.ssh].max_preview_download_bytes` 超過時にダウンロードせずエラー表示。画像キャッシュキーと重複ハッシュキャッシュは `scope_id` で分離。
- 編集/端末/アクション/BulkAction: SSHモードではローカル `sh` を直接使わず、`ssh -tt` または `ssh -T` で `cd -- '<remote_cwd>' && <cmd>` をリモート実行する。ローカルPTYのcwdにはリモートパスを設定しない。パス・引数は `shell_quote` でエスケープ。BulkActionはキャンセル時にローカル `ssh` 子プロセスを kill する。トップレベル `editor_command` は使わず `[storage.ssh].editor_command` またはリモート `$EDITOR` を使う。
- 監視: ローカル `notify` は `supports_local_watch` が true のバックエンドのみ。SSHでは任意で `SshWatcher` が現在ディレクトリのみ監視する（`watch_mode=off|auto|inotify|python|poll`, 既定 off）。固定スクリプトを `ssh -T ... -- sh -s` の stdin で実行し、イベントをデバウンスして既存 `BackendEvent::FileChanged` に流す。予期しない停止は世代を照合して一度だけ警告し、自動再接続しない。
- 検索: `SearchEngine` は `StorageBackend::max_search_file_bytes` を超えるファイルを読み飛ばす（SSH既定1MiB、0で無制限）。重複検索はスコープ付きキャッシュを使う。
- Guide Information の `Backend` に `SSH user@host:port` を表示。

## Action / Backend Operation

- Action は `operation` 指定の **Backend Operation** と、`command` 指定の **Shell Action** に分ける。Shell Action は Local/SSH のみ（`capabilities.shell=true`、`backends` で限定可能）。
- 既定 Action: Copy (`operation="copy"`, recursive=true) / Move / Delete / Chmod / Chown (chmod/chown は `elevation="optional"`) + Shell Action 例 `Archive (tar.gz)` / `Create symlink`。旧 `command` 設定は互換のため Shell Action として読み込む。
- `ActionConfig` は `operation` / `overwrite` / `recursive` / `backends` / `elevation` / `interactive` / `bulk` / `separator` を持つ。`[[actions]]` は従来どおり一覧を置換し、`[[extra_actions]]` は既定一覧へ追記する。
- ActionMenu は `backend.kind()` / `capabilities()` / `backends` / 選択件数から `action_disabled_reason` を算出し、無効 Action を理由付きで表示する。`elevation="optional"` は `capabilities.elevation=true` のバックエンドのみトグル表示。
- ActionForm は Backend Operation 用に `destination` / `new name` / `directory name` / `mode` / `owner+group` の固定フィールドを表示し、操作サマリーをプレビューする。入力はシェルへ渡さずバックエンド API / 引数へ渡す。宛先欄は URI（`ssh://` / `od://` / `rc://`）の補完に対応し、リモート補完は全体3秒 timeout・SSH 非対話。OneDrive 補完は期限ベース refresh と失敗抑止に対応。`tab://ID[表示名]` の補完は将来のタブ実装で追加する（`docs/tabs-design.md`）。
- Backend Operation は `TaskKind::FileOperation` として実行し、進捗・キャンセル・`TaskData::FileOperation { operation, completed, skipped, errors }` を返す。`skipped` は Move でスキップした移動元（元に残した項目）を示し、完了メッセージ・Task Details に表示する。完了後は selected のうち `completed` のみ選択/マーク/重複結果から整理し、`tick_tasks` で非同期 Refresh する。
- 宛先が URI（`ssh://` / `od://` / `rc://`）の通常選択 Copy/Move は `execute_backend_operation` が共通コーディネーターへ投入し、宛先 backend/path を Task 登録時に固定する。`tab://` 宛ては将来のタブ実装で同じ経路へ統合する。通常パス宛ては従来の backend `copy_entry` / `move_entry` と `overwrite` / `recursive` を維持し、elevated 時は従来の PTY sudo 経路を使う。URI 宛ての sudo は拒否し、`overwrite` 設定は自動上書きに使わず衝突画面（項目ごと / マーク / 一括の Overwrite / SaveAs / Skip）で解決する。SaveAs は UI と coordinator で同じ backend 別 basename 規則（NUL / `/` / `.` / `..` 禁止、OneDrive はさらに制御文字・`\ / : * ? " < > |`・末尾空白/ピリオド禁止と UTF-8 必須）を検証し、存在・重複衝突時は前回の決定とメッセージを復元して再入力させる。衝突待ちタスクは `[CONFLICT]`、Tasks の Enter/ダブルクリック、ステータスバー競合表示クリックでモーダルを開き直せる。`Ctrl+C` は待機タスクをキャンセル、`t` は編集中以外でモーダルを閉じる。
- `elevation="sudo"` または `optional` ON の Backend Operation は Local/SSH の `capabilities.elevation=true` の場合のみ、固定 POSIX コマンド（`cp -a [-n]` / `mv` / `mkdir -p` / `rm [-rf]` / `chmod [-R]` / `chown [-R]`）を `shell_quote` した引数で組み立て、既存の `sudo -- sh -c ...` PTY 経路で実行する。OneDrive/rclone は `elevation=false` で Sudo 無効、Optional は通常経路のみ。--ssh のリモート sudo も同じ PTY 経路を維持する。
- 初回起動時は `run_tui` が `config_path` 未指定のとき `ensure_user_config_sample()` を呼び、ユーザー設定が無ければコメント化サンプルを原子的に作成する（既存ファイル不変）。

## 並列タスク

- v0.1.4 は単一ワークスペース固定で、`WORKSPACE_TABS_ENABLED = false` によりタブバー・`Alt+n` / `Alt+w` / `Alt+Left` / `Alt+Right`・タブクリック・`tab://` の補完/解決/Action 宛先を無効化している。`WorkspaceTab` の状態構造やタスクの開始元情報は将来の複数タブ有効化に備えた内部スケルトンとしてのみ保持し、タスク結果を開くと現在の単一ワークスペース内で開始元の backend / 場所へ復元する。将来のタブ設計は `docs/tabs-design.md`。
- Terminal/Edit は `TerminalKey { backend_instance_id, path }` で識別し、異なるバックエンドの同一パス文字列を同時に保持できる。Tasks からの Terminal 復帰は開始元 backend を復元して `active_terminal` を設定し、復帰前の Tasks スナップショットを `terminal_origin` に保存する。非同期ディレクトリ更新完了時も Terminal フォーカス中の `active_terminal` は保持する。
- URI 宛て転送は `core::transfer` の bounded range 読み取りと排他作成 session を使用し、転送先は Local / SSH / rclone / OneDrive（SharePoint 含む）。SSH はタスク単位 `SshTransferSession` が read handle と writer 接続を所有し、`abort` は close/remove をそれぞれ最大1秒で試してから接続を kill。rclone は task 単位の持続 `cat` で読み、一時ファイルへの `rcat` + `moveto` で書き、abort は子プロセスを kill して一時ファイル削除を best-effort。OneDrive は upload session の `conflictBehavior=fail` / eTag `If-Match` / `deferCommit` 後に明示コミット（Business・SharePoint は POST、Personal は `@microsoft.graph.sourceUrl` 付き metadata PUT）し、中止時は upload URL を `DELETE`。rclone は原子的 no-clobber 保証なし、OneDrive は session 作成後の同時変更や最終応答喪失の原子性を Graph が保証しない。失敗・キャンセル時の未完了排他ファイルは session の `abort` で削除する（上書き部分ファイルと完了済み項目は残る）。詳細と制限は `docs/backend-transfer-design.md` を参照。
- `TaskManager` (`src/tui/tasks.rs`) が単調増加の `TaskId`、タスク記録、イベント受信、キューを管理する。
- タスク状態: `Queued` → `Running` → (`Cancelling` →) `Finished` / `Cancelled` / `Failed(String)`。
- ワーカーは `spawn_core_task` で起動し、`ProgressUpdate` を `TaskEvent` に変換して単一の unbounded channel へ送る。一括アクションは `TaskKind::BulkAction` として非同期コマンド実行し、進捗・結果を同じイベント系へ流す。
- 進捗イベントには必ず `TaskId` が付く。結果データは `TaskUpdate::Finished` でのみ運び、進捗と混在させない。
- 終了イベントは 1 タスクにつき 1 回のみ有効。終了済みタスクへの遅延イベントは無視する。
- キャンセルはタスク単位。`Queued` は即時キャンセル、スキャン系・一括アクションの `Running` は `Cancelling` にして `CancellationToken` を通知し、ワーカーが `Cancelled` を返す。ターミナル系はセッションを kill して即時キャンセルする。
- 並列上限超過は FIFO キューで待機し、完了・キャンセル時に `pump_tasks` が次を起動する。
- ターミナル/アクションは `poll_terminal_tasks` が子プロセス終了を監視し、終了コードに応じて `Finished` / `Failed` に遷移させる。`TerminalSession` は Drop 時・kill 時に子プロセスを終了する。
- 履歴は `history_limit` 超過時に古い完了タスクから削除する。実行中・待機中タスクは削除しない。
- TUI 操作:
  - ステータスバーに実行中/待機中数と最新進捗を表示する。
  - Search Results 画面: Files/Previewと同じ左右ペイン関係。一覧は `Up/Down`・`Shift+Up/Down`・`PageUp/PageDown`・`e` Edit・`Enter/Right` 位置ジャンプ・`Tab` でPreviewへ。Previewは共通描画（ローディング/画像/Edit Terminal）で、`n/p`・スライドショーはSearch Results内を移動する。
  - Tasks 画面 (`t`): 専用コンポーネントでTask一覧とDetailsを表示。`selected_task_id` で新規追加・履歴削除後も選択を維持し、Detailsは `TaskRecord` から直接描画して進捗・完了へ追従（スクロール維持）。一覧は `x` / `c`・`Ctrl+C` でキャンセル、`Enter/Right` で結果またはターミナルを開く、`Tab` でDetails、Detailsは `Up/Down/PageUp/PageDown/Home/End` スクロール、`Ctrl+C` キャンセル、`Esc` で一覧→Explorer。
  - StatusBarヒントは `(view_mode, focus)` ごとに切り替え、Tasks DetailsにはPreview専用キー（`e`等）を表示しない。Guideの初期セクションはTasksでは常にFiles、Search PreviewではPreview/Edit。
  - `refresh_current_view`: Tasksではタスク選択同期のみ（ディレクトリ非更新）、Searchでは選択Previewとディレクトリを更新して検索結果集合は維持。
  - `Ctrl-C`: Tasks 画面では選択タスク、それ以外では最新の実行中タスクをキャンセルする（ターミナルフォーカス中は子プロセスへ送信）。
  - `Esc` は画面遷移のみでタスクをキャンセルしない。
  - ターミナル/エディタフォーカス中: `Esc` は即座に子プロセスへ転送し、500ms以内の2回目でデタッチする。`Ctrl+]` はグローバル復旧キーとして端末/モーダル/プレビューからExplorerへ戻る。`Ctrl+A` も子プロセスへ転送する。子プロセスの mouse mode/encoding に従いTerminalペイン内のマウス入力を転送する。
  - Preview/Edit: タイトルは `Preview: <filename>` / `Edit: <filename>`。画像プロトコル名はGuideのInformationへ移動。画像表示中はダブルクリックと `e` によるEdit遷移を抑止する。
  - Guideは `Files` / `Preview/Edit` / `Duplicates` / `Information` の4セクション（Information は常に末尾）。`Tab`/矢印/数字/タブクリックで切替、Duplicates画面では `Duplicates` を既定表示、Informationで画像プロトコルを一時切替（`p`/`Shift-p`/`Backspace`/チップクリック）。
  - ソートキー `n/z/D` は同一列再指定で方向トグル（フロントエンドソートのみ）。再取得は `R` または `[input] refresh_alt_key`（既定`F5`）。`r` は従来通り最後の検索結果ジャンプ。
  - 一覧ホイールは1ノッチ1行（reverse_scroll対応、クランプ時はプレビュー再読込なし）。StatusBarの `[R/F5] Refresh` はクリックでも再取得可能。
  - Explorer右クリックメニューは File（Open/Edit/Preview/Mark）/ Tools（Refresh/Search/Duplicate/GoTo/Tasks）/ Actions（設定action）をセクション表示し、ショートカットを併記する。ディレクトリ選択時は Tools に `Duplicate Search in Folder` が追加され、`App::run_duplicate_search_at` で選択フォルダをルートに検索する。画像表示中のEditは無効。
  - 狭い画面でもポップアップは全画面化せず、`popup_bounds` 内へのクランプ、内部スクロール、ショートカット列省略、Guideタブ短縮、Quitボタン縦配置で適応する。

## TUI・プレビュー

- `ratatui` + `crossterm`。コンポーネントは `Component` trait を通じて描画・イベント処理を分離する。
- 端末監視は `notify` によりカレントディレクトリを監視し、300ms デバウンスで `FileChanged` イベントを送る。変更時は一覧をリフレッシュする。
- プレビュー読み込みはデバウンス付きバックグラウンドタスクで行い、選択変更時は `CancellationToken` で古いタスクをキャンセルする。結果適用時に現在の選択パスと一致するか確認する。
- 画像プレビュー:
  - `src/core/image_format.rs` が拡張子・デコーダ可否の共通判定を持つ。`image` crate の `from_extension` と `reading_enabled` を使うため、TUI・リモートプレビュー・FileInfo・テストで対応形式がずれない。`image` は default features ではなく AVIF エンコーダを除いたデコーダ feature を明示し、`ratatui-image` の `image-defaults` も外している。AVIF は組み込み対象外で README / 設定サンプルの外部プレビュー設定例（ImageMagick 等）で扱う。アニメーション再生・HEIC/HEIF・SVG も対象外。
  - `original_image` を保持し、ズーム・パン・スケールモード・背景を適用してクロップした画像をプロトコル別にエンコードする。
  - 描画キャッシュ (`PreviewRenderKey`) により、ズーム・パン・サイズ・画像が変わらない場合は再エンコードしない。
  - ポップアップ表示中は画像を隠し、復帰時は画像プロトコルを再送するとともに画面全体の通常セルを強制再描画する。画像プロトコルの Skip セルは維持し、端末全体の消去は行わない。
  - 対応プロトコルは Sixel / Kitty graphics / iTerm2 / Halfblocks（`ratatui-image` 経由）。Halfblocks は primitive 実装（`▀` + 前景/背景色）で、chafa 機能は無効。
  - プレビュータイトルに選択中プロトコルとズーム率を表示する。
  - 画像サイズはメモリ上限（総メモリの1%、1MB〜64MBにクランプ）で制限する。
- テキストプレビュー: syntect の `SyntaxSet` / `ThemeSet` を遅延ロードし、行ごとのスタイル付き `Line` を描画する。256KBを超えるテキストはハイライトを省略して応答性を維持する。
- ハイライト worker の異常終了時は debug ログを出し、元テキストを表示する。リリースビルドは `panic = "abort"` のため panic 後のフォールバックはできない。
- アーカイブプレビュー: `zip` は EOCD/Central Directory を `read_range` で読み、`tar` / 圧縮 TAR（gzip / zstd / xz / bzip2）は先頭部分から一覧を生成する。圧縮 TAR は worker で展開し、zstd window / xz デコーダーメモリを各 32 MiB に制限する。外部プレビューの優先順位は変更しない。
- 画像プレビューの操作: `+`/`-`（および `z`/`x`）でズーム、矢印でパン、`m` でスケールモード、`b` で背景、`n`/`p` で前後画像、`s` でスライドショー。
- `Picker` は `[preview] protocol` で固定可能。`auto` 時は端末クエリを使用する。tmux/screen では `Picker::halfblocks()` にフォールバックし、クエリタイムアウトによる初回キー入力消費を避ける。
- WezTerm は Kitty/Sixel を広告するが `ratatui-image` では iTerm2 プロトコルのみ安定動作する。起動時の環境変数判定は `TERM_PROGRAM` / `LC_TERMINAL` を優先し（`herdr` 等で継承された `WEZTERM_*` を誤判定しない）、両方空の場合のみ `WEZTERM_EXECUTABLE` / `WEZTERM_PANE` を見る。環境変数が SSH 越しに失われる場合に備え、**そのセッションで最初の画像を開いた時だけ** `maybe_challenge_protocol` が XTVERSION（`CSI > 0 q`）を1回問い合わせる。対象は Kitty/Sixel、または SSH セッションの Halfblocks（multiplexer 内と env で WezTerm 確定済みは除外）。クエリは `tokio::task::spawn_blocking` で画像取得・デコード・仮エンコードと並行実行し、結果を `BackendEvent::ProtocolChallengeDone` で受け取る。`PreviewRenderKey.generation` によりプロトコル切替後の古いエンコード結果を破棄し、デコード済み `PreviewImage` と縮小レベルキャッシュは再利用する。タイムアウトは起動時の `Picker::from_query_stdio()` 実測時間から `clamp(rtt*2+100ms, 150ms, 1000ms)` で算出し、`CSI > 0 q` + `CSI c` を送って XTVERSION+DA1 が揃い次第終了する。クエリ中は `InputControl::with_input_suspended` で crossterm 入力スレッドを一時停止し、`terminal_io_lock` で ratatui 描画との stdout 排他を取る。応答終了時は非ブロッキング drain を行い遅延応答がキー入力として消費されないようにする。WezTerm 応答時は `PreviewService::set_picker` とエンコードキャッシュを更新して iTerm2 に切り替え、成否にかかわらずセッション内で再試行しない。手動プロトコル選択/固定設定もチャレンジ済みとして扱う。
- マウス操作: 左クリックで選択・フォーカス切替・ダブルクリックでディレクトリ移動、右クリックでアクションメニュー、ホイールで移動/スクロール/パン。

## ファイル情報・タスク失敗・対話 Action

- `src/core/file_info.rs`: `FileInfo` / `FileKind` / サイズ・mode・時刻フォーマッタ・制御文字サニタイズ。`StorageBackend::get_file_info` はデフォルトで `get_metadata` から変換し、Local は Unix stat + `getpwuid_r`/`getgrgid_r` + `readlink`、SSH は SFTP attrs + `READLINK` + `getent` による best-effort 名前解決（キャッシュ付き）。
- `src/tui/components/file_info.rs`: `i` で開く排他ポップアップ (`InputLayer::FileInfo`)。非同期 `BackendEvent::FileInfoLoaded`、request_id 照合、`R` 再取得、スクロール、狭い画面クランプ。Explorer/Search/Duplicates/Preview の `i` と右クリック `Info` から開く。
- 失敗情報: `TaskFailure { summary, detail }`、`TaskUpdate::Failed(TaskFailure)`、`TaskRecord.failure`。`process_task_events`/`apply_task_event` で Error 通知（`Task #id (description) failed: summary`）を一元化。Terminal 終了時はセッション削除前に `TerminalSession::screen_tail` で出力末尾を取得し Task Details に表示、BulkAction は stdout/stderr を末尾 8KiB 捕捉する。
- Action 設定: `ElevationMode::{None,Sudo,Optional}` と `interactive: bool`。`elevation="optional"` は ActionForm の `Run with sudo` トグル（既定OFF、実行/キャンセル後リセット）。`sudo -- sh -c '<cmd>'` をローカル/SSHで実行し、パスワードは PTY 上の通常プロンプトで入力（tmadoは保存しない）。
- 対話 Task: Terminal/Action は `[TTY]` 表示・Task Details の Interaction 行・detached 時の一度だけの Warning 通知。`TerminalSession::screen_tail` とプロセスグループ kill を追加。`interactive=true`/sudo の複数コマンドは 1 つの PTY スクリプトとして順次実行。
- 終了復元: `TerminalGuard` が raw mode / マウス全モード / カーソル / 色 / alternate screen を復元し、panic hook（`panic="abort"` でも実行）と SIGTERM/SIGHUP/SIGINT/SIGQUIT の tokio signal で通常終了経路へ合流。`EventHandler::shutdown` で入力スレッド停止＋キュー破棄し、`tcflush(TCIFLUSH)` で type-ahead を除去。

## テスト・検証

- TDD を基本とし、テストは各モジュール内 `#[cfg(test)] mod tests` に置く。
- 実行: `cargo test`。`src/main.rs` の単体テストに加え、`tests/e2e.rs` が PTY 上の実バイナリ操作（起動・移動・preview・画像プロトコル・アーカイブ・検索・マウス・ホットリロード・XDG 隔離）を検証する。
- ターゲットカバレッジは 80% 以上（`cargo-tarpaulin`）。新機能追加時はテストを追加する。
- 外部 API（OneDrive）は `wiremock` でモックする。一時ファイルは `tempfile` を使う。
- 並列タスクは `TaskManager` の単体テストに加え、`App` の並列実行・上限キュー・キャンセル・ターミナル終了を検証する。
- 画像表示の検証用フィクスチャは `tests/fixtures/visual/` に置く（写真・イラスト・図・文字・生成色パターン）。ライセンスと出典は同ディレクトリの `README.md` に記載し、テストで1MiB未満・デコード可能・Halfblocks描画可能を確認する。

### ヘッドレス環境での視覚的検証

GUI や端末エミュレーターがない環境では、仮想ディスプレイ上で端末を動かしスクリーンショットを取得して検証できる。必要なツールの例: `Xvfb`, `xterm`, `kitty`, `WezTerm`, `imagemagick` (`import`, `convert`), `xdotool`, `tmux`。

- TUI スナップショット: `Xvfb :99 ...` → `xterm`/`kitty`/`wezterm` でビルド済みバイナリを起動 → `DISPLAY=:99 import -window root out.png` でキャプチャする。
- プロトコル別確認:
  - Sixel: `xterm -ti vt340`（DA 応答に `4` を含む）
  - Halfblocks: `xterm -ti vt100`
  - Kitty: `kitty`（ソフトウェア GL 環境では `LIBGL_ALWAYS_SOFTWARE=1`）
  - iTerm2: WezTerm（ソフトウェア GL 環境では `LIBGL_ALWAYS_SOFTWARE=1`、`libegl1` が必要）
- tmux 内では端末クエリが外側端末へ届かず Halfblocks にフォールバックするため、Sixel/Kitty/iTerm2 の確認は tmux を挟まず直接実行する。
- キー操作は tmux の `send-keys` が安定。スクリーンショットは `tmux capture-pane -p -e` でも取得可能（ANSI 色付き、画像プロトコル本体は不可）。

## OneDrive 認証

- CLI からデバイスフロー認証を実行できる: `tmado --onedrive-auth`。スコープは `Files.ReadWrite.All` / `Sites.ReadWrite.All` / `offline_access`。
- トークンは `$XDG_STATE_HOME/tmado/onedrive_token.json`（未設定時は macOS `~/Library/Application Support/tmado/onedrive_token.json`、その他 `~/.local/state/tmado/onedrive_token.json`）に `0600` で保存され、`od://` パスを開く際に読み込まれる。macOS では旧 `~/.local/state/tmado/onedrive_token.json` が存在し新パスに無い場合のみ読み込みフォールバックし、更新時は新パスへ保存する。
- 認証には `[storage.onedrive]` の `auth_method` / `client_id` / `tenant_id` と任意の `redirect_uri` を使用する。現在の `auth_method` は `device_flow` のみ。`client_id` は Azure AD アプリ登録で取得した値が必要で、空・`common`・サンプルのプレースホルダは認証前に明示エラーにする。`redirect_uri` は未設定・空文字を許容し、設定時のみ URL を検証して `BasicClient` に渡す（`device_flow` では未使用）。認証サーバーのエラーは `error` / `error_description` を含めて表示する。
- トークンは `$XDG_STATE_HOME/tmado/onedrive_token.json`（macOS の既定は `~/Library/Application Support/tmado/onedrive_token.json`）に保存され、起動のたびの再認証は不要。access token は期限切れ/5分前以内に refresh token で更新する（期限なし `expiry=None` は現状どおり更新しない）。
- token path ごとの共有 token store をプロセス内で使い、通常アクセス・パス補完・バックエンド切り替えでトークンと失敗状態を共有する。refresh は single-flight のバックグラウンドタスクで、補完が timeout しても継続する。成功時はメモリ更新と `save_token` の原子保存を行い、保存失敗時はメモリ上の新トークンで継続して警告を出す。
- 一時エラー（ネットワーク・5xx・429 等）は `[storage.onedrive].refresh_backoff_secs`（既定30）または `Retry-After` に従って抑止する。認証エラー（`invalid_grant` 等）はトークンファイル更新まで抑止し、access token が有効な間は既存 token を使い、期限切れ後の通常アクセスエラーとして表面化させる。補完は抑止中静かに候補なしとし、明示的な切り替えは一時エラー抑止中のみキャッシュしたエラーを表示する。
- トークンファイルの内容が外部で更新された場合は即時に再読み込みして抑止を解除する。refresh 実行中にファイルが更新された場合は古い refresh 結果で上書きしない。詳細は `docs/onedrive-token-refresh-design.md`。
- `--ssh` と `od://` / `rc://` を同時指定した起動時は従来どおり SSH のリモートパスとして扱い、TUI 起動後にステータスバーへ警告を表示する。
- `od://` は仮想ルート。`od://onedrive/...`（`/me/drive`）、`od://sites/<site-slug>/<library-slug>/...`（`/sites/{id}/drives` + `/drives/{id}/root...`）、`od://shared/...`（`/me/drive/sharedWithMe` と `remoteItem` の `/drives/{id}/items/{itemId}`）を扱う。旧 `od://<path>` は廃止。
- 仮想エントリの表示名は `slug[displayName]`。サイト・ライブラリの slug は表示名から生成し衝突時は `-2` を付与。`FileMetadata.display_name` を Explorer が使用する。
- Graph の `@odata.nextLink` ページングを実装。`scope_id_for_path` でキャッシュを drive 単位に分離。drive 間 copy は `parentReference: { driveId, id }`、drive 間 move は copy 完了後の元アイテム削除で実装。
- Explorer の `/` キーはキャッシュ済みエントリを対象にしたファイル名フィルタ（`InputMode::Filter`）。追加 API リクエストなしで絞り込み、`Esc` で解除。
- Explorer の `.` キーは実行時の隠しファイル表示（`App.show_hidden`、初期値は `Config.show_hidden`）を切り替える。`directory_entries` から再構築し、設定ファイルは書き戻さない。選択パスが残れば維持し、消えた場合は近傍を選択して必要時のみ `update_preview` する。表示中は Files タイトルに `[Hidden]` を付ける。
- Duplicates ビューは共通祖先パスを `Common:` 行にまとめ、相対パスを表示する。共通プレフィックスヘッダと選択中パス行は `duplicate_prefix_marquee` / `duplicate_path_marquee` でスクロール表示し、非選択行は末尾省略する。Paths 行はチェックボックス列クリックでマーク、ダブルクリックで位置ジャンプ、ホイールはフォーカスを奪わず対象ペインをスクロールする。
- Duplicates の Groups タイトルは表示件数（フィルタ時 `表示/全体`）・reclaimable 合計・ソート列/方向を表示する。`z`/`c`/`n` で reclaimable size / 件数 / ハッシュのソート（同一キーで方向トグル）、`/` で `InputMode::DuplicateFilter` のライブフィルタ（パス / 表示名 / ハッシュ、Enter 確定、Esc で元へ復元）、`C` で全マーク解除。`x` は全マークを確認つきで `TaskKind::DeleteFiles { targets: Vec<DeleteTarget>, verify_hash }` へ渡す。
- 重複結果は `DuplicateGroup { hash: ContentHash, size, entries: Vec<DuplicateEntry> }`、各エントリは `FileRef` (`location` / `scope_id` / `path`)・`modified`・`identity` を持つ。ハードリンクは同一 `(device, inode)` を折りたたみ、`reclaimable_bytes()` は一意ファイル数から算出する。検出は `walk_files` + `PathFilter` の後に並列 BLAKE3 ハッシュ（`[duplicates].hash_concurrency`）を行い、ハッシュ前後で size/modified が変わったファイルを除外する。
- マークは `duplicate_marks: HashMap<FileRef, DuplicateValidation>` で保持し、検出結果更新時は `reconcile_duplicate_marks` でスキャン時点と一致しないマークを警告つきで外す。削除ワーカーは `LocationRegistry` で `FileRef.location` の backend を解決し、`validate_delete_target` で size / modified / identity（および既定の `verify_hash=true` では BLAKE3 内容一致）を再検証してから削除する。Explorer 通常削除は `DeleteTarget { validation: None }`。削除失敗ファイルはマークと結果に残る。
- `SmartMark` は `TaskKind::SmartMark { groups: Vec<Vec<FileRef>>, criterion }`。`N/O` は最新/最古、`L/S` は最長/最短パスを残し、各グループで1件だけ残して他をマークする。Groups フォーカスは全グループ、Paths フォーカスは選択グループが対象。同着は短いパス→辞書順、`modified=None` 混在時はパス順にフォールバックする。成功時は `TaskData::SmartMark { marks: Vec<FileRef>, target_paths: Vec<FileRef> }` で対象スコープの既存マークを置き換え、失敗・キャンセル時は変更しない。完了時に `DuplicateSearch` は `Found N duplicate groups`、`SmartMark` は `Smart mark: Marked N file(s)` の成功通知を出す。`DeleteFiles` は `TaskData::Deleted { deleted: Vec<FileRef>, errors }` を返し `Deleted N file(s)` 通知を維持する。
- Search Results の選択中パスは `search_result_marquee` で `render_scrolling_text` を適用し、`App::marquee_animation_active` / `next_marquee_delay` の tick 対象にする。

## キャッシュ・状態データ

- 実行時生成物はキャッシュと状態データに分離する。詳細は `docs/cache-storage-design.md`。
- キャッシュ DB は `$XDG_CACHE_HOME/tmado/cache.db`（未設定時 `~/.cache/tmado/cache.db`）の単一 SQLite DB とし、将来のキャッシュも別 DB を増やさずテーブル追加する。`PRAGMA user_version` で管理し、不一致時は disposable 前提で再作成する。
- `file_metadata` は `path`（scope 付きキー）/ `size` / `modified` / `hash` / `hash_algorithm` / `last_used` を持つ（schema v2）。ヒット時は `last_used` を更新し、`modified IS ?` で NULL も一致させる。ハッシュ参照はアルゴリズムも一致させ、v1 などバージョン不一致時は disposable として再作成する。
- `[cache]` は `max_entries`（既定 100000、0で無制限）、`max_age_days`（既定 90、0で期限なし）。起動時に期限切れ→`(last_used, path)` 昇順の上限超過分を削除し、削除があれば `VACUUM`。実行中は書き込み1024回ごとに期限切れ・上限超過のみ削除する。
- DB を開けない場合は警告を出して no-op キャッシュで継続し、実行中の読み書き・整理エラーでも一度警告してセッション内はキャッシュを無効化する。重複検出はキャッシュミス扱いで継続する。
- 接続は `busy_timeout=2s`。旧 `~/.cache/tmado/metadata.db`、`./dd4x_cache.db`、旧 `~/.cache/tmado/onedrive_token.json` は移行・フォールバックしない。macOS の旧 `~/.local/state/tmado/onedrive_token.json` は新パスにトークンが無い場合のみ読み込みフォールバックし、保存は新パスへ行う。

## 将来実装の設計（未実装）

- 複数タブ、タブ間転送、`tab://` 仮想ストレージ参照: `docs/tabs-design.md`
- 重複検出拡張（結果モデル・フィルタ・並列ハッシュ・安全削除・UI）: `docs/duplicates-extension-design.md`
- 選択・プレビュー UI 共通化、衝突画面の手動プレビュー、重複ビューのプレビュー修正、クロスバックエンド重複検出: `docs/shared-selection-preview-design.md`
- ActionForm のソースヘッダ表示: `docs/action-form-source-header-design.md`
- パス値・Action プレースホルダーの仕様: `docs/action-placeholders-design.md`

## 既知の課題

- OneDrive 認証フローの TUI 内導線（現状は CLI `--onedrive-auth` のみ）。
- カバレッジ 80% 目標への引き上げ。
- 設定画面の TUI 内 UI（現状は設定ファイル編集のみ）。
- ホットリロードはカレントディレクトリの非再帰監視。
