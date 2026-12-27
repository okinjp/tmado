# tmado File Manager

tmado は Rust で実装されたターミナル向けファイルマネージャーです。ローカルディスクに加え、SSH リモートサーバー、OneDrive、rclone リモートを同じ TUI で操作できます。画像・テキスト・アーカイブのプレビュー、重複ファイル検出、キーワード検索、バックグラウンドタスク、設定可能なアクションを備えています。

## 主な機能

- **ローカル / リモート対応**: ローカル、SSH（OpenSSH + SFTP）、OneDrive（Microsoft Graph）、rclone を操作できます。
- **SSH リモートファイラーモード**: リモートサーバーに tmado をインストールせず、SFTP とリモートシェルで閲覧・プレビュー・編集・検索・ファイル操作を行えます。
- **リッチプレビュー**:
  - 画像: Sixel / Kitty graphics / iTerm2 / Halfblocks フォールバック、ズーム・パン・スケールモード・背景切替・スライドショー
  - テキスト: シンタックスハイライト
  - アーカイブ: zip / tar / tar.gz / tar.zst / tar.xz / tar.bz2 の内容一覧
- **重複ファイル検出**: ファイルサイズによるグルーピングと BLAKE3 ハッシュによる検索。SQLite キャッシュで再検索を高速化します。
- **キーワード検索**: 現在のディレクトリ以下のファイル内容を検索します。
- **並列タスク**: 検索・重複検出・ファイル操作・アクション・ターミナルをバックグラウンドで管理し、進捗表示・キャンセル・履歴に対応します。
- **ワークスペース / バックエンド間転送**: Local / SSH / OneDrive / rclone 間で URI 宛ての Copy / Move と衝突解決を利用できます（v0.1.4 では単一ワークスペース固定）。
- **ファイル情報表示**: サイズ、パーミッション、owner/group、時刻、symlink target などを表示します。
- **設定可能なアクション**: バックエンド API を使う操作（Copy / Move / Delete / Chmod / Chown など）と、任意のシェルコマンドを実行する Shell Action を追加できます。
- **マウス操作**: クリック選択、フォーカス切替、ダブルクリックで開く、右クリックメニュー、ホイールスクロールに対応します。
- **OneDrive 認証**: CLI からデバイスフロー認証を実行できます。

## ワークスペースとバックエンド間転送

- v0.1.4 ではワークスペースは単一固定です。タブバー、`Alt+n` / `Alt+w` / `Alt+Left` / `Alt+Right`、タブクリック、`tab://` の補完・解決は無効です。複数タブは v0.2.0 で有効化予定です。
- Files で項目を選択またはマークし、既存の Copy / Move Action の宛先欄に `ssh://` / `od://` / `rc://` URI を指定すると共通コーディネーターの安全な転送経路になります。既存ディレクトリか、単一項目の場合は存在しない新しい名前を宛先に指定でき、sudo は拒否されます。URI 宛てでは Action の `overwrite = true` による自動上書きは行いません。通常パス宛ての Copy / Move は従来どおりバックエンドのネイティブ操作（上書き・sudo を含む）を使います。
- 転送先は Local / SSH / rclone / OneDrive（SharePoint のライブラリを含む）に対応します。rclone は宛先ディレクトリ内に一時ファイル `.tmado-part-<pid>-<seq>.tmp` を `rclone rcat` で書き、完了時に `rclone moveto` で最終名へ移動します。中止時は子プロセスを終了し一時ファイルの削除を best-effort で試みます。rclone には原子的な no-clobber 保証がなく、競合時に既存ファイルを置換する可能性があるため、同時変更のない宛先で使用してください。
- OneDrive / SharePoint への新規ファイルは upload session の `conflictBehavior=fail`、上書きは既存アイテムの eTag を使った `If-Match` で開始します。転送は `deferCommit` で保留し、全チャンクと転送元の最終確認が成功した後に明示的にコミットします（Business / SharePoint は upload URL への零長 POST、OneDrive Personal は `@microsoft.graph.sourceUrl` 付き metadata PUT）。中止時は upload session を `DELETE` で破棄します（best-effort）。空ファイルは完了時に `conflictBehavior=fail` で作成し、既存空ファイルの上書きは `If-Match` 付き PUT を使います。Graph の仕様上、session 作成後の同時変更や最終コミット応答の喪失に対する完全な原子性・no-clobber は保証されません。
- 宛先欄と Go to Path のリモート補完は `ssh://` / `od://` / `rc://` に対応し、最大3秒でタイムアウトします。補完時の SSH 認証は非対話です。OneDrive の access token は期限切れ/5分前以内なら補完時にも refresh token で更新し、失敗時は抑止して再試行を抑えます（詳細は OneDrive の節）。
- 衝突する既存項目は転送衝突画面で項目ごと（またはマーク / 一括）に 上書き / 別名保存 / スキップ を選びます。上書きは安全に識別・検証できる通常ファイル同士に限り、既存 symlink や型の異なる置換は上書きできません。別名は宛先バックエンドのファイル名規則で検証され、存在や別項目との衝突が判明した場合は選択を保持したまま再入力へ戻ります。移動でスキップした項目は元に残り、Tasks の完了表示と Task Details に skipped として表示されます。
- 衝突待ちのタスクは Tasks に `[CONFLICT]` と表示され、Tasks の Enter / ダブルクリック、ステータスバーの通知・競合表示クリックから衝突画面を開き直せます。Ctrl+C で待機中のタスクをキャンセルでき、モーダルを閉じて開き直しても決定中の選択は保持されます。
- 転送元のシンボリックリンクは拒否し、Local / SSH の宛先 symlink も上書き・削除しません。OneDrive / rclone の宛先上書き・中止時は上記の制限に従います。失敗・キャンセル時は、排他作成中の不完全なファイルを削除できた場合は削除し、それ以前に完了した項目やディレクトリは残ります。上書き中の不完全ファイルは残ります。移動元は全コピー完了後に削除しますが、削除中の失敗やキャンセルでは一部が残ることがあります。転送中の同時変更は避けてください（特に SSH の SFTP v3 は親ディレクトリや最終要素の置換を原子的に防げません）。
- Tasks から検索結果や Terminal を開くと、元のバックエンドと場所を現在のワークスペースに復元します。Terminal/Edit は backend instance とパスの組で管理するため、異なるバックエンドで同じパス文字列を同時に開けます。

## スクリーンショット

### テキスト・コードプレビュー

![main.rs のシンタックスハイライト付きプレビュー](docs/screenshots/text-preview.png)

### 画像プレビュー

![earth.jpg の画像プレビュー](docs/screenshots/image-preview.png)

### 重複ファイル検索

![重複ファイル検索画面](docs/screenshots/duplicates.png)

### タスク一覧・詳細

![タスク一覧と検索結果の詳細](docs/screenshots/task-history.png)

## 動作環境

- Linux（主対象）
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
# 例: v0.1.4 の amd64 バイナリを取得する場合
VERSION=0.1.4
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

OpenSSH の鍵、ssh-agent、`~/.ssh/config` を利用します。リモートサーバー側に tmado は不要ですが、SFTP サブシステムとシェルが必要です。ホスト鍵の確認やパスワード・keyboard-interactive 認証などの対話が必要な場合は、接続時に入力できます。パスワードは保存しません。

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

- `--ssh-option KEY=VALUE`（複数可）: `ssh -o KEY=VALUE`
- `--ssh-arg ARG`（複数可）: `ssh` の追加 argv（`-` 始まりのみ。attached 形式推奨）
- `--ssh-config PATH` / `--ssh-identity PATH` / `--ssh-jump DEST`: `-F` / `-i` / `-J`
- オプションの優先順位は CLI → `[storage.ssh].options` → tmado 既定値（タイムアウト、keepalive）。明示した `BatchMode=yes` は尊重します
- 認証画面は `Esc` または `[x]` でキャンセルでき、`PageUp` / `PageDown` で表示をスクロールできます。接続プールの追加接続や再接続時にも認証を求めることがあります
- ControlMaster は必須ではなく、自動管理しません。`~/.ssh/config` や `--ssh-option` で設定したものはそのまま利用します
- ファイル操作は永続 SFTP、編集・端末・対話 Action は `ssh -tt`、非対話一括 Action は `ssh -T` でリモート実行されます
- リモート監視と非対話の一括 Action は認証画面を開きません。追加認証が必要な場合は ssh-agent やユーザー設定の ControlMaster を利用するか、Action を対話モードにしてください
- リモート監視は既定で無効です。必要なら `[storage.ssh] watch_mode = "auto"` などで現在ディレクトリを監視できます（`inotify` / `python` / `poll`、既定 `off`）
- 監視が予期せず停止した場合は警告します。自動再接続はせず、`R` で手動更新できます。ディレクトリ移動時には新しい監視を開始します
- `--ssh` と `od://` / `rc://` を同時に指定した場合、`--ssh` を優先して SSH のリモートパスとして扱い、起動後のステータスバーに警告を表示します
- SSH モード中の `Go to Path` は同じ接続先のリモートパスのみ指定できます。別ホスト・別バックエンドへは新しい tmado を起動してください

#### OneDrive

OneDrive for Business、SharePoint Online の複数サイト、共有アイテムを `od://` で利用する前に、設定ファイルの `[storage.onedrive]` に Azure AD アプリの `client_id` / `tenant_id` を設定し、デバイスフローで認証します。

1. Microsoft Entra ID（Azure portal）でアプリを登録し、アプリケーション（クライアント）ID を取得する
2. アプリの認証設定で「パブリック クライアント フローを許可する」を有効にする
3. 委任されたアクセス許可に `Files.ReadWrite.All` と `Sites.ReadWrite.All` を設定する（SharePoint サイト一覧・ライブラリ操作用）
4. `tmado.toml`（または `~/.config/tmado/config.toml`）に設定する

```toml
[storage.onedrive]
auth_method = "device_flow"   # 現在は device_flow のみ対応
client_id = "your-azure-app-client-id"
tenant_id = "common"          # 組織専用ならテナント ID、個人アカウント中心なら consumers など
# redirect_uri = "http://localhost:8080"  # 任意。device_flow では未使用（将来のブラウザ認可フロー用）
refresh_backoff_secs = 30     # 一時エラー時の refresh 再試行抑止（秒）。Retry-After があれば優先
```

```bash
tmado --onedrive-auth
```

`client_id` 未設定のまま実行した場合や認証サーバーがエラーを返した場合は、原因が分かるエラーメッセージが表示されます。`redirect_uri` は `device_flow` では不要で、未設定・空文字でも動作します。

認証後のトークンは `$XDG_STATE_HOME/tmado/onedrive_token.json` に保存されます。`XDG_STATE_HOME` 未設定時は Linux では `~/.local/state/tmado/onedrive_token.json`、macOS では `~/Library/Application Support/tmado/onedrive_token.json` です（macOS では旧 `~/.local/state/tmado/onedrive_token.json` の既存トークンも読み込みます）。Unix では `0600` 権限で作成されます。

- 起動のたびに再認証は不要です。トークンが有効ならそのまま利用します
- アクセストークンの有効期限は通常 60〜90 分程度（サーバー応答の `expires_in` に従う）で、期限切れの約5分前にリフレッシュトークンで自動更新します。通常の API アクセス・パス補完・バックエンド切り替えで共通のトークン状態を共有し、同時更新は1回に集約します
- 一時的な refresh 失敗（ネットワーク・5xx・429 など）は `refresh_backoff_secs`（既定30秒）または `Retry-After` に従って再試行を抑止します。認証エラー（refresh token の失効など）はトークンファイルが更新されるまで再試行せず、access token がまだ有効な間は既存トークンを使い続けます
- refresh 成功後にトークンファイルの保存に失敗した場合は、メモリ上の新トークンで継続し、警告を表示します
- 外部で `tmado --onedrive-auth` を再実行してトークンファイルが更新された場合、抑止状態を解除して新しい access token を使用します
- リフレッシュトークンは Microsoft Entra ID の既定では未使用90日で失効し、利用のたびに新しいトークンへ更新されます。ただしテナントポリシー・条件付きアクセス・ユーザーによる取り消しなどで早期に無効になることがあります
- リフレッシュトークンが失効・削除された場合や認証情報を消した場合のみ、`tmado --onedrive-auth` で再認証してください

認証後の仮想パス:

```text
od://                                        ルート一覧（OneDrive for Business / Shared / SPO サイト）
od://onedrive/...                            OneDrive for Business
od://sites/<site-slug>/<library-slug>/...    SharePoint Online のサイトとドキュメントライブラリ
od://shared/...                              共有されたファイル・フォルダ（Shared with me）
```

- 一覧では仮想エントリを `slug[Display Name]` の形式で表示します（例: `marketing[Marketing Team]`、`documents[Documents]`）
- サイト一覧はアクセス可能な SharePoint サイトを表示します。個人用 Microsoft アカウントなど SharePoint が利用できない場合は OneDrive と Shared のみ表示されます
- 旧 `od://<path>` の直接 OneDrive パスは廃止しました。OneDrive は `od://onedrive/...` を使用してください
- ルート一覧のサイト一覧は `Sites.ReadWrite.All` の権限が必要です。権限がない場合は OneDrive と Shared のみ表示されます
- 異なるドライブ（OneDrive と SharePoint、サイト A とサイト B など）への copy は Graph の non-synchronous copy で対応します。異なるドライブへの move は copy 完了後に元アイテムを削除します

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

Copy / Move / Rename / Mkdir / Delete は利用できます。バックエンド間の Copy / Move は URI 宛て Action で利用できます（上記の転送先制限を参照）。

### キー操作

#### エクスプローラー画面

- **矢印キー**: ファイルリストの移動
- **Enter / 右矢印**: ディレクトリを開く / ファイルを開く（アーカイブはプレビューへ移動）
- **Backspace / 左矢印**: 親ディレクトリへ移動
- **Space**: ファイルを選択（マーク）
- **Tab**: フォーカスの切り替え（リスト ↔ プレビュー）
- **s**: ファイル内容の検索
- **/**: 現在の一覧をファイル名で絞り込み（キャッシュ済みエントリを対象。追加取得なし）。`Esc` で解除
- **d**: 現在のディレクトリで重複ファイル検索を開始
- **e**: 外部エディタで開く。`.`（カレントディレクトリ）を選択している場合は既定シェルを Terminal で開く（Local / SSH のみ）
- **i**: 選択項目のファイル情報を表示
- **a**: アクションメニューを表示（削除はメニューの Delete から確認付きで実行できます）
- **g**: 指定したパスへ移動（Go to Path。ファイルパスは親ディレクトリで選択＋プレビュー）
- **t**: タスク一覧を表示
- **r**: 最後の検索結果にジャンプ
- **n / z / D**: 名前順 / サイズ順 / 日付順でソート（再指定で昇順・降順切替）
- **h / ?**: ガイドの表示切替
- **Esc**: ステータス/エラーバナーをクリア
- **q**: 終了

#### パスジャンプ（Go to Path）

- Explorer に限らず、Terminal / 編集画面 / モーダル表示中を除いて `g` で開けます
- 入力欄には現在のパスが初期値として入ります。ステータスバーの `Dir:` をクリックしても同じ画面を開けます
- 相対パスは現在のディレクトリ基準、`~` はホームディレクトリとして解決します
- ディレクトリへ移動するほか、ファイルパスを指定すると親ディレクトリを開いてそのファイルを選択・プレビューします
- 入力中は候補一覧を表示し、Local・現在のバックエンド（SSH / OneDrive / rclone）のパスを非同期で補完します
  - SSH モードでもリモートパスを補完します
  - ローカルモードで `ssh://` と入力すると `~/.ssh/config` の Host を候補表示します。候補の `ssh://host` はリモートの初期ディレクトリ、末尾に `/` を付けた `ssh://host/` はルートを開きます
- 操作:
  - **Tab**: 選択中の候補（未選択なら先頭）で補完
  - **Up / Down**: 候補選択（ホイールでも移動可能）
  - **Enter**: 入力したパス、または選択中の候補へジャンプ
  - **Esc**: キャンセル
  - **← / → / Home / End / Delete / BackSpace**: 入力位置の編集
  - **Ctrl+A / Ctrl+E / Ctrl+U / Ctrl+W**: 行頭 / 行末 / 全消去 / 単語削除
  - **貼り付け**: 改行を除いてカーソル位置へ挿入
- 入力欄を空にすると、そのセッション内で移動した最近のパスを候補表示します（バックエンド切替時にクリア）
- 存在しないパスなどは入力欄を閉じずにエラー表示するため、そのまま修正できます
- SSH モードでは同一接続先のリモートパスのみ指定できます。別ホスト・別バックエンドは新しい tmado を起動してください

#### プレビュー画面

- **矢印キー**: テキストスクロール / 画像パン
- **+ / = / z / x / -**: 画像のズームイン・ズームアウト
- **m**: 画像スケールモード切替（FitAll / FitWidth / FitHeight / ActualSize）
- **b**: 画像背景切替（Checkerboard / Gray / None）
- **n / p**: 次の画像 / 前の画像
- **s**: スライドショー開始・停止
- **a**: 選択中ファイルのアクションメニューを表示（Explorer ビュー）
- **e**: 編集 / ターミナルを開く（Preview 対象が `.` の場合は既定シェルを開く。Local / SSH のみ）
- **i**: 現在の Preview 対象のファイル情報を表示
- **h / ?**: ガイド表示
- **Tab / Esc**: エクスプローラーへ戻る
- **Preview ペインのダブルクリック**（`double_click_to_edit = true`）: テキスト/通常ファイルを Edit へ（画像表示中は無効）。`.` の場合は既定シェルを開く。Files フォーカスからはフォーカス切替後さらに2クリック（実質トリプルクリック）で発動します

#### エディタ / ターミナル画面

- **Esc**: そのままエディタ/アプリへ送信（Vim のモード切替などに利用）
- **Esc を 500ms 以内に2回**: 子プロセスを残したままエクスプローラーへデタッチ
- **Ctrl+]**: どの画面からでも1段階戻る / ターミナルからデタッチ
- **Ctrl+A** など通常の制御キー: 子プロセスへそのまま送信
- 子プロセスがマウス入力を有効にしている場合、Terminal ペイン内のクリック/ホイール等を転送します

#### Guide / Help

- **h / ?**: ヘルプを開く。`[1 Files]` / `[2 Preview/Edit]` / `[3 Information]` の3セクション
- **Tab / Shift-Tab / 左 / 右 / 1・2・3 / タブクリック**: セクション切り替え
- **Up / Down / PageUp / PageDown / ホイール**: 現在セクションのスクロール
- Information セクションで **p / Shift-p**: 画像プロトコルを一時切り替え、**Backspace / Reset**: 起動時の検出値へ戻す（セッション限定、設定ファイルへは保存しない）

#### Search Results 画面

- **Up / Down / Shift+Up・Down / PageUp・PageDown**: 結果選択（Preview が追従）
- **Enter / 右矢印 / ダブルクリック**: 結果のファイル位置へジャンプ
- **e**: 選択結果を Edit で開く（画像表示中は不可）
- **Tab**: 一覧 ↔ Preview のフォーカス切替。Preview の **Esc** は一覧へ戻る
- **Esc（一覧）**: Explorer へ戻る
- Preview は通常の Preview と同じ操作（テキストスクロール、画像ズーム/パン、`n/p` で Search Results 内の前後画像、ダブルクリック Edit、`e` Edit）

#### タスク画面

- **Up / Down / Shift+Up・Down / PageUp・PageDown**: タスク選択（右 Details が追従）
- **x / c**: 選択中タスクをキャンセル
- **Enter / 右矢印 / ダブルクリック**: 結果へジャンプ / 実行中ターミナルを開く / `[CONFLICT]` タスクの衝突画面を開く
- **Tab**: 一覧 ↔ Details のフォーカス切替。Details では **Up/Down/PageUp/PageDown/Home/End** でスクロール、**Ctrl-C** で選択タスクをキャンセル
- **Esc**: Details → 一覧 → Explorer の順に戻る
- **Ctrl-C**: タスク画面では選択中タスク、それ以外では最新の実行中タスクをキャンセル
- タスク追加・進捗・完了に追従し、選択中タスクは Task ID で保持されます
- 失敗したタスクは StatusBar にエラー通知され、Task Details に終了コードと端末出力末尾が表示されます
- 対話タスクは一覧に `[TTY]` と表示され、選択して Enter で Terminal へ再アタッチできます。`sudo` 等のパスワードプロンプトは Terminal 上で直接入力します
- 衝突待ちタスクは `[CONFLICT]` と表示され、Enter / ダブルクリックまたはステータスバーの競合表示クリックで衝突画面を開き直せます

#### マウス操作

- **左クリック**: ファイル選択、フォーカス切替、ダブルクリックでディレクトリを開く（Search Results / Tasks では開く / 位置へジャンプ）
- **右クリック**: ファイル上でコンテキストメニュー（Open / Edit / Preview / Info / Mark / Refresh / Search / Duplicates / Go to Path / Task History / 設定 Action）。`.` では Edit が Shell として表示されます
- **ポップアップ**: 外側クリックでは閉じません。Guide / FileInfo / InputBox / ActionMenu は右上の `[x]`、ActionForm は `[Cancel]`、QuitConfirm は `[No]` で閉じます（`Esc` も利用可能）
- 画像プレビュー中はポップアップ表示中の画像を一時的に隠し、閉じると画面を消去せずに画像と画面を再描画します
- **ホイール**: 一覧は1ノッチ1行、Preview/Details はスクロール/パン（3ステップ）。ホバー中のペインをスクロールし、フォーカスは奪いません
- **ステータスバーの `[h] Guide` / `[R/F5] Refresh` / `Dir: ...` / 競合表示**: クリックで Guide 表示 / 再取得 / パスジャンプ表示 / 衝突画面を開く

### アーカイブプレビュー

- zip / tar / tar.gz / tar.zst / tar.xz / tar.bz2 の内容一覧をプレビューできます（圧縮 TAR の別名: tgz / tzst / txz / tbz / tbz2）
- ZIP は Central Directory を固定予算（読み取り 512 KiB、最大 1,000 エントリ、出力 128 KiB）で段階的に読み込みます。上限に達した場合は `... (truncated)` を表示します
- tar / 圧縮 TAR は入力 1 MiB・展開後 1 MiB・最大 1,000 エントリ・出力 128 KiB の予算内で一覧を取得し、上限到達時は `... (truncated)` を表示します。zstd の window と xz のデコーダーメモリは各 32 MiB に制限し、不正なファイルや制限を超える形式はエラー表示になります
- ZIP64 とマルチディスク ZIP は未対応です

### ファイル情報ポップアップ

- Explorer / Search Results / Duplicates / Preview で `i`、または右クリックメニューの `Info` で表示します
- サイズ（bytes + IEC 単位）、パーミッション（`-rw-r--r-- (0644)`）、owner/group（名前 + uid/gid）、リンク数、inode/blocks、modified/accessed/changed、symlink target、取得済みハッシュを表示します
- バックエンドにより取得できない項目は省略されます（例: OneDrive は POSIX 権限/owner なし、SSH は SFTP attrs から取得できる範囲 + owner/group 名は best-effort）
- `Up/Down` / `PageUp/PageDown` / `Home/End` / ホイールでスクロール、`R` で再取得、`Esc` / `q` / `i` で閉じます

### ディレクトリ遷移ローディング

- ディレクトリ移動・Go to Path・親へ移動・Refresh では、ロード中にモーダルの Loading ポップアップを表示します
- ロード中は背面の一覧操作を抑止し、`Esc` / `[Cancel]` / `Ctrl+]` でキャンセルできます。キャンセル時は元のディレクトリ・一覧へ即座に戻り、遅れて届いた結果は破棄します
- OneDrive / SharePoint などのバックエンド切替はバックグラウンドで接続し、接続と一覧取得が成功した場合のみ新しいバックエンドへ切り替えます
- ファイル変更監視やタスク完了後の自動 Refresh は背面で実行され、モーダルを表示しません

### ステータスバー・通知・自動スクロール

- ステータスバーは通知 / 読み込み中表示 / タスク進捗 / 選択情報と現在ディレクトリ（`Dir:`）を1行で表示します
- 幅が狭い端末ではタスク詳細を `Tasks: N` に短縮し、ディレクトリ表示へ幅を回します
- 収まらないディレクトリパスと Files の選択中ファイル名は自動スクロールします
- 通知ラベルは `Info` / `OK` / `Warn` / `Err`。表示時間は Info 4秒、Success / Warning 6秒、Error は永続です
- Edit/Terminal を `Esc Esc` または `Ctrl+]` で明示デタッチすると、バックグラウンドで継続している旨を Info 通知で表示します

## 設定

tmado は以下の優先順位で設定ファイルを参照します（先勝ち）。

1. `--config` で指定したファイル
2. カレントディレクトリの `tmado.toml`
3. ユーザーワイド設定: `$XDG_CONFIG_HOME/tmado/config.toml`（未設定時は `~/.config/tmado/config.toml`）
4. 既定値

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
| `show_hidden` | `false` | 隠しファイルを表示する |
| `show_dotdot` | `true` | `..` を表示する |
| `show_current` | `true` | `.` を表示する |
| `duplicate_preview` | `true` | 重複ビューでプレビューを表示する |
| `image_scale_mode` | `"FitAll"` | 画像の初期スケールモード（`FitAll` / `FitWidth` / `FitHeight` / `ActualSize`） |
| `image_background` | `"Checkerboard"` | 画像背景（`None` / `Gray` / `Checkerboard`） |
| `editor_command` | なし | 外部エディタコマンド。未指定時は `$EDITOR` または `vim` |

### ストレージ設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `storage.local.default_path` | `"."` | Local の開始パス |
| `storage.onedrive.auth_method` | `"device_flow"` | OneDrive 認証方式。現在は `device_flow` のみ対応 |
| `storage.onedrive.client_id` | `""` | Azure AD アプリのクライアント ID。認証・利用時に設定必須 |
| `storage.onedrive.tenant_id` | `"common"` | Azure AD テナント ID |
| `storage.onedrive.redirect_uri` | なし | 任意。`device_flow` では未使用（将来のブラウザ認可フロー用） |
| `storage.onedrive.refresh_backoff_secs` | `30` | 一時的な OneDrive refresh 失敗後の再試行抑止秒数。`Retry-After` があれば優先 |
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

画像読み込み中はプレビュー領域にパスとスピナーを表示します。デコード・エンコード・構文ハイライトはバックグラウンドで行われ、UI をブロックしません。同一ディレクトリの前後画像はローカル時のみメモリへ先読みされ、リモートバックエンドでは既定で無効です。

大きな画像は `max_pixels` でデコード上限を守りつつ、`max_dimension` へ縮小してからメモリキャッシュへ保持します。上限超過時は設定変更を促すメッセージを表示します。8MiB を超える画像ファイルは自動先読みの対象外です。

#### 外部プレビュー（`[[previewers]]`）

拡張子などに一致するファイルを任意のローカルコマンドでプレビューできます。出力はプレーンテキスト（既存のシンタックスハイライト）、ANSI SGR テキスト、または画像ファイル（`{out}`）に限定されます。コマンドには `{input}` / `{out}` / `{width_px}` / `{height_px}` / `{name}` / `{ext}` / `{backend}` を自動シェルクォート付きで渡せます。

- 既定では Preview ペインを `Tab` またはクリックで選択したときだけ実行します。`[preview.external].auto_load` と各プレビューアの `auto_load`（`inherit` / `none` / `local` / `all`）で制御できます
- リモート（SSH / OneDrive / rclone）は入力上限付きで一時ファイルへストリームし、失敗・タイムアウト・上限超過時は組み込みプレビューへフォールバックします
- カレントの `tmado.toml` に書いた `[[previewers]]` は既定で無効です。信頼済みユーザー設定で `allow_project_previewers = true` を指定した場合のみ有効になり、ユーザー設定より優先されます。プロジェクトローカル定義は常に自動実行されず、初回実行前に Preview ペインで Yes/No 確認（既定 No）を表示し、同じ設定の承認はセッション中のみ保持します
- プロジェクトローカル定義のプレビューアが選択されている間は Preview タイトルに `[Project]` バッジ（収まらない場合はステータスバー）を表示し、上書き・隠蔽時のみ Notice を表示します

### タスク設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `tasks.max_concurrent` | `2` | 重複検索・キーワード検索・一括アクションの同時実行数上限 |
| `tasks.max_terminals` | `4` | ターミナル/エディタ/アクションの同時実行数上限 |
| `tasks.history_limit` | `100` | 完了タスク履歴の保持件数 |
| `tasks.deduplicate` | `true` | 同じ検索・重複探索の実行中タスクの重複起動を抑止 |
| `input.refresh_alt_key` | `"F5"` | `R` に加える代替リフレッシュキー。`"none"` で無効 |

### キャッシュと状態データ

- ハッシュキャッシュは `$XDG_CACHE_HOME/tmado/cache.db`（未設定時は `~/.cache/tmado/cache.db`）の単一 SQLite DB に保存します。削除しても次回起動時に自動再生成されます
- キャッシュを開けない場合は警告を出し、永続キャッシュなしで起動・処理を継続します
- 起動時に期限切れ削除・上限超過分の LRU 削除を行い、実行中も定期的に整理します
- OneDrive トークンはキャッシュではなく状態データとして `$XDG_STATE_HOME/tmado/onedrive_token.json` に `0600` で保存します（未設定時は Linux `~/.local/state/tmado/onedrive_token.json`、macOS `~/Library/Application Support/tmado/onedrive_token.json`）
- 旧 `metadata.db` やカレントディレクトリの旧 DB は読み込みません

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

- `operation = "copy" | "move" | "rename" | "mkdir" | "delete" | "chmod" | "chown"` はバックエンド API を使い、進捗・キャンセル・失敗詳細を管理します。`backends` で対象バックエンドを限定できますが、バックエンドが未対応の操作を有効にすることはできません
- クラウドバックエンド（rclone / OneDrive / SharePoint）での非対応操作と、カスタム Action 作成時の制約は「クラウドバックエンド共通の制限」を参照してください。実装上の細かい差分は開発者向けドキュメント [`docs/backend-action-abstraction-design.md`](docs/backend-action-abstraction-design.md) に記載しています
- `elevation = "none" | "sudo" | "optional"` は Shell Action と Backend Operation で共通です。`optional` は ActionForm に `Run with sudo` トグル（既定 OFF）を表示し、Local/SSH の通常実行ではネイティブ操作、ON 時は固定 POSIX コマンドを PTY 上の `sudo` で実行します。パスワードは保存せず、通常の端末プロンプトを使います。通常パスの Backend Operation と `--ssh` のリモート sudo は従来の PTY 経路を維持しますが、URI（`ssh://` / `od://` / `rc://`。v0.1.4 では `tab://` は無効）宛て転送には sudo を適用できません
- `[[actions]]` は Action 一覧を置き換えます。既定 Action を残して追加する場合は `[[extra_actions]]` を使ってください
- Shell Action の `command` では `{0}` / `{}`（選択パス）や `{1:ラベル}` などのプレースホルダを利用できます。値は自動的に POSIX シェルクォートされるため、テンプレート側で `"{0}"` や `'{0}'` のように引用符で囲まないでください（引用符内・コマンド置換内のプレースホルダは検証エラーになります）
- `{source.uri}` / `{source.path}` と `{destination.uri}` / `{destination.path}` も使用できます。destination は他タブがちょうど一つのときその現在ディレクトリです（v0.1.4 の単一ワークスペースでは使用できません）。`.path` は実行元と同じバックエンドインスタンスでのみ使用でき、`.uri` を指定しても任意の Shell Action が別バックエンドへ自動的にアクセスできるわけではありません。
- `bulk = true` は複数パスを1コマンドへ渡すモードで、`{0}` / `{}` は単独の引数としてのみ使用できます（`{0}.ext` は不可）。1ファイルごとにコマンドを繰り返す場合は `bulk = false` にし、`{0}.webp` のような単語連結を利用できます
- `interactive = true` の複数コマンドは1つの PTY で順次実行し、途中失敗で停止します。通常の複数選択アクションは非対話で stdout/stderr を捕捉します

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

通常終了・panic・SIGTERM/SIGHUP/SIGINT/SIGQUIT 時は raw mode / alternate screen / マウスモードを復元し、終了時の未読キー入力を破棄します。SIGKILL など捕捉不能な終了時のみ、端末で `reset` が必要になります。

## トラブルシューティング

- **画像が表示されない / 文字ブロックになる**: 端末が対応する画像プロトコルを確認し、必要なら `[preview] protocol` を明示指定してください。tmux / screen 内では自動判定が Halfblocks へフォールバックします
- **SSH 接続できない**: `ssh <host>` で接続と認証方法を確認し、明示した `BatchMode=yes` や SSH の設定を見直してください
- **OneDrive 認証に失敗する**: `[storage.onedrive]` の `client_id` が Azure AD アプリのアプリケーション（クライアント）ID になっているか、アプリの認証設定でパブリッククライアントフローが有効かを確認してください。`client_id` 未設定の場合は設定を促すエラーになります
- **OneDrive / SharePoint / rclone の新規ファイル作成**: 空の新規ファイルを作る専用の組み込み操作はありません。ファイルのコピー・移動は Copy / Move Action の宛先に `od://` / `rc://` URI を指定してください。空ファイルを作る場合は Web UI や rclone 等の外部ツールを使用してください
- **Local / SSH の新規ファイル作成**: `.` の編集から既定シェルを開いて `touch` 等を実行するか、`[[extra_actions]]` に `command = "touch -- {1:file name}"` のような Shell Action を追加してください（サンプル設定にコメント付きで記載）。プレースホルダは自動でシェルクォートされるためテンプレート側で引用符を付けず、上書き保護が必要なら `set -C` や `: >` の挙動を考慮してください
- **SharePoint サイトが表示されない**: `Sites.ReadWrite.All` の委任されたアクセス許可を追加したうえで `tmado --onedrive-auth` を再実行してください。個人用 Microsoft アカウントでは SharePoint サイトは表示されません（OneDrive と Shared は利用可能です）
- **共有ファイルが見たい**: `od://` ルートの `shared[Shared with me]` を開いてください（`/me/drive/sharedWithMe` 由来）
- **キャッシュを削除したい**: `$XDG_CACHE_HOME/tmado/cache.db`（未設定時 `~/.cache/tmado/cache.db`）を削除しても構いません。次回起動時に再生成されます
- **OneDrive の再認証が必要**: `$XDG_STATE_HOME/tmado/onedrive_token.json`（未設定時は Linux `~/.local/state/tmado/onedrive_token.json`、macOS `~/Library/Application Support/tmado/onedrive_token.json`）を削除して `tmado --onedrive-auth` を再実行してください
- **設定ファイルを初期状態に戻したい**: ユーザー設定ファイルを削除するか、`--config` で別ファイルを指定してください

## 開発に参加する

開発環境、アーキテクチャ、テスト方法、設計ドキュメントへの案内は [`AGENTS.md`](AGENTS.md) を参照してください。

## ライセンス

tmado は [Apache License 2.0](LICENSE) の下で配布されています。

Copyright 2026 okinjp

詳細は [`LICENSE`](LICENSE) および [`NOTICE`](NOTICE) を参照してください。
