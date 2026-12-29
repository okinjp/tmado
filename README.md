# tmado File Manager

tmado は Rust で実装されたターミナル向けファイルマネージャーです。ローカルディスクに加え、SSH リモートサーバー、OneDrive、rclone リモートを同じ TUI で操作できます。画像・テキスト・アーカイブのプレビュー、重複ファイル検出、キーワード検索、バックグラウンドタスク、設定可能なアクションを備えています。

## 主な機能

- **ローカル / リモート対応**: ローカル、SSH（OpenSSH + SFTP）、OneDrive（Microsoft Graph）、rclone を操作できます。
- **SSH リモートファイラーモード**: リモートサーバーに tmado をインストールせず、SFTP とリモートシェルで閲覧・プレビュー・編集・検索・ファイル操作を行えます。
- **リッチプレビュー**:
  - 画像: Sixel / Kitty graphics / iTerm2 / Halfblocks フォールバック、ズーム・パン・スケールモード・背景切替・スライドショー
  - テキスト: シンタックスハイライト
  - アーカイブ: zip / tar / tar.gz / tar.zst / tar.xz / tar.bz2 の内容一覧
- **重複ファイル検出**: ファイルサイズによるグルーピングと BLAKE3 ハッシュによる検索。隠しファイル・サイズ・拡張子・glob フィルタ、ハードリンク折りたたみ、並列ハッシュ、SQLite キャッシュ、削除前のメタデータ / 任意ハッシュ検証に対応します。
- **キーワード検索**: 現在のディレクトリ以下のファイル内容を検索します。
- **並列タスク**: 検索・重複検出・ファイル操作・アクション・ターミナルをバックグラウンドで管理し、進捗表示・キャンセル・履歴に対応します。
- **バックエンド間転送**: Local / SSH / OneDrive / rclone 間で URI 宛ての Copy / Move と衝突解決を利用できます。
- **ファイル情報表示**: サイズ、パーミッション、owner/group、時刻、symlink target などを表示します。
- **設定可能なアクション**: バックエンド API を使う操作（Copy / Move / Delete / Chmod / Chown など）と、任意のシェルコマンドを実行する Shell Action を追加できます。
- **マウス操作**: クリック選択、フォーカス切替、ダブルクリックで開く、右クリックメニュー、ホイールスクロールに対応します。
- **OneDrive 認証**: CLI からデバイスフロー認証を実行できます。

## スクリーンショット

### テキスト・コードプレビュー

![main.rs のシンタックスハイライト付きプレビュー](docs/screenshots/text-preview.png)

### 画像プレビュー

![earth.jpg の画像プレビュー](docs/screenshots/image-preview.png)

組み込みの画像プレビューは `image` デコーダで読み取れる形式に対応します。`png` / `apng`、`jpg` / `jpeg` / `jfif`、`gif`、`webp`、`bmp`、`ico`、`tiff` / `tif`、`tga`、`qoi`、`pnm`（`pbm` / `pgm` / `ppm` / `pam`）、`hdr`、`exr`、`ff` が対象です。アニメーション再生には対応せず、静止画として表示します。AVIF、HEIC/HEIF、SVG は組み込みでは未対応です。AVIF は外部プレビュー設定で対応できます（後述の `[[previewers]]` 例を参照）。

### 重複ファイル検索

![重複ファイル検索画面](docs/screenshots/duplicates.png)

### タスク一覧・詳細

![タスク一覧と検索結果の詳細](docs/screenshots/task-history.png)

## 動作環境

- Linux（主対象）、macOS、Android (Termux)
- Rust stable（ソースビルド時）
- 端末: 通常の TUI 操作には VT100 互換端末。画像プレビューは端末の対応プロトコルに依存します
- 任意の外部ツール:
  - SSH モード: `ssh`（OpenSSH、SFTP サブシステム）
  - rclone: `rclone`
  - SSH リモート監視: `inotifywait` または `python3`（`watch_mode` を有効にした場合）
  - sudo 実行: `sudo`（`elevation` を有効にした Action 利用時）

SQLite は bundled 機能でビルドされるため、通常は SQLite 開発用ヘッダーは不要です。

## インストール

### Cargo でインストール

crates.io からソースを取得してビルドします。Linux の配布バイナリ対象外アーキテクチャでも、Rust と C コンパイラが利用できる環境なら `cargo install` で導入できます。

```bash
cargo install tmado
```

### GitHub Release のバイナリ

`v*` タグのリリース時に CI が Linux 向けのビルド済みバイナリを生成し、GitHub Release に添付します。

- `tmado-<version>-linux-amd64.tar.gz`（x86_64）
- `tmado-<version>-linux-arm64.tar.gz`（aarch64）
- アーカイブには `tmado` / `README.md` / `LICENSE` / `NOTICE` / `tmado.toml.sample` を同梱
- `SHA256SUMS` で検証できます

```bash
# 例: v0.1.9 の amd64 バイナリを取得する場合
VERSION=0.1.9
ARCH=amd64  # arm64 も選択可能

curl -LO "https://github.com/okinjp/tmado/releases/download/v${VERSION}/tmado-${VERSION}-linux-${ARCH}.tar.gz"
curl -LO "https://github.com/okinjp/tmado/releases/download/v${VERSION}/SHA256SUMS"
sha256sum --ignore-missing -c SHA256SUMS
tar -xzf "tmado-${VERSION}-linux-${ARCH}.tar.gz"
install -m 0755 "tmado-${VERSION}-linux-${ARCH}/tmado" ~/.local/bin/
```

### ソースからビルド・インストール

```bash
git clone https://github.com/okinjp/tmado.git
cd tmado
cargo build --release
```

生成されたバイナリは `target/release/tmado` です。

補助スクリプトを使ってビルドから配置までまとめて行うこともできます。

```bash
# ~/.local/bin へインストール
./build.sh install-user

# /usr/local/bin へインストール（sudo 使用）
./build.sh install-system

# ビルドのみ
./build.sh build-only
```

## 使い方

### 起動

```bash
tmado
tmado /path/to/dir
tmado --path /path/to/dir
tmado --yes /path/to/dir
```

`PATH` は `--path` を付けずに位置引数としても指定できます（`-p` / `--path` との併用はできません）。

主な起動オプション:

| オプション | 説明 |
|---|---|
| `[PATH]` | 開始パスを位置引数で指定（例: `tmado od://`） |
| `-p, --path <PATH>` | 開始パス（既定: `.`）。`ssh://...`、`od://...`、`rc://...` も指定可能 |
| `-y, --yes` | 終了確認をスキップする |
| `-c, --config <PATH>` | 使用する設定ファイルを明示指定する |
| `--onedrive-auth` | OneDrive のデバイスフロー認証を行いトークンを保存する |
| `--ssh <DEST>` | SSH リモートファイラーモードで接続する（`[user@]host[:port]`） |
| `--ssh-option <KEY=VALUE>` | OpenSSH の `-o` オプションを追加する（複数指定可） |
| `--ssh-arg <ARG>` | `ssh` に渡す追加の生引数（`-` 始まり、複数指定可） |
| `--ssh-config <PATH>` | OpenSSH の設定ファイルを指定する（`ssh -F`） |
| `--ssh-identity <PATH>` | SSH 秘密鍵ファイルを指定する（`ssh -i`） |
| `--ssh-jump <DEST>` | ProxyJump 先を指定する（`ssh -J`） |
| `--debug-log <PATH>` | デバッグビルドでのみ有効なログ出力先 |
| `-h, --help` / `-V, --version` | ヘルプ / バージョン表示 |

### バックエンドの指定

#### ローカル

通常はカレントディレクトリ、または `--path` / `g`（Go to Path）で移動したパスを操作します。

#### SSH リモートファイラー

OpenSSH の鍵、ssh-agent、`~/.ssh/config` を利用します。リモートサーバー側に tmado は不要ですが、SFTP サブシステムとシェルが必要です。パスワードは保存しません。

```bash
# URI 形式（--path または -p で指定）
tmado --path ssh://user@host/home/user
tmado --path ssh://user@host:2222/var/log

# --ssh 指定（パス省略時は [storage.ssh].default_path、既定はリモートホーム）
tmado --ssh user@host
tmado --ssh user@host --path /var/log
tmado --ssh host-alias          # ~/.ssh/config の Host エイリアス

# SSH オプションを追加
tmado --ssh server --ssh-option ProxyJump=bastion \
  --ssh-option IdentityFile=~/.ssh/id_ed25519 --path /srv
tmado --ssh server --ssh-arg -4
tmado --ssh server --ssh-jump bastion --ssh-identity ~/.ssh/id_ed25519
```

- オプションの優先順位は CLI → `[storage.ssh].options` → tmado 既定値。明示した `BatchMode=yes` は尊重します
- 認証画面は `Esc` / `[x]` でキャンセル、`PageUp` / `PageDown` でスクロールできます。ControlMaster は自動管理せず、`~/.ssh/config` の設定を利用します
- ファイル操作は永続 SFTP、編集・端末・対話 Action は `ssh -tt`、非対話一括 Action は `ssh -T` で実行します
- リモート監視は既定で無効です。`[storage.ssh] watch_mode` で有効化でき、追加認証は行いません。停止時は警告を表示し、`R` で手動更新します
- `--ssh` と `od://` / `rc://` を同時に指定すると SSH のリモートパスとして扱い、起動後のステータスバーに警告を表示します
- SSH モード中の `Go to Path` は同一接続先のリモートパスのみ指定できます。別ホスト・別バックエンドは新しい tmado を起動してください

#### OneDrive

OneDrive for Business、SharePoint Online の複数サイト、共有アイテムを `od://` で利用する前に、`[storage.onedrive]` を設定して認証します。

1. Microsoft Entra ID でアプリを登録し、アプリケーション（クライアント）ID を取得する
2. アプリの認証設定で「パブリック クライアント フローを許可する」を有効にする
3. 委任されたアクセス許可に `Files.ReadWrite.All` と `Sites.ReadWrite.All` を設定する
4. `tmado.toml`（または `~/.config/tmado/config.toml`）に設定する

```toml
[storage.onedrive]
auth_method = "device_flow"   # 現在は device_flow のみ対応
client_id = "your-azure-app-client-id"
tenant_id = "common"          # 組織専用ならテナント ID、個人中心なら consumers など
# redirect_uri = "http://localhost:8080"  # 任意。device_flow では未使用
refresh_backoff_secs = 30     # 一時エラー時の refresh 再試行抑止（秒）
```

```bash
tmado --onedrive-auth
```

`client_id` 未設定時はエラーになります。認証後のトークンは `$XDG_STATE_HOME/tmado/onedrive_token.json`（未設定時は Linux `~/.local/state/tmado/onedrive_token.json`、macOS `~/Library/Application Support/tmado/onedrive_token.json`）に `0600` で保存されます（macOS では旧パスのトークンも読み込みます）。

- 起動ごとの再認証は不要です。アクセストークンは自動更新されます
- 認証の期限切れ・失効時は `tmado --onedrive-auth` で再認証してください

仮想パス:

```text
od://                                        ルート一覧（OneDrive / Shared / SharePoint サイト）
od://onedrive/...                            OneDrive for Business
od://sites/<site-slug>/<library-slug>/...    SharePoint Online のサイトとドキュメントライブラリ
od://shared/...                              共有されたファイル・フォルダ（Shared with me）
```

- エントリは `slug[Display Name]` 形式で表示します
- 個人用 Microsoft アカウントなど SharePoint が利用できない場合は OneDrive と Shared のみ表示されます。サイト一覧には `Sites.ReadWrite.All` が必要です
- 旧 `od://<path>` の直接 OneDrive パスは廃止しました。`od://onedrive/...` を使用してください
- 異なるドライブへの copy は Graph の非同期コピー、move はコピー完了後に元を削除します

#### rclone

`rclone` コマンドを利用して `rc://<remote>/<path>` 形式のパスを操作します。事前に `rclone config` でリモートの設定を済ませてください。

```bash
tmado --path rc://myremote/documents
```

### クラウドバックエンド共通の制限

rclone / OneDrive / SharePoint では以下は利用できません。

- Shell Action（`Archive (tar.gz)` / `Create symlink` / ユーザー定義 Shell Action）
- sudo 実行（`elevation`）
- Chmod / Chown
- POSIX メタデータ（mode / owner / group など）の表示
- 空の新規ファイル作成の組み込み操作

Copy / Move / Rename / Mkdir / Delete は利用できます。バックエンド間の Copy / Move は URI 宛て Action で利用できます。

### バックエンド間転送

- Files で項目を選択またはマークし、Copy / Move Action の宛先に `ssh://` / `od://` / `rc://` URI を指定して転送します
- URI 宛てでは sudo と `overwrite = true` による自動上書きを使いません。通常パス宛ての Copy / Move は従来どおりネイティブ操作（上書き・sudo）を使います
- 転送先は Local / SSH / rclone / OneDrive（SharePoint ライブラリを含む）に対応します
- 衝突時は転送衝突画面で項目ごと・一括に 上書き / 別名保存 / スキップ を選択します。symlink や型違いは上書きできず、Move でスキップした項目は元に残ります
- 転送元の symlink は拒否し、Local / SSH の宛先 symlink は上書き・削除しません。失敗・中止時は完了済み項目や上書き中の部分ファイルが残る場合があります
- 衝突待ちは Tasks の `[CONFLICT]` から再開でき、Ctrl+C でキャンセルできます。Tasks から検索結果や Terminal を開くと開始時のバックエンドと場所を復元します

### キー操作

#### エクスプローラー画面

- **矢印キー**: ファイルリストの移動
- **Enter / 右矢印**: ディレクトリを開く / ファイルを開く（アーカイブはプレビューへ移動）
- **Backspace / 左矢印**: 親ディレクトリへ移動
- **Space**: ファイルを選択（マーク）
- **Tab**: フォーカスの切り替え（リスト ↔ プレビュー）
- **s**: ファイル内容の検索
- **/**: 現在の一覧をファイル名で絞り込み（キャッシュ済みエントリを対象。追加取得なし）。`Esc` で解除
- **d**: 現在のディレクトリで重複ファイル検索を開始（Actions メニューの `Duplicate Search in Folder` で選択中のディレクトリを対象にできます）
- **e**: 外部エディタで開く。`.`（カレントディレクトリ）を選択している場合は既定シェルを Terminal で開く（Local / SSH のみ）
- **i**: 選択項目のファイル情報を表示
- **a**: アクションメニューを表示（削除はメニューの Delete から確認付きで実行できます）
- **g**: 指定したパスへ移動（Go to Path。ファイルパスは親ディレクトリで選択＋プレビュー）
- **t**: タスク一覧を表示
- **r**: 最後の検索結果にジャンプ
- **n / z / D**: 名前順 / サイズ順 / 日付順でソート（再指定で昇順・降順切替）
- **.**: 隠しファイル（`.` で始まるファイル）の表示を切り替え（設定ファイルは書き換えず、表示中は Files タイトルに `[Hidden]` を表示）
- **h / ?**: ガイドの表示切替
- **Esc**: ステータス/エラーバナーをクリア
- **q**: 終了

#### パスジャンプ（Go to Path）

- `g` で開き、現在パスを初期値にします（Terminal / 編集画面 / モーダル中は不可）。ステータスバーの `Dir:` クリックでも開けます
- 相対パス・`~`・ファイルパス（親ディレクトリを開いて選択）に対応します
- 入力中は Local・現在のバックエンド・`ssh://` Host を非同期補完します（最大3秒）。`ssh://host` は初期ディレクトリ、`ssh://host/` はルートを開きます
- 操作: `Tab` 補完 / `Up`・`Down` 候補選択 / `Enter` 決定 / `Esc` キャンセル / `←`・`→`・`Home`・`End`・`Delete`・`BackSpace` 編集 / `Ctrl+A`・`Ctrl+E`・`Ctrl+U`・`Ctrl+W` / 貼り付け
- 入力欄が空のときは最近のパスを候補表示します。存在しないパスは入力欄を閉じずにエラー表示します
- SSH モードでは同一接続先のリモートパスのみ指定できます

#### プレビュー画面

- **矢印キー**: テキストスクロール / 画像パン
- **+ / = / z / x / -**: 画像のズームイン・ズームアウト
- **m**: 画像スケールモード切替（FitAll / FitWidth / FitHeight / ActualSize）
- **b**: 画像背景切替（Checkerboard / Gray / None）
- **n / p**: 前後の画像
- **s**: スライドショー開始・停止
- **a**: アクションメニュー表示（Explorer ビュー）
- **e**: 編集 / ターミナルを開く（`.` は既定シェル。Local / SSH のみ）
- **i**: ファイル情報を表示
- **h / ?**: ガイド表示
- **Tab / Esc**: エクスプローラーへ戻る
- **ダブルクリック**（`double_click_to_edit = true`）: テキスト/通常ファイルを Edit へ（画像は無効、`.` は既定シェル。Files からはフォーカス切替後に再有効）

#### エディタ / ターミナル画面

- **Esc**: 子プロセスへ送信
- **Esc を 500ms 以内に2回**: 子プロセスを残してデタッチ
- **Ctrl+]**: 1段階戻る / ターミナルからデタッチ
- **Ctrl+A** などの制御キー: 子プロセスへ送信
- 子プロセスがマウス入力を有効にしている場合、Terminal ペイン内のクリック / ホイール等を転送します

#### Guide / Help

- **h / ?**: ヘルプを表示（`Files` / `Preview/Edit` / `Duplicates` / `Information` の4セクション。Information は常に末尾）
- **Tab / Shift-Tab / 左 / 右 / 1・2・3・4 / タブクリック**: セクション切り替え
- Duplicates 画面では Help を開くと `Duplicates` セクションを表示
- **Up / Down / PageUp / PageDown / ホイール**: スクロール
- Information セクションで **p / Shift-p**: 画像プロトコルを一時切り替え、**Backspace / Reset**: 起動時の検出値へ戻す

#### 重複ファイル画面（Duplicates）

- **Up / Down**: 現在のフォーカス（Groups / Paths）の行移動
- **Tab**: フォーカス切替（Groups → Paths → Preview）
- **Space**: Paths フォーカス時、選択パスのマーク切替
- **/**: グループをパス / 表示名 / ハッシュでフィルタ（ライブ絞り込み、Enter で確定、Esc で戻す）
- **z / c / n**: グループを reclaimable size / 件数 / ハッシュでソート（同じキーで昇順・降順切替）
- **C**: 全マークを解除
- **A / I**: 選択グループの全マーク / マーク反転
- **N / O**: SmartMark（最新 / 最古を残す）
- **L / S**: SmartMark（最長 / 最短パスを残す）
- SmartMark は Groups フォーカスでは全グループ、Paths フォーカスでは選択グループが対象。グループごとに1件を残し、それ以外をマークする。対象グループの既存マークは置き換える
- **x**: 全グループのマーク済みファイルを削除（確認あり。削除前にスキャン時点の size / modified / identity を再検証し、`[duplicates].verify_hash = true` なら BLAKE3 を再計算して内容変更も拒否する）
- **Enter / 右矢印**: Paths フォーカス時、選択ファイルの位置へジャンプ
- **i**: 選択パスのファイル情報
- **t**: タスク履歴
- **R / F5**: ディレクトリとプレビューの更新
- **Esc**: Explorer へ戻る
- Groups タイトルに表示中の件数、reclaimable 合計、ソート状態を表示する
- Paths ペインは選択グループの共通祖先パスを `Common:` 行に表示し、各行は相対パスを表示する。長い共通プレフィックスと選択中パスは自動スクロール表示する
- 検出対象は `[duplicates]` の設定で絞り込めます（既定: 隠しファイル除外、0 バイト除外、並列ハッシュ 2）。ハードリンクは同一ファイルとして1件に折りたたみます
- マークしたファイルを別の重複検索や削除操作で更新した場合、一致しなくなったマークは自動的に外れます
- **マウス**: Groups / Paths クリック選択、チェックボックス列クリックでマーク、Paths 行ダブルクリックで位置ジャンプ、Preview クリックでフォーカス・ダブルクリックで Edit、ホイールでホバー中のペインをスクロール（フォーカスは奪わない）
- 重複検索完了時は `Found N duplicate groups`、SmartMark 完了時は `Smart mark: Marked N file(s)` を通知する

#### Search Results 画面

- **Up / Down / Shift+Up・Down / PageUp・PageDown**: 結果選択（Preview が追従）
- **Enter / 右矢印 / ダブルクリック**: 結果のファイル位置へジャンプ
- **e**: 選択結果を Edit で開く（画像表示中は不可）
- **Tab**: 一覧 ↔ Preview のフォーカス切替。Preview の **Esc** は一覧へ戻る
- **Esc（一覧）**: Explorer へ戻る
- 選択中の長いパスは一覧幅に合わせて自動スクロール表示する
- Preview は通常の Preview と同じ操作（スクロール、画像ズーム / パン、`n/p`、ダブルクリック Edit、`e` Edit）

#### タスク画面

- **Up / Down / Shift+Up・Down / PageUp・PageDown**: タスク選択（Details が追従）
- **x / c / Ctrl-C**: 選択中タスクをキャンセル
- **Enter / 右矢印 / ダブルクリック**: 結果へジャンプ / 実行中 Terminal を開く / `[CONFLICT]` 画面を開く
- **Tab**: 一覧 ↔ Details のフォーカス切替。Details は **Up/Down/PageUp/PageDown/Home/End** でスクロール、**Ctrl-C** でキャンセル
- **Esc**: Details → 一覧 → Explorer の順に戻る
- 対話タスクは `[TTY]` と表示され、Enter で Terminal に再アタッチできます。`sudo` 等のプロンプトは Terminal 上で入力します
- 失敗したタスクは StatusBar にエラー通知され、Task Details に終了コードと端末出力末尾が表示されます

#### マウス操作

- **左クリック**: ファイル選択、フォーカス切替、ダブルクリックでディレクトリを開く（Search Results / Tasks では開く / 位置へジャンプ、Duplicates Paths では位置へジャンプ）
- **右クリック**: ファイル上でコンテキストメニュー（Open / Edit / Preview / Info / Mark / Refresh / Search / Duplicates / Go to Path / Task History / 設定 Action）。`.` では Edit が Shell として表示されます
- **ポップアップ**: 外側クリックでは閉じません。Guide / FileInfo / InputBox / ActionMenu は右上の `[x]`、ActionForm は `[Cancel]`、QuitConfirm は `[No]` で閉じます（`Esc` も利用可能）
- **ホイール**: 一覧は1ノッチ1行、Preview/Details はスクロール / パン。ホバー中のペインをスクロールし、フォーカスは奪いません
- **ステータスバー**: `[h] Guide` / `[R/F5] Refresh` / `Dir: ...` / 競合表示のクリックで各画面を開きます
- 画像プレビュー中はポップアップ表示中の画像を隠し、閉じると画像と画面を再描画します

### アーカイブプレビュー

- zip / tar / tar.gz / tar.zst / tar.xz / tar.bz2（tgz / tzst / txz / tbz / tbz2 を含む）の内容一覧を表示します
- 大きなアーカイブは読み取り・エントリ数・出力サイズの上限内で表示し、超過時は `... (truncated)` と表示します
- ZIP64 とマルチディスク ZIP は未対応です

### ファイル情報ポップアップ

- Explorer / Search Results / Duplicates / Preview で `i`、または右クリックメニューの `Info` で表示します
- サイズ（bytes + IEC 単位）、パーミッション、owner/group（名前 + uid/gid）、リンク数、inode/blocks、modified/accessed/changed、symlink target、取得済みハッシュを表示します
- バックエンドにより取得できない項目は省略されます（例: OneDrive は POSIX 権限 / owner なし、SSH の owner/group 名は best-effort）
- `Up/Down` / `PageUp/PageDown` / `Home/End` / ホイールでスクロール、`R` で再取得、`Esc` / `q` / `i` で閉じます

### ディレクトリ遷移ローディング

- ディレクトリ移動・Go to Path・親へ移動・Refresh では、ロード中にモーダルの Loading ポップアップを表示します
- ロード中は背面の一覧操作を抑止し、`Esc` / `[Cancel]` / `Ctrl+]` でキャンセルできます。キャンセル時は元のディレクトリへ戻ります
- OneDrive / SharePoint などのバックエンド切替はバックグラウンドで接続し、接続と一覧取得が成功した場合のみ切り替えます
- ファイル変更監視やタスク完了後の自動 Refresh は背面で実行され、モーダルを表示しません

### ステータスバー・通知・自動スクロール

- ステータスバーは通知 / 読み込み中表示 / タスク進捗 / 選択情報と現在ディレクトリ（`Dir:`）を1行で表示します
- 狭い端末ではタスク詳細を `Tasks: N` に短縮します
- 収まらないディレクトリパスと Files の選択中ファイル名は自動スクロールします
- 通知は `Info`（4秒）/ `OK`（6秒）/ `Warn`（6秒）/ `Err`（永続）で表示します
- Edit/Terminal を `Esc Esc` または `Ctrl+]` でデタッチすると、バックグラウンド継続を Info 通知で表示します

## 設定

tmado は以下の優先順位で設定ファイルを参照します（先勝ち）。

1. `--config` で指定したファイル
2. カレントディレクトリの `tmado.toml`
3. ユーザーワイド設定: `$XDG_CONFIG_HOME/tmado/config.toml`（未設定時は `~/.config/tmado/config.toml`）
4. 既定値

`--config` で明示指定したファイルの読み込み・構文エラーは起動時にエラーとして表示されます。カレントディレクトリとユーザー設定の自動探索では、読み込み・構文エラーを警告ログに出して次の候補へフォールバックします。

初回起動時（`--config` 未指定、カレントディレクトリに `tmado.toml` なし、ユーザー設定なし）には、コメント化された設定サンプルが上記ユーザー設定パスへ自動生成されます。既存ファイルは上書きしません。`TMADO_NO_CONFIG_SAMPLE=1` で無効化できます。

全項目のコメント付きサンプルは [`tmado.toml.sample`](tmado.toml.sample) を参照してください。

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

[duplicates]
include_hidden = false
min_size = 1
max_size = 0
include_extensions = []
exclude_extensions = []
include_globs = []
exclude_globs = []
hash_concurrency = 2
verify_hash = false

[storage.local]
default_path = "/home/user/Documents"

[storage.onedrive]
auth_method = "device_flow"
client_id = "your-microsoft-client-id"
tenant_id = "common"
# redirect_uri = "http://localhost:8080"   # 任意（device_flow では未使用）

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
double_click_to_edit = true

[preview.remote]
delay_ms = 350
prefetch_neighbors = 0
max_pixels = 16777216
max_dimension = 2560
cache_bytes = 33554432
encode_cache_entries = 2

[preview.external]
# Trusted user config only: enable [[previewers]] in ./tmado.toml
allow_project_previewers = false
# none | local | all (local = Local backend only)
auto_load = "none"
max_input_bytes = 16777216
max_text_bytes = 262144
max_text_lines = 2000
max_image_bytes = 16777216
timeout_ms = 5000

# External previewer rules (trusted config; project-local tmado.toml also
# supports [[previewers]] when allow_project_previewers = true above).
[[previewers]]
name = "bat"
match = ["*.rs", "*.md"]
backends = ["local"]
output = "text"
text_format = "ansi"
auto_load = "inherit"
command = "bat --style=plain --color=always {input}"

[[previewers]]
name = "pdf"
match = ["*.pdf"]
output = "image"
command = "pdftoppm -png -singlefile -scale-to {height_px} {input} {out}"

# AVIF is not built in; delegate conversion to an installed tool.
# Remote {input}/{out} paths have no extension, so ImageMagick coder prefixes
# are used. Raise per-rule timeout_ms if conversion is slow.
[[previewers]]
name = "avif"
match = ["*.avif", "*.AVIF"]
output = "image"
timeout_ms = 15000
command = "magick avif:{input} png:{out}"

[input]
refresh_alt_key = "F5"

[tasks]
max_concurrent = 2
max_terminals = 4
history_limit = 100
deduplicate = true

[cache]
max_entries = 100000
max_age_days = 90

[ui]
marquee_enabled = true
marquee_start_delay_ms = 1500
marquee_step_interval_ms = 200
marquee_end_pause_ms = 1500
marquee_gap_columns = 4
marquee_max_cycles = 2
```

### 一般設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `theme_color` | `"Yellow"` | アクセント色（`Yellow` / `Blue` / `Green` / `Cyan`） |
| `confirm_quit` | `true` | 初期画面以外で終了前に確認する |
| `reverse_scroll` | `false` | マウスホイールのスクロール方向を反転する |
| `show_hidden` | `false` | 起動時の隠しファイル表示（実行中は `.` で切替可能、設定ファイルは書き換えない） |
| `show_dotdot` | `true` | `..` を表示する |
| `show_current` | `true` | `.` を表示する |
| `duplicate_preview` | `true` | 重複ビューでプレビューを表示する |
| `image_scale_mode` | `"FitAll"` | 画像の初期スケールモード（`FitAll` / `FitWidth` / `FitHeight` / `ActualSize`） |
| `image_background` | `"Checkerboard"` | 画像背景（`None` / `Gray` / `Checkerboard`） |
| `editor_command` | なし | 外部エディタコマンド。未指定時は `$EDITOR` または `vim` |

### 重複検索設定 (`[duplicates]`)

| キー | 既定値 | 説明 |
|---|---:|---|
| `duplicates.include_hidden` | `false` | `.` で始まる隠しファイル・ディレクトリを重複検索に含める |
| `duplicates.min_size` | `1` | 対象にする最小サイズ（バイト）。`0` で空ファイルも含める |
| `duplicates.max_size` | `0` | 対象にする最大サイズ（バイト）。`0` で上限なし |
| `duplicates.include_extensions` | `[]` | 対象拡張子の許可リスト（大文字小文字・先頭 `.` を無視） |
| `duplicates.exclude_extensions` | `[]` | 対象外にする拡張子 |
| `duplicates.include_globs` | `[]` | ルート相対パスに一致させる include glob（`*` / `**` / `?` / 文字クラス） |
| `duplicates.exclude_globs` | `[]` | 除外する exclude glob。各ディレクトリ名位置からの一致も対象 |
| `duplicates.hash_concurrency` | `2` | 並列ハッシュ worker 数（1 以上） |
| `duplicates.verify_hash` | `false` | 重複ビューからの削除前に BLAKE3 を再計算して内容を検証する |

`min_size > max_size`（`max_size > 0` のとき）や不正な glob は重複検索開始時にエラーになります。

### ストレージ設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `storage.local.default_path` | `"."` | Local の開始パス |
| `storage.onedrive.auth_method` | `"device_flow"` | OneDrive 認証方式。現在は `device_flow` のみ対応 |
| `storage.onedrive.client_id` | `""` | Azure AD アプリのクライアント ID。認証・利用時に設定必須 |
| `storage.onedrive.tenant_id` | `"common"` | Azure AD テナント ID |
| `storage.onedrive.redirect_uri` | なし | 任意。`device_flow` では未使用（将来のブラウザ認可フロー用） |
| `storage.onedrive.refresh_backoff_secs` | `30` | 一時的な OneDrive refresh 失敗後の再試行抑止秒数 |
| `storage.ssh.default_path` | `"."` | `--ssh` でパス省略時のリモート開始パス |
| `storage.ssh.connect_timeout_ms` | `10000` | SSH 接続タイムアウト（ミリ秒、秒単位に切り上げ、0 は1秒、上限 2147483647000） |
| `storage.ssh.keepalive_interval_sec` | `15` | keepalive 間隔（秒、0 で無効） |
| `storage.ssh.keepalive_count_max` | `3` | keepalive 失敗許容回数 |
| `storage.ssh.pool_size` | `2` | 永続 SFTP セッション数 |
| `storage.ssh.max_preview_download_bytes` | `33554432` | 画像プレビュー取得上限（バイト、0 で無制限） |
| `storage.ssh.search_max_file_bytes` | `1048576` | キーワード検索で読み飛ばす上限（バイト、0 で無制限） |
| `storage.ssh.options` | `[]` | `ssh -o KEY=VALUE` に追加するオプション |
| `storage.ssh.editor_command` | なし | SSH 編集コマンド。未指定時はリモート `$EDITOR` |
| `storage.ssh.shell_command` | なし | SSH 端末コマンド。未指定時はリモート `$SHELL` |
| `storage.ssh.watch_mode` | `"off"` | リモート監視方式（`off` / `auto` / `inotify` / `python` / `poll`） |
| `storage.ssh.watch_interval_ms` | `1000` | `poll` 監視の間隔（ミリ秒） |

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
| `preview.max_pixels` | Local `67108864` / Remote `16777216` | デコード許容画素数。超過時はエラー表示 |
| `preview.max_dimension` | Local `4096` / Remote `2560` | デコード後の最大辺（`0` で無効） |
| `preview.cache_bytes` | Local `67108864` / Remote `33554432` | デコード画像キャッシュの上限バイト数 |
| `preview.encode_cache_entries` | Local `4` / Remote `2` | エンコード結果キャッシュの件数 |
| `preview.encode_delay_ms` | `20` | ズーム/パン/リサイズ連続操作をまとめてからエンコードを開始する遅延（ミリ秒、`0` で無効） |
| `preview.double_click_to_edit` | `true` | Preview ペインのダブルクリックで Edit へ入るか（画像表示時は常に無効） |
| `preview.remote.*` | 上記 Remote 値 | リモートバックエンド（OneDrive / rclone / SSH）用の上書き |
| `preview.external.allow_project_previewers` | `false` | カレントの `tmado.toml` の `[[previewers]]` を有効化（信頼済みユーザー設定のみ有効） |
| `preview.external.auto_load` | `"none"` | 外部プレビューアの自動実行。`"none"` / `"local"`（Local のみ） / `"all"` |
| `preview.external.max_input_bytes` | `16777216` | 外部プレビューへの入力上限（バイト、0 で無制限） |
| `preview.external.max_text_bytes` | `262144` | 外部テキスト出力の上限（バイト） |
| `preview.external.max_text_lines` | `2000` | 外部テキスト出力の行数上限 |
| `preview.external.max_image_bytes` | `16777216` | 外部画像出力ファイルの上限（バイト） |
| `preview.external.timeout_ms` | `5000` | 外部プレビューコマンドのタイムアウト（ミリ秒） |
| `previewers` | なし | 外部プレビューア定義の配列。`name` / `match` / `backends` / `input` / `output` / `text_format` / `syntax` / `auto_load` / 各上限 / `command` |
| `preview_debounce_ms` | なし | 旧設定。指定時は `preview.delay_ms` のエイリアス（Local）として優先 |

画像読み込み中はパスとスピナーを表示し、デコード・エンコード・構文ハイライトはバックグラウンドで実行します。画像は `max_pixels` で上限を守り `max_dimension` へ縮小してキャッシュします。8MiB を超える画像は自動先読みしません。

#### 外部プレビュー（`[[previewers]]`）

拡張子などに一致するファイルを任意のローカルコマンドでプレビューできます。出力はプレーンテキスト（既存のシンタックスハイライト）、ANSI SGR テキスト、または画像ファイル（`{out}`）に限定されます。コマンドには `{input}` / `{out}` / `{width_px}` / `{height_px}` / `{name}` / `{ext}` / `{backend}` を自動シェルクォート付きで渡せます。

- 既定では Preview を `Tab` またはクリックで選択したときのみ実行します。`preview.external.auto_load` と各ルールの `auto_load`（`inherit` / `none` / `local` / `all`）で自動実行を制御できます
- リモート（SSH / OneDrive / rclone）は上限付きで一時ファイルへストリームし、失敗・タイムアウト・上限超過時は組み込みプレビューへフォールバックします
- プロジェクトローカルの `[[previewers]]` は `allow_project_previewers = true` のときのみ有効で、常に手動実行 + Yes/No 承認（既定 No、セッション中のみ記憶）です。上書き・隠蔽時は Notice を表示し、選択中は `[Project]` バッジを表示します

### タスク設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `tasks.max_concurrent` | `2` | 重複検索・キーワード検索・一括アクションの同時実行数上限 |
| `tasks.max_terminals` | `4` | ターミナル/エディタ/アクションの同時実行数上限 |
| `tasks.history_limit` | `100` | 完了タスク履歴の保持件数 |
| `tasks.deduplicate` | `true` | 同じ検索・重複探索の実行中タスクの重複起動を抑止 |
| `input.refresh_alt_key` | `"F5"` | `R` に加える代替リフレッシュキー。`"none"` で無効 |

### キャッシュと状態データ

- ハッシュキャッシュは `$XDG_CACHE_HOME/tmado/cache.db`（未設定時は `~/.cache/tmado/cache.db`）に保存します。削除しても次回起動時に自動再生成されます。スキーマはアルゴリズム列付きの v2 で、旧 DB は disposable として再作成されます
- OneDrive トークンは `$XDG_STATE_HOME/tmado/onedrive_token.json`（未設定時は Linux `~/.local/state/tmado/onedrive_token.json`、macOS `~/Library/Application Support/tmado/onedrive_token.json`）に `0600` で保存します

| キー | 既定値 | 説明 |
|---|---:|---|
| `cache.max_entries` | `100000` | キャッシュするハッシュ件数の上限。`0` で無制限 |
| `cache.max_age_days` | `90` | 未使用のキャッシュを削除するまでの日数。`0` で期限なし |

### UI 設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `ui.marquee_enabled` | `true` | 収まらないディレクトリパス・選択中ファイル名の自動スクロール |
| `ui.marquee_start_delay_ms` | `1500` | 自動スクロール開始までの待機（ミリ秒） |
| `ui.marquee_step_interval_ms` | `200` | 1列スクロールする間隔（ミリ秒） |
| `ui.marquee_end_pause_ms` | `1500` | 末尾で停止する時間（ミリ秒） |
| `ui.marquee_gap_columns` | `4` | 周回時の空白列数 |
| `ui.marquee_max_cycles` | `2` | 最大周回数（`0` で無制限） |

### Action 設定

既定 Action は、バックエンド API を使う **Backend Operation** と、Local/SSH 向けの **Shell Action** に分かれています。

- Backend Operation（全バックエンド、capability に応じて有効化）: `Copy` / `Move` / `Delete` / `Chmod` / `Chown`。`operation` で指定します
  - `Copy` / `Move` / `Rename` / `Mkdir` / `Delete` は rclone / OneDrive / SharePoint でも利用できます
  - `Chmod` / `Chown` は Local / SSH のみです
- Shell Action（Local / SSH のみ）: `command` テンプレートで任意コマンドを実行します。既定例は `Archive (tar.gz)` と `Create symlink`。OneDrive/rclone では無効理由付きで ActionMenu に表示されます

```toml
# 既定 Action を残したまま追加する
[[extra_actions]]
name = "Convert to WebP"
command = "magick {0} {0}.webp"
confirm = false
bulk = false
backends = ["local", "ssh"]

# 共通操作を同じ定義から通常実行 / sudo 実行できる
[[extra_actions]]
name = "Copy overwrite"
operation = "copy"
overwrite = true
backends = ["local", "ssh", "rclone", "onedrive"]
```

- `operation = "copy" | "move" | "rename" | "mkdir" | "delete" | "chmod" | "chown"` はバックエンド API を使い、進捗・キャンセル・失敗詳細を管理します。`backends` で対象を限定でき、未対応バックエンドでは無効になります。クラウドの制約は「クラウドバックエンド共通の制限」を参照してください
- `elevation = "none" | "sudo" | "optional"` は Shell Action と Backend Operation で共通です。`optional` は ActionForm に `Run with sudo` トグル（既定 OFF）を表示し、ON 時は固定 POSIX コマンドを PTY 上の `sudo` で実行します。パスワードは保存しません。URI（`ssh://` / `od://` / `rc://`）宛て転送には sudo を適用できません
- `[[actions]]` は Action 一覧を置き換えます。既定 Action を残して追加する場合は `[[extra_actions]]` を使ってください
- Shell Action の `command` では `{0}` / `{}`（選択パス）や `{1:ラベル}` などのプレースホルダを利用できます。値は自動的に POSIX シェルクォートされるため、テンプレート側で `"{0}"` や `'{0}'` のように引用符で囲まないでください（引用符内・コマンド置換内は検証エラー）
- `{source.uri}` / `{source.path}` も使用できます。`.path` は実行元と同じバックエンドインスタンスでのみ有効で、`.uri` を指定しても別バックエンドへ自動アクセスできるわけではありません
- `bulk = true` は複数パスを1コマンドへ渡すモードで、`{0}` / `{}` は単独の引数としてのみ使用できます。1ファイルごとに実行する場合は `bulk = false` にします
- `interactive = true` の複数コマンドは1つの PTY で順次実行し、途中失敗で停止します

```toml
[[actions]]
name = "Deploy"
command = "systemctl restart myapp"
confirm = true
bulk = false
elevation = "optional"   # none (既定) | sudo | optional
interactive = true       # 複数コマンドでも PTY で対話実行
```

### 端末終了時の復元

通常終了時は端末状態を復元します。SIGKILL など捕捉できない終了時のみ、端末で `reset` が必要です。

## トラブルシューティング

- **画像が表示されない / 文字ブロックになる**: 端末の対応プロトコルを確認し、必要なら `[preview] protocol` を指定してください。tmux / screen 内では Halfblocks になります
- **SSH 接続できない**: `ssh <host>` で接続・認証を確認し、SSH 設定を見直してください
- **OneDrive 認証に失敗する**: `client_id` とアプリの「パブリック クライアント フロー」設定を確認してください
- **SharePoint サイトが表示されない**: `Sites.ReadWrite.All` を追加して `tmado --onedrive-auth` を再実行してください。個人用アカウントでは表示されません
- **OneDrive の再認証が必要**: トークンファイル（`$XDG_STATE_HOME/tmado/onedrive_token.json`、未設定時は Linux `~/.local/state/tmado/onedrive_token.json`、macOS `~/Library/Application Support/tmado/onedrive_token.json`）を削除して `tmado --onedrive-auth` を再実行してください
- **新規ファイルを作成したい**: クラウドでは空ファイル作成の組み込み操作はありません。Copy / Move は Action の宛先に URI を指定し、空ファイルは Web UI や rclone 等を使用してください。Local / SSH では `.` の編集からシェルで `touch` するか、`[[extra_actions]]` に `command = "touch -- {1:file name}"` を追加してください
- **キャッシュ / 設定を初期化したい**: キャッシュ `$XDG_CACHE_HOME/tmado/cache.db`（未設定時 `~/.cache/tmado/cache.db`）を削除するか、ユーザー設定ファイルを削除 / `--config` で別ファイルを指定してください

## 開発に参加する

開発環境、アーキテクチャ、テスト方法、設計ドキュメントへの案内は [`AGENTS.md`](AGENTS.md) を参照してください。

## ライセンス

tmado は [Apache License 2.0](LICENSE) の下で配布されています。詳細は [`LICENSE`](LICENSE) および [`NOTICE`](NOTICE) を参照してください。

Copyright 2026 okinjp
