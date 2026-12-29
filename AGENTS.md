# tmado 開発者ガイド

この文書は tmado の開発に参加する外部開発者向けの入口です。利用者向けの機能・設定・操作方法は [`README.md`](README.md)、より詳細な実装メモは [`GEMINI.md`](GEMINI.md)、設計背景は [`docs/`](docs/) を参照してください。

## 開発環境

### 必須

- Rust stable
- `cargo` / `rustfmt` / `clippy` を含む標準ツールチェーン
- Linux（主対象）、macOS、Android (Termux) のビルドを CI で検証します（Windows は未対応）

### ビルドと実行

```bash
cargo build
cargo test
cargo run -- --path .
cargo build --release
```

- SQLite は `rusqlite` の `bundled` 機能を使うため、通常はシステムの SQLite 開発ヘッダー不要です。
- リリースプロファイルはサイズ最適化（`opt-level = "z"`, `lto = true`, `strip = true`, `panic = "abort"`）です。
- `./build.sh install-user` / `./build.sh install-system` / `./build.sh build-only` でリリースビルドと配置ができます。

### テスト・検証用の任意ツール

- SSH バックエンドの実機確認: OpenSSH (`ssh`)、SFTP サブシステム
- rclone バックエンド: `rclone`
- ヘッドレス描画検証: `Xvfb`, `xterm`, `kitty`, `WezTerm`, `imagemagick`, `xdotool`, `tmux`
- PTY E2E テスト: `tests/e2e.rs` に統合済み（隔離 HOME/XDG 上で実バイナリを起動し、`cargo test` で実行）

## リポジトリ構成

```text
src/
  main.rs            CLI 引数解析、OneDrive 認証 CLI、TUI 起動
  core/
    mod.rs           StorageBackend trait、共通型、転送 session trait
    image_format.rs  画像プレビュー対応形式の共通定義・判定
    transfer.rs      URI/tab 宛て転送コーディネーター、衝突検証、排他書き込み
    local.rs         Local バックエンド、symlink 親の同一性検証付き転送書き込み
    ssh.rs           OpenSSH + SFTP v3 バックエンド、タスク単位転送 session、認証ブリッジ、監視ヘルパー
    ssh_pty.rs       SFTP pipe と分離した SSH 認証用制御端末
    onedrive.rs      Microsoft Graph バックエンド、OAuth2 デバイスフロー、範囲読み取り検証
    rclone.rs        rclone CLI バックエンド、子プロセス RAII / キャンセル終了
    file_ref.rs      バックエンド非依存の FileRef / ContentHash / LocationRegistry
    walk.rs          共通ファイル走査と PathFilter（隠し・サイズ・拡張子・glob）
    duplicate.rs     重複検出（サイズ + BLAKE3 + 並列ハッシュ + キャッシュ + 削除検証）
    search.rs        キーワード検索（共通 walker を使用）
    cache.rs         SQLite ハッシュキャッシュ、TTL/LRU 整理
    paths.rs         XDG キャッシュ・状態データパス解決
    config.rs        設定読み込み、既定値、初回サンプル生成
    action.rs        Shell Action のプレースホルダ展開
    archive.rs       zip / tar / gzip・zstd・xz・bzip2 圧縮 TAR 一覧（予算付き読み取り）
    file_info.rs     ファイル情報・フォーマッタ
    terminal.rs      PTY + vt100 ターミナルセッション
  tui/
    mod.rs           端末初期化・復元、TUI イベントループ
    app.rs           App 状態、ナビゲーション、タスク連携、ファイル操作
    tasks.rs         TaskManager、TaskKind / TaskStatus / イベント
    preview_service.rs 画像デコード/エンコード・構文ハイライトの worker
    events.rs        TUI / Backend イベント定義
    handler.rs       入力スレッド、ファイル監視
    ssh_watch.rs     SSH リモート監視ヘルパー
    marquee.rs       ステータスバー等の自動スクロール状態
    task_display.rs  タスク表示の短縮・コマンド要約
    notifications.rs 通知レベル・TTL
    components/      Explorer / Preview / StatusBar / Task / TransferConflicts などの UI 部品
docs/                設計ドキュメント
tests/fixtures/      画像プレビュー検証用フィクスチャ
tmado.toml.sample    全設定のコメント付きサンプル
```

## アーキテクチャ

- **単一バイナリ**: `tmado` 1つの実行ファイルで、CLI・TUI を提供します。
- **非同期ランタイム**: `tokio` をベースにし、バックエンド I/O や検索・重複探索・アクションをバックグラウンドで実行します。
- **TUI**: `ratatui` + `crossterm`。`Component` trait で描画と入力処理を分離し、`App` が画面状態とフォーカスを管理します。
- **バックエンド抽象化**: ストレージ固有処理は `src/core/` の `StorageBackend` 実装に閉じ込め、`BackendKind` / `BackendCapabilities` で機能差を表現します。TUI は `StorageBackend` と共通型のみを使います。
- **タスク管理**: 検索・重複探索・ファイル操作・アクション・ターミナルは `TaskManager` で状態管理し、進捗・キャンセル・履歴を統一します。転送の衝突待ちは共通の通知・Tasks・ステータスバーから開き直せます。
- **重複検出**: 共通の `FileRef` / `LocationRegistry` / `walk_files` / `PathFilter` を使い、サイズ + BLAKE3（並列・キャッシュ・ハードリンク折りたたみ）で検出します。重複ビューの削除は `DeleteTarget` のスキャン時メタデータと既定の再ハッシュを再検証してから実行します。設定は `[duplicates]`（既定: hidden 除外 / min_size 1 / max_size 0 / hash_concurrency 2 / verify_hash true）。
- **タブと転送**: `WorkspaceTab` はバックエンド Arc・場所・一覧・選択を保持し、タスクは開始元タブ ID と backend handle/location を保持します。v0.1.4 では `WORKSPACE_TABS_ENABLED = false` でタブ UI・`Alt` ショートカット・タブクリック・`tab://` を無効化し、タスク復帰は単一タブ内で復元します（タブ有効化は v0.2.0）。`ssh://` / `od://` / `rc://` など URI 宛ての Copy/Move が `core::transfer` コーディネーターを使い、通常パスは従来のバックエンド操作を使います。転送先は Local / SSH / rclone / OneDrive（SharePoint 含む）に対応し、OneDrive は upload session と `deferCommit`、rclone は一時ファイル + `moveto` を使います（原子的 no-clobber の完全保証はありません）。
- **プレビュー**: テキスト/画像/アーカイブの読み込みとデコード/エンコード/ハイライトはワーカーで行い、選択変更時は古いリクエストを破棄します。
- **ランタイムデータ**: キャッシュと認証状態を分離し、XDG ディレクトリ配下へ保存します（後述）。

### バックエンド対応状況

| バックエンド | パス形式 | 一覧・読取 | 書き込み | create_dir | rename | copy/move | 再帰削除 | chmod/chown | Shell/Action | sudo |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Local | 通常パス | ○ | ○ | ○ | ○ | ○ | ○ | ○（Unix） | ○ | optional |
| SSH | `ssh://user@host[:port]/path` / `--ssh` | ○ | ○ | ○ | ○ | ○ | ○ | ○ | ○ | optional |
| rclone | `rc://remote/path` | ○ | ○ | ○ | ○ | ○ | ○ | - | - | - |
| OneDrive / SharePoint | `od://onedrive/...`, `od://sites/<site>/<library>/...`, `od://shared/...` | ○ | ○ | ○ | ○ | ○ | ○ | - | - | - |

- capability は `BackendCapabilities` で表現し、未対応操作は明示エラーにします。
- rclone と OneDrive / SharePoint は capability が同一です（`shell` / `posix_metadata` / `chmod` / `chown` / `elevation` は false、`create_dir` / `rename` / `copy` / `move_items` / `recursive_delete` は true）。
- バックエンドごとの実装条件（再帰コピー・削除、上書き、仮想ルート制約、キャンセル、ハッシュ取得元など）とユーザー定義 Action 作成者向けの制約は [`docs/backend-action-abstraction-design.md`](docs/backend-action-abstraction-design.md) の「バックエンド別実装差分」を参照してください。
- SSH は OpenSSH バイナリと SFTP サブシステムを使い、リモートに tmado は不要です。
- SSH 認証は SFTP pipe と別の制御 PTY を使い、起動・Go to Path・プール追加・再接続時の対話を直列化します。認証情報を保存・ログ出力しません。

### 設計方針・不変条件

- ストレージ固有の処理を TUI に追加しない。新しい操作は `StorageBackend` / capability として設計する。
- UI スレッドを長時間ブロックしない。時間がかかり得る処理は非同期タスク/Activity とし、キャンセルと世代 ID を扱う。
- エラーは `anyhow::Result` で伝播し、ユーザーに影響するエラーはステータスバーやタスク失敗詳細へ反映する。
- ファイル走査では symlink ディレクトリを辿らず、ループを避ける。
- 設定は `serde(default = "...")` で部分指定可能にする。新しいキーには既定値を用意し、`tmado.toml.sample` と初回設定テンプレート (`src/core/config_template.toml`) を更新する。
- キャッシュは高速化のみの disposable データとして扱い、読み書き失敗で起動・処理を止めない。
- 旧バージョンとの設定・Action・データ互換性を維持する。公開前の名前・パス変更などは明示的に方針を決める。
- 終了時は raw mode / alternate screen / マウスモードを復元し、未読キー入力を破棄する。
- パスやコマンド引数はバックエンド/シェルへ渡す前に適切にクォートする。

## 設定とランタイムデータ

### 設定ファイル探索

優先順位（先勝ち）:

1. `--config PATH`
2. カレントディレクトリの `tmado.toml`
3. `$XDG_CONFIG_HOME/tmado/config.toml`（未設定時 `~/.config/tmado/config.toml`）
4. コード内の既定値

初回起動時はユーザー設定がなければコメント化サンプルを自動生成します。`TMADO_NO_CONFIG_SAMPLE=1` で無効化できます。テストでは実 HOME を汚さないよう一時ディレクトリを使ってください。

### 保存先

| データ | パス | 扱い |
|---|---|---|
| ハッシュキャッシュ DB | `$XDG_CACHE_HOME/tmado/cache.db`（未設定時 `~/.cache/tmado/cache.db`） | disposable。schema v2（hash_algorithm 付き）。削除可 |
| OneDrive トークン | `$XDG_STATE_HOME/tmado/onedrive_token.json`（未設定時: macOS `~/Library/Application Support/tmado/onedrive_token.json`、その他 `~/.local/state/tmado/onedrive_token.json`） | 状態データ。Unix は `0600` |

- 詳細は [`docs/cache-storage-design.md`](docs/cache-storage-design.md) を参照してください。
- 旧 `metadata.db` / `./dd4x_cache.db` / 旧 `~/.cache/tmado/onedrive_token.json` からの移行フォールバックはありません（公開前の方針）。macOS の旧 `~/.local/state/tmado/onedrive_token.json` は読み込み時のみフォールバックします。
- 新しい実行時ファイルを追加する場合は `src/core/paths.rs` にパス解決を追加し、キャッシュと状態データの性質を分けてください。

## 拡張ガイド

### 新しい StorageBackend の追加

1. `src/core/` に構造体を作り `StorageBackend` を実装する:
   - `list_directory`: ディレクトリ一覧と `FileMetadata` を返す
   - `get_metadata`: 1ファイル/ディレクトリのメタデータを返す
   - `calculate_hash`: コンテンツの一意ハッシュを返す
   - `read_file` / `read_range`: 全内容・部分読み込み
   - `write_file` / `delete_file`: 書き込み・削除。失敗ステータスは必ずエラーにする
   - `kind` / `capabilities`: 種別と対応操作を返す
   - `create_dir` / `rename_entry` / `delete_entry` / `copy_entry` / `move_entry` / `set_mode` / `set_owner`: 高レベル操作。`OperationContext` で進捗・キャンセルを通知し、未対応は明示エラーにする
   - `scope_id`: キャッシュ名前空間（リモートは接続先ごとに分離）
2. `src/core/config.rs` に必要な設定を追加し、既定値と `tmado.toml.sample` を更新する。
3. TUI のパススキーム解析・ナビゲーション（例: `od://`, `rc://`, `ssh://`）とバックエンド生成箇所を更新する。バックエンドは `Send + Sync` であること。
4. クラウドバックエンドでは並列タスクから共有される前提で、認証トークン更新などの共有状態を排他制御する。
5. `wiremock` などで外部 API をモックし、通常ケースとエラーケースのテストを追加する。
6. 実環境でのスモークテスト手順を `README.md` / 本ガイド / 設計ドキュメントに反映する。

### 新しい設定キーの追加

1. `src/core/config.rs` の適切な構造体に `#[serde(default = "...")]` 付きでフィールドを追加する。
2. 既定値関数と `Default` 実装を更新する。
3. `tmado.toml.sample` と `src/core/config_template.toml` にコメント付きで追記する。
4. `README.md` の設定表を更新する。
5. 既定値・部分指定・上書き・互換エイリアス（必要な場合）のテストを追加する。

### 新しい機能/設計変更

- 仕様が複雑な機能や挙動変更は、実装前に `docs/` に設計ドキュメントを追加する。
- 既存の設計ドキュメントと実装がズレたら、実装更新時にドキュメントも更新する。
- UI 変更は狭い画面・キーボード/マウス両方・リモートバックエンドでも破綻しないか検討する。
- ユーザーに見える変更は `README.md`、開発者向け変更は `AGENTS.md` / `GEMINI.md` に反映する。

## テスト・検証

- 基本は `cargo test`。テストは各モジュール内の `#[cfg(test)] mod tests` に置く。
- `tests/e2e.rs` は PTY 上で実バイナリを起動する E2E テスト。一時 HOME / XDG_CONFIG_HOME / XDG_CACHE_HOME / XDG_STATE_HOME を隔離し、キャッシュ DB や初回設定サンプルが実環境を汚さないことも検証する。
- 一時ファイル/DB は `tempfile` の一時ディレクトリを使い、実 HOME / XDG / CWD を汚さない。
- 外部 API（OneDrive）は `wiremock` でモックする。
- 画像プレビューは `tests/fixtures/visual/` のフィクスチャでデコード・サイズ上限・Halfblocks 描画を検証する。出典とライセンスは同ディレクトリの `README.md` に記載する。
- `src/tui/mod.rs` の `bench_preview_speed_comparison` は手動用の `#[ignore]` テストです。
- カバレッジ目標は 80% 以上（`cargo-tarpaulin`）。新機能追加時はテストを追加する。

### ヘッドレス環境での視覚的検証

GUI や端末エミュレーターがない環境では、仮想ディスプレイ上で端末を動かしスクリーンショットを取得して検証できます。必要なツール例: `Xvfb`, `xterm`, `kitty`, `WezTerm`, `imagemagick` (`import`, `convert`), `xdotool`, `tmux`。

- TUI スナップショット: `Xvfb :99 ...` → `xterm`/`kitty`/`wezterm` でビルド済みバイナリを起動 → `DISPLAY=:99 import -window root out.png` でキャプチャする
- プロトコル別確認:
  - Sixel: `xterm -ti vt340`（DA 応答に `4` を含む）
  - Halfblocks: `xterm -ti vt100`
  - Kitty: `kitty`（ソフトウェア GL 環境では `LIBGL_ALWAYS_SOFTWARE=1`）
  - iTerm2: WezTerm（ソフトウェア GL 環境では `LIBGL_ALWAYS_SOFTWARE=1`, `libegl1` が必要）
- tmux 内では端末クエリが外側端末へ届かず Halfblocks にフォールバックするため、Sixel/Kitty/iTerm2 の確認は tmux を挟まず直接実行する
- キー操作は tmux の `send-keys` が安定。スクリーンショットは `tmux capture-pane -p -e` でも取得可能（ANSI 色付き、画像プロトコル本体は不可）

## 開発ワークフロー

- 作業単位（機能・設計・修正）ごとにブランチを分け、コミット履歴から変更内容を追えるようにする。
- `main` / `master` へのマージはメンテナーが行う。作業ブランチから直接マージしない。
- 仕様変更は設計ドキュメント、実装、テスト、設定サンプル、README/AGENTS を同じ変更単位で揃える。
- リリース前に open な `workaround` Issue を確認し（`gh issue list --label workaround --state open`）、解除・再検討の条件に該当するものがないか確認する。
- `v*` タグを push すると `.github/workflows/release.yml` が先に `cargo test --release --locked`（`CARGO_BUILD_JOBS=1`）を実行し、成功後に Linux amd64 / arm64 のリリースアーカイブと `SHA256SUMS` を生成して GitHub Release に添付します。同じタグでは build 成功後に `cargo publish --locked` で crates.io へも自動 publish します（リポジトリ secret `CARGO_REGISTRY_TOKEN` が必要、公開済みバージョンはスキップ）。タグ名 `vX.Y.Z` と `Cargo.toml` の version が一致している必要があります。
- 既存機能・設定・Action の後方互換を維持する。互換性を壊す変更が必要な場合は、理由と移行方針をドキュメント化する。
- `.github/workflows/` の Action はフル SHA に固定し、更新は Dependabot（`.github/dependabot.yml`）または月次統合 workflow で行う。Action を追加する場合はリポジトリ設定の allowed actions にも追加する。
- `.github/workflows/monthly-dependencies.yml` は月次レビュー日に未マージの Dependabot minor/patch グループ PR と `dtolnay/rust-toolchain@stable` の SHA 更新を1つの PR にまとめる（手動実行は `workflow_dispatch`）。major 更新やその他の未グループ PR は自動統合せず、PR 本文または workflow summary に手動確認項目として残す。open な `workaround` Issue の一覧も PR 本文と workflow summary に出力する。実行には Contents と Pull requests の write 権限を持つ fine-grained PAT を `MONTHLY_DEPS_TOKEN` secret に設定する必要がある（`workaround` Issue の読み取りには GitHub Actions のトークンを使う）。マージコンフリクトも自動解決しない。
- コミット前に `cargo test` と `cargo build` を実行し、可能なら `cargo build --release` も確認する。
- ユーザー向けドキュメントと開発者向けドキュメントの責務を混在させない（ユーザー向けは `README.md`、開発者向けは本ファイルと `GEMINI.md`、設計詳細は `docs/`）。

## 設計ドキュメント一覧

| ドキュメント | 内容 |
|---|---|
| [`docs/backend-action-abstraction-design.md`](docs/backend-action-abstraction-design.md) | Backend Operation / Shell Action / capability / 任意 sudo の設計 |
| [`docs/cache-storage-design.md`](docs/cache-storage-design.md) | キャッシュ DB・状態データの保存先、TTL/LRU 整理、障害時フォールバック |
| [`docs/new-file-delegation-design.md`](docs/new-file-delegation-design.md) | 空ファイル作成を Terminal / ユーザー定義 Shell Action に委譲する方針と懸念 |
| [`docs/current-directory-shell-design.md`](docs/current-directory-shell-design.md) | カレントディレクトリ (.) の Edit を既定シェル Terminal 起動へ置き換える設計 |
| [`docs/edit-recovery-design.md`](docs/edit-recovery-design.md) | Edit/Terminal のエスケープ、デタッチ、復帰設計 |
| [`docs/file-info-popup-design.md`](docs/file-info-popup-design.md) | ファイル情報ポップアップと取得項目 |
| [`docs/image-preview-performance-design.md`](docs/image-preview-performance-design.md) | 画像デコード/エンコード worker、キャッシュ、先読み設計 |
| [`docs/loading-indicators-design.md`](docs/loading-indicators-design.md) | 非同期ディレクトリローダー、Activity、未実装の blocking 処理対策 |
| [`docs/onedrive-token-refresh-design.md`](docs/onedrive-token-refresh-design.md) | OneDrive access token 更新、補完・切り替え共有、失敗抑止、`--ssh` 起動警告 |
| [`docs/path-jump-design.md`](docs/path-jump-design.md) | Go to Path の入力・非同期補完・ファイルジャンプ設計 |
| [`docs/preview-plugin-design.md`](docs/preview-plugin-design.md) | 外部コマンドによるプレビュー拡張、承認、リモート入力、Loading 設計 |
| [`docs/popup-mouse-close-design.md`](docs/popup-mouse-close-design.md) | ポップアップのマウス閉じる操作と外側クリック方針 |
| [`docs/sharepoint-multiple-sites-design.md`](docs/sharepoint-multiple-sites-design.md) | SharePoint Online 複数サイト・ドキュメントライブラリの仮想ルートと Graph 対応設計 |
| [`docs/ssh-remote-filer-design.md`](docs/ssh-remote-filer-design.md) | SSH リモートファイラー、SFTP、監視、リモート実行 |
| [`docs/statusbar-task-navigation-design.md`](docs/statusbar-task-navigation-design.md) | ステータスバー、通知、マーキー、ビュー履歴 |
| [`docs/task-failure-interactive-design.md`](docs/task-failure-interactive-design.md) | タスク失敗詳細、対話 Action、終了復元 |
| [`docs/task-search-pane-ui-design.md`](docs/task-search-pane-ui-design.md) | Search Results / Tasks のペイン操作 |
| [`docs/ui-mouse-terminal-design.md`](docs/ui-mouse-terminal-design.md) | マウス操作、Preview/Edit、Guide、狭い画面対応 |
| [`docs/action-form-source-header-design.md`](docs/action-form-source-header-design.md) | ActionForm ソースヘッダ表示の将来設計（Backend Operation 限定） |
| [`docs/action-placeholders-design.md`](docs/action-placeholders-design.md) | パス値・Action プレースホルダー（`source` / `destination` URI・path）の設計 |
| [`docs/backend-transfer-design.md`](docs/backend-transfer-design.md) | ストレージバックエンド間転送、衝突解決、排他作成・上書き・中止時の制限 |
| [`docs/duplicates-view-design.md`](docs/duplicates-view-design.md) | 重複排除ビューの Guide・マウス・共通パス表示・SmartMark の判定/スコープ/通知 |
| [`docs/duplicates-extension-design.md`](docs/duplicates-extension-design.md) | 重複検出の結果モデル・フィルタ・並列ハッシュ・安全削除・UI 拡張・共通走査 |
| [`docs/hidden-files-toggle-design.md`](docs/hidden-files-toggle-design.md) | Explorer の隠しファイル表示トグル（実行時状態、キャッシュ再構築、UI 表示） |
| [`docs/shared-selection-preview-design.md`](docs/shared-selection-preview-design.md) | 衝突・重複画面の選択/プレビュー UI 共通化、手動プレビュー、クロスバックエンド重複の将来設計 |
| [`docs/tabs-design.md`](docs/tabs-design.md) | 複数タブ、タブ間転送、`tab://` 仮想ストレージ参照の将来設計（v0.1.4 では無効） |

## 既知の制約・未完了項目

リリース前に確認・解消を検討している項目:

- Terminal/Edit 開始時のプレースホルダ、起動時 SSH 接続メッセージは未実装
- v0.1.4 は単一ワークスペース固定で、タブ UI と `tab://` は無効（将来設計は `docs/tabs-design.md`）。URI（`ssh://` / `od://` / `rc://`）宛ての Copy/Move は共通コーディネーターを使用し、転送先は Local / SSH / rclone / OneDrive に対応。rclone は一時ファイル + `moveto` の best-effort で原子的 no-clobber 保証なし、OneDrive は upload session の `conflictBehavior=fail` / `If-Match` / `deferCommit` + 明示コミット / 中止時 `DELETE` を使うが、session 作成後の同時変更や最終応答喪失に対する完全な原子性は Graph が保証しない。URI 宛ての sudo は拒否し、Action の `overwrite` 設定は自動適用せず衝突画面で解決する。通常パス Action は従来のバックエンド操作と PTY sudo を維持し、SSH/SFTP v3 の上書きは親ディレクトリ置換を原子的に防げない
- 設定画面の TUI 内 UI、OneDrive 認証の TUI 内導線は未実装（設定ファイル / CLI 認証のみ）
- Windows は未対応。Linux は CI でテストとビルド、macOS は Intel runner でテストと Apple Silicon 向けクロスビルド、Android (Termux) は `aarch64-linux-android` のクロスビルドのみ検証します（#39, #40）
- `ratatui-image` は Android で利用できない `rustix::shm` を 12.x が参照するため 11.1 系に固定しています（#41）
- 一時的な回避策・プラットフォーム制約は GitHub Issue の `workaround` ラベルで管理します（`is:issue is:open label:workaround`）。コード・CI の該当箇所には `WORKAROUND(#NN)` コメントを置き、詳細は Issue を参照します
- 旧 `metadata.db` / 旧トークン配置からの移行は提供しない（公開前方針）
- 一部の設計ドキュメントに実装状況とズレた記述が残っている（リリース前に更新する）
