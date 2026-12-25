# SSH リモートファイラーモード設計

## 目的

- tmado をローカル端末で起動したまま、SSH 越しにリモートサーバーの
  ファイルツリーを閲覧・プレビュー・編集・検索・重複検索・アクション実行できる
  「SSH リモートファイラーモード」を追加する。
- リモートサーバーには **tmado のインストールを要求しない**。
  OpenSSH サーバーが提供する SFTP サブシステムと通常のシェルだけを使う。
- ローカルモードの既存機能・OneDrive / rclone バックエンドを壊さず、
  可能な限り既存の `StorageBackend` / TUI / タスク / Preview の仕組みを再利用する。
- 認証・鍵・`~/.ssh/config`・ProxyJump・known_hosts はシステムの OpenSSH に任せ、
  tmado 自体はパスワードや秘密鍵を保持・入力しない。

### 前提

- tmado はクライアント側（ローカル）で動作する。
- リモートは POSIX パスを持つ Unix 系サーバー（Linux / macOS / BSD）を対象とする。
- クライアントにも OpenSSH の `ssh` バイナリがあり、リモートに SFTP があること。
- 初期実装では **1 プロセスにつき 1 つのリモート接続先** を扱う。
  ローカル↔リモートや別ホストへの同時切替は対象外（別プロセスで起動する）。

## 1. 現状調査と影響範囲

| 箇所 | 現状 | SSH モードで問題になる点 |
|---|---|---|
| `App::new` / `navigate_to` | `od://` / `rc://` / ローカルパスを文字列で分岐。相対パスは `std::fs::canonicalize` | SSH URI・リモート相対パスを扱えない。リモートでローカル FS を参照してしまう |
| `StorageBackend` | `list_directory` / `get_metadata` / `read_file` / `read_range` / `write_file` / `delete_file` / `calculate_hash` | SSH 実装を追加できるが、接続スコープやウォッチ可否の情報がない |
| Preview | `backend.preview_policy()` で Local/Remote を切替。画像は `read_file` で全取得 | Remote 既定値は使えるが、SSH は転送量上限・タイムアウト・キャッシュスコープが必要 |
| ファイル監視 | `EventHandler` が `notify` で `current_dir` をローカル監視 | リモートパスをローカル監視してしまう。SSH では監視を無効化する必要がある |
| エディタ / ターミナル | ローカル PTY で `sh -c <cmd>`、`cwd = current_dir` | リモートパスはローカル cwd に存在しない。コマンドもローカル実行される |
| アクション / BulkAction | `ActionRunner` のコマンドをローカル `sh` で実行 | リモートファイルに対してローカルコマンドが走る。cwd もローカル前提 |
| 編集対象判定 | `open_in_editor_for_path` / `preview_target_is_regular_editable` が `std::fs::metadata` にフォールバック | リモートパスをローカル metadata で判定してしまう |
| 重複検出キャッシュ | `Cache::get_hash(path, size, modified)` のキーが `PathBuf` のみ | ローカルとリモート、別ホストの同一 `/path` が衝突する |
| `terminals` / `TaskKind` | 端末セッションとタスク対象がパスのみ | 同一プロセス内で複数ロケーションを扱う将来拡張時に衝突する。MVP は単一ロケーションで回避できるが、Task 詳細には接続先情報があるとよい |
| Guide / Information | `terminal_info.backend` は `Local` / `OneDrive` / `rclone` | SSH 接続先（user@host）を表示できていない |

## 2. 方式の検討

### 2.1 候補比較

| 方式 | 概要 | 評価 |
|---|---|---|
| A. `ssh` コマンドを操作ごとに実行 | `ssh host ls/cat/...` を都度実行 | 実装は軽いがプロセス起動・クォート・バイナリ転送・性能・エラー処理が辛い。却下 |
| B. SFTP バッチ CLI | `sftp -b -` でコマンド列を実行 | メタデータ取得や部分読み込み、エラー判定が不安定。却下 |
| C. sshfs マウント | ローカルにマウントして既存ローカル処理を使う | fuse/マウント権限・外部依存・パス空間の汚染・切断時の挙動が環境依存。却下 |
| D. リモートに tmado を配置して補助サーバーを動かす | リモートで tmado のサーバーモードを動かす | サーバーに tmado の導入が必要。今回の「インストール不要」に反する。将来の拡張候補 |
| **E. システム OpenSSH + 永続 SFTP** | ファイル操作は `ssh -s host sftp` 上の SFTP v3、編集/端末/アクションは `ssh -tt` PTY | 認証・config・ProxyJump・known_hosts を OpenSSH に委譲でき、サーバー側は標準 SFTP のみ。**採用** |

### 2.2 採用構成

- **データプレーン（一覧・メタデータ・読み書き・ハッシュ）**:
  - システムの `ssh` を `-T -o BatchMode=yes ... -s <destination> sftp` で起動し、
    stdio 上で SFTP v3 を話す。
  - Rust 側は SFTP クライアントクレート（`openssh-sftp-client` 系、または
    同等の Tokio 対応 SFTP v3 実装）を利用する。SSH の暗号・認証自体は実装しない。
  - SSH 接続は 1 回の起動で永続化し、接続を使い回す。
- **制御/対話プレーン（エディタ・シェル・アクション）**:
  - 既存の `TerminalSession`（ローカル PTY）の上で `ssh -tt <destination> -- <remote command>`
    を起動する。子プロセスはローカルの `ssh` クライアントだが、端末画面・入力・
    detach/cancel は既存機構をそのまま利用できる。
- **認証**:
  - ssh-agent、`~/.ssh/config`、`IdentityFile`、`ProxyJump`、`KnownHosts` は
    OpenSSH に一任。`BatchMode=yes` で TUI 内のパスワード/パスフレーズ入力は行わない。
  - 初回接続前にローカル端末（alternate screen に入る前）で簡単な事前確認を行い、
    失敗時は「先に `ssh <destination>` を実行して鍵/known_hosts を設定してください」
    という分かりやすいエラーで終了する。
  - `Go to Path` から未知のホストへ接続する場合は、TUI 内では事前確認できないため
    `BatchMode=yes` の失敗として通知する（MVP では SSH モード中の別ホスト切替は禁止）。
- **SFTP 接続プール**:
  - 1 本の SFTP 接続で大きな画像読み込み中に一覧操作が詰まらないよう、
    小さなプール（既定 2 セッション、メタデータ用と転送用）を持つ。
  - 各セッションは `CancellationToken`/リクエスト ID で TUI 側の古い要求を破棄できる。
    SFTP プロトコル上の読み込み中断が難しい場合も、上限サイズとタイムアウトで抑える。
  - 再接続は冪等操作（list/get_metadata/read/read_range）のみ 1 回自動リトライ。
    write/delete は結果不明時の重複実行を避けるため自動リトライせず、エラー通知＋`R` で再試行。

## 3. 起動方法・URI・設定

### 3.1 CLI

既存の `path` 引数に SSH URI を渡せるようにする。

```bash
# URI 形式（Go to Path の入力でも同じ形式を受け付ける）
tmado ssh://user@host/home/user
tmado ssh://user@host:2222/var/log

# SSH モード指定（パス省略時はリモートホーム）
tmado --ssh user@host
tmado --ssh user@host --path /var/log
tmado --ssh host-alias          # ~/.ssh/config の Host エイリアス
```

- `--ssh <destination>` は `[user@]host[:port]` を受け付ける。
  OpenSSH のオプション注入を避けるため、`-` で始まる値は拒否する。
- `--ssh` と `--onedrive-auth` は同時指定不可。
- SSH の追加オプションは `--ssh-option` / `--ssh-arg` で渡せる（§3.2）。
- SSH URI のパス部分は POSIX の絶対パス。省略時はリモートホーム（接続時の
  SFTP `realpath(".")` で解決）。
- `--path` / 位置引数は、`--ssh` との併用時はリモート側のパスとして扱う。
  相対パスは SFTP セッションの初期位置（＝リモートホーム）を基準に解決する。
  `~` はリモートホームへ展開する。
- SSH URI のパスはパーセントエンコードをデコードして扱う（空白・日本語パス対応）。
  ただし `/` の区切りはデコード後もパス区切りとして扱う。

### 3.2 SSH オプション引数

`~/.ssh/config` で表現しきれない接続オプションや、起動ごとに変えたい
`ProxyJump` / `IdentityFile` 等を CLI から渡せるようにする。

```bash
tmado --ssh server --ssh-option ProxyJump=bastion \
  --ssh-option IdentityFile=~/.ssh/id_ed25519 --path /srv

tmado ssh://server/srv --ssh-option ConnectTimeout=5 --ssh-arg -4

tmado --ssh server --ssh-option "ProxyCommand=ssh bastion nc %h %p"
```

#### CLI 引数

| 引数 | 繰り返し | 内容 |
|---|---|---|
| `--ssh-option <KEY=VALUE>` | 可 | OpenSSH の `-o KEY=VALUE` として1引数で渡す。`KEY` は英字のみ、値は空可（`NUL`/改行は拒否） |
| `--ssh-arg <ARG>` | 可 | `ssh` に渡す追加の生引数1トークン。`-` で始まる値のみ許可し、`--ssh-arg=-4` のようにハイフン値を許可する。`-i/path`・`-F/path`・`-Jhost` など attached 形式や `-4`/`-v` 等のフラグ用 |
| `--ssh-config <PATH>` | 不可 | 便宜引数。`-F <PATH>` を追加する（`--ssh-arg -F<PATH>` と同等。ローカルパスのみ） |
| `--ssh-identity <PATH>` | 不可 | 便宜引数。`-i <PATH>` を追加する（`--ssh-option IdentityFile=<PATH>` と同等。ローカルパスを展開） |
| `--ssh-jump <DEST>` | 不可 | 便宜引数。`-J <DEST>` を追加する（`--ssh-option ProxyJump=<DEST>` と同等） |

- `--ssh-option` は設定ファイルの `ssh_config` の `-o` と同じ記法で、値をシェル解釈
  しない。`KEY=VALUE` 形式のみ受け付け、`KEY` に `-` や空白を許さない。
- `--ssh-arg` は「1回の指定 = `ssh` の argv 1要素」とし、文字列を空白分割しない。
  値が `-` で始まらない場合は destination がずれるため拒否する。
  値を分けて渡す必要があるオプション（`-i path` 等）は attached 形式
  （`-i/path`）や `--ssh-option IdentityFile=path` を使う。
- これらの引数は `--ssh` または `ssh://` の指定時のみ有効。ローカルモードで
  指定された場合はエラーにする。
- URI / destination の `user@host:port` と `--ssh-option User=...` / `Port=...` が
  競合する場合は、明示された destination（URI/`--ssh`）を優先する。
- すべての SSH サブプロセス（事前確認、SFTP プール、監視ヘルパー、端末/エディタ/
  アクション）に同じ解決済みオプションを適用する。
- `connect_timeout_ms` は秒単位に切り上げ、0 も 1 秒として扱う。OpenSSH の
  `ConnectTimeout` の上限を超える 2147483647000ms 超は接続前に明示エラーとする。

#### 設定ファイル

```toml
[storage.ssh]
# `--ssh-option` と同じ `KEY=VALUE` 形式。CLI 指定が設定より優先。
options = [
  "ProxyJump=bastion",
  "IdentitiesOnly=yes",
]
```

#### オプション順序と既定値

OpenSSH の `-o` は「最初に得られた値が優先」されるため、次の順で `ssh` に渡す。

1. CLI の `--ssh-identity` / `--ssh-jump` / `--ssh-config` / `--ssh-option` /
   `--ssh-arg`（指定順。CLI は設定を上書き）
2. 設定ファイル `[storage.ssh].options`
3. tmado の安全既定値（`BatchMode=yes`, `ConnectTimeout=<connect_timeout_ms>`,
   `ServerAliveInterval=<keepalive_interval_sec>`,
   `ServerAliveCountMax=<keepalive_count_max>`）

これにより、ユーザーが同じキーを明示した場合はその値を優先しつつ、
未指定時は TUI 内で認証プロンプトを出さない既定値が効く。
ただし `BatchMode=no` や `ProxyCommand` を明示した場合はユーザー責任で、
TUI 内での対話プロンプトや任意コマンド実行が起こり得る旨を Help/README に記載する。
`ssh` の destination は常に最後の位置引数として固定し、`--ssh-arg` に
destination を追加できないよう検証する。

#### ControlMaster / 接続共有

**tmado は ControlMaster を必須とせず、MVP では自動管理しない。**

- ファイル操作は永続 SFTP セッションを使い回すため、1 操作ごとに `ssh` を
  起動し直すことはない（主な接続は SFTP プールと任意の監視ヘルパーのみ）。
- 端末/エディタ/アクションはユーザーが開いたときだけ接続を追加する。
  公開鍵 + ssh-agent の通常環境では、ControlMaster なしでも実用的に動く。
- ユーザーが `~/.ssh/config` や `--ssh-option` / `--ssh-arg` で
  `ControlMaster=auto`, `ControlPath=...`, `ControlPersist=...` を設定した場合は、
  その設定をそのまま利用する（tmado 側で打ち消さない）。
- tmado が独自に ControlMaster を起動・管理すると、ソケットの配置/権限/掃除、
  異常終了時の残骸、`ControlPersist` で tmado 終了後も master が残る問題、
  複数 tmado インスタンスとの衝突、プラットフォーム差への対応が必要になるため、
  MVP では行わない。
- ControlMaster が特に有効なのは、次のような環境:
  - 高遅延の踏み台/ProxyJump 越しで、認証や TCP/SSH ハンドシェイクの往復を減らしたい
  - セキュリティキー（FIDO等）のタッチ認証を複数接続で繰り返したくない
  - サーバー側の `MaxStartups` 等が厳しく、複数同時接続を抑えたい
- 逆に、`BatchMode=yes` ではパスワード入力や対話的 OTP は前提にできないため、
  OTP 必須環境ではユーザーが ControlMaster を事前確立しておく運用を案内する。
- 将来の最適化として、ユーザー設定に応じて SFTP/監視/端末間で認証を共有する
  tmado 管理の任意モード（`connection_sharing = "managed"` 等）を検討できるが、
  MVP は `ssh_config` 尊重・自動管理なしとする。

### 3.3 設定

`~/.ssh/config` を主な接続設定とし、tmado 固有の挙動だけを `[storage.ssh]` に置く。

```toml
[storage.ssh]
# --ssh / ssh:// でパス省略時の開始位置（リモート側。"." はリモートホーム）
default_path = "."
# 接続・応答のタイムアウト
connect_timeout_ms = 10000
keepalive_interval_sec = 15
keepalive_count_max = 3
# SFTP セッション数（一覧と転送を分離）
pool_size = 2
# `--ssh-option` と同じ Key=Value 形式（任意）
options = ["ProxyJump=bastion", "IdentitiesOnly=yes"]
# 画像プレビューでダウンロードを許可する最大バイト数（0で無制限）
max_preview_download_bytes = 33554432
# リモートシェル/エディタ（未設定時はリモートの $SHELL / $EDITOR）
# shell_command = "$SHELL"
# editor_command = "vim"
# カレントディレクトリの変更監視（オプション、§8.1）
# off | auto | inotify | python | poll
watch_mode = "off"
watch_interval_ms = 1000
```

- パスワード・秘密鍵・トークンは設定ファイルに書かない（既存の OneDrive 設定と同様、
  認証情報は OpenSSH 側の管理）。
- 設定ファイルに書く `editor_command` / `shell_command` は **リモート側で実行するコマンド**
  として扱う。ローカル用のトップレベル `editor_command` は SSH モードでは使わない
  （ローカルの `code` 等をリモートで誤実行しないため）。
- 既存の `[preview.remote]` 設定を SSH にも適用する（delay/prefetch/max_pixels 等）。
- 将来は `[storage.ssh.profiles]` で表示名・既定パスを定義できる余地を残すが、
  MVP は URI と `~/.ssh/config` のみで足りる。

## 4. パス・ロケーション抽象化

### 4.1 Location モデル

`App` が現在のバックエンドとパスを扱いやすくするため、パススキーム解析を
`App::new` / `navigate_to` から共通のロケーション解決へ切り出す。

```rust
enum LocationKind {
    Local,
    OneDrive,
    Rclone { remote: String },
    Ssh {
        destination: String, // user@host[:port]
        host: String,
        user: Option<String>,
        port: Option<u16>,
    },
}

struct OpenedLocation {
    kind: LocationKind,
    backend: Arc<dyn StorageBackend>,
    root_path: PathBuf,   // 表示・current_dir に使う仮想パス
    label: String,        // "Local" / "OneDrive" / "rclone" / "SSH user@host"
    is_local: bool,
}

fn open_location(spec: &LocationSpec, config: &Config) -> Result<OpenedLocation>;
```

- SSH の仮想パスはリモートの POSIX 絶対パス（`/home/user/...`）を `PathBuf` で表す。
  バックエンド送信時に `/` 区切りへ正規化する（クライアントが Unix 系である前提）。
- `LocationKind::scope_id()` を導入し、永続キャッシュ・端末/タスクのキーに使う。
  - Local: 既存互換のため空スコープ（または `local:`）
  - OneDrive: `od://`
  - rclone: `rc://<remote>`
  - SSH: `ssh://<user>@<host>:<port>`（ユーザー名・ポートを正規化）
- `StorageBackend` に以下を追加（既存実装はデフォルト実装で互換維持）:
  - `fn scope_id(&self) -> String`
  - `fn supports_local_watch(&self) -> bool { false }`（Local のみ `true` を上書き）
  - 必要なら `fn normalize_path(...)` 相当のロケーション固有解決

### 4.2 ナビゲーション

- SSH モードでは:
  - 相対パスはリモート `current_dir` に結合して扱う。
  - 絶対パス `/...` はリモートの絶対パス。
  - `~` は接続時に取得したリモートホームへ展開。
  - `ssh://` URI は同じ接続先ならパス部分へ移動。別ホスト・ローカルパス・
    他スキームは MVP ではエラー通知（別プロセスで起動する案内）。
  - ディレクトリ判定は `StorageBackend::get_metadata` を使い、
    `std::fs::canonicalize` / `std::fs::metadata` は一切使わない。
- ローカルモードの既存挙動は維持する（`od://` / `rc://` も既存のまま）。
- `go_to_parent` / `open_search_result_location` は仮想パスの `parent()` で動作するため
  既存処理を再利用できる。`show_dotdot` / `show_current` も同様。

### 4.3 編集対象判定の同期処理見直し

- `open_in_editor_for_path` と `preview_target_is_regular_editable` の
  `std::fs::metadata` フォールバックを廃止し、以下のいずれかで判定する。
  - 現在の `entries` / `search_results` のメタデータに一致するものを使う。
  - 見つからない場合は `backend.get_metadata` を非同期で取得してから判定する
    （編集開始を async 化、または事前に解決）。
- SSH ではディレクトリ/画像/アーカイブ/存在しないパスをローカル FS と誤認しない。

## 5. SSH バックエンド仕様

### 5.1 SFTP マッピング

`SshBackend` は SFTP の操作を `StorageBackend` に写像する。

| メソッド | SFTP 実装 |
|---|---|
| `list_directory` | `opendir` + `readdir`。返却された attrs をそのまま `FileMetadata` に変換（N+1 stat を避ける）。symlink のみ `lstat`/`stat` 相当でリンク先がディレクトリか判定 |
| `get_metadata` | `lstat`。symlink なら `stat` で `is_dir` を解決。壊れたリンクは `is_dir=false` |
| `read_file` | open + read。サイズ 0 / EOF を正しく処理 |
| `read_range` | open + seek/read で指定 offset/length のみ取得（アーカイブプレビュー用） |
| `write_file` | create/truncate + write + close |
| `delete_file` | remove（ディレクトリは既存 UI の削除対象外。エラーを返す） |
| `calculate_hash` | `read_file` 相当のストリーム読み込みで BLAKE3。ファイル全体を一括メモリに載せず chunk 更新する |
| `preview_policy` | `PreviewPolicy::Remote` |
| `supports_local_watch` | `false` |

- `FileMetadata.modified` は SFTP attrs の mtime（秒）を UTC に変換。
- `size` は attrs.size、ディレクトリは 0 として扱う（既存 UI 表示に合わせる）。
- symlink は LocalBackend と同様に `is_symlink=true` とし、
  検索・重複探索のディレクトリ降下では symlink ディレクトリを辿らない既存方針を維持。
- パーミッションエラー等の個別エラーは、一覧では既存 LocalBackend 同様に
  そのエントリをスキップしログへ出す。ディレクトリ自体が開けない場合はエラー返却。
- SFTP 応答はステータスコード（NO_SUCH_FILE / PERMISSION_DENIED 等）を
  anyhow エラーへ変換し、ユーザー向けメッセージに含める。

### 5.2 接続・エラー処理

- 起動（URI / `--ssh`）時に SFTP セッションを確立し、`realpath(".")` でホームを取得。
  すべての SFTP/監視/対話サブプロセスは §3.2 の解決済み SSH オプションを共有する。
- 接続失敗、SFTP サブシステムなし、ホスト鍵/認証失敗は分かりやすいメッセージで
  起動前に報告する（alternate screen に入る前の事前確認を含む）。
  事前確認も同じオプション（`--ssh-option`/`--ssh-arg`）で実行する。
- 操作中の切断:
  - 表示中はステータス通知で「SSH connection lost; press R to reconnect」等を出す。
  - 冪等操作は 1 回だけ再接続して再試行。
  - 再接続後も `current_dir`・選択中パスは維持し、`refresh()` で一覧を再取得する。
  - 回復不能ならセッションを閉じてエラーを返し、アプリは落とさない。
- 接続数は最小限に抑える:
  - 起動時の事前確認は独立した `ssh -- true` をできるだけ増やさず、
    最初の SFTP 接続（`realpath`/一覧）で検証する。
  - SFTP プールは既定 2 セッション。`watch_mode = "off"` では監視用接続を追加しない。
  - ControlMaster を使うかどうかはユーザーの `ssh_config` / SSH オプションに委ねる。
- 終了時（`q` やエラー終了）は SFTP セッションの子 `ssh` プロセスを kill/close し、
  端末/アクションの子プロセスは既存 `TerminalSession` の Drop/kill に従う。

## 6. Preview / 検索 / 重複検索

### 6.1 Preview

- `PreviewPolicy::Remote` により `[preview.remote]` の既定値を使う。
  - delay 350ms、画像先読みなし、縮小デコード上限など。
- テキストは既存の `effective_preview_max_size()` に従い、`read_file` で取得。
- 画像は `max_preview_download_bytes` を超える場合はダウンロードせず
  「File too large for remote preview」等のエラーを表示する。
  （ローカル/OneDrive/rclone の既存挙動は変えない）
- アーカイブは既存の `read_range` ベースの処理がそのまま動く
  （zip の EOCD/Central Directory、tar/tar.gz の先頭 1MB）。
- 画像キャッシュキーにロケーションスコープを含める（またはロケーション切替時に
  確実に clear する）。SSH 再接続・`R` の invalidate は現在のパスに対して行う。
- 画像の `n/p` / スライドショーは現在の一覧（Explorer / Search Results）を対象に
  既存実装が動く。SFTP では1枚ずつダウンロードするため、Remote 既定の遅延で
  連続キー操作を間引く。

### 6.2 検索・重複検索

- `SearchEngine` / `DuplicateDetector` は `StorageBackend` 経由なので
  SSH でもそのまま利用できる。
- ただしネットワーク越しでは読み込みコストが大きいため、以下を設ける。
  - キーワード検索: SFTP バックエンドでは `search_max_file_bytes`
    （既定 1MiB、0 で無制限）を超えるファイルを読み飛ばす設定を追加し、
    タスク完了メッセージにスキップ数を出せるようにする（将来でも可）。
  - 検索・重複探索は既存の `TaskManager` / `CancellationToken` でキャンセル可能。
  - SFTP 接続プールを共有し、一覧操作と並行しても UI を塞がない。
- 重複検出の SQLite ハッシュキャッシュは **スコープ付きキー** にする。
  - 例: `Cache::get_hash(scope, path, size, modified)`、内部キーは
    `scope_id + path`（Local は既存キーと互換）。
  - これによりローカル `/home/user/a` と SSH `/home/user/a`、別ホストの同一パスが
    衝突しない。キャッシュ DB は既存 `~/.cache/tmado/cache.db` を共用するが
    スコープで分離する。

## 7. 編集・ターミナル・アクション（リモート実行）

SSH モードでは、ファイル操作系のコマンドをローカルで実行してはならない。
現在のローカル実行箇所をバックエンドの実行先に応じて切り替える。

### 7.1 リモートコマンドの組み立て

- POSIX シェル用のクォート関数 `shell_quote` を導入し、パス・引数を
  単一引用符で安全にエスケープする（`'` は `'\''`）。
- `ssh` 起動引数（`<resolved ssh options>` は §3.2 の解決済みオプション列）:
  - ファイル操作: `ssh -T <resolved ssh options> -s <dest> sftp`
  - 端末/エディタ/アクション: `ssh -tt <resolved ssh options> <dest> -- <remote shell>`
  - 監視ヘルパー: `ssh -T <resolved ssh options> <dest> -- sh -s -- '<watch_dir>'`
  - 事前確認: `ssh -T <resolved ssh options> <dest> -- true`
- ローカル PTY の `cwd` にはリモートパスを設定しない。
  ローカルの安全なカレントディレクトリ（クライアントのホーム等）で `ssh` を起動し、
  リモート側で `cd -- '<remote_cwd>' && ...` を実行する。
- 例:
  - シェル起動: `cd -- '/home/user/project' && exec "${SHELL:-/bin/sh}"`
  - エディタ: `cd -- '/home/user/project' && "${EDITOR:-vim}" -- '/home/user/project/a.txt'`
    （`[storage.ssh] editor_command` があればそれを優先）
  - 設定アクション: `ActionRunner` が生成したコマンドをリモート cwd で実行
    （パスはリモートパスとしてそのままクォートされる）
  - BulkAction: 各コマンドを `ssh -T` の非 PTY 実行で順次実行。
    キャンセル時は実行中のローカル `ssh` 子プロセスを kill する。

### 7.2 ローカル実行との整合

- Local / OneDrive / rclone のエディタ・アクションは既存挙動を維持する
  （OneDrive/rclone は現状ローカル実行のまま。今回の変更は SSH モードに限定）。
- `open_in_editor_target` / `execute_action_task` / `BulkAction` の起動部分を
  `ExecutionTarget::{Local, Ssh { destination, ... }}` のような抽象に分け、
  SSH のときだけリモートコマンドラッパーを使う。
- タスク説明・Task Details の `CWD` はリモートパスを表示し、
  Task 種別や Description に接続先（例: `user@host:/path`）を含めると分かりやすい。
- `TerminalSession` は既存の PTY / vt100 / detach / Esc Esc / Ctrl+] / マウス転送を
  そのまま利用する。端末の終了やデタッチ後の再アタッチも既存タスク画面から行える。
- 端末終了時に active だった場合は既存の `poll_terminal_tasks` が `refresh()` を
  呼ぶため、リモート編集後の一覧・Preview も更新される。
- MVP は単一ロケーションなので `terminals` のパスキー衝突は起きないが、
  将来的に複数ロケーションを扱う場合は `TerminalKey { scope_id, path }` と
  `TaskKind` の接続先保持へ拡張する（§14）。

## 8. ファイル監視 / Refresh

- SSH バックエンドではローカル `notify` ウォッチャーを起動しない。
  `run_app` の watch/unwatch を `is_local` / `supports_local_watch()` で条件分岐する。
- 明示的な `R` / `F5`（`refresh_current_view()`）で再一覧・Preview 更新できる。
  - リモートエディタ/シェル終了時、アクティブ端末の終了時は既存の refresh 経路で更新。
- リモートの変更検知は既定では行わないが、**小さなリモートヘルパーによる
  現在ディレクトリ監視をオプションで有効化できる**（§8.1）。
- SSH の監視イベントも `FileChanged` に変換し、Preview キャッシュを無効化する。
- リモートの切断後も `R` で一覧の再取得を試みる。SFTP の再接続は既存の
  transport error 時の再試行に従い、監視ヘルパーの再開とは独立する。

### 8.1 リモート監視ヘルパー（オプション）

「リモートに常駐ソフトを入れず、現在ディレクトリ（非再帰）の変更だけを検知する」
ための小さなヘルパーを SSH の exec チャネル経由で一時実行する。

#### 方式

| 方式 | 実装 | 特徴 |
|---|---|---|
| `inotify` | `inotifywait -m`（inotify-tools） | イベント駆動・低遅延。Linux で `inotifywait` がある場合のみ |
| `python` | 固定の小さな Python3 スクリプトを stdin で実行し、`os.scandir` のスナップショットを一定間隔で比較 | 追加インストール不要（Python3 がある場合）。ポーリングだが POSIX 差異を吸収しやすい |
| `poll` | POSIX sh + `find`/`stat` によるポーリング | stat の引数差異に注意し、対応環境向けのフォールバック |
| `off` | ヘルパーなし | 既定。手動 `R` のみ |

- `watch_mode = "auto"` は `inotifywait`、`python3`、`poll` の順に選ぶ。
  選択後に失敗した場合は別方式への自動切替を行わず、停止を通知する。
- ヘルパーはリモートにファイルを配置しない。tmado に固定埋め込みのスクリプトを
  `ssh -T` の stdin へ流して実行し、終了時に SSH チャネルごと終了する
  （デーモン・常駐なし）。
- 取得するイベントは作成 / 変更 / 削除 / 移動（rename）程度の粗い種別と相対パス。
  stdout の改行区切り形式で伝えるため、改行を含むファイル名は正確に扱えない。
- 監視対象はローカル `notify` と同じく **現在のディレクトリのみ（非再帰）**。
  サブディレクトリ配下の変更は検知しない。ディレクトリ移動時はヘルパーを
  終了して新しい `current_dir` で開始する。接続切断時は自動再起動しない。

#### クライアント側統合

- `SshWatcher`（または `RemoteWatchService`）を追加し、`EventHandler` の
  ローカルウォッチャーとは別タスクとして管理する。
- ヘルパー出力を 100〜300ms 程度でデバウンスし、現在ディレクトリへの変更なら
  既存の `BackendEvent::FileChanged` 相当を流す。
  - `PreviewService` の該当パスキャッシュ無効化。
  - 親が `current_dir` なら既存の `refresh()`（一覧・Preview 再取得）。
- 自分自身の削除/アクション/編集終了による変更もイベントになるが、
  デバウンスと既存 refresh により二重更新を吸収する。
- ヘルパーの出力が予期せず終了した場合は監視を停止し、手動 Refresh を案内する
  Warning を1回通知する（メインのファイル操作は継続）。認証プロンプトの繰り返しを
  避けるため自動再接続はせず、ディレクトリ移動時に新しい監視を開始する。
  意図的な停止と古い監視から遅れて届いた通知は表示しない。
- `watch_mode = "off"` では SSH exec チャネルを追加で開かない。
  既定は余分な SSH 接続とリモート負荷を避けるため `off` とし、
  ユーザーが `auto` 等を指定した場合のみ有効化する。
- 将来、複数ロケーションを扱う場合は監視タスクのキーに `scope_id` を含める。

## 9. UI / Guide / Information

- StatusBar / Explorer のパス表示はリモート絶対パスのままでよいが、
  Guide の `Information` に接続先を表示する:
  - `Backend : SSH user@host:port`
  - `Remote  : /home/user (home)` など（必要なら）
- Guide `Preview/Edit` の注意書きに、SSH では Remote 設定（遅延・先読みなし）が
  適用されること、`R` で再接続/再取得できることを追記する。
- `Go to Path` 入力では:
  - SSH モード: 絶対/相対リモートパス、`~`、同一接続先の `ssh://` URI を受け付ける。候補補完もバックエンドの `list_directory` を非同期に利用する。
  - 別スキーム/別ホストはエラー通知（「SSH モードでは別ホストへ切替できません。
    新しい tmado を起動してください」）。
- 起動時のタイトル/ステータスやタスク説明で SSH 接続先が分かるようにする。
- 既存のキー操作（`e`, `Enter`, `R`, タスク画面, マウス, Guide 等）は変更しない。
  SSH モードでも同じ操作感でリモートを操作できることを重視する。

## 10. セキュリティ

- パスワード・秘密鍵・エージェント転送の設定を tmado 内に持たない。
  OpenSSH の設定と agent をそのまま使う。`StrictHostKeyChecking` を
  自動で無効化しない。`BatchMode=yes` で TUI 内の対話認証を禁止する。
- 接続先文字列は空白や `-` 始まりを検証し、`ssh` のオプションとして解釈されないようにする。
- SFTP 系の操作はシェルを介さない。シェル実行が必要な端末/エディタ/アクションは
  `shell_quote` でパス・引数をエスケープし、ユーザー設定コマンドのみを実行する。
- リモート権限は SSH ユーザーの権限に従う（追加のサンドボックスは提供しない）。

## 11. エラー・失敗時の扱い

- 接続失敗: 起動前にエラー終了（`ssh <dest>` で事前確認する案内）。
- 認証/ホスト鍵エラー: OpenSSH の stderr を要約して通知。
- 操作中切断: 通知＋`R` で再接続。一覧は前回内容を保持し、無理に空にしない。
- SFTP の権限エラー/存在しないパス: 既存の通知レベルに合わせてエラー表示。
- 画像ダウンロード上限超過: Preview にエラーメッセージを表示（アプリは継続）。
- リモート実行コマンド失敗: 既存のタスク `Failed` / 通知に stderr を含める。
- `q` 終了時は SFTP セッション・端末子プロセスをクリーンアップする。

## 12. テスト計画

### 12.1 共通・単体

- URI/`--ssh` パーサ:
  - `user@host`, `host:port`, `user@host:port`, IPv6/エイリアス、`~`、空白/日本語パス。
  - `-` 始まりの接続先拒否、`--ssh` と `--onedrive-auth` の排他。
  - 同一ホストの `ssh://` 再指定、別ホスト/ローカルパスの拒否（SSH モード）。
- SSH オプション引数:
  - `--ssh-option KEY=VALUE` の複数指定・`--ssh-arg` の attached/フラグ・
    `--ssh-config`/`--ssh-identity`/`--ssh-jump` の展開と検証（`--` 始まり以外の
    `--ssh-arg`、不正キー、NUL/改行、非 SSH モード指定の拒否）。
  - CLI → 設定 → 既定値の順序で `ssh` コマンド列へ反映され、
    全サブプロセス（SFTP/事前確認/端末/監視）で同一オプションが使われること。
  - destination の `user@host:port` と `User`/`Port` オプションの優先順位。
- Location 解決:
  - SSH 相対/絶対パスが `std::fs` を呼ばずバックエンドへ渡ること。
  - ローカル/OneDrive/rclone の既存 `navigate_to` 回帰。
  - `supports_local_watch` による watcher 無効化。
- `SshBackend`（SFTP クライアントをモック/インメモリ実装に差し替え）:
  - attrs → `FileMetadata`（通常ファイル/ディレクトリ/symlink/壊れた symlink/mtime/size）。
  - `list_directory` が per-entry stat を増やさないこと。
  - `read_file` / `read_range`（offset/length/EOF）/ `write_file` / `delete_file`。
  - `calculate_hash` がローカル BLAKE3 と一致。
  - SFTP エラーコード → anyhow メッセージ。
  - プールの同時要求、冪等操作の 1 回再接続、write/delete の非自動リトライ。
- コマンド生成（`ssh` を実行せず引数と文字列を検証）:
  - SFTP 起動引数（`-T`, `BatchMode=yes`, `-s <dest> sftp`）。
  - 端末/エディタ/アクションの `ssh -tt` とリモート cwd、`shell_quote` の
    空白・`'`・`$()`・`;` 等のエスケープ。
  - ローカル PTY の cwd にリモートパスを設定しないこと。
  - デタッチ/キャンセルでローカル `ssh` 子プロセスが終了すること。
- Preview:
  - SSH で Remote 設定（delay/prefetch=0）が選ばれる。
  - `max_preview_download_bytes` 超過時に `read_file` を呼ばずエラー表示。
  - `read_range` による zip/tar プレビュー。
  - 画像キャッシュのスコープ分離/ロケーション切替時 clear。
- キャッシュ:
  - ローカルと SSH、別ホストで同一仮想パスのハッシュが混ざらない。
- 検索/重複:
  - モック SFTP バックエンドで検索・重複探索・キャンセル・最大サイズスキップ。
- UI/Guide:
  - Information の `Backend: SSH user@host` 表示、SSH モードの GoTo エラー。
- リモート監視ヘルパー（ssh スタブ/擬似イベントで検証）:
  - `watch_mode` の設定値（off/auto/inotify/python/poll）と auto の方式選択。
  - ヘルパー出力のイベントが現在ディレクトリの `FileChanged`・Preview 無効化・
    デバウンス済み refresh に変換されること。
  - 監視対象外パス、ディレクトリ移動での再開、ヘルパー異常終了・接続断での
    警告と停止、古い監視からの通知の破棄。
  - `off` 時に追加の SSH exec プロセスを起動しないこと。

### 12.2 統合・手動確認

- `cargo test` は外部 SSH サーバーなしで完結させる（モック SFTP / 純粋関数テスト）。
- オプションの手動/CI 統合テスト（環境変数や `#[ignore]`）:
  - ローカル `sshd` またはコンテナ上の OpenSSH に対して、
    一覧 → Preview（テキスト/画像/アーカイブ）→ 編集 → アクション →
    検索・重複探索 → キャンセル → デタッチ/再アタッチ → `R` 再接続。
- `ssh` の PATH スタブ（一時ディレクトリでリモートコマンドを実行するスクリプト）で、
  UI からの端末/エディタ/アクションがリモート側 cwd とパスで動くことを確認できる。

## 13. MVP の範囲と対象外

### 対象

- `--ssh` / `ssh://` による単一リモートホストへの接続と起動時事前確認。
- SFTP による一覧・メタデータ・読み込み（部分読み込み含む）・書き込み・削除・ハッシュ。
- 既存 TUI の閲覧・Preview・画像/テキスト/アーカイブ・Edit（リモートエディタ）・
  端末（リモートシェル）・設定アクション（リモート実行）・検索・重複探索。
- SFTP の transport error 時の再接続と `R` による再取得、監視停止時の通知、
  ローカル watcher の無効化。
- オプションのリモート監視ヘルパー（`watch_mode`、既定 `off`）。
- スコープ付き重複キャッシュ、リモート実行の安全なクォート。
- Guide/Information/ステータスの SSH 接続先表示。

### 将来拡張（今回対象外）

- 複数 SSH ホストの同時接続・セッション切替、ローカル↔SSH の同時切替。
- リモートサーバー上の tmado デーモン/補助サーバーモード。
- ファイルのダウンロード/アップロード進捗 UI、ストリーミングコピー、
  再帰削除、mkdir/rename/chmod/chown。
- 再帰的なリモート監視、ローカル `notify` と同等のきめ細かなイベント、
  inotify を利用できない環境向けの専用バイナリアップロード。
- ControlMaster の tmado 自動管理、ポートフォワーディング UI、SFTP 以外の転送方式。
- プロファイル管理 UI、TUI 内パスワード入力。
