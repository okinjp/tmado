# ファイル情報ポップアップ設計

## 目的

- 選択中（または Preview 対象）のファイル/ディレクトリについて、
  `ls -l` / `stat` 相当の情報を TUI 内のポップアップで確認できるようにする。
- ローカルだけでなく OneDrive / rclone / SSH(SFTP) でも、取得できる情報を
  同じ UI で表示し、未対応項目は無理に偽装せず明示する。
- 既存の排他ポップアップ原則（外側クリックは消費して何もしない、狭い画面でも
  全画面化せず `popup_bounds` へクランプ、内部スクロール）を維持する。

## 1. 現状調査

| 箇所 | 現状 | 問題 |
|---|---|---|
| `FileMetadata` (`core/mod.rs`) | `path`, `size`, `is_dir`, `is_symlink`, `modified`, `hash` のみ | 権限・owner/group・uid/gid・リンク数・inode・atime/ctime・symlink target がない |
| `LocalBackend::get_metadata` | `fs::symlink_metadata` から上記最小限のみ抽出 | 追加の stat 情報は取得可能だが UI へ出していない |
| `SshBackend` / `SftpAttrs` | permissions/uid/gid/atime を SFTP attrs として受信しているが `FileMetadata` へは未反映 | SFTP で ls 相当の情報を表示できていない |
| `RcloneBackend` | `lsjson --hash` の size/modtime/hash のみ | rclone がメタデータを返す場合も未活用 |
| `OneDriveBackend` | size/modified/hash 等 | POSIX 権限/owner は概念として存在しない |
| UI | Explorer は name/size/date 列、Preview/Edit、Guide、各モーダルのみ | 選択項目の詳細を確認する導線がない |
| `ContextMenu` | File: Open / Edit / Preview / Mark | 情報表示項目がない |
| `InputLayer` / `mod.rs` | Quit / Guide / ActionMenu / ActionForm / InputBox / Terminal / View | File Info 用の排他レイヤー・描画・ルーティングがない |

## 2. データモデル

一覧描画の性能を落とさないため、一覧用 `FileMetadata` の取得経路は変えず、
情報ポップアップを開いたときだけ呼ばれる詳細取得 API を追加する。

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, Default)]
pub struct FileInfo {
    pub path: PathBuf,
    pub kind: FileKind,          // lstat 基準。symlink は Symlink
    pub size: Option<u64>,       // 実サイズ（bytes）。ディレクトリは None でも可
    pub mode: Option<u32>,       // パーミッション + 必要なら type bits
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub owner: Option<String>,   // 名前解決できた場合
    pub group: Option<String>,
    pub nlink: Option<u64>,
    pub inode: Option<u64>,
    pub blocks: Option<u64>,     // 512-byte blocks など取得元の単位を明記
    pub modified: Option<DateTime<Utc>>,
    pub accessed: Option<DateTime<Utc>>,
    pub changed: Option<DateTime<Utc>>,
    pub symlink_target: Option<PathBuf>,
    pub hash: Option<String>,    // 既に取得済みのものだけ。自動計算しない
}
```

`StorageBackend` にデフォルト実装付きメソッドを追加する。

```rust
async fn get_file_info(&self, path: &PathBuf) -> Result<FileInfo> {
    // 未実装バックエンドは get_metadata から分かる範囲だけ返す
    let meta = self.get_metadata(path).await?;
    Ok(FileInfo::from_metadata(&meta))
}
```

- `FileMetadata` は一覧・ソート用として現状維持（必要なら将来拡張）。
- ポップアップ表示時に App 側で `backend_label` と `scope_id` を付加する。
- `hash` は既存 `FileMetadata.hash` や rclone が返した値のみ利用し、
  重いハッシュ計算は自動実行しない（「未計算」と表示）。

## 3. バックエンド別の取得内容

### 3.1 Local

`std::fs::symlink_metadata` + Unix `std::os::unix::fs::MetadataExt` を使用。

| 項目 | 取得 |
|---|---|
| kind | `file_type()`（symlink は `is_symlink`） |
| size | `len()` |
| mode | `mode()`（type + permission bits） |
| uid / gid | `uid()` / `gid()` |
| owner / group 名 | `libc::getpwuid_r` / `libc::getgrgid_r` で名前解決（スレッドセーフ）。失敗時は数値のみ |
| nlink / inode / blocks | `nlink()` / `ino()` / `blocks()` |
| modified / accessed / changed | `mtime()` / `atime()` / `ctime()` を UTC へ |
| symlink_target | `std::fs::read_link`（symlink 時） |
| hash | 取得しない（`None`） |

- 名前解決・read_link は `spawn_blocking` 側で実行し、NSS/LDAP 等の遅延で
  Tokio worker を塞がない。`uid/gid -> name` は小さなキャッシュを任意で持つ。
- Unix 以外のクライアントでは取得できる項目のみ設定し、未取得は `None`。

### 3.2 SSH (SFTP)

- `SftpAttrs` で既に受信している `size` / `permissions` / `uid` / `gid` /
  `atime` / `mtime` を保持する（現在 `atime` を捨てているため追加）。
- `get_file_info` は既存 SFTP プールで `lstat` を取得し、symlink 時は
  `stat` で target の存在/type を確認、`readlink` でリンク先文字列を取得する
  （必要なら SFTP クライアントへ `READLINK` を追加）。
- `mode` は SFTP permissions の permission bits + type から組み立てる。
- owner/group 名は SFTP だけでは取れないため、**数値 uid/gid を必ず表示**し、
  名前は best-effort で解決する。
  - 解決方法: 同じ SSH 接続設定・オプションで `getent passwd <uid>` /
    `getent group <gid>`（利用不可なら `id -nu` / `id -ng`）を共通の
    タイムアウト付きで実行し、`name:x:uid...` を解析する。
  - 引数は数値 uid/gid のみを渡し、コマンド注入は不可。
  - 結果は `SshBackend` 内でキャッシュし、失敗・タイムアウト・未対応環境では
    名前を `None` にして数値表示へフォールバックする（情報ポップアップ自体は成功）。
  - 追加の SSH exec 接続が発生するため、ポップアップは非同期ロード表示にする（§5）。
- POSIX の nlink/inode/blocks/ctime は SFTP v3 標準 attrs にないため `None`。
- hash は既存メタデータにないため `None`（重複検索キャッシュの値を流用しない）。

### 3.3 rclone

- `lsjson` の取得済みフィールド（Size / ModTime / Hashes / IsDir）を利用。
- 可能なら `--metadata` 相当で返るバックエンド固有メタデータ（owner/group/mode 等）を
  `FileInfo` に載せるが、値の意味はリモートにより異なるため未取得項目は `None`。
- POSIX 権限が得られない場合はパーミッション欄を非表示または `-` とし、
  「バックエンド未対応」と分かる表示にする。

### 3.4 OneDrive

- 既存 Graph メタデータから size / modified 等を返す。
- POSIX の mode/uid/gid/owner/group/nlink/inode/blocks は対象外（`None`）。
- hash は Graph が返し既存コードで保持している値があれば表示。

## 4. 表示仕様

### 4.1 起動・対象パス

| 画面 / フォーカス | `i` の対象 |
|---|---|
| Explorer（一覧） | 選択中エントリ（`.` / `..` も可） |
| Search Results（一覧） | 選択中検索結果 |
| Duplicates（Paths） | 選択中パス（Groups フォーカス時は対象なし／通知） |
| Preview / Edit | 現在の Preview 対象パス（画像/ディレクトリ含む） |
| Tasks | 対象なし（タスク情報は既存 Task Details） |

- Explorer のコンテキストメニュー `File` セクションに
  `Info`（ショートカット `i`）を Preview と Mark の間に追加する。
- 対象パスが取得できない場合は何もしない、または Info 通知。

### 4.2 ポップアップ形状・操作

- 新規 `FileInfoComponent`。`InputLayer::FileInfo` を追加し、表示中は全入力
  （キー・マウス・ホイール）を消費して背後の画面へ渡さない。
- レイアウト:
  - `popup_bounds(frame)` 内で中央寄せ。幅は 70%（最小/最大クランプ）、
    高さは 70% を `popup_bounds` へクランプ。狭い画面でも全画面化しない。
  - 二重枠タイトル ` File Info: <name> `（名前は中央省略）。
  - 本文はスクロール可能。右端に共通 `render_scroll_indicator`。
- 操作:
  - `Esc` / `q` / `i`: 閉じる（外側クリックでは閉じない）。
  - `Up` / `Down`: 1 行スクロール、`PageUp` / `PageDown`: ページ、
    `Home` / `End`: 先頭/末尾、ホイール: 3 行相当（`reverse_scroll` に従う）。
  - `R` / 代替キー: 情報を再取得（chmod 等の変更反映）。ローディング表示へ戻る。
  - その他のキー/クリック/ホイール外側は消費して何もしない。
- ポップアップを開いたままバックグラウンドで選択が変わっても対象は固定。
  ディレクトリ移動・ビュー切替・別モーダル起動時は閉じる。

### 4.3 表示項目と整形

取得できた項目だけセクション表示し、未対応セクションは出さない。
値が `None` の個別項目も可能な限り非表示にする（ノイズ削減）。

```text
 File Info: photo.png

 General
   Path        : /home/user/photos/photo.png
   Type        : Regular file (image)
   Backend     : Local

 Size
   Size        : 1,234,567 bytes (1.18 MiB)

 Permissions / Ownership
   Mode        : -rw-r--r-- (0644)
   Owner       : alice (uid 1000)
   Group       : staff (gid 1000)
   Links       : 1

 Filesystem
   Inode       : 1234567
   Blocks      : 2048 (1.00 MiB allocated)

 Timestamps
   Modified    : 2026-12-23 12:34:56 +09:00
   Accessed    : 2026-12-23 12:30:00 +09:00
   Changed     : 2026-12-23 12:34:56 +09:00

 Symlink
   Target      : ../shared/photo.png

 Hash
   Hash        : (not computed)
```

- **Type**:
  - 基本種別: `Regular file` / `Directory` / `Symbolic link` / `Other`
  - tmado の拡張子判定による補助ラベル（`image`, `archive` 等）を括弧で付加。
- **Size**:
  - 数値は 3 桁区切り + bytes、併記で IEC 単位（KiB/MiB/GiB/TiB、小数 2 桁）。
  - ディレクトリは実サイズを `None` として `-` または非表示。
- **Mode**:
  - 種別文字 + `rwx` 9 文字（setuid/setgid/sticky は `s/S/t/T` で表現）+
    8 進 4 桁 `(0644)`。
  - 例: `-rwsr-xr-x (4755)`, `drwxrwxrwt (1777)`, `lrwxrwxrwx (0777)`。
- **Owner / Group**:
  - 名前解決できた場合 `name (uid N)` / `name (gid N)`。
  - 名前なしの場合は `uid N` / `gid N`。値を取得できない場合は行自体を省略。
- **Blocks**:
  - 取得元の blocks を表示し、環境に応じて補助単位を括弧で表示
    （Local は 512-byte blocks として換算）。
- **Timestamps**:
  - ローカルタイムゾーンで `%Y-%m-%d %H:%M:%S %:z` 表示。
  - SFTP は秒精度。未取得の accessed/changed は行を省略。
- **Symlink**:
  - `symlink_target` がある場合だけ表示。長いパスは折り返し。
- **Hash**:
  - 既存で取得済みの値があれば表示。なければ `(not computed)` を表示
    （重い再計算はしない）。OneDrive/rclone で未取得ならセクション省略でもよい。
- **Backend**:
  - 現在の `terminal_info.backend`（例: `Local`, `OneDrive`, `rclone`,
    `SSH user@host:port`）。SSH では scope ID も分かる場合は併記可。
- **制御文字のサニタイズ**:
  - ファイル名・パス・symlink target・owner/group 名に含まれる制御文字
    （ESC, C0/C1, 改行, タブ等）は表示前に可視表現へエスケープし、
    端末エスケープシーケンス注入を防ぐ。

### 4.4 ローディング / エラー /  Racing

- 開いた直後はタイトルとパス、`Loading file info...` を表示。
- 非同期取得完了は `BackendEvent::FileInfoLoaded { request_id, path, result }` で受ける。
  - `App` に `file_info_request_id` を持ち、古いリクエスト結果は破棄。
  - ポップアップが閉じられた後・別パスへ変わった後の結果も破棄。
- 取得失敗時はポップアップ内に
  `Failed to read file info: <error>` を表示し、`R` で再試行可能。アプリは継続。
- 表示中にファイルが削除されても、取得済みスナップショットは保持し、
  `R` でエラー表示へ更新できる。

## 5. コンポーネント / イベント統合

- 追加:
  - `src/tui/components/file_info.rs`: 描画（セクション整形・折り返し・スクロール・
    スクロールバー）。テスト用に矩形/スクロール量/対象パスアクセサを提供。
  - `InputLayer::FileInfo`（`ui.rs`）: `active_input_layer` で Guide の次（または
    同時に開かない前提でモーダル群の先頭）に配置。`run_app` の入力処理で
    `file_info.is_some()` を他のモーダルより先にディスパッチし、`continue` する。
  - `App` 状態:
    - `file_info: Option<FileInfoState>`（request_id, path, scroll, result）
    - `file_info_request_id: u64`
  - `BackendEvent::FileInfoLoaded` と `App::apply_file_info_loaded`。
- 開く処理は共通ヘルパー `App::open_file_info_for_path(path)`:
  - 状態を Loading に置き換え、request_id を進め、backend を clone して
    `tokio::spawn` で `backend.get_file_info(&path)` を実行し、イベント送信。
  - `event_tx` がないテスト環境では同期結果を直接適用できるテスト用ヘルパーを用意。
- 描画順は既存モーダル同様、最後に描画して最前面に出す。
- キー `i` のハンドリング:
  - Explorer / Search / Duplicates の各一覧ハンドラに追加。
  - PreviewComponent の `i` に追加（画像表示中も可）。
  - コンテキストメニューの `ContextMenuAction::Info` 追加。
- `handle_global_escape` でも `file_info` を閉じる対象に追加。
- ステータスバー/Guide:
  - Explorer / Search / Duplicates / Preview のヒントに `[i] Info` を可能な範囲で追加
    （幅不足時は既存の左側省略に従う）。
  - Guide の Files / Preview セクションへ `i: File Info` を追記。
  - README / GEMINI にキーと表示内容、バックエンドごとの対応差を記載。

## 6. テスト計画

### 6.1 コア

- `FileInfo` の `format` 系:
  - サイズの桁区切り・IEC 換算（0 bytes, 1023, 1024, KiB/MiB/GiB）。
  - mode 文字列（通常ファイル/ディレクトリ/symlink/setuid/setgid/sticky）。
  - owner/group の名前あり・数値フォールバック。
- LocalBackend:
  - 通常ファイル/ディレクトリ/symlink の `get_file_info`（size/mode/uid/gid/
    nlink/inode/timestamps/symlink target）。
  - 制御文字を含む symlink target/名前のサニタイズ。
- SshBackend（モック SFTP）:
  - attrs の size/permissions/uid/gid/atime/mtime → `FileInfo` 変換。
  - owner/group 名解決成功・失敗・タイムアウト時の数値フォールバック。
  - symlink の target 取得（READLINK）と未対応時の省略。
- rclone / OneDrive:
  - 取得可能なフィールドのみ入ること、未対応 POSIX 項目が `None` でエラーにならないこと。
- `StorageBackend` デフォルト実装が既存 `FileMetadata` から最低限の情報を返すこと。

### 6.2 UI / イベント

- Explorer / Search / Duplicates / Preview で `i` が対象パスの取得を開始し、
  `FileInfoLoaded` 適用後にポップアップへ内容が表示されること。
- 古い request_id の結果、閉じた後の結果が無視されること。
- ローディング表示・エラー表示・`R` 再取得。
- ポップアップのキー操作（Esc/q/i 閉じる、上下/Page/Home/End/ホイールスクロール、
  `reverse_scroll`）と外側クリック無反応。
- 狭い画面（例: 40x12 / 20x5）で `popup_bounds` 内へクランプされ、
  内容がスクロール可能でステータスバーが残ること。
- `InputLayer` 優先順位: FileInfo 表示中は背後の Explorer/Preview/Tasks が
  操作されないこと。
- コンテキストメニューの `Info` 項目、無効条件、実行でポップアップが開くこと。
- Guide / StatusBar ヒント更新の回帰テスト。

## 7. 実装順序

1. `FileInfo` / 表示フォーマッタ / `StorageBackend::get_file_info` と Local 実装 + テスト
2. SSH SFTP attrs/READLINK/名前解決、rclone/OneDrive の利用可能項目 + テスト
3. `FileInfoComponent` と `InputLayer::FileInfo`、非同期イベント/状態管理 + テスト
4. `i` キー・コンテキストメニュー・Guide/StatusBar/README/GEMINI 更新
5. 狭い画面・マウス・排他レイヤーの回帰テストと手動確認

## 8. 今回の対象外

- `ls -l` の ACL / xattr / SELinux ラベル / capabilities 表示
- 所有権・権限の編集 UI（既存の Action/外部コマンドで行う）
- ハッシュのオンデマンド計算 UI
- ディレクトリ内訳（du 相当）やフォルダサイズ集計
- 情報ポップアップからのコピー/クリップボード連携
- Windows 固有の ACL/属性表示
