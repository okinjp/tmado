# バックエンド抽象化とユーザー定義 Action 設計

## 目的

- OneDrive / rclone / SSH などではローカルの `cp` / `mv` / `rm` シェルコマンドを
  そのまま使えないため、バックエンド非依存のファイル操作方法を定義する。
- ユーザー定義 Action を「どこまで自由にするか」の線引きを決め、
  クラウドでも安全に動く組み込み操作と、ローカル/SSH 向けのシェル Action を
  明確に分離する。
- 既存の Action 設定（`command` テンプレート、ショートカット、confirm、bulk、
  elevation、interactive）を壊さずに拡張する。

## 1. 現状調査

| 箇所 | 現状 | 問題 |
|---|---|---|
| `StorageBackend` (`core/mod.rs`) | `list_directory` / `get_metadata` / `read_file` / `read_range` / `write_file` / `delete_file` / `calculate_hash` 程度 | mkdir / rename / move / recursive copy / recursive delete / POSIX 権限変更がない |
| `delete_file` | ファイル1件の削除のみ | ディレクトリ削除・再帰削除・移動・コピーを表現できない |
| `copy_between_backends` | 全データを `read_file` でメモリへ載せ `write_file` | 大きなファイルでメモリ消費が大きい。再帰コピー・移動・進捗・キャンセルがない |
| `ActionRunner` | `command` 文字列のプレースホルダ置換のみ | コマンドはシェル前提。OneDrive/rclone では仮想パスを `cp`/`mv`/`rm` に渡しても動かない |
| 既定 Action (`default_actions`) | `Copy (cp)` / `Move (mv)` / `Remove (rm)` / `Chmod` / `Chown` がシェルコマンド | OneDrive/rclone で実行するとローカルシェルが仮想パスを操作しようとして失敗する。SSH では偶然リモートシェルで動くが、バックエンド仕様に依存 |
| Action 実行 (`App::execute_action_task`) | 常にローカルシェルまたは SSH リモートシェルを起動 | バックエンドのネイティブ機能を利用できない。サーバー側コピー（rclone/OneDrive）もできない |
| Action 設定 (`ActionConfig`) | すべて `command: String` 必須 | バックエンド操作を設定する表現がない |
| ActionMenu / ショートカット | すべての設定 Action を無条件に有効表示 | シェル非対応バックエンドでも実行可能に見える |
| SSH `StorageBackend` | `delete_file` は SFTP REMOVE、write は SFTP 書き込み | rename/mkdir/rmdir/copy/recursive delete 未実装 |
| OneDrive / rclone | 読み書き・削除 API は一部あるが、移動/コピー/フォルダ作成 API 未実装 | バックエンド操作タスクから利用できない |
| マーク済み削除 | 現在は `App::delete_marked` 直実行（別設計で `TaskKind::DeleteFiles` 化を検討中） | バックエンド操作抽象化と Task 化を揃える必要がある |

## 2. 基本方針

### 2.1 シェル文字列をバックエンド操作へ自動変換しない

`cp -r {0} {1}` のような文字列を解析して OneDrive API 呼び出しへ変換する方式は採用しない。

- シェル構文・フラグ・パイプ・複合コマンドを正しく解釈するのは非現実的。
- 変換ミスが破壊的操作（削除・上書き）につながる。
- バックエンドごとに意味が異なる（OneDrive のコピーは非同期ジョブ、rclone は CLI、
  SFTP はクライアント側ストリームなど）。

代わりに、Action を以下の2種類に明確に分ける。

| Action 種別 | 対象バックエンド | 内容 |
|---|---|---|
| **Backend Operation Action**（新規・既定） | 全バックエンド（能力に応じて無効化） | `copy` / `move` / `rename` / `mkdir` / `delete` / `chmod` / `chown` など抽象化された操作 |
| **Shell Action**（既存） | Local / SSH のみ | 任意のシェルコマンド。`elevation` / `interactive` / `bulk` / `separator` を利用可能 |

### 2.2 ユーザー定義の範囲

ユーザーに許可する自由度を次のように区切る。

- **許可する**:
  - Backend Operation の選択（`operation = "copy"` 等）
  - Action の表示名、ショートカット、`confirm`、対象バックエンドの限定/公開
  - 操作オプション（上書き方針、再帰削除の許可など、操作ごとに定義した安全な項目）
  - 固定入力フィールドのデフォルト値・ラベル上書き（必要な範囲）
  - Shell Action の任意コマンドテンプレート（Local/SSH 限定）
- **許可しない（MVP）**:
  - 任意のシェル文字列を OneDrive/rclone 用に解釈・変換する機能
  - バックエンド操作を自由なスクリプト/プラグインで拡張する機能
  - バックエンド内部の生コマンド（rclone の任意サブコマンド等）を直接埋め込む設定
  - 暗黙の上書き削除（上書きは明示オプション、既定はエラー）
- **将来検討**:
  - 複数の Backend Operation を並べた宣言的ワークフロー（例: copy → verify）
  - ユーザー定義の複合アクション（シェルステップとバックエンド操作の混在）
  - プラグイン機構は提供しない（セキュリティ・全バックエンド互換性の観点）

### 2.3 busybox 同梱・サンドボックス案の評価

検討案として busybox を同梱し、サンドボックス内で POSIX コマンドを抽象化する案は
採用しない。

- busybox バイナリの同梱でサイズ・アーキテクチャ対応・更新保守のコストが増える。
- OneDrive / rclone の操作は最終的に Graph API / rclone CLI のネイティブ呼び出しが
  必要であり、busybox だけではクラウド操作を解決できない。
- サンドボックスで特権昇格（sudo）を行うと、権限境界の設計が複雑になり、
  ユーザー環境の sudo ポリシーとも整合しにくい。
- ローカル/SSH で特権実行が必要な POSIX 操作は、後述 §4.4 のように
  **内部で固定の POSIX コマンドへ変換して既存の sudo PTY 経路で実行する**方が
  小さく安全に実現できる。

## 3. バックエンド操作抽象化

### 3.1 能力（Capabilities）

バックエンドごとに実装可能な操作を宣言する。

```rust
#[derive(Clone, Debug, Default)]
pub struct BackendCapabilities {
    pub shell: bool,              // 任意シェル実行が可能（Local / SSH）
    pub posix_metadata: bool,     // mode / uid / gid
    pub create_dir: bool,
    pub rename: bool,
    pub copy: bool,               // ファイル/ディレクトリのコピー
    pub move_items: bool,         // 移動（同一バックエンド内）
    pub recursive_delete: bool,
    pub chmod: bool,
    pub chown: bool,
    /// POSIX シェル経由の一時特権昇格（sudo）が利用可能。
    /// Local / SSH のみ true。OneDrive / rclone は false。
    pub elevation: bool,
}
```

`StorageBackend` に `fn capabilities(&self) -> BackendCapabilities` を追加。
既定はすべて false（未実装を安全側に倒す）。

バックエンド別の想定:

| Backend | shell | copy/move/rename/mkdir/delete | POSIX chmod/chown | 備考 |
|---|---:|---:|---:|---|
| Local | true | 実装 | 実装 | `elevation=true`。`tokio::fs` / `spawn_blocking`、メタデータ保持可 |
| SSH (SFTP) | true | 実装 | 実装（`SETSTAT`） | `elevation=true`（リモート sudo）。copy は SFTP 読み書き |
| rclone | false | 実装 | false | `elevation=false`。`rclone` CLI を引数配列で実行（詳細は §11） |
| OneDrive | false | 実装 | false | `elevation=false`。Graph API の copy / move / delete / mkdir。copy は非同期監視（詳細は §11） |

### 3.2 操作インターフェース

既存の低レベルメソッドは維持しつつ、高レベルの操作を追加する。
未対応バックエンドは `UnsupportedOperation` エラーを返す（UI は capabilities で事前に無効化）。

```rust
pub struct FileOperationContext<'a> {
    pub progress: Option<&'a mut dyn FnMut(u64, u64, String)>, // 実装時は channel 等
    pub cancel: CancellationToken,
}

pub struct CopyOptions {
    pub overwrite: bool,
    pub recursive: bool,
}

pub struct MoveOptions {
    pub overwrite: bool,
}

pub enum BackendOperationKind {
    Copy,
    Move,
    Rename,
    Mkdir,
    Delete,
    Chmod,
    Chown,
}

#[async_trait]
pub trait StorageBackend {
    // 既存...
    fn capabilities(&self) -> BackendCapabilities { BackendCapabilities::default() }

    async fn create_dir(&self, path: &Path, recursive: bool) -> Result<()>;
    async fn rename_entry(&self, from: &Path, to: &Path, overwrite: bool) -> Result<()>;
    async fn delete_entry(&self, path: &Path, recursive: bool) -> Result<()>;
    async fn copy_entry(
        &self,
        src: &Path,
        dest: &Path,
        options: &CopyOptions,
        ctx: &FileOperationContext<'_>,
    ) -> Result<()>;
    async fn move_entry(
        &self,
        src: &Path,
        dest: &Path,
        options: &MoveOptions,
        ctx: &FileOperationContext<'_>,
    ) -> Result<()>;
    async fn set_mode(&self, path: &Path, mode: u32, recursive: bool) -> Result<()>;
    async fn set_owner(&self, path: &Path, uid: Option<u32>, gid: Option<u32>, recursive: bool) -> Result<()>;
}
```

- 再帰コピー/移動/削除の進行はバックエンド実装内で `progress` と `cancel` を確認する。
- 既存の `read_file` / `write_file` は小さいプレビュー用として残す。
  コピーはストリームまたはネイティブ API を使い、ファイル全体をメモリへ載せない。
- Local:
  - `copy_entry`: ファイルは `tokio::fs::copy` 相当、ディレクトリは再帰。
  - `rename_entry` / `move_entry`: `rename`（同一 FS）、上書き方針を事前チェック。
  - `delete_entry`: recursive=false はファイル/空ディレクトリ、true は再帰削除。
  - chmod/chown は Unix で mode/uid/gid を設定。再帰対応。
- SSH:
  - mkdir/rename/delete は SFTP コマンド追加（MKDIR / RENAME / RMDIR / REMOVE）。
  - copy は SFTP で chunk 読み書き。必要なら同一 SSH 接続内でキャンセル確認。
  - chmod/chown は SFTP v3 SETSTAT（permissions / uidgid）を追加した場合のみ対応。
- rclone:
  - `rclone copy` / `moveto` / `delete` / `deletefile` / `mkdir` を
    `Command` の引数配列で実行し、シェルを介さない。
  - `--ignore-existing` 等で overwrite=false を表現。進捗は rclone の `--stats` ではなく
    ファイル単位でカウントするか、まずは件数進捗でよい。
- OneDrive:
  - mkdir: `POST /children`、delete: `DELETE`（フォルダは再帰削除されるか事前確認）、
    move/rename: `PATCH` で parentReference/name 更新。
  - copy: Graph の copy API（非同期 monitor URL を polling）。進捗は 0/1 または
    polling 状態をメッセージ表示。
  - 上書き・同名衝突は API エラーをそのまま分かりやすく通知。
- 共通エラー:
  - `Unsupported`（capability なし）、`AlreadyExists`（overwrite=false）、
    `PermissionDenied`、`NotFound`、`Cancelled` を型付きエラーに整理し、
    UI の無効理由/エラー通知に利用する。

### 3.3 宛先パスと選択項目

- Action 実行時の選択は現在のビューに応じて決定する:
  - Explorer: `selected_paths` が非空ならそれら、なければ現在選択行。
  - Duplicates: `marked_paths`（Paths フォーカス時）。
  - Search Results: 選択結果は 1 件（複数選択は未対応でもよい）。
- 宛先は入力フィールド（`destination` 等）から受け取り、相対パスは現在の
  `current_dir` 基準で解決する。OneDrive/rclone の仮想パスも同じ規則。
- 同一バックエンド内の操作を対象とする。異なるバックエンド間のコピー/移動
  （例: Local → OneDrive）はパス URI の扱いとストリーミング転送が必要なため将来拡張。
- 操作前の検証:
  - 宛先が自分自身の配列内・子孫（ディレクトリを自身の中へコピー等）でないこと。
  - `rename`/`mkdir` は単一選択のみ、`copy`/`move` は複数選択時は宛先が既存ディレクトリ。
  - `overwrite=false` で宛先が存在する場合は実行前または実行時にエラー。

## 4. Action 設定の拡張

### 4.1 設定形式（後方互換）

既存の `command` ベース設定は `kind = "shell"` としてそのまま有効にする。
新しいバックエンド操作は `operation` 指定で表す。

```toml
# 既存のシェル Action（Local / SSH のみ）
[[actions]]
name = "Convert to WebP"
command = "convert {0} {0}.webp"
shortcut = "w"
confirm = false
bulk = false
elevation = "optional"
interactive = false

# 新しい Backend Operation Action（全バックエンド）
[[actions]]
name = "Copy"
operation = "copy"
shortcut = "c"
confirm = true
overwrite = false
# 対象バックエンドを明示的に限定する場合（省略時は capability で自動判定）
# backends = ["local", "ssh", "rclone", "onedrive"]

[[actions]]
name = "Move"
operation = "move"
shortcut = "m"
confirm = true
overwrite = false

[[actions]]
name = "Delete"
operation = "delete"
shortcut = "x"
confirm = true
recursive = true

[[actions]]
name = "New Folder"
operation = "mkdir"
shortcut = "n"

[[actions]]
name = "Rename"
operation = "rename"
confirm = true

[[actions]]
name = "Chown"
operation = "chown"
confirm = true
elevation = "optional"   # 通常はネイティブ操作、必要な実行だけ sudo
```

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ActionKind {
    #[default]
    Shell,
    BackendOperation,
}

pub enum BackendOperationAction {
    Copy { overwrite: bool },
    Move { overwrite: bool },
    Delete { recursive: bool },
    Mkdir,
    Rename,
    Chmod { recursive: bool },
    Chown { recursive: bool },
}

pub struct ActionConfig {
    // 既存...
    pub name: String,
    pub shortcut: Option<char>,
    pub confirm: bool,

    // Shell Action 用（既存）
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub bulk: bool,
    #[serde(default)]
    pub separator: String,
    #[serde(default)]
    pub elevation: ElevationMode,
    #[serde(default)]
    pub interactive: bool,

    // Backend Operation Action 用（新規）
    #[serde(default)]
    pub operation: Option<BackendOperationAction>,
    #[serde(default)]
    pub backends: Vec<BackendKind>, // 省略時は capability 自動判定
}
```

- `operation` が指定されていれば Backend Operation、未指定なら従来の Shell Action。
- 設定検証:
  - Shell Action は `command` 非空必須。`interactive` / `bulk` / `separator` は
    Shell Action でのみ有効。
  - `elevation` は Shell Action / Backend Operation の両方で共通に指定できる
    （§4.4）。Backend Operation で `elevation` を使う場合は、対象バックエンドの
    `capabilities().elevation` が必要。`interactive` は Backend Operation では
    特権実行時に自動で PTY を使うため指定不要（指定時は警告して無視）。
  - Backend Operation で `command` / `bulk` を指定した場合は警告して無視
    （MVP は警告 + 無視で後方互換）。
  - 不明な `operation` は警告してその Action を無効化。
  - 同じショートカットの重複は警告。組み込みキー（`x` 等）との衝突は組み込みを優先。
- **既定 Action の移行**:
  - 既定の Copy / Move / Remove は Backend Operation に置き換える。
  - Chmod / Chown は capability 対応バックエンド（Local、将来 SSH）でのみ有効。
  - 旧設定ファイルに残る `command = "cp ..."` は互換のため Shell Action として
    読み込むが、OneDrive/rclone では無効（理由表示）となる。
- **既定 Action を残したまま追加できる `[[extra_actions]]`**:
  - 現状 `[[actions]]` を1つでも書くと既定 Action 一覧が丸ごと置き換わるため、
    サンプル Action を1つ追加するだけでも Copy/Archive/Symlink 等が消えてしまう。
  - `Config` に `#[serde(default)] pub extra_actions: Vec<ActionConfig>` を追加し、
    読み込み後に `actions` の後ろへ連結する。`[[actions]]` の置換互換は維持し、
    サンプルの Shell Action は `[[extra_actions]]` で追記する。

### 4.2 操作ごとの入力フィールド

Backend Operation は固定の入力スキーマを持ち、ActionForm がそれを描画する。
Secret 入力は不要。宛先パス等は通常のテキスト入力。

| operation | 入力フィールド | 選択要件 |
|---|---|---|
| `copy` / `move` | `destination`（相対/絶対パス、既定は現在ディレクトリ） | 1件以上。複数時は宛先ディレクトリ必須 |
| `rename` | `new_name`（パス区切り禁止） | 1件のみ |
| `mkdir` | `name`（作成するディレクトリ名） | 選択なしでも可 |
| `delete` | なし（確認は `confirm`） | 1件以上 |
| `chmod` | `mode`（8進数 3〜4桁、例: `0644`） | 1件以上 |
| `chown` | `owner`, `group`（名前または数値、空可） | 1件以上 |

- ActionForm のプレビューはシェルコマンドではなく操作サマリーを表示:
  - `Copy 3 items -> /home/user/backup`
  - `Delete 12 marked files (recursive)`
  - `Rename "a.txt" -> "b.txt"`
- `confirm = true` の場合は実行前に既存の確認画面（ActionForm）を開く。
  破壊的操作（delete / overwrite）は既定で `confirm = true` を推奨。
- 入力値はシェルへ渡さない。バックエンド API / 引数配列へ直接渡す。

### 4.3 ActionMenu の能力判定

- `ActionMenu` 生成時、現在の `app.backend.capabilities()` と `ActionConfig.backends` を
  照合し、実行できない Action は無効表示（グレー）にする。
  - 無効理由例:
    - `Shell action is not available on OneDrive`
    - `Chmod is not supported on this backend`
    - `Elevation is not supported on this backend`
    - `Rename requires exactly one selected item`
- ショートカット経由でも同じ判定を行い、無効な Action は実行しない。
- disabled の理由を ActionMenu の既存 `disabled_reason` に載せる。

### 4.4 共通操作での一時特権昇格（二重定義の回避）

`chown` / `chmod` のように「通常はバックエンド権限で実行できるが、環境によっては
sudo が必要」な操作を、通常用 Action と sudo 用 Shell Action の二重定義にしない。
`elevation` を Action 種別をまたぐ共通オプションとして扱い、**1つの Action 定義**から
実行時に通常経路 / 特権経路を選ぶ。

```toml
# 1つの定義で、通常はバックエンド API、必要なときだけ sudo を使う
[[actions]]
name = "Chown"
operation = "chown"
confirm = true
elevation = "optional"   # none | sudo | optional
```

- `elevation = "none"`（既定）: 常にバックエンドのネイティブ操作。
- `elevation = "sudo"`: 常に特権経路。`capabilities().elevation == false` の
  バックエンドでは ActionMenu で無効（理由表示）。
- `elevation = "optional"`: ActionForm に既存の `Run with sudo` トグルを表示し、
  実行ごとに選択（既定OFF、実行/キャンセル後リセット）。
  - `capabilities().elevation == false` のバックエンドではトグルを出さず通常実行のみ。
- ActionForm のバッジ・コマンド/操作プレビューは Shell Action と同じく
  `[sudo optional]` / `[sudo]` と選択状態を表示する。

#### 実行経路の選択

| 条件 | 実行方式 | Task 種別 |
|---|---|---|
| 特権不要 / `optional` でOFF | バックエンドのネイティブ操作（`copy_entry` / `set_owner` 等） | `TaskKind::FileOperation`（非対話・詳細進捗・キャンセル） |
| `sudo` / `optional` でON、Local または SSH | 固定の POSIX コマンド＋`sudo --` を PTY 上で実行する特権アダプタ | PTY 付き FileOperation（Terminal で sudo プロンプト入力可） |
| 特権要求あり、OneDrive / rclone（`elevation=false`） | 実行不可（`Sudo` は無効化、`Optional` は通常経路のみ） | — |

#### 特権アダプタ（Local / SSH のみ）

- 操作を内部で以下の安全なコマンドへ変換し、シェルクォートした引数で実行する。
  ユーザーがコマンド文字列を書く必要はない。

| Operation | 特権実行コマンド（概念） |
|---|---|
| `copy` | `sudo -- cp -a -- <sources...> <dest>`（overwrite=false なら事前確認/`cp -n` 相当） |
| `move` | `sudo -- mv -- <sources...> <dest>` |
| `rename` | `sudo -- mv -- <src> <dest>` |
| `mkdir` | `sudo -- mkdir -p -- <path>` |
| `delete` | `sudo -- rm -f -- <files...>` / recursive は `rm -rf --` |
| `chmod` | `sudo -- chmod [-R] <mode> -- <paths...>` |
| `chown` | `sudo -- chown [-R] <owner>[:<group>] -- <paths...>` |

- コマンドは `sh -c` ではなく `Command` の引数配列または `shell_quote` 済み文字列で
  組み立て、ユーザー入力のパス・名前をシェル解釈させない。
- Local はローカル PTY、SSH は `ssh -tt` 経由の PTY で実行し、既存の
  `sudo` プロンプト表示・キー入力・出力末尾取得・TaskFailure 詳細・
  プロセスグループ kill をそのまま利用する。
- パスワードは tmado が保持・引数渡し・ログ出力しない（既存 §対話 Action と同じ）。
  sudo の timestamp キャッシュは OS / リモート sudoers に従い、tmado は `sudo -k` を
  自動実行しない。`elevation = "optional"` の通常実行では sudo を呼ばないため、
  毎回パスワードを要求しない。
- 特権アダプタの進捗は外部コマンドの出力からはファイル単位で取れないため、
  Task Details の進捗は粗い表示（Running / finished / error tail）とする。
  非特権のネイティブ経路は従来どおり詳細進捗・キャンセルを使う。
- SSH でリモートに `sudo` が無い/許可されていない場合は、コマンド失敗を
  終了コードと端末出力末尾付きで TaskFailure に表示する。

#### なぜ二重定義が不要になるか

- ネイティブ操作の `set_owner` が権限不足で失敗した場合、ユーザーは同じ
  `Chown` Action を開き直し、`optional` トグルを ON にして再実行するだけでよい。
- sudo 用の別 Action（`command = "sudo chown ..."`）を用意する必要がない。
- 逆に、任意のシェル処理（例: `sudo systemctl restart`）は従来どおり Shell Action の
  `elevation` を使う。Backend Operation と Shell Action の両方で
  `ElevationMode` の UI/PTY/通知の実装を共有する。

### 4.5 初期提供する Shell Action の例

Backend Operation へ移行した後も、ユーザーが Shell Action を設定する際のヒントになる
初期 Action を 1〜2 個用意する。いずれも `backends = ["local", "ssh"]` を明示し、
OneDrive/rclone では ActionMenu に無効理由付きで表示されるようにする。

#### 既定で有効にする例（2個）

1. **Archive (tar.gz)**
   - `command = "tar -czf {0}.tar.gz -- {0}"`
   - `confirm = true`, `bulk = false`, `backends = ["local", "ssh"]`
   - 選択項目の隣に `.tar.gz` を作る。`{0}` の基本、シェル Action、バックエンド限定の例。
   - `tar` は Unix 系 Local/SSH で一般的。既存アーカイブを上書きし得るため confirm あり。
2. **Create symlink**
   - `command = "ln -s {0} {1:link path}"`
   - `confirm = true`, `bulk = false`, `backends = ["local", "ssh"]`
   - `{1:label}` の引数フィールドと confirm の例。POSIX の `ln` のみで動く。
   - リンク先パスの入力は ActionForm のフィールドとして表示される。

#### 設定サンプルにコメントで載せる応用例

`Convert to WebP` は外部ツール依存があるため既定有効にせず、生成される設定サンプル
（§4.6）および `tmado.toml.sample` にコメント例として載せる。

```toml
# [[extra_actions]]   # 既定 Action を残したまま追加
# name = "Convert to WebP"
# command = "magick {0} {0}.webp"   # ImageMagick 7。古い環境では convert
# confirm = false
# bulk = false
# backends = ["local", "ssh"]

# 発展例:
# Deploy (sudo): command = "systemctl restart myapp", elevation = "optional", interactive = true
# Bulk convert:  command = "convert {0} {0}.webp", bulk = false  # per-file repetition
# ffmpeg scale:  command = "ffmpeg -i {0} -vf scale={1:width:-2} {2:output}", bulk = false
```

既定 Action の Copy / Move / Delete / Chmod / Chown は Backend Operation に移行し、
Shell Action の既定例は Archive と Create symlink の 2 個に絞る。
OneDrive/rclone では ActionMenu に無効理由付きで表示される。

### 4.6 初回起動時のユーザー設定サンプル生成

ユーザー設定ファイルがまだ無い初回起動時に、ユーザー設定（XDG または `~/.config/tmado/config.toml`）
へサンプルを自動生成できるようにする。ユーザーが各設定項目と Action の書き方を
すぐ確認できるようにすることが目的。

#### 生成条件

- 通常の TUI 起動時（`--onedrive-auth` 等の補助 CLI では行わない）。
- `--config` が明示されていない。
- カレントにプロジェクト設定 `tmado.toml` が存在しない。
- ユーザー設定ファイルが存在しない。
- ユーザー設定パスが解決できる（XDG_CONFIG_HOME または HOME がある）。
- 上記条件を満たさない場合・作成失敗時は何も上書きせず、起動を継続する
  （権限エラー等は warning ログのみ。設定が無くてもデフォルトで動作する）。
- 既存ファイルは絶対に上書きしない。書き込みは一時ファイル + `create_new`/rename で
  原子的に行い、途中失敗で壊れたファイルを残さない。
- テスト・CI で実 HOME を汚さないよう、環境変数 `TMADO_NO_CONFIG_SAMPLE=1` で無効化可能にする。
  生成ロジックはパスを引数に取る純粋な関数としてテストする。

#### ファイル内容: 初期値+コメント化サンプル

**推奨は「全設定をコメントで初期値表示し、動作はコード既定のまま」**とする。
アクティブな初期値を大量に書き出すと、将来の tmado 更新で既定値・既定 Action が
変わってもユーザーファイル側が固定されてしまうため。ファイルヘッダーで
「`#` を外した項目だけが有効。コメント中の値は現在の既定値」と明記する。

```toml
# tmado user configuration sample (generated on first launch)
# Uncomment a line to override the built-in default.
# Existing file is never overwritten by tmado.

# --- General ---
# theme_color = "Yellow"
# confirm_quit = true
# reverse_scroll = false
# show_hidden = false
# show_dotdot = true
# show_current = true
# duplicate_preview = true
# image_scale_mode = "FitAll"
# image_background = "Checkerboard"
# editor_command = "vim"

# --- Preview ---
# [preview]
# max_size = 1048576
# protocol = "auto"
# delay_ms = 100
# loading_animation = true
# ...

# --- Tasks / Input / Storage ---
# [tasks]
# max_concurrent = 2
# ...
# [storage.ssh]
# watch_mode = "off"

# --- Actions ---
# Built-in actions (no config needed):
#   Copy / Move / Delete / Chmod / Chown  (backend operations)
#   Archive (tar.gz) / Create symlink      (POSIX shell actions; Local/SSH only)
#
# Add an example without replacing built-ins:
# [[extra_actions]]
# name = "Convert to WebP"
# command = "magick {0} {0}.webp"
# confirm = false
# bulk = false
# backends = ["local", "ssh"]
#
# Defining [[actions]] replaces the entire built-in action list.
```

#### 設定のマージ規則との整合

- 生成ファイルはコメントだけなので、そのまま読み込むと `Config::default()` と
  同じ動作になり、将来の既定値変更も自動で反映される。
- `[[extra_actions]]` をコメント解除すると既定 Action を残したまま追加できる。
- `[[actions]]` をコメント解除した場合は従来どおり Action 一覧を置き換えるため、
  テンプレートのコメントで明示する。
- `tmado.toml.sample` と生成テンプレートは同じ内容を維持する（埋め込みテンプレート
  ファイルをバイナリへ `include_str!` し、テストで主要項目・初期値の一致を確認）。

#### テスト

- 一時 HOME/XDG で未作成時に期待パスへ生成され、主要セクション・コメント例・
  ヘッダーが含まれること。
- 2回目の起動で既存ファイルが上書きされないこと（内容変更後も不変）。
- `--config` 指定・プロジェクト `tmado.toml` あり・既存ユーザー設定あり・
  HOME/XDG なし・書き込み不可では生成されず、起動エラーにならないこと。
- 生成ファイルがそのまま `Config::load` でデフォルト設定として解釈できること。
- `[[extra_actions]]` を有効にすると既定 Action が残ったまま追加されること。
- 通常の `App::new` テストが実 HOME にファイルを作らないこと。

## 5. 実行タスクと結果

- Backend Operation は `TaskManager` の組み込みタスクとして実行する。

```rust
pub enum TaskKind {
    // 既存...
    FileOperation {
        operation: BackendOperationKind,
        sources: Vec<PathBuf>,
        destination: Option<PathBuf>,
        args: FileOperationArgs, // mode, owner, group, recursive, overwrite
    },
}
```

- `TaskData` に操作結果（成功/失敗パス、移動元/先など）を追加し、
  `TaskUpdate::Progress` でファイル単位またはバイト単位の進捗を送る。
- キャンセルは `CancellationToken` をバックエンド操作へ渡し、可能な範囲で即時中断。
- 失敗は TaskFailure に詳細（失敗パス、原因、未完了件数）を入れ、
  Task Details / StatusBar 通知へ表示する。
- 完了後:
  - 現在ビューを非同期 Directory Loader で再取得（`app.refresh().await` を直接呼ばない）。
  - 選択・マーク・Duplicates 一覧を結果に応じて更新する。
  - 削除操作は既存のマーク済み削除タスク設計（`DeleteFiles` / `FileOperation::Delete`）と
    共通化する。スマートマークは Backend Operation ではなく既存の `SmartMark` Task のまま。
- 権限と昇格:
  - OneDrive/rclone はバックエンドの認証権限で実行（`elevation` は非対応）。
  - Local/SSH の Backend Operation は通常はネイティブ API で実行し、`elevation` が
    指定された実行だけ §4.4 の特権アダプタ（PTY + sudo）を使う。
  - 非特権失敗時に同じ Action の `optional` トグルを ON にして再実行できる。
    特権経路の実行は PTY 付き Task として Terminal へアタッチ可能にする。

## 6. 複数バックエンド横断の Search / Dedup / Bulk Action

複数のバックエンド（Local / SSH の複数接続先 / rclone / OneDrive）を対象に
Search や Dedup を実行できるようになった場合に備え、結果パス・バルク実行・
シェル Action の境界を先に定義しておく。

### 6.1 スコープ付きパスとロケーション

現在の検索結果・重複結果・マークは単なる `PathBuf` で、同一の `/home/user/a` が
Local と SSH で衝突する。横断実行では `LocationId` で包む。

```rust
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocationId(pub String); // scope_id: "local", "ssh://user@host:22", "rc://remote", "od://"

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScopedPath {
    pub location: LocationId,
    pub path: PathBuf,
}
```

- `App` に `LocationRegistry`（`LocationId -> LocationHandle { backend, label, spec/home, ... }`）を置き、
  `active_location` を別に持つ。SSH は接続先ごとに独立したバックエンドインスタンスを持つ。
- `FileMetadata` の `path` は各バックエンド内の仮想パスのまま。
  検索結果・重複結果・マーク集合は `ScopedPath` を使う。
  - `TaskData::Search` / `TaskData::Duplicates` / `TaskData::Deleted` も `ScopedPath` 化。
  - `selected_paths` / `marked_paths` も `HashSet<ScopedPath>` にする。
- UI の一覧表示は `Local: /a/b` / `SSH host: /a/b` のようにロケーションラベルを
  併記（狭い画面では短縮）。Preview / FileInfo / Edit / Action は `ScopedPath.location`
  からバックエンドと接続設定を解決する。
- Search Results の「位置へジャンプ」は対象 `LocationId` を active に切り替え
  （必要なら接続を再利用/再接続）、そのバックエンドでパスを選択する。
- `open_task_at` で別ロケーションの Terminal を開く場合も、LocationRegistry から
  該当バックエンド/接続情報を取得して復帰する。
- マーク済み削除・スマートマーク Task も `ScopedPath` を扱い、削除結果の
  クリーンアップをロケーション単位で行う。

### 6.2 横断 Search / Dedup の実行

- Search / Duplicate タスクは `Vec<SearchTarget>`（`LocationId + root`）を受け取り、
  開始時に `LocationRegistry` からバックエンドの `Arc` スナップショットを作成する。
- 進捗は全体件数 + 対象ロケーション名をメッセージに含める。
  - 例: `Searching 'foo' on SSH host (26 files scanned)`
- 1つのターゲットが失敗しても他を継続し、成功分は結果へ反映、失敗は
  Task Details の警告/失敗一覧へ記録する。全ターゲット失敗時は Failed。
- **Dedup のハッシュアルゴリズム統一**:
  - 現状 `calculate_hash` の戻り値は Local=BLAKE3、OneDrive=SHA1、rclone=提供ハッシュ等で、
    バックエンドを跨いで文字列比較すると異なるアルゴリズムを同一視してしまう。
  - 横断 Dedup では **正規化したコンテンツハッシュ（BLAKE3）** を共通利用する。
    `StorageBackend` に canonical hash 取得（SSH はストリーム、Local は BLAKE3、
    OneDrive/rclone はチャンク読み込みまたは正規化ハッシュ）を用意し、
    `DuplicateDetector` は `(size, blake3)` でグループ化する。
  - ネイティブハッシュは同一バックエンド内の高速パス/表示用に限定し、異なる
    アルゴリズム同士を同一視しない。永続キャッシュキーは
    `(scope_id, path, size, modified, algorithm)` とする。
  - 巨大なリモートファイルの読み込みはストリーム + キャンセル確認で行う。

### 6.3 バルク実行のスコープ処理

複数バックエンドの結果をまとめて選択して Action を実行する場合、
`ActionContext { selection: Vec<ScopedPath>, active_location: LocationId }` から
**実行計画（ActionPlan）** を作り、実行前に検証する。

#### Backend Operation Action

- 各選択項目の所属バックエンドの `capabilities()` を確認する。
  - 1件でも未対応の項目があれば、無効化またはエラー（どの項目/バックエンドが
    未対応か明示）。未対応項目を黙ってスキップしない。
- 宛先を必要としない操作（`delete` / `chmod` / `chown`）:
  - ロケーション単位にグループ化し、1つの論理 Task 内で各バックエンドへ操作を実行。
  - 進捗: `[Location] current/total`、失敗詳細: ロケーション + パス + エラー。
  - キャンセルは全グループへ伝播。
- 宛先を必要とする操作（`copy` / `move` / `rename` / `mkdir`）:
  - 宛先は active location 内のパスとして解決する（相対パスは active の
    `current_dir` 基準）。
  - `copy` / `move` は全選択項目が宛先と同じ `LocationId` に属する場合のみ許可。
    異なるロケーション間のコピー/移動は「未対応」として明確に拒否する。
    バックエンド間転送（Local↔OneDrive等）は将来の専用 Transfer 操作として
    ストリーミング実装する。
  - `rename` は単一選択・同一ロケーションのみ。`mkdir` は active location のみ。
- 結果適用は `ScopedPath` 単位で行い、対象ロケーションの画面・マーク・
  Duplicates グループを更新する。Refresh は影響する各ロケーションについて
  非同期 Directory Loader を要求する（非アクティブは次回表示時に更新でもよい）。

#### Shell Action

- Shell Action は実行ドメイン（Local シェル / SSH 接続先ごとのリモートシェル）に
  依存するため、`LocationId` ごとに独立した `ExecutionDomain` を持つ。
- 選択項目に `capabilities().shell == false` のバックエンド（OneDrive/rclone）が
  含まれる場合は実行不可とし、理由を表示する。
- 既定では **1つの実行ドメイン内の選択だけ**を許可する（安全側）。
  - 複数ドメインに跨る任意シェルコマンドは、パス引数や相対パスの意味が
    ドメインごとに変わるため暗黙分割しない。
  - 将来 `multi_location = true` のような明示オプトインを追加する場合は、
    `{0}` のパスだけをドメインごとに渡し、追加引数は各ドメインで同一解釈になる
    ことをドキュメント化する。それでも `interactive` / `elevation` は
    1つの PTY で複数ドメインのプロンプトを扱えないため単一ドメイン必須とする。
- 単一ドメイン内の既存 bulk Action は従来どおり:
  - `bulk = true`: そのドメインのパスのみでチャンク分割し、`separator` で連結。
  - `bulk = false`: 選択項目ごとにコマンド生成。
  - ドメインは Local ならローカルシェル、SSH なら該当 `SshConnectionSpec` の
    `ssh -tt`/`ssh -T` を使う（`App` の単一 `ssh_connection` に依存しない）。
- `ActionForm` のプレビュー/確認には対象ロケーションと件数を表示する:
  - `Apply "Convert to WebP" to 3 items in Local`
  - 複数ロケーション対応の Backend Operation では
    `Delete 12 items across Local, SSH host (2 locations)` のように表示。

### 6.4 変更が必要な既存構造

- `App::backend` 単体から `LocationRegistry` + active location へ。
- タスクのパス・結果・マーク・削除/スマートマークの対象を `ScopedPath` に統一。
- `Preview` / `FileInfo` / `open_search_result_location` / `open_task_at` の
  バックエンド解決を `LocationId` 経由に。
- `BulkAction` ワーカーは単一 backend/単一 SSH spec ではなく、実行計画の
  ドメイン/ロケーション群を扱う。単一ドメイン時は既存挙動を維持。
- `ActionRunner` はドメインごとの `ScopedPath.path` を使ってコマンド生成し、
  `ScopedPath` の `location` をシェル文字列へ混ぜない。

## 7. 設計上の判断（どこまでユーザー定義可能か）

| レベル | 内容 | 採用 |
|---|---|---|
| L0 | 組み込み Backend Operation（copy/move/delete/mkdir/rename/chmod/chown） | 採用。既定 Action もこれへ移行 |
| L1 | Action の名前/ショートカット/confirm/backends 限定/安全なオプション | 採用 |
| L2 | シェルコマンド Action（Local/SSH のみ、command テンプレート、elevation、interactive） | 既存機能として維持 |
| L3 | 宣言的な複数ステップ Action / ワークフロー | 将来検討。まずは単一操作のみ |
| — | 任意シェル文字列のクラウド変換、プラグイン、生バックエンドコマンド注入 | 不採用 |

- OneDrive などでユーザーができるのは「用意されたバックエンド操作を選び、
  名前・ショートカット・確認・安全なオプションを設定する」ところまで。
  任意の処理をクラウド上で行いたい場合は、将来のワークフロー/バックエンド側の
  正式な拡張点を経由する。
- Local/SSH では従来どおり任意のシェル Action が使えるため、既存ユーザーの
  カスタマイズ性は落ちない。

## 8. テスト計画

### 8.1 バックエンド操作

- Local:
  - ファイル/ディレクトリの copy / move / rename / mkdir / delete（recursive true/false）。
  - 上書きなし時の既存宛先エラー、上書きあり時の置換。
  - 自分自身へのコピー・子孫への移動の拒否。
  - 進捗コールバック、キャンセル、権限エラー。
  - chmod/chown（Unix）。
- SSH（モック SFTP / 実 SFTP 手動）:
  - MKDIR / RENAME / RMDIR / REMOVE 追加と copy のチャンク転送・キャンセル。
  - capabilities と unsupported エラー。
- rclone:
  - `rclone copy` / `moveto` / `delete` / `mkdir` の引数生成（シェル非経由）、
    overwrite=false の引数、失敗ステータス。
- OneDrive（wiremock）:
  - mkdir / delete / move/rename / copy の非同期 monitor polling。
  - 上書き・衝突・認証エラーのマッピング。
- 共通:
  - 異なるバックエンドで capability が正しく false になり、Action が無効化されること。
  - 大きなファイルの copy が全量メモリ読み込みにならないこと（ストリーム/ネイティブ呼び出し）。

### 8.2 Action 設定・UI・Task

- 旧形式 `command` の設定が Shell Action として読み込めること。
- `operation` 指定の設定解析、不正 operation の警告、`backends` 限定。
- ActionMenu で OneDrive 上の Shell Action / chmod が無効理由付きで無効になること。
- ActionForm の操作別フィールド（destination/new_name/name/mode/owner/group）、
  入力検証、プレビュー文言。
- `TaskKind::FileOperation` の進捗・キャンセル・失敗詳細・完了後の非同期 Refresh。
- Backend Operation の `elevation`:
  - `Chown` / `Chmod` の1定義から、トグルOFFでネイティブ API、ONで
    `sudo -- chown/chmod` の PTY 実行になること。Action が二重定義されないこと。
  - OneDrive/rclone で `elevation=sudo` が無効理由付きで無効、`optional` はトグルなしで
    通常実行になること。
  - 特権実行の失敗で終了コード/端末出力末尾が TaskFailure に出ること、
    パスワードが引数・ログ・Task説明に含まれないこと。
  - `copy/move/rename/mkdir/delete` の特権コマンドの引数クォートと overwrite/recursive の反映。
- 既定 Action の Copy/Move/Remove が全バックエンドで Backend Operation として動くこと。
- 既存の Shell Action（elevation optional / interactive / bulk）の回帰テスト。

- 初回起動サンプル生成（§4.6）:
  - 一時ディレクトリでの生成/非上書き/条件分岐/読み込み互換、`[[extra_actions]]` の追加。
  - 既存の `App::new` / `Config::load` テストがユーザー設定を生成しないこと。

### 8.3 相互運用・横断実行

- 同じファイルパスを Local と SSH に置いた Dedup で、`ScopedPath` と canonical BLAKE3 に
  より別ロケーションとして扱われ、異なるハッシュアルゴリズムを誤比較しないこと。
- 横断 Search の結果一覧でロケーションラベルが表示され、Preview/位置ジャンプ/FileInfo が
  対象バックエンドを解決できること。
- 混在ロケーション選択での Backend Operation:
  - `delete`/`chmod`/`chown` がロケーション単位に分割され、未対応バックエンドが
    あれば事前に拒否されること。
  - `copy`/`move` の異ロケーション宛先が明確なエラーになること。
- Shell Action:
  - Local/SSH 混在や SSH 複数ホスト混在の選択が既定で拒否され、
    単一ドメイン内の bulk は従来どおり動くこと。
  - 任意将来の `multi_location` オプトイン時も interactive/elevation は
    単一ドメイン必須であること。
- 既定の Shell Action 例（Archive / Create symlink）が Local/SSH で表示され、
  OneDrive/rclone では無効理由付きで無効になること。WebP 等の応用例は
  `[[extra_actions]]` としてサンプル/コメントに含まれること。

## 9. 実装順序

1. `BackendCapabilities` と操作インターフェース、型付きエラー、Local 実装 + テスト
2. SSH SFTP の mkdir/rename/delete/copy と rclone ネイティブ操作実装 + テスト
3. OneDrive Graph の mkdir/delete/move/copy 実装 + wiremock テスト
4. `ActionConfig` の operation/backends/options/elevation 共通化、設定検証、
   ActionMenu 能力判定、ActionForm の操作入力 + テスト
5. `TaskKind::FileOperation` 実行・進捗/キャンセル/結果適用・非同期 Refresh、
   Local/SSH の特権アダプタ（PTY sudo）・既定 Action 移行 + テスト
6. `LocationRegistry` / `ScopedPath` 化、横断 Search/Dedup の canonical hash と
   スコープ別バルク実行計画（ドメイン分割・検証）+ テスト
7. `[[extra_actions]]` のマージ、初回起動サンプル生成（埋め込みテンプレート、
   opt-out、原子作成）+ テスト
8. Guide / README / GEMINI / sample 更新、狭い画面・回帰テスト

## 10. 対象外 / 将来

- 異なるバックエンド間のコピー/移動（Local ↔ OneDrive 等）と URI 宛先
- 複数バックエンド操作を組み合わせたユーザー定義ワークフロー
- プラグイン機構、ユーザー提供スクリプトのサンドボックス実行
- バックエンド固有の特殊操作（共有リンク作成、タグ、バージョン管理、ゴミ箱復元など）
- OneDrive/rclone 上での sudo / 特権昇格（バックエンド権限の範囲内で動作）
- 競合時の自動リネーム（`file (1).txt`）等の高度な衝突解決（MVPは error/overwrite）
- 生成済みユーザー設定の自動アップグレード/マージ（既存ファイルは尊重し、
  テンプレート更新はリリースノート/サンプルで案内する）

## 11. バックエンド別実装差分（Action 作成者・開発者向け）

この節は、ユーザー定義 Action の `operation` / `backends` を設計・追加する人向けの
現行実装の詳細です。利用者向けの共通制約は README の「クラウドバックエンド共通の制限」に
集約しています。

### 11.1 rclone / OneDrive の capability

`BackendCapabilities` は rclone と OneDrive / SharePoint で同一です。

| Backend | shell | posix_metadata | create_dir | rename | copy | move_items | recursive_delete | chmod | chown | elevation |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| rclone | false | false | true | true | true | true | true | false | false | false |
| OneDrive / SharePoint | false | false | true | true | true | true | true | false | false | false |

そのため ActionMenu 上の有効・無効も共通です。

| Action | rclone | OneDrive / SharePoint | 無効理由の例 |
|---|---:|---:|---|
| Copy / Move / Delete | 有効 | 有効 | — |
| Rename / Mkdir（ユーザー定義 Backend Operation） | 有効 | 有効 | — |
| Chmod / Chown | 無効 | 無効 | `chmod is not supported on ...` |
| Archive / Create symlink / カスタム Shell Action | 無効 | 無効 | `Shell action is not available on ...` |
| `elevation = "sudo"` の Backend Operation / Shell Action | 無効 | 無効 | `Elevation is not supported on ...` |
| `elevation = "optional"` | 通常実行のみ | 通常実行のみ | sudo トグルは表示しない |

- `backends = ["local", "ssh", "rclone", "onedrive"]` のように列挙しても、capability が
  false の操作・Action は有効になりません。`backends` は「対応バックエンドの中から
  対象を絞る」ためのフィルタです。
- Shell Action は `capabilities().shell == true` かつ `BackendKind::Local | Ssh` の
  場合のみ実行できます。rclone / OneDrive を `backends` に追加しても実行されません。
- 新規空ファイル作成の Backend Operation は存在しません（§「新規ファイル作成の
  Terminal / Shell Action 委譲設計」参照）。
- バックエンド間コピー（Local → rclone / OneDrive など）は未実装です。同一バックエンド内の
  Copy / Move のみ利用できます。

### 11.2 rclone 実装の詳細

- 外部の `rclone` コマンドを PATH から起動します（シェル経由ではなく引数配列）。
- パスは `rc://<remote>/<path>`。1つの `RcloneBackend` は1つの remote に固定されます。
  異なる rclone remote 間の copy/move は同一バックエンド操作では行えません。
- 低レベル操作:
  - 一覧: `rclone lsjson --hash <remote>:<path>`
  - メタデータ: 親ディレクトリの `lsjson` 結果から名前を検索
  - ハッシュ: `lsjson` の `Hashes` のうち最初の1件。存在しなければエラー
  - 読込: `rclone cat` / 範囲読込は `rclone cat --offset N --count L`
  - 書込: `rclone rcat`、削除: `rclone deletefile`
- バックエンド操作:
  - `create_dir`: `rclone mkdir`。`recursive` 引数は現行実装では使用しません
  - `rename`: 宛先が存在し `overwrite = false` ならエラー。`overwrite = true` は
    宛先を `purge` / `deletefile` してから `moveto`。`overwrite = false` の上書きは拒否
  - `delete_entry`: ディレクトリ + `recursive = true` は `purge`、非再帰は `rmdir`、
    ファイルは `deletefile`
  - `copy_entry`: ディレクトリは `CopyOptions::recursive = true` が必要。
    既定の Copy Action は `recursive = true`。宛先が存在し `overwrite = false` ならエラー
  - `move_entry`: `moveto`。宛先が存在し `overwrite = false` ならエラー
  - `set_mode` / `set_owner`: 明示的に非対応エラー
- symlink 判定は常に false（`lsjson` の情報からは判定しない）。
- キャンセル: 一覧の `lsjson` と copy/move/delete の子プロセスは `kill_on_drop` を付け、
  キャンセル時に `kill` + `wait` で回収します。
- プレビューは `PreviewPolicy::Remote`、キャッシュ scope は `rc://<remote>` です。

### 11.3 OneDrive / SharePoint 実装の詳細

- Microsoft Graph API を HTTP クライアントで呼び出します。仮想パスは
  `od://onedrive/...`、`od://sites/<site>/<library>/...`、`od://shared/...` です。
- 複数ドライブ（OneDrive / SharePoint サイトのライブラリ / Shared）を1つの
  バックエンドで扱えます。
- 低レベル操作:
  - 一覧: Graph の children API。ページング（`@odata.nextLink`）対応
  - メタデータ: drive item API / shared item API
  - ハッシュ: Graph の SHA-1 ハッシュ（取得可能な場合）
  - 読込・書込・削除は Graph の content / delete API
- バックエンド操作:
  - `create_dir`: `recursive = false` は指定パスの最終要素のみ作成。
    `recursive = true` は不足している親ディレクトリを順に作成。仮想ルートや
    ドライブルートの作成は拒否
  - `delete_entry`: `recursive = false` でディレクトリを指定した場合は明示エラー。
    `recursive = true` は Graph の delete（フォルダは再帰削除）。ドライブ root の削除は拒否
  - `copy_entry`: Graph の copy API を開始し、返却された monitor URL を polling して完了待ち。
    `CopyOptions::recursive` は現行実装では参照せず、フォルダも Graph 側で再帰コピーされる
  - `move_entry` / `rename_entry`: 同一ドライブ内は item の `PATCH`。異なるドライブ間は
    copy 完了後に元アイテムを削除。`overwrite = false` で宛先が存在すればエラー、
    `overwrite = true` は宛先を先に削除
  - 共有アイテム（`od://shared/...`）は item ID ベースで操作
  - `set_mode` / `set_owner`: 明示的に非対応エラー
- symlink 判定は常に false。POSIX の mode / uid / gid は取得しません。
- キャンセル: 一覧は HTTP future の drop、copy monitor は `OperationContext::check_cancel` で
  キャンセルを確認します。バックエンド切替を伴うディレクトリ遷移は、接続・一覧成功後にのみ
  新しいバックエンドを反映します。
- プレビューは `PreviewPolicy::Remote`、キャッシュ scope は drive 単位です。

### 11.4 差分を追加・変更するときのチェックリスト

- `BackendCapabilities` を変更する場合は、README の共通制限と ActionMenu の無効理由テストを
  同時に更新する。
- 操作の引数（`overwrite` / `recursive` など）の意味をバックエンド間で揃えるか、
  差がある場合はこの節に明記する。
- rclone / OneDrive のどちらかだけが対応する操作を追加する場合は、利用者向け README に
  バックエンド別の説明を追加し、ここに実装差分を書く。
- 新規ファイル作成やバックエンド間転送を追加する場合は、別途設計ドキュメントを作成する。
