# リモート待機・非同期処理のローディング表示設計

## 目的

- リモートバックエンド（SSH/SFTP、rclone、OneDrive）や遅いストレージで
  ディレクトリ移動・再取得を行った際、TUI が固まったように見えないようにする。
- バックエンド I/O を UI スレッドで直接待たず、処理中であること・対象・進捗を
  どこかのペインに即座に表示する。
- ローディング表示が無いまま時間がかかり得る処理を洗い出し、優先度と設計を揃える。

## 1. 現状調査

### 1.1 UI をブロックしている処理（ローディング表示なし）

| 処理 | 呼び出し経路 | 現状 |
|---|---|---|
| ディレクトリ移動 | Explorer `Enter/Right` → `activate_selected_entry`、`Left/Backspace` → `go_to_parent`、ダブルクリック → `handle_mouse_event` | `self.refresh().await` が `backend.list_directory` を UI タスク上で await。完了まで再描画も入力処理も止まる |
| Go to Path | InputBox Enter → `navigate_to` | `backend.get_metadata` + `refresh` を UI で await |
| 検索結果から位置へ | Search `Enter/Right`/ダブルクリック、右クリック Open | `open_search_result_location` が `refresh_entries` を await |
| タスクから復帰 | Tasks `Enter`/ダブルクリックの Terminal/Action 再アタッチ | `open_task_at` が `refresh().await` |
| Refresh | Explorer/Search/Task の `R`/F5、StatusBar Refresh、ActionMenu Refresh | `refresh_current_view` が `refresh_entries` を await |
| ビュー終了時の戻り | Search/Tasks/Duplicates の `Esc` | `refresh().await` |
| ファイル変更ウォッチャー | `BackendEvent::FileChanged` 受信時 | `app.refresh().await` をイベントループ内で直接 await。SSH監視ヘルパー有効時は変更のたびにブロック |
| ローカル→SSH への切替 | `Go to Path` で `ssh://` | `navigate_to` 内で `SshBackend::connect`（SSH接続/SFTP realpath）を await。接続完了まで無表示 |
| 削除 (`delete_marked`) | Duplicates `x` | マーク済みパスごとに `backend.delete_file` を UI で順次 await。**TaskManager ではなく App メソッド直実行**で、進捗・Tasks履歴・キャンセル・失敗詳細の対象外。最後に `refresh().await` もブロック |
| スマートマーク (`mark_smart`) | Duplicates `N`/`O` | グループ内パスごとに `backend.get_metadata` を UI で await。Task ではなく、リモートで件数分の往復が発生し進捗・キャンセル・失敗詳細の対象外 |
| パス補完 | InputBox 入力変更 → `request_path_suggestions` | Local は `spawn_blocking`、SSH等はバックエンド `list_directory` をデバウンス付きで非同期実行し、候補一覧に `Loading...` を表示（`docs/path-jump-design.md`） |
| Terminal/Edit の開始 | `open_in_editor` / Action 実行 / Terminal タスク開始 | ローカルPTY上で `ssh -tt` 等を起動する。接続・認証・シェル起動完了まで Terminal ペインは空で、ローディング表示がない（ログイン/ProxyJump/鍵タッチ待ちで数秒かかることがある） |
| 起動時の SSH 接続 | `App::new_with_options`（`run_tui` の alternate screen 前） | `SshBackend::connect` の完了まで画面に何も出ない（ターミナルに戻りカーソルだけ） |

### 1.2 既にローディング表示がある処理

| 処理 | 表示 |
|---|---|
| Preview のテキスト/画像/アーカイブ読み込み | `PreviewLoading` + `Loading <path>` + スピナー（`PreviewComponent`/共通 Preview 描画） |
| 画像デコード/エンコード/シンタックスハイライト | Preview の Loading 表示を維持 |
| ファイル情報ポップアップ | 開いた直後に `Loading file info...`、取得失敗時はエラー、`R` 再取得 |
| キーワード検索・重複探索 | TaskManager の Progress + StatusBar / Tasks Details の進捗バー |
| Action/Task の実行 | TaskManager の進捗 / Terminal ペイン / エラー通知 |
| SSH監視ヘルパー起動失敗 | Warning 通知（起動自体はバックグラウンド） |

### 1.3 問題の本質

- バックエンド I/O の多くがイベントハンドラの async 処理として UI イベントループ上で
  `await` されており、待機中は再描画も次の入力処理も行われない。
- 単に「await の前に Loading を描く」だけでは、スピナーが動かず入力にも応答できない。
  真の解決には **バックエンド操作をバックグラウンドタスクへ逃がし、完了をイベントで
  受け取る** 必要がある。
- StatusBar は通知 > タスク進捗 > 選択情報の優先順位で、汎用の「処理中」表示枠がない。
- ペインタイトルにも処理中表示がなく、古い一覧がそのまま残るため遷移中と判別できない。

## 2. 共通ローディング / アクティビティ基盤

### 2.1 フォアグラウンドアクティビティモデル

長いタスク（検索・重複探索・Action 等）は既存の `TaskManager` に任せ、
TUI の操作を直接ブロックしていた短〜中時間のバックエンド操作は
**Background Activity** として扱う。

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    Connecting,
    ListDirectory { navigate: bool },
    PathCompletion,
}

#[derive(Clone, Debug)]
pub struct ActivityState {
    pub id: u64,          // monotonic request/activity id
    pub kind: ActivityKind,
    pub label: String,     // "Loading /remote/path" / "Deleting files" 等
    pub detail: Option<String>,
    pub progress: Option<(u64, u64)>, // current, total
    pub started_at: Instant,
    pub cancellable: bool,
}
```

- `App` に `activity: Option<ActivityState>`（同時に1つを想定）と
  `activity_id: u64` を置く。
- 同じ種類の新規要求は、実行中なら **置き換えず無視**（または明示キャンセル）する。
  ディレクトリ移動中に別の移動キーを押しても、古い要求と混ざらないようにする。
  - 進行中のディレクトリ移動/スマートマーク Task/削除 Task 中は、競合する操作を
    Info 通知または単純無視で抑止する。
  - `Esc` でキャンセル可能なアクティビティ（ディレクトリ移動、パス補完）は
    リクエストIDを無効化してUI上の待機を解除する。バックエンド呼び出し自体の
    中断が難しい場合は結果を破棄する（SFTP プールの処理はバックグラウンドで完了）。
- 完了結果は `BackendEvent` で受け取り、`activity.id` と一致する場合のみ状態へ反映する。
  古いIDの結果は無視する。
- 既存の `TaskManager` との役割分担:
  - Tasks: 検索・重複探索・Action/Terminal、および **マーク済み削除 (`DeleteFiles`)**・
    **スマートマーク (`SmartMark`)** など、実行・キャンセル・履歴・失敗詳細を伴う処理。
  - Activity: ディレクトリ一覧取得、接続、パス補完など、UI の閲覧操作に付随する
    一時的な待機。
  - マーク済み削除とスマートマークは Action と同じ TaskManager ライフサイクル
    （Queued/Running/Finished/Failed/Cancelled、進捗、キャンセル、Tasks 履歴、
    StatusBar、Task Details）で扱うが、後述 §4.1 / §4.2 の理由でユーザー設定の
    シェル Action ではなく組み込み Task とする。

### 2.2 表示場所と優先順位

1. **StatusBar（主表示）**
   - 左側のステータス領域にスピナー + ラベル + 進捗を表示する。
   - 例:
     - `⠋ Loading /home/user/projects...`
     - `⠋ Refreshing /var/log...`
     - `⠋ Deleting files 3/10 (4 failed)`
     - `⠋ Calculating smart marks 4/12...`
     - `⠋ Connecting SSH alice@host...`
   - スピナーは既存の loading animation（`| / - \` または点字）を 120ms 間隔で更新。
     動きを抑えたい場合は `preview.loading_animation = false` の既存設定に従う。
   - 幅が足りない場合はラベル/パスを中央または末尾省略し、ヒント領域（`[h] Guide` 等）は
     既存どおり維持する。
2. **左ペイン（一覧）タイトル**
   - ` Files [Loading...] ` / ` Search Results [Refreshing...] ` のようにタイトルへ状態を付加。
   - 一覧が空の場合はペイン内中央に `⠋ Loading <path>...` を表示。
   - 既存の一覧は消さずに残す（古い一覧が新ディレクトリだと誤認しないよう、
     一覧はディム表示または操作無効、タイトル/ステータスで移動先を明示）。
3. **Terminal/Edit 開始**
   - Terminal 出力がまだ 1 バイトも届いていない起動直後（一定時間以上）は
     Preview ペイン中央に `⠋ Starting terminal / connecting...` を表示する。
4. **FileInfo/Preview**
   - それぞれ既存の Loading 表示を維持する（§3 で重複しないよう整理）。

StatusBar の表示優先順位（1行を奪い合うため明示）:

1. Error / Warning / Info 通知（既存）
2. フォアグラウンド Activity（Loading/Deleting/Connecting 等）
3. 実行中/待機中 Task の進捗（既存）
4. 通常の選択情報 / ビュー情報（既存）

- 通知が消えた後も Activity が続いていれば表示が復帰する。
- Task と Activity が同時に進む場合でも、StatusBar は Activity を優先し、
  Tasks の詳細進捗は Tasks 画面で確認できる。Task の存在自体は
  `Tasks: N` を Activity の後ろに併記してもよい。
- 狭い端末では Activity ラベルを最優先で短縮し、スピナーと短いラベル
  （`Loading…` 等）を残す。

### 2.3 スピナー更新と再描画

- `App::activity_animation_active()` を追加し、`next_tick_delay()` に
  スピナー更新間隔（既存 `loading_animation_ms`、無効時は不要）を含める。
- `run_app` の Tick 処理で Activity があれば `should_redraw = true`。
- ローディング表示は操作開始から一定時間（例: 150ms）未満では出さない
  「遅延表示」も検討するが、リモートでは即表示してよい。
  MVP は操作開始時に即 `activity` を設定し、高速なローカル操作では次フレーム前に
  完了して表示されないことを許容する（点滅を避けるため `started_at` から
  100ms 経過するまで描画しない方式でもよい。定数で調整可能にする）。

## 3. ディレクトリ移動・Refresh の非同期化（最優先）

### 3.1 イベントと状態

```rust
pub enum DirectoryLoadMode {
    Navigate, // ディレクトリ移動（対象へ移動）
    Refresh,  // 現在地の再取得（選択維持）
}

pub struct PendingDirectoryLoad {
    pub activity_id: u64,
    pub target_path: PathBuf,
    pub mode: DirectoryLoadMode,
    pub previous_dir: PathBuf,
    pub previous_selection: Option<PathBuf>,
}

pub enum BackendEvent {
    // 既存...
    DirectoryLoaded {
        request_id: u64,
        path: PathBuf,
        mode: DirectoryLoadMode,
        result: Result<Vec<FileMetadata>, String>,
    },
}
```

### 3.2 フロー

1. 移動/Refresh 要求を受けたら、**現在の一覧を変更せずに** `PendingDirectoryLoad` と
   `ActivityState` を設定し、バックエンド一覧取得を `tokio::spawn` する。
   - 対象パス:
     - Navigate: 選択ディレクトリ / 親 / GoTo / 検索結果の親
     - Refresh: `current_dir`
   - SSH の接続切替を伴う場合は後述 §3.5。
2. UI は即座に再描画され、StatusBar/タイトルにローディングが表示される。
   イベントループは入力受付を継続する（quit、Guide、通知消去等は可能）。
3. `DirectoryLoaded` 受信時:
   - `request_id` が現在の `PendingDirectoryLoad.activity_id` と一致しなければ破棄。
   - `Ok(entries)`:
     - 既存 `refresh_entries` の隠しファイル除外・`..`/`.` 挿入・ソートロジックを
       `apply_directory_entries(path, entries, mode)` として共通化。
     - `Navigate`: `current_dir = target`、選択は既存挙動に合わせて先頭/デフォルト
       （または旧挙動のインデックスフォールバック）へ。`Refresh`: 選択中パスを維持し、
       消えていれば既存のクランプ規則でフォールバック。
     - activity をクリア、`update_preview()` を呼ぶ（Preview 側は既存の
       ローディングプレースホルダを表示）。
     - 保留中の watcher refresh があれば1回だけ再要求する。
   - `Err(error)`:
     - activity をクリア、`current_dir`・選択・一覧は **変更前のまま維持**。
     - `Error` 通知を表示（`Failed to load <path>: <error>`）。`R` で再試行可能。
4. 移動中の入力制御:
   - ディレクトリ移動/Refresh/スマートマークなど一覧に依存する操作は
     アクティビティ中は無効化（消費して無視、または短い Info 通知）。
     削除/スマートマーク Task の実行中も同じく重複操作・ディレクトリ移動を抑止する。
   - quit、Guide/FileInfo/ActionMenu 等のモーダル、通知の Esc 消去、
     Preview のスクロール/ズームは許可する。
   - `Esc` は進行中のディレクトリ移動をキャンセルする（`activity.id` を進めて結果を
     破棄し、現在地を維持）。モーダル表示中はモーダルが Esc を優先する。
   - 連打による複数移動は「後勝ち」にせず、進行中の初回要求を維持する。
     ユーザーがキャンセルしてから再移動する。
5. watcher からの `FileChanged`:
   - イベントループ上で `refresh().await` を呼ばず、非同期 Refresh 要求へ変更する。
   - すでに Refresh 実行中なら `refresh_queued` フラグだけ立て、完了後に1回再実行
     （300ms の既存 watcher デバウンスと合わせてイベント連打を吸収）。
   - ディレクトリ移動中に変更イベントが来た場合は、移動完了後に Refresh を1回実行。
6. 既存メソッドの置き換え:
   - `activate_selected_entry` / `go_to_parent` / `navigate_to` /
     `open_search_result_location` / `refresh_current_view` /
     Search・Task・Duplicates の Esc 戻り / `open_task_at` の Terminal 復帰時 refresh。
   - UI ハンドラから `app.refresh().await` を除去し、`request_directory_load(...)` を呼ぶ。
   - 起動時 `App::new` の初回一覧取得は TUI 表示前なので同期のままでよい（§3.4）。

### 3.3 対象となる一覧系ビュー

- Explorer / Search Results / Tasks / Duplicates のいずれも
  「ディレクトリを再取得して一覧を差し替える」処理は同じ Directory Loader を使う。
- Search/Tasks/Duplicates から Explorer へ戻る `Esc` は、戻り先の
  `current_dir` をバックグラウンド Refresh しつつ画面を切り替える
  （一覧はローディング表示、完了後にエントリ表示）。
- Search 結果の位置ジャンプは、Explorer へ切り替えて対象パスを選択するまでを
  ロード完了後に確定する（完了まで旧画面 + ローディング表示）。
- `open_task_at` の Terminal/Action 再アタッチは端末表示を優先しつつ、
  Explorer 一覧の Refresh は非同期で行う。

### 3.4 SSH 接続を伴う遷移・起動

- ローカルモードで `Go to Path` に `ssh://` を入力した場合:
  - `SshBackend::connect`（SFTP 接続 + `realpath`）をバックグラウンドで実行し、
    `ActivityKind::Connecting`（`Connecting SSH user@host...`）を表示。
  - 成功時は `BackendConnected` イベントで backend / `ssh_connection` / `ssh_home` /
    `terminal_info.backend` を差し替え、続けて Directory Loader で開始位置を取得する。
  - 失敗時は現在のバックエンド/画面を維持し、Error 通知。
- SSH モード起動時（`--ssh` / `ssh://`）は alternate screen に入る前に接続する現状を
  維持しつつ、TUI 起動前の標準エラーへ
  `Connecting to SSH user@host...` を1行表示する（raw mode 前なのでアニメーション不要）。
  TUI 内で `--ssh` を再指定することはない。

## 4. その他の時間がかかり得る処理の候補と対応方針

| 優先 | 処理 | 現状の問題 | 設計 |
|---|---|---|---|
| 高 | ディレクトリ移動・Refresh・位置ジャンプ・watcher refresh | UI スレッド await でフリーズ | §3 の非同期 Directory Loader + StatusBar/タイトル Loading + Esc キャンセル |
| 高 | ローカル→SSH 接続 (`Go to Path`) | 接続中無表示でフリーズ | `Connecting` Activity + `BackendConnected` イベント。失敗時は旧状態維持 |
| 高 | マーク済み削除 (`delete_marked` / Duplicates `x`) | App メソッドで直接 await。Task ではないため進捗・キャンセル・履歴・失敗詳細がなく、最後の refresh もブロック | **TaskManager の組み込み `TaskKind::DeleteFiles`** として実行（§4.1）。`StorageBackend::delete_file` を使用し、進捗/キャンセル/履歴/失敗詳細/完了後クリーンアップを Action Task と同じ枠組みで提供。UI は即 return |
| 高 | スマートマーク (`mark_smart` / Duplicates `N`/`O`) | App メソッドで直接 await。Task ではないため進捗・キャンセル・失敗詳細がなく、リモートでは件数分の metadata 往復で UI が止まる | **TaskManager の組み込み `TaskKind::SmartMark`** として実行（§4.2）。進捗・キャンセル・失敗詳細・Tasks履歴を提供し、完了時に `duplicate_marks` 更新 |
| 中 | Terminal/Edit 開始（SSH/エディタ起動） | Terminal ペインが空のまま無表示 | Terminal 出力が一定時間（例: 150ms）届かない場合に中央へ `Starting terminal...` / `Connecting...` を表示。1バイトでも出力が来たら通常描画へ。`TerminalSession` に `started_at` を持たせる |
| 中 | パス補完 (`request_path_suggestions`) | 以前は `std::fs::read_dir` 同期実行 | **対応済み**: `spawn_blocking` / バックエンド非同期 + デバウンス + キャンセル + 候補一覧（`docs/path-jump-design.md`） |
| 低 | 起動時 SSH 接続 | alternate screen 前に無表示 | stderr に1行の接続中メッセージを表示（スピナー不要） |
| 低 | ActionRunner の大量選択コマンド生成 | 大量選択時に CPU 消費 | 通常は軽微。必要なら実行前に Activity を出すが MVP 対象外 |
| 対象外 | Preview 読み込み・画像デコード/エンコード・ハイライト | 既に Loading あり | 既存維持。ローディング表示の文言/スピナーを共通 Activity と統一するかは任意 |
| 対象外 | ファイル情報ポップアップ | 既に Loading あり | 既存維持（SSH owner 名解決中も Loading） |
| 対象外 | キーワード検索・重複探索・Action/Terminal タスク | 既に StatusBar/Tasks に進捗 | TaskManager を維持。DeleteFiles も同じ TaskManager に統合 |

### 4.1 マーク済み削除を組み込みタスク化（`TaskKind::DeleteFiles`）

#### 現状の整理

- 現在の `App::delete_marked()` はバックエンドの `delete_file` を逐次 await する
  専用メソッドで、`TaskManager` を使っていない。
- Duplicates の `x` が `delete_marked().await` を直接呼び、完了まで UI が止まる。
- 設定の既定 Action `Remove (rm)`（シェルコマンド `rm -rf`）とは別実装であり、
  `x` は組み込み削除、ActionMenu の Remove は設定Action、という二重構造になっている。
- マーク集合も Explorer は `selected_paths`、Duplicates は `duplicate_marks` に分かれており、
  `delete_marked` が両方を都合よく統合している。

#### 方針: Action ではなく「組み込み Task」

マーク済み削除は TaskManager の一級タスクとして扱う。ユーザー設定の Action には
委ねないが、Action と同じタスク体験（進捗・キャンセル・Tasks履歴・失敗詳細・
StatusBar通知）を提供する。

理由:

- 削除は `StorageBackend::delete_file` を使うことで Local / SSH / rclone / OneDrive の
  どのバックエンドでも同じ意味で動く。シェル `rm` はクラウドバックエンドや
  リモート実行設定に依存し、`rm -rf` の挙動も異なる。
- 削除後に `duplicate_marks` / `selected_paths` から成功項目を除去し、
  `duplicates` グループを更新する必要がある。単なるシェルコマンド結果だけでは
  この UI 状態を安全に更新できない。
- `x` の挙動をユーザーの `actions` 設定上書きやショートカット衝突に依存させない。
- Action タスクと同じく、長いリモート削除の進捗・キャンセル・失敗詳細を
  既存の TaskFailure / Task Details / Tasks 画面で確認できるようにする。

#### 実装モデル

```rust
pub enum TaskKind {
    // 既存...
    DeleteFiles { targets: Vec<DeleteTarget>, verify_hash: bool },
    SmartMark { groups: Vec<Vec<FileRef>>, criterion: SmartMarkCriterion },
}

pub enum TaskData {
    Duplicates(Vec<DuplicateGroup>),
    Search(Vec<PathBuf>),
    Deleted { deleted: Vec<FileRef>, errors: Vec<(FileRef, String)> },
    SmartMark { marks: Vec<FileRef>, target_paths: Vec<FileRef> },
}
```

- `TaskClass` は既存の Scan キューを利用（BulkAction と同じ扱い）し、`max_concurrent`
  の対象にする。実行中は他の削除/ディレクトリ移動を抑止する。
- 開始時に `App::delete_marked` はマークを drain せず、対象パスをスナップショットして
  `TaskKind::DeleteFiles` を登録して即 return する。
  - 同じパスを含む実行中 DeleteFiles があれば二重実行を抑止（Info/Error 通知）。
  - `x` キー/実行メニューからの呼び出しは即座に戻り、StatusBar / Tasks に
    `Tasks: 1 | Delete 3 files ... [progress]` が表示される。
- ワーカー:
  - `DeleteTarget` ごとに削除前検証を行い、`StorageBackend::delete_file` を実行。検証はスキャン時メタデータと既定の BLAKE3 再計算を使う。
  - 各開始/完了で `TaskUpdate::Progress(TaskProgress { phase: "Deleting", current, total, message })`
    を送る。既存の進捗バー・パーセント表示を再利用する。
  - 個別失敗しても残りを続行し、`(path, error)` を収集する。
  - `CancellationToken` を各ファイル前に確認。キャンセル時は実行中の1件の完了を待って
    停止し、それまでの `deleted` / `errors` を部分結果として返す。
- 完了・失敗・キャンセル:
  - 全成功: `TaskUpdate::Finished { message: "Deleted N file(s)", data: Some(TaskData::Deleted { deleted, errors: [] }) }`。
  - 一部/全部失敗: `TaskFailure` に要約 `Deleted X/Y; Z failed` と詳細
    （失敗パスとエラー一覧）を入れ、結果データ `TaskData::Deleted` も保持できるよう
    `TaskFailure` または `TaskUpdate::Failed` に部分結果を付随させる。
    Task 一覧は FAILED（赤）、Task Details に Deleted/Errors の両方を表示し、
    Error 通知を出す。
  - キャンセル: `TaskUpdate::Cancelled` にも部分結果 `data: Option<TaskData>` を
    持たせ、削除済みパスを UI 状態へ反映できるようにする。未処理パスはマークを残す。
- 結果適用（App）:
  - `deleted` の `FileRef` を `duplicate_marks` から、パスを `selected_paths` から除去。
  - `duplicates` から `deleted` を除去し、残り1件以下のグループを削除。
  - 失敗・未処理パスはマークを残して再試行可能にする。
  - 完了後に Directory Loader で現在ビューを非同期 Refresh（`refresh().await` を
    UI イベントループで呼ばない）。
  - 成功時は既存同様 `Deleted N file(s)`、失敗時は詳細付き Error 通知。
- Task 画面での表示:
  - Type: `Delete Files`
  - Description: `Delete N marked file(s)`（SSH時は接続先付き）
  - Progress / Results Summary に削除件数・失敗一覧
  - Tasks の `x/c`・`Ctrl+C` で他 Task と同様にキャンセル可能。
- 既定 Action `Remove (rm)` は汎用シェル Action として残すが、マーク済み削除の `x`
  とは別物であることを Guide / README に明記する。設定Actionのショートカットと
  組み込みキーの衝突方針も整理する（`x` はマーク済み削除を優先）。
- Explorer 側のマーク済み削除導線（READMEには `x` の記載があるが現状ハンドラ未接続）も
  同じ `TaskKind::DeleteFiles` を使うように揃える。

### 4.2 スマートマークを組み込みタスク化（`TaskKind::SmartMark`）

#### 方針

- `mark_smart` も `TaskKind::SmartMark` として TaskManager に統合する。
- 対象グループのパス一覧と `leave_newest` / `leave_oldest` の選択をスナップショットして
  タスクを作成し、UI は即 return する。
- ワーカーが各パスについて `backend.get_metadata(p).await` を順次実行し、
  `TaskUpdate::Progress` で `Calculating smart marks (4/12)...` を報告する。
  - 途中の `CancellationToken` をパスごとに確認し、キャンセル可能。
  - 1件でも metadata 取得に失敗した場合は、部分的なマーク変更を行わず
    `TaskFailure`（失敗パスとエラー詳細）にする。
- 完了時は計算したメタデータから keep 対象を除いたマーク対象パスを
  `TaskData::SmartMark { marks, target_paths }` として返し、App が `duplicate_marks` に適用する。
  - 変更対象は開始時スナップショットのグループのみ。実行中に別グループへ移動しても
    対象は変わらない。
  - キャンセル/失敗時はマークを変更しない。
- Task 一覧/Details では Type `Smart Mark`、進捗、結果確認ができ、
  `x/c`・`Ctrl+C` で他 Task と同様にキャンセルできる。
- 実行中は同じグループの N/O 再実行とディレクトリ移動を抑止する。

### 4.3 その他の同期・ブロッキング処理の判定

「何でも Task にする」と Tasks 履歴が UI 操作で埋まるため、以下を基準にする。

- **Task にする**: バックエンド/ファイルシステムへの複数回の I/O、破壊的または
  状態を変更する処理、数秒以上かかり得る処理で、進捗・キャンセル・失敗詳細・
  履歴が有用なもの。
- **Activity にする**: 画面遷移・閲覧に密結合した短〜中時間の待機で、履歴は不要だが
  UI をブロックしてはいけないもの。
- **既存の専用 worker / Loading を維持**: モーダル内の読み込みや背景サービス。

| 処理 | 判定 | 理由 / 扱い |
|---|---|---|
| ディレクトリ移動・Refresh・位置ジャンプ・watcher refresh | Activity（Directory Loader） | 画面遷移そのもの。頻繁に発生し Tasks 履歴には不向き。§3 |
| ローカル→SSH 接続 | Activity (`Connecting`) | 接続待ちを表示し、失敗時は旧画面維持。Tasks 履歴不要 |
| マーク済み削除 / スマートマーク | **Task** (`DeleteFiles` / `SmartMark`) | 複数 I/O・状態変更・キャンセル/失敗詳細/履歴が有用 |
| Action / Terminal / BulkAction | 既存 Task | 変更なし |
| キーワード検索 / 重複探索 | 既存 Task | 変更なし |
| パス補完 (`request_path_suggestions`) | InputBox 内の候補一覧 + `Loading...` | 非同期デバウンス + キャンセルで実装済み。Tasks 履歴には不向き（`docs/path-jump-design.md`） |
| ローカルパスの `canonicalize` / `std::fs::metadata` フォールバック | `spawn_blocking` またはバックグラウンド化 | NFS 等で遅延し得る。ローカル操作の補助であり Task 履歴は不要 |
| Terminal/Edit 開始の SSH 接続待ち | Preview 内プレースホルダ | Task 自体は既に Terminal class。起動待ちの可視化のみ |
| 起動時の SSH 接続 | alternate screen 前の stderr メッセージ | TUI 起動前で TaskManager 管理外 |
| Preview 読み込み・画像デコード/エンコード・ハイライト | 既存 Preview worker + Loading | モーダル/ペイン固有の非同期処理として既に適切 |
| ファイル情報ポップアップの metadata 取得 | 既存 async + ポップアップ Loading | モーダル固有。Task 履歴不要 |
| ActionRunner のコマンド文字列生成 | 同期のまま（必要なら worker 内へ） | CPU のみで通常軽微。大量選択時も Task 履歴には不向き |
| SSH 監視ヘルパー | 背景サービス | ユーザー操作タスクではなく接続監視。失敗は通知 |

### 4.4 Terminal 起動プレースホルダ

- `TerminalSession` に `started_at: Instant` を追加。
- Terminal 描画時、`active_terminal` のセッションの `version() == 0` かつ
  `started_at.elapsed() >= STARTING_PLACEHOLDER_DELAY (150ms)` の間は、
  画面内容の代わりに中央へ `⠋ Starting terminal...`（SSHなら `Connecting...` を含む）を表示。
- 出力が1バイトでも来れば通常の Terminal 描画へ切り替え、既存の
  Edit タイトル/デタッチ/Esc 転送はそのまま。
- `TerminalSession` の起動自体（ローカル PTY の spawn）は軽量なので同期のまま。
  SSH 認証・リモートシェル起動待ちがこのプレースホルダの対象。

## 5. テスト計画

### 5.1 Activity / StatusBar

- 遅延するモック `StorageBackend` を使い、Directory Loader 開始直後に:
  - 呼び出しが即 return し、`activity` が設定される。
  - StatusBar にスピナー + `Loading <target path>`、一覧タイトルに `[Loading...]` が出る。
  - スピナーが tick で変化し、ローディング中も quit/Help 等の入力が処理できる。
- 通知 > Activity > Task 進捗 > 選択情報の優先順位。通知消去後に Activity 表示が復帰。
- 狭い端末（例: 40x12 / 20x5）でラベルが短縮され、ヒント領域や `popup_bounds` を壊さない。

### 5.2 ディレクトリローダー

- Navigate 成功: `current_dir` 更新、hidden/dotdot/current 処理、ソート、選択、
  `update_preview` 呼び出し、activity 解除。
- Refresh 成功: 選択中パス保持、消えた場合のクランプ、activity 解除。
- 失敗: 旧ディレクトリ・旧一覧・選択を維持し、Error 通知。activity 解除、`R` で再試行可。
- 古い request_id の結果が後から届いても無視されること。
- ローディング中の移動/削除キーが抑止され、`Esc` でキャンセルできること
  （キャンセル後に遅延結果が届いても適用されない）。
- watcher の `FileChanged` が複数来ても、非同期 Refresh が1回にまとまること。
- Explorer/ Search 位置ジャンプ / Tasks 復帰 / Duplicates Esc / `R` Refresh の各経路。

### 5.3 削除・スマートマーク・接続・ターミナル

- `TaskKind::DeleteFiles`:
  - `x` 実行で Task が即登録され、UI がブロックせず進捗が StatusBar / Tasks Details に
    表示されること。
  - `backend.delete_file` が使用され、シェル `rm` に依存しないこと。
  - 全成功・部分失敗・全失敗・キャンセルで結果が正しく適用され、成功削除パスが
    marks / duplicates から除去され、失敗・未処理パスは残ること。
  - 部分失敗 Task が FAILED + Error 通知 + 詳細（失敗パス/エラー）になり、
    Tasks の `x/c` / `Ctrl+C` でキャンセルできること。キャンセル時の部分結果も反映。
  - 同一パスへの重複実行抑止と完了後の非同期 Refresh。
- `TaskKind::SmartMark`:
  - `N`/`O` で Task が即登録され、metadata 取得の進捗が表示されること。
  - 完了時に `duplicate_marks` が更新され、失敗/キャンセル時は変更されないこと。
  - metadata 失敗の TaskFailure 詳細、Tasks からのキャンセル、重複実行抑止。
- `Go to Path` の SSH 接続中に `Connecting` 表示、成功後の backend 差し替えと
  ディレクトリロード、失敗時の旧状態維持。
- Terminal/Edit 起動直後は一定時間後に `Starting terminal...` が表示され、
  最初の出力で消えること。既存の Terminal 入力/デタッチに回帰がないこと。
- パス補完が UI をブロックしないこと（`spawn_blocking` / バックエンド非同期 + デバウンス + キャンセル）。

### 5.4 回帰

- Preview/FileInfo の既存 Loading、Task 進捗、各モーダルの排他入力と
  狭い画面クランプ、SSH リモート機能の既存テストを維持する。

## 6. 実装順序

1. `ActivityState` / StatusBar 表示 / スピナー tick / 一覧タイトル表示の共通基盤 + テスト
2. Directory Loader（`DirectoryLoaded` イベント、Navigate/Refresh、Esc キャンセル、
   watcher 非同期化、全ナビゲーション経路の置換）+ テスト
3. `TaskKind::DeleteFiles` / `TaskKind::SmartMark` の TaskManager 統合
   （進捗・部分結果/マーク結果・キャンセル・クリーンアップ）+ テスト
4. Terminal 起動プレースホルダ + テスト
5. ローカル→SSH 接続 Activity / 起動時 stderr メッセージ（パス補完の非同期化は `docs/path-jump-design.md` で対応済み）
6. Guide / README / GEMINI 更新、狭い画面・回帰テスト・手動確認

## 7. 対象外 / 将来

- バックエンドへの中止要求の即時中断保証（SFTP/rclone/OneDrive の進行中呼び出しは
  結果破棄が基本。真の中断は各バックエンド/トランスポート側の対応が必要）
- ネットワーク転送バイト数や転送速度の表示
- ディレクトリ一覧の段階的ストリーミング表示（全件取得後に反映する現方式を維持）
- 全画面のスプラッシュ/モーダルローディング（既存 UI の一貫性を優先）
- Activity 履歴の永続化・タスク履歴への統合（Tasks と Activity は別概念として維持）

## 8. ディレクトリ遷移ローディングの実装確認（追補）

実装を確認した結果、`begin_directory_load_from()` による非同期 Directory Loader と `ActivityState` / `DirectoryLoaded` は既に存在するが、**すべてのディレクトリ遷移経路で使われていない**。

### 8.1 既に非同期ローダーを使っている経路

- 検索結果の位置ジャンプ (`open_path_location` / `open_search_result_location`)
- `navigate_back()` で Explorer へ戻る際の Refresh
- `open_task_at()` の Terminal/Action 再アタッチ時の Refresh
- ファイル監視 (`FileChanged`) による Refresh
- タスク完了後の `pending_refresh`（Explorer 表示中）

これらは `pending_directory_load` と `ActivityState` を設定し、StatusBar に `⠋ Loading <path>...` / `⠋ Refreshing <path>...`、Explorer タイトルに `Files [Loading...]` / `Files [Refreshing...]` を表示する。

### 8.2 未対応の経路（UI を同期ブロックし、ローディング表示がない）

- Explorer で `Enter` / `Right` / ダブルクリックした際の `activate_selected_entry()` → `refresh().await`
- `Backspace` / `Left` の `go_to_parent()` → `refresh().await`
- マウスダブルクリックによるディレクトリ移動 → `refresh().await`
- `Go to Path` / `navigate_to()` のバックエンド切替・移動（`od://` / `rc://` / Local / SSH 接続を含む）
- ContextMenu の Refresh など `refresh_current_view()` を直接呼ぶ経路
- 既知の未対応処理（`delete_marked` / `mark_smart` の直接 await と完了後 `refresh().await`）

### 8.3 表示の問題点

- 非同期ローダー中の StatusBar スピナーは `⠋` 固定表示で、`ActivityState.started_at` を使ったアニメーション tick がない（`next_tick_delay()` が Activity のみでは tick を返さない）
- 非同期ローダー中も古い一覧がそのまま操作可能に見える。タイトルと StatusBar で示しているが、一覧側のローディング表現（中央プレースホルダや操作ロック）はない
- `begin_directory_load_from()` は新しい要求で `pending_directory_load` を上書きするが、古い要求との競合・`previous_dir` の扱いを遷移経路ごとに統一する必要がある
- `Esc` で `cancel_activity()` は pending を破棄するが、遷移先のバックエンド接続処理そのものはキャンセルできない

### 8.4 設計方針

1. **全ディレクトリ遷移を共通の `navigate_directory(target, mode, select_path)` に集約**
   - `activate_selected_entry`、`go_to_parent`、マウスダブルクリック、`navigate_to`、ContextMenu Refresh、`refresh_current_view` の Explorer 経路を統一
   - `event_tx` がある通常 TUI では必ず `begin_directory_load_from()` を使用し、`await` 完了まで UI をブロックしない
   - `event_tx` がないテスト環境では従来の同期フォールバックを維持
   - バックエンド切替（`od://` / `ssh://` / `rc://`）は接続・認証・バックエンド生成も含めて Activity 表示し、完了後に Directory Loader で一覧取得する（少なくとも接続開始前に `Loading/Connecting...` を表示して即座に描画する）
2. **Activity のスピナーアニメーション**
   - `ActivityState` がある間は `preview.loading_animation_ms`（既定 120ms）と同じ間隔で `next_tick_delay()` が tick を返し、フレームを進める
   - `preview.loading_animation = false` の場合は静止アイコンまたは省略でもよい
3. **ローディング中の一覧表現**
   - 古い一覧は残し、タイトルを `[Loading...]` / `[Refreshing...]` にする
   - 遷移中は一覧のクリック/開く/削除などを無効化するか、新しい遷移要求で置き換える（実装時にどちらかに統一）。少なくともローディング中の二重起動を抑止する
   - 読み込み失敗時は `previous_dir` に戻し Error 通知、Refresh 失敗時は現在の一覧を維持
4. **キャンセルと世代管理**
   - 新しい要求は `activity_id` を進めて古い結果を破棄
   - `Esc` は pending を破棄して Activity を消す（バックエンド処理は結果破棄）
5. **テスト**
   - Terminal / Explorer の Enter・Backspace・Goto・マウスダブルクリック・Refresh で、完了前に Activity と Explorer タイトルのローディング表示が立つこと
   - 遅いバックエンド（wiremock / 遅延 mock）で UI がブロックされず入力可能であること
   - 失敗時に元のディレクトリ・一覧が維持されること
   - E2E でディレクトリ遷移中の StatusBar / タイトル表示を確認

### 8.5 懸念点の深掘り

#### 8.5.1 同期処理から非同期化する際の状態管理

- `open_path_location()` は現在 `current_dir` を先に更新してから `begin_directory_load_from()` を呼ぶ。読み込み中に `Esc` でキャンセルした場合、`pending_directory_load` は消えるが `current_dir` は遷移先のまま残り、一覧は旧ディレクトリのままという不整合になり得る
- 設計では Navigate 時に `current_dir` を確定前に書き換えず、`PendingDirectoryLoad.target_path` を表示用に使い、成功時のみ `current_dir` を更新する。既存の `open_path_location` / `open_task_at` など前倒し更新している箇所も統一する
- `cancel_activity()` は `pending_directory_load.previous_dir` を復元できるようにし、古い要求の `DirectoryLoaded` は `activity_id` 不一致で破棄する。連続で遷移した場合は最新の要求だけを採用する
- 読み込み中に旧一覧の操作を許可すると、操作対象と表示先が食い違う。**旧一覧は表示したまま操作を抑止**するか、操作時に新しい遷移要求へ置き換えるかをどちらかに統一する（推奨: 旧一覧は操作不可、キーは `Esc` キャンセルのみ受け付ける）

#### 8.5.2 Activity の tick と描画

- 現状 `next_tick_delay()` は `preview_loading` / 通知 / マーキー / タスク実行中 / アクティブ Terminal は見るが、`app.activity` だけでは短い tick を返さない。そのため StatusBar の `⠋` が回らず、Activity 中に再描画も起きにくい
- `activity.is_some()` の間は `preview.loading_animation_ms`（既定 120ms）で tick を返し、フレームを進める。`preview.loading_animation = false` の場合は静止表示（または初期フレーム固定）とする
- 通知が優先表示される間は StatusBar の Activity が隠れるが、Explorer タイトルの `Files [Loading...]` は残すため、狭い画面でもローディングを認識できるようにする

#### 8.5.3 バックエンド切替と接続時間

- `navigate_to()` で `od://` / `rc://` / `ssh://` へ切り替える場合、トークン読込・設定読込・SSH 接続・OneDrive/SharePoint の discovery が発生する。現在はバックエンド生成をその場で `await` してから `refresh` するため、Activity を出す前に UI が止まり得る
- `navigate_to` のバックエンド解決もバックグラウンド化し、開始時点で `Connecting...` / `Loading...` を表示する。SSH は `SshBackend::connect` の完了を `BackendConnected` 系イベントで受け取る（[`loading-indicators-design.md`](loading-indicators-design.md) の既存方針を踏襲）
- 接続中に `Esc` でキャンセルしても、バックグラウンド接続処理自体は完了して結果が破棄される（真の中断は SshBackend のキャンセル対応が必要）。キャンセル後は元のバックエンド・一覧を維持する

#### 8.5.4 既存テストへの影響

- 多くの既存テストは `App::new`（`event_tx = None`）で `refresh().await` を直接呼び、完了直後に `entries` を検証している。同期フォールバックを残すため影響を抑えられるが、`event_tx` ありのテストは `DirectoryLoaded` イベントを明示的に配送する必要がある
- `activate_selected_entry` / `go_to_parent` の挙動を非同期化すると、既存の E2E テストの「キー送信直後に screen を見る」待ち条件と、`FileChanged` と競合するケースを再確認する必要がある
- 遅延 mock を使った Activity 表示テストでは、完了前の `pending_directory_load` / `activity` / Explorer タイトルを検証するタイミングを明示的に待つ

### 8.6 モーダルな「同期ロードポップアップ」方式の検討

要件として「非同期ローダー（バックグラウンドで一覧だけ更新）ではなく、ポップアップを出して同期的に待つ UX を維持しつつ、ローディング表示とキャンセルを受け付けたい」場合の実現方式を整理する。

#### 8.6.1 純粋な同期呼び出しでは要件を満たせない

`list_directory().await` を UI スレッド上でそのまま待つと、呼び出し前に 1 フレーム描画してポップアップを出せても、待機中はイベントループが回らないため以下ができない。

- スピナーのアニメーション更新
- `Esc` や `Ctrl+]` の入力受付
- ウィンドウリサイズへの追従

したがって「キャンセルを受け付ける」には、**見た目と操作はモーダル同期ロードのまま**、内部的にロード処理を別タスク/スレッドで走らせ、モーダルポップアップ内の小さなループで結果と入力を待つ必要がある。

#### 8.6.2 提案フロー

1. ディレクトリ遷移を開始したら即座に `LoadingPopup` を描画する（対象パス、`Loading...` / `Refreshing...`、スピナー、`[Cancel]` ボタン、`Esc` 案内）
2. `list_directory()`（およびバックエンド切替時は接続処理）をバックグラウンドタスクとして spawn する
3. モーダルポップアップ内で `tokio::select!` により以下を待つ
   - ロード完了（成功/失敗）
   - `Esc` / `[Cancel]` クリック / `Ctrl+]`
   - スピナー更新用 tick
4. ロード成功時はポップアップを閉じ、`current_dir` と一覧を更新する
5. 失敗時はポップアップを閉じ、元のディレクトリ・一覧を維持して Error 通知
6. キャンセル時はポップアップを閉じ、元のディレクトリ・一覧を維持する。遅延して届いた結果は `request_id` 不一致で破棄する
7. ポップアップ表示中は他のキー・マウス操作（背面の一覧操作）を消費し、モーダルとして扱う

#### 8.6.3 長所

- ロード中に他のディレクトリ操作・ファイル操作・タスク起動ができないため、古い一覧と遷移先が食い違う競合状態を避けられる
- `current_dir` を成功時だけ更新すればよく、失敗・キャンセル時の状態復元が単純になる
- ユーザーに「待っている」ことが明確で、進捗表示とキャンセル操作が 1 か所に集約される
- 既存の同期ロードに近いメンタルモデルを維持できる

#### 8.6.4 懸念点と対策

- **内部的には非同期**: 完全な同期実装ではキャンセル/スピナーを両立できない。実装はバックグラウンドタスク + モーダル待機ループになることを明記する
- **キャンセルの実効性**: `StorageBackend::list_directory()` はキャンセルトークンを受け取らない。キャンセル時は `JoinHandle::abort()` と世代 ID で結果破棄を行うが、SFTP の送受信中や rclone 子プロセス実行中に future を drop すると接続プールの状態が壊れる可能性がある。SshBackend は中断後に該当 SFTP セッションを破棄/再接続するか、リクエストキャンセルを安全に扱えるよう別途対応が必要。少なくとも「即座に画面は戻るがバックエンド処理は完了を待つ/破棄する」ケースを明示する
- **モーダル中の他イベント**: タスク完了イベント、ファイル監視イベント、プレビュー結果、通知期限、スライドショー等の tick をどう扱うかを決める必要がある。ポップアップ中は背面操作と競合するイベントを保留または破棄し、ロード完了後に通常ループへ戻す。タスク完了通知は失わないよう保留キューを検討する
- **バックエンド切替**: `od://` / `ssh://` / `rc://` 切替では接続処理と旧バックエンドの状態保持が必要。キャンセル時に旧バックエンドへ戻れるよう、新バックエンドは接続成功後に差し替える（接続前に `self.backend` を置き換えない）
- **優先表示**: ステータスバーに通知がある場合でもポップアップは前面に表示されるため、ローディング表示自体は隠れない
- **テスト**: `event_tx` ありの経路ではモーダルループのテストが必要。既存の同期 `refresh().await` テストは `event_tx = None` のフォールバックとして維持する
- **既存の非同期 Directory Loader との関係**: 現在の `begin_directory_load_from` / `DirectoryLoaded` / `ActivityState` は非モーダル用として残すか、モーダル LoadingPopup に置き換えるかを決める。全経路をモーダル方式へ統一するなら、非モーダル用の状態・イベントを簡素化できる可能性がある

#### 8.6.5 推奨

モーダルな同期ロード UX を望む場合は、**「ポップアップ + バックグラウンドタスク + モーダル待機ループ」** が現実的で、純粋な同期呼び出しより要件を満たしやすい。実装前の確認事項として、SFTP/rclone の中断安全性と、モーダル中に保留するイベントの範囲を決める必要がある。

#### 8.6.6 非モーダル（ステータスバー）方式との関係

内部実装だけを見れば、モーダル LoadingPopup 方式も非モーダル Directory Loader 方式も同じ非同期プリミティブを使える。

- `list_directory` をバックグラウンドタスクとして spawn
- 完了を `BackgroundEvent::DirectoryLoaded` 系イベントで受け取る
- `request_id` / `activity_id` で古い結果を破棄
- Activity の tick でスピナーを更新

したがって「内部的に非同期ならステータスバー方式と同じ」という理解は、**バックエンド処理・イベント配送・キャンセル結果破棄の層ではほぼ正しい**。違いは UI ポリシーと入力ゲーティングにある。

| 観点 | ステータスバー方式（非モーダル） | LoadingPopup 方式（モーダル） |
|---|---|---|
| ロード中の背面 UI | 操作可能。別ディレクトリ移動・タスク・Preview 等が動く | 背面操作を入力レイヤーで抑止。Esc / Cancel / Ctrl+] のみ |
| ロード表示場所 | StatusBar の Activity + Explorer タイトル | 中央のモーダルポップアップ（常に前面） |
| 古い一覧の扱い | 表示したまま | ポップアップの背後に保持。完了/失敗後に戻る |
| 複数遷移の競合 | latest-wins で複数要求が競合し得る | 実行中は新規遷移不可なので単純 |
| 失敗・キャンセル時の復元 | `previous_dir` と一覧の整合を個別に管理 | 成功時のみ `current_dir` を差し替えればよい |
| 実装の中心 | メインイベントループ + 状態機械 | メインループ + 排他 `InputLayer::DirectoryLoading`（専用の入れ子ループは必須ではない） |
| 通知との関係 | 通知が優先され StatusBar の Activity が隠れ得る | ポップアップは通知より前面で常に見える |

実装上の推奨:

- 非同期タスク・イベント・キャンセル処理は共通化し、**表示と入力ゲーティングだけをモーダル/非モーダルで切り替える**
- モーダル方式も `tui/mod.rs` のメインイベントループに `InputLayer::DirectoryLoading` を追加し、イベントを消費しつつ `DirectoryLoaded` と tick を処理する形にすれば、専用の `tokio::select!` 入れ子ループを新設せずに実現できる
- この場合もバックエンドのキャンセル実効性（SFTP/rclone の future drop）は共通の課題として残る

#### 8.6.7 リモートバックエンドで操作を抑止するべきか

結論として、**リモートではモーダルに入力操作を抑止した方が安全に後処理しやすい**。ただし「UI の入力抑止だけ」では不十分で、バックエンド種別ごとのキャンセル安全策と、既に動いているバックグラウンドタスクの扱いを決める必要がある。

##### バックエンド別の危険性

- **SSH / SFTP (`SftpPool`)**
  - 接続は `SftpPool` が複数の `SftpClient` を `AsyncMutex` で共有する。リクエスト送信中・応答読み取り中に future を drop すると、同じセッションに部分的/未読の応答が残り、プロトコルストリームがずれる危険がある
  - `SftpPool::execute` は transport error 時のみ再接続する。プロトコル不整合は transport error と判定されない可能性がある
  - 入力抑止で他の UI 操作が同じスロットを使うのを防げるが、preview worker・検索/重複タスク・ファイル操作タスクは `Arc<backends>` を保持したまま並行実行され得る
  - 対策案: キャンセル時は future を即 drop せず**結果を破棄するだけにしてリクエスト完了を待つ**か、`SftpPool::execute` にキャンセル対応を追加し、キャンセル時はそのスロットの `SftpClient` を kill して `None` に戻してから mutex を解放する。部分応答を残したままセッションを再利用しない
- **rclone**
  - `list_directory` / `read_file` などは `Command::output().await` で子プロセスを待つ。future を drop しても子プロセスが残る可能性があるため、`kill_on_drop(true)` と明示的な kill/wait が必要
  - 子プロセスは独立しており SFTP のような共有ストリームはないが、同じリモートパスに対する一覧と削除/移動が並行すると結果が不定になる。UI のモーダル抑止で新規操作は防げるが、既存のバックグラウンドタスクは同様に残る
- **OneDrive / SharePoint (Graph HTTP)**
  - HTTP リクエストの future drop は比較的安全だが、refreshtoken の更新が並行すると token 更新の競合が起き得る。モーダル中も preview/検索タスクが `get_valid_token()` を呼ぶ可能性がある
  - Graph はサーバー側で操作が完了している可能性があるため、キャンセル後に一覧を再取得して状態を確定させる必要がある

##### 既存のバックグラウンド処理との関係

モーダル LoadingPopup で抑止できるのは**UI からの新しい操作**だけである。以下は `Arc<StorageBackend>` を保持して動き続ける可能性がある。

- Preview worker（画像読み込み・デコード・先読み）
- 重複探索 / キーワード検索タスク
- 非特権 FileOperation タスク
- ターミナル/アクションタスク（SSH リモート実行）
- ファイル監視（Local のみ。SSH は任意のリモート監視）

したがって「リモートでは操作を抑止すれば安全」と言うには、次のどちらかを追加する必要がある。

1. **遷移前に競合タスクを静止する**: 現在ディレクトリの Preview 先読みをキャンセルし、検索/重複/ファイル操作タスクにはキャンセルトークンを立て、完了を待つ（または「実行中のため移動できません」と通知）
2. **バックエンド操作ゲートを設ける**: リモートバックエンドに共有の操作ゲート（例: `RwLock` / `Semaphore`）を置き、ディレクトリ遷移中は新規の一覧・変更操作を待機させる。長時間の検索全体をロックするとナビゲーションまで待たされるため、ファイル単位でロックを取得する設計にする

##### 推奨する方針

- **モーダル LoadingPopup は全バックエンドで採用**し、ロード中の UI 操作を抑止する
- **SSH のキャンセル**は「即座に画面は戻すがリクエストは完了を待って結果破棄」または「キャンセル時に該当 SFTP セッションを kill して再利用しない」のどちらかに統一する。部分応答を残したセッションを再利用しない
- **rclone** は子プロセスを `kill_on_drop(true)` にし、キャンセル時に kill + wait する
- **OneDrive / SharePoint** は HTTP リクエストのキャンセルを許容し、キャンセル後に必要なら一覧を再取得する。token refresh は単一ロックで直列化する
- 遷移中に走っている背景タスクのうち、変更操作（delete/move/copy/chmod/chown/write/dir create）と、同じディレクトリを対象とする Preview 先読みはキャンセルまたは待機の対象にする
- `Esc` の意味を「画面を即座に戻す（バックエンド処理は結果破棄）」にするか「安全に中断できるまで待つ」にするかをバックエンドごとに明示する

#### 8.6.8 キャンセル時の UX: 結果破棄 + 即時復帰の条件

キャンセル時に「リクエスト完了を待ってからポップアップを閉じる」より、**UI は即座に元のディレクトリへ戻し、遅延結果を `request_id` で破棄する**方が操作感は良い。ただし「単に future を drop して放置する」ではなく、**バックエンドの安全な後始末を保証できること**が条件になる。

- **OneDrive / SharePoint (HTTP)**: リクエスト future の drop で HTTP 通信を中断できるため、即時復帰 + 結果破棄で問題が少ない。token refresh は直列化する
- **rclone**: キャンセル時に子プロセスを kill + wait する。放置せず、必ずプロセスを回収する
- **SSH / SFTP**: 即時復帰するなら、キャンセルしたリクエストのセッションを再利用してはならない。該当 `SftpClient` を kill してプールから外し、次のリクエストで遅延再接続する（またはバックグラウンドで安全に完了させてからセッションを返す）。これを実装できるなら即時復帰が可能
- セッションの kill/再接続を実装しない場合のみ、「安全に中断できるまで待つ」方式にフォールバックする（この場合は Esc 後にポップアップを「Cancelling...」表示にして、完了後に閉じる）

推奨:

1. Esc / Cancel 押下でポップアップを即座に閉じ、元のディレクトリ・一覧へ戻す
2. その遷移の `request_id` を無効化し、遅延結果は破棄する
3. バックエンド側では rclone は kill+wait、SSH は使用中 SFTP セッションを破棄して遅延再接続、HTTP はリクエスト中断を行う
4. セッション破棄が保証できないバックエンド実装では「Cancelling...」を表示し、安全に完了してから閉じる

これにより、通常はストレスなく元の画面へ戻りつつ、部分応答を残したセッション再利用によるプロトコル破損を防げる。
