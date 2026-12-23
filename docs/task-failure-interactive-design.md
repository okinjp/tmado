# Task 失敗表示・インタラクティブ Action/Task 設計

## 目的

1. Task が失敗したとき、原因・終了コード・出力末尾が StatusBar と Task History /
   Task Details で確実に確認できるようにする。
2. Action / Task の実行中にパスワードプロンプト（sudo 等）、確認入力、SSH パスフレーズ、
   対話的コマンドへ応答できるようにする。
3. Action 単位の一時的な特権昇格（`sudo`）を、パスワードを tmado に保存せず
   PTY 上の通常の sudo プロンプトとして実行できるようにする。
4. 遠隔（SSH）Action/Task でも同じ体験を提供し、ローカル実行と同じ入出力経路を使う。
5. 正常終了・エラー終了・panic・終了シグナル時に端末モード/マウス/代替画面を確実に復元し、
   終了時に残ったキー入力や画面の残滓を後続シェルへ漏らさない。

## 1. 現状調査（失敗表示の欠落箇所）

| 経路 | 現状の処理 | 問題 |
|---|---|---|
| 検索・重複探索 (`spawn_core_task`) | エラーを `TaskUpdate::Failed(error.to_string())` にし、`TaskManager::process_events` → `App::process_task_events` で `Error` 通知 | 通知は出るがタスク ID/説明がなく文脈不足。`anyhow` の原因チェーンは `to_string()` で切れる。詳細エラーは Task Details の 1 行のみ |
| Action/Terminal 起動失敗 (`launch_terminal_job`) | `task_manager.apply_event(Failed)` を直接呼び、個別に `notify(Error, "Failed to start terminal: ...")` | 通知経路が他と不統一。Task 詳細に追加情報なし |
| Terminal/Action の非ゼロ終了 (`poll_terminal_tasks`) | `task_manager.apply_event(Failed("Terminal exited with code N"))` を直接呼ぶ。通知なし。セッションを `terminals.remove` で即削除 | **StatusBar にエラーが出ない**。Task Details も終了コードだけで、端末に出ていた stderr/エラーメッセージはセッション削除とともに消える。ユーザーには「Task が FAILED になったが何が起きたか分からない」状態になる |
| BulkAction (`launch_scan_task`) | `tokio::process::Command` を PTY なしで spawn。デフォルト stdio のまま。stdout/stderr を捕捉しない | 失敗時の stderr が Task に残らない。出力が TUI 画面を壊す可能性がある。入力プロンプトは TTY がなく失敗/ハングする |
| 通知 (`NotificationCenter`) | Error は `dismissible` で手動消去まで残るが、同一レベルは上書き | 最新エラーだけ StatusBar に出る。複数同時失敗は Task History 側で追う必要がある |
| Task 詳細 (`task_details_text`) | `TaskStatus::Failed(error)` の文字列だけを `Error` 行に表示 | 終了コード・出力末尾・原因チェーン・操作コンテキストがない。BulkAction のどのコマンドで失敗したかも不明 |
| ActionForm / Action 実行 | 単一 Action は `TerminalSession`（PTY）で実行し Terminal フォーカスへ移る。BulkAction は非 PTY | 単一 Action は対話可能だが、キュー待ち時は `PendingTerminal` が `focus_on_start` を保持しないため、開始されても Terminal へフォーカスされずプロンプトが見えない。BulkAction は基本的に対話不可 |
| Terminal 画面と Task | 入力は Terminal フォーカス時のみ `handle_terminal_event` から PTY へ転送 | パスワード等の入力自体は可能だが、Action に昇格指定や対話モードの概念がなく、隠れたプロンプトへの導線・表示もない |
| プロセス終了 | `TerminalSession::kill` は直接の child（`sh`）を kill | `sh -c command` の子プロセス（sudo 等）が残る可能性。特権昇格対応では確実なプロセスグループ終了が必要 |

### 失敗表示の根本原因

- Terminal/Action の終了が `TaskManager` のイベントパイプラインを迂回して
  `apply_event` されており、通知処理と結び付いていない。
- セッション削除前に端末画面の出力末尾を保存していないため、最も有用な
  エラーメッセージが失われる。
- 失敗情報の型が単一の文字列しか持たず、「StatusBar 向け要約」と
  「Task Details 向け詳細」を分離できない。
- BulkAction の stdio が捕捉されず、PTY もない。

## 2. 失敗情報モデルと表示設計

### 2.1 データモデル

`TaskStatus::Failed(String)` は互換性のため維持しつつ、`TaskRecord` に
失敗詳細を追加する。

```rust
#[derive(Clone, Debug, Default)]
pub struct TaskFailure {
    /// StatusBar / Task 一覧向けの短い要約（1 行）
    pub summary: String,
    /// Task Details 向けの詳細（原因チェーン、終了コード、出力末尾など複数行可）
    pub detail: Option<String>,
}
```

- `TaskUpdate::Failed` を `Failed(TaskFailure)` へ変更する。
  既存のコンストラクタ・テストは `TaskFailure::from_message(...)` で移行する。
- `TaskStatus::Failed(String)` は `summary` と同期し、既存の色/ラベル判定を維持。
- `TaskRecord` に `failure: Option<TaskFailure>` を追加（成功・キャンセル時は None）。

### 2.2 終了コード・出力末尾の取得

Terminal/Action の非ゼロ終了時、`terminals.remove(&path)` の前に
`TerminalSession` の vt100 画面から出力末尾を取得する。

- `TerminalSession` に `screen_tail(max_lines, max_bytes) -> String` 相当を追加。
  `parser.lock().screen().contents()` から空行・制御 ANSI を除去し、
  末尾最大 30 行 / 8KiB に切り詰める。
- 端末出力は **メモリ上の Task 履歴にのみ保持** し、ログファイルや永続キャッシュへ
  書かない。
- 終了コード:
  - 0: 既存どおり `Finished("Terminal exited")`
  - 非 0: `summary = "Exited with status N"`、`detail` に出力末尾。
  - signal/不明: 取得できる範囲で同様。
- BulkAction（非 PTY）:
  - stdout/stderr を `Stdio::piped()` で捕捉し、リングバッファ（末尾 8KiB）に保持。
  - `summary = "Command failed (exit N)"` 等、`detail` に失敗コマンドと出力末尾。
  - 明示的に stdin を null にして TUI の入力を奪わせない（非対話 Bulk の場合）。
  - 出力を TUI へ直接流さない。
- 検索・重複探索など `anyhow::Error`:
  - `format!("{:#}", error)` で原因チェーンを detail に保存。
  - summary は最初の 1 行 / 適切な長さに要約。
- 起動失敗: summary と detail に OS エラー、コマンド/バックエンド情報を保存。

### 2.3 すべての完了を共通経路へ

`TaskManager::apply_event` を直接呼ぶ箇所を整理し、App 側で
「適用 + 変更時通知」を一箇所に集約する。

```rust
impl App {
    fn apply_task_event(&mut self, event: TaskEvent) -> bool {
        let changed = self.task_manager.apply_event(event.clone());
        if changed {
            if let TaskUpdate::Failed(failure) = &event.update {
                if let Some(task) = self.task_manager.get(event.task_id) {
                    self.notify(
                        NotificationLevel::Error,
                        format!(
                            "Task #{} ({}) failed: {}",
                            task.id, task.description, failure.summary
                        ),
                    );
                }
            }
        }
        changed
    }
}
```

- `spawn_core_task` のイベントは `process_events` が返したものについて
  同じ通知処理を通す（重複通知しないよう `apply_event` 適用済みイベント用の
  `notify_task_event` と分ける）。
- `poll_terminal_tasks`、`launch_terminal_job` の失敗もこの経路へ寄せる。
- 既に終了済み/キャンセル済みタスクへの遅延 Failed は `apply_event` が false を
  返すため通知しない（キャンセル後にエラーバナーを出さない）。

### 2.4 StatusBar / Task History / Task Details 表示

- **StatusBar 通知（Error, 消去まで残る）**:
  - 形式: `Error: Task #12 (Action: Deploy) failed: Exited with status 1`
  - summary のみ。長い場合は StatusBar の右寄せヒントと同じ幅計算で末尾/中央省略し、
    1 行を超えない。
  - 既存の通知優先順位（Error は下位通知を上書きしない/下位は上書きしない）に従う。
- **Task History 一覧**:
  - 既存の状態色（FAILED は赤）と `[TTY]` 等のマーカーを維持。
  - 説明が長い場合も既存の省略ロジックを維持。
- **Task Details**:
  - 既存の `Error : ...` を拡張し、失敗セクションを表示する。

```text
 Error
   Failed      : Exited with status 1
   Detail      :
     fatal: could not read from remote repository
     ...
```

  - detail は折り返し表示し、Task Details の既存スクロール（Up/Down/Page/Home/End）で
    全文閲覧可能。スクロール位置は進捗更新で保持し、別タスク選択時のみ先頭へ。
  - 複数行の detail がある場合も Task 一覧の行は 1 行に収める。
- 成功時は failure をクリア。再起動/再実行は新規 Task なので混在しない。

### 2.5 テスト（失敗表示）

- Terminal/Action が stderr に `boom` を出して exit 7 で終了した場合:
  - Task 状態が Failed、終了コード 7 が summary に含まれる。
  - `failure.detail` に `boom` が含まれる（セッション削除後も）。
  - Error 通知が 1 回だけ出て Task ID/説明/失敗要約を含む。
  - Task Details の描画文字列に `boom` と終了コードが表示される。
- `spawn_core_task` 相当のバックグラウンド失敗（モック/不正パス）で
  Error 通知と failure 詳細が設定され、原因チェーンが含まれること。
- 起動失敗（存在しないコマンド等）で通知・詳細が一度だけ設定されること。
- キャンセル後に遅延 Failed が来ても通知されず、状態が Cancelled のままであること。
- BulkAction 失敗時:
  - stderr が TUI に出ず、failure.detail の末尾に含まれる。
  - 失敗したコマンドで停止し、後続コマンドが実行されない。
- 複数タスク失敗時に Task History の各レコードへ失敗詳細が保持されること。

## 3. インタラクティブ Action / Task 設計

### 3.1 基本方針

- 対話入力の表示・入力先は既存の **Terminal ペイン（PTY）** を再利用する。
  TUI 内に別の入力欄を新設して秘密情報を保持するのではなく、sudo / SSH / コマンド自身が
  制御端末を介してプロンプトを出し、ユーザーが Terminal へ直接入力する。
- tmado はパスワード・パスフレーズを変数・ログ・Task 説明・コマンド引数・
  永続ファイルへ保存しない。
- 特権昇格は Action 単位の明示設定で `sudo` をラップするだけに留め、
  tmado 全体を root 化する状態は持たない。

### 3.2 ActionConfig 拡張

```toml
[[actions]]
name = "Deploy"
command = "systemctl restart myapp"
elevation = "optional" # none (default) | sudo | optional
interactive = true     # 複数選択で BulkAction になる場合も PTY で対話実行
```

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ElevationMode {
    #[default]
    None,      // 常に通常実行
    Sudo,      // 常に sudo
    Optional,  // 実行のたびに ActionForm で sudo 有無を選ぶ（既定は通常）
}

pub struct ActionConfig {
    // 既存フィールド...
    #[serde(default)]
    pub elevation: ElevationMode,
    /// 複数コマンドになる bulk 実行でも PTY を使う。
    /// 単一コマンド Action は従来どおり PTY。
    #[serde(default)]
    pub interactive: bool,
}
```

- `ActionRunner` のプレースホルダ処理・コマンド生成は維持し、実行ラッパーだけを追加する。
- 単一コマンド Action は既存どおり PTY（対話可能）。
- 複数コマンドでも、`interactive = true` の場合は非対話 BulkAction にせず
  PTY タスクとして実行する。`elevation = "sudo"` の場合も常に PTY。
  `elevation = "optional"` の場合は実行時選択で sudo が選ばれたときだけ
  PTY 対話タスク、通常選択なら非対話 BulkAction とする。
- 既存 `confirm` / `bulk` / `separator` / ショートカットは維持。
- `ActionMenu` のプレビュー/説明に `[sudo]` / `[sudo optional]` / `[interactive]`
  バッジを表示し、実行前に何が起きるか分かるようにする。
- 設定の不明な `elevation` 値は設定ロード時に警告して `none` へフォールバック
  （既存設定の後方互換）。

### 3.3 時々だけ特権が必要な場合（`elevation = "optional"`）

常に root が必要な操作ばかりではないため、Action 設定で
「通常は非特権、必要な実行のときだけ sudo」を選べるようにする。

- `elevation = "optional"` の Action は、実行のたびに **既定 OFF** の
  `[ ] Run with sudo` トグルを ActionForm に表示する。
  - トグルは `Tab` / `Shift-Tab` のフォーカス移動に含め、`Space` / `Enter` で切替。
    `Enter` がトグルのときは実行せず切替だけ行う。
  - フィールドがなく `confirm = false` の Action でも、optional の場合は
    選択画面を省略せず ActionForm を開く（既存の直接実行バイパスを適用しない）。
  - タイトル/実行ボタンに `[sudo]` の選択状態を表示し、ActionForm のコマンド
    プレビューも選択に応じて `sudo -- sh -c '...'` / 通常コマンドを切り替える。
  - Action キャンセル・実行完了・別 Action 起動時に選択状態はリセットし、
    次回は常に通常実行から始める（選択が残って意図せず昇格しない）。
- `elevation = "sudo"` は従来どおり常時昇格（トグルなし）。
  `elevation = "none"` は通常実行のみ。
- 実行時の判断は `action_elevated_now: bool` に保持し、実際の `sudo` ラップは
  `ActionConfig.elevation == Sudo || (elevation == Optional && action_elevated_now)`
  のときだけ適用する。通常選択時は sudo を呼ばず、パスワードプロンプトも
  認証キャッシュも必要としない。
- 権限不足で通常実行が失敗した場合は、Task 失敗詳細（§2）に stderr/終了コードが
  残る。同じ Action を再度開き、トグルを ON にして再実行できる。
  自動リトライによる権限昇格は行わない（途中まで実行されたコマンドの再実行や
  意図しない昇格を避けるため、必ずユーザー選択を挟む）。
- コンテキストメニュー/設定ショートカットから実行した場合も同じ ActionForm を通る。
- SSH モードでも同じで、トグル ON のときだけリモートの
  `sudo -- sh -c '...'` を PTY 上で実行する。
- `ActionForm` の既存入力欄はパスワードを入れない。sudo のパスワードは
  §3.4 のとおり TTY プロンプトで入力する。

### 3.4 一時的特権昇格（sudo）の実行方法

- コマンド文字列をシェル経由でラップする。パス・コマンドは `shell_quote` で保護。
  - ローカル:
    `sudo -- sh -c '<command>'`
  - SSH:
    `cd -- '<remote_cwd>' && sudo -- sh -c '<command>'`
  - cwd は sudo 実行前のディレクトリを継承する。
- `sudo -S` / 標準入力へのパスワード供給 / `sudo` のパスワード保持は行わない。
  sudo が `/dev/tty` に対して出す通常のパスワードプロンプトを PTY 上にそのまま表示し、
  ユーザーが Terminal へ入力する。
- sudo の認証キャッシュ（timestamp_timeout）は OS/リモート側の sudoers 設定に従う。
  tmado は `sudo -k` を自動実行しない（ユーザーの他作業の認証状態を壊さないため）。
  「一時的」は tmado が資格情報や root シェル状態を保持しないことを意味する。
  キャッシュを無効化したい場合は sudoers 側で `timestamp_timeout=0` を設定する旨を
  README/Guide に記載する。
- SSH モード:
  - 既存 `SshConnectionSpec` の `BatchMode=yes` は SSH 自体の認証を非対話にするが、
    リモートで起動した `sudo` のプロンプトは `ssh -tt` の PTY 上で動作する。
  - tmado の追加オプション次第でリモート sudo の設定に従う。
- 将来の `doas` / `pkexec` 等は `ElevationMode` の追加で拡張可能にする。
- 失敗時は §2 の failure summary/detail に終了コードと端末出力末尾を保存する
  （sudo のプロンプト表示は含まれ得るが、入力したパスワードは端末エコーされない）。

### 3.5 対話実行のタスク分類

| Action 設定/選択 | 実行方式 | Task 種別 | 入力 |
|---|---|---|---|
| 単一コマンド | PTY (`TerminalSession`) | `TaskKind::Action` | 対話可・Terminal でも入力 |
| 複数コマンド・通常 Bulk | 非 PTY プロセス（stdout/stderr パイプ捕捉） | `TaskKind::BulkAction` | 非対話（プロンプトは不可） |
| 複数コマンド・`interactive=true`、常時 sudo、または optional で sudo 選択 | 1 つの PTY で全コマンドを順次実行 | `TaskKind::Action`（対話スクリプト扱い） | 対話可 |
| Terminal / エディタ | 既存 PTY | `TaskKind::Terminal` | 対話可 |
| SSH の上記 | ローカル PTY 上で `ssh -tt` / 非PTYでは `ssh -T` | 同上 | ローカルと同様 |

- 対話 PTY の複数コマンド実行:
  - 1 つのシェルスクリプトとして順次実行し、途中失敗（非 0）で停止する。
  - sudo の認証キャッシュが PTY 単位の場合でも、同一 PTY 内で認証を共有できる。
  - 進捗はコマンド単位の詳細バーではなく「Running (interactive, N commands)」と
    して不定表示にする（PTY 出力を解析して command 境界を推測しない）。
  - コマンド一覧は Task Details または description に件数を表示。
- 非対話 BulkAction は従来の並列/高速性を維持し、stdout/stderr のみ捕捉する。

### 3.6 アタッチ・入力の流れ

1. 単一 Action / 即時実行できる Terminal・Action は従来どおり Terminal ペインへ
   フォーカスを移し、プロンプトを表示する。
2. Terminal フォーカス中のキーは既存 `handle_terminal_event` → `key_to_bytes` →
   PTY writer へ転送される。Enter / Tab / Backspace / 矢印 / Home/End /
   PageUp/Down / Insert/Delete / F1-F12 / Ctrl+文字 / 通常文字を扱う。
3. 子プロセスがマウスレポートを有効にしている場合は既存のマウス転送を使う。
4. `Esc` は1回目を子へ転送、500ms 以内の2回目でデタッチ（既存仕様）。
   `Ctrl+]` でもデタッチ。デタッチしても PTY とプロセスは残り、Task は実行継続。
5. Tasks 画面の一覧で該当 Task を `Enter` / 右矢印 / ダブルクリックすると
   `open_task_at` が Terminal を再アタッチしてフォーカスする。
6. キャンセル（Tasks の `x/c`・`Ctrl+C`、または Terminal 内から子への Ctrl+C）で
   プロセスを終了する。Task キャンセル時は PTY 子プロセスグループ全体を終了する。

### 3.7 バックグラウンド対話タスクの発見性

- `PendingTerminal` に `focus_on_start` / `interactive` を保持する。
- 即時開始の Action は従来どおり Terminal フォーカス。
- キュー待ち後に開始された対話 Task、または detached 中の対話 Task は
  Terminal を勝手に奪わず、Task 一覧/詳細にマーカーを付ける。
  - Task 一覧の状態表示に `[TTY]`（対話セッション）を付加。
  - Task Details に `Interaction : TTY (Enter in list to attach)` を表示。
- 非表示の対話 Task が開始された、または出力が変化した場合に一度だけ
  Warning/Info 通知:
  `Task #12 is interactive; open Tasks (t) and press Enter to attach.`
  - 同一デタッチ期間で通知連発しないよう Task ごとに通知済みフラグを持つ。
  - アタッチ時・再デタッチ時に必要ならリセット。
  - 「待機中」と断定せず、対話タスクであることを伝える（プロンプト文字列の
    ヒューリスティック判定はしない）。
- 初回フォーカスされた Terminal では従来どおりプロンプトが見えるため通知不要。

### 3.8 セキュリティ・秘密情報の扱い

- ActionForm の既存プレースホルダ入力はコマンド引数へ展開されるため、
  パスワード入力欄としては追加しない（argv/プロセス一覧に残るため）。
  パスワードは sudo 等の TTY プロンプトで入力する。
- 入力キーをログに残さない。Terminal フォーカス中のキー入力は既存どおり
  PTY へ送るだけで `input_value` 等へ保持しない。
- TTY のエコー無効は sudo / ssh / 子プログラムに任せる。tmado は表示文字を
  マスクする処理を持たず、子がエコーしない入力は画面にも残らない。
- 失敗時の端末出力末尾は Task 詳細でのみ表示し、ログ・`tmado.toml`・キャッシュ DB へ
  永続化しない。Task 履歴の保持上限で消える。
- Terminal 出力の表示・保存時も制御文字をそのまま画面へ再注入しないよう、
  取得した文字列は vt100 が解釈済みのセル内容由来にする。
- キャンセルはローカル child だけでなく PTY セッションのプロセスグループを終了し、
  昇格した子プロセスを孤児として残さない。

### 3.9 エラー詳細・プロセス終了の実装ポイント

- `TerminalSession`:
  - 出力末尾取得ヘルパー。
  - detach と kill を分離（kill はプロセスグループ/PTY クローズを含む）。
  - `child.try_wait` の終了コードと signal を Task failure へ渡す。
- `App`:
  - 失敗イベントの共通適用・通知。
  - `poll_terminal_tasks` でセッション削除前に出力末尾を取得し、
    `TaskFailure { summary, detail }` を生成。
  - `launch_terminal_job` の失敗も共通経路へ。
  - `execute_action_task` / ActionRunner ラッパーで `elevation` と `interactive` を反映。
  - `PendingTerminal` に `focus_on_start` / 対話フラグを保持。
- `core::ssh`:
  - 既存 `remote_command_in_dir` に elevation ラッパーを追加できるようにする。
- `TaskComponent`:
  - `[TTY]` マーカー、Details の Interaction/Error Detail 表示。
- Guide / README / GEMINI / `tmado.toml.sample`:
  - 対話入力・sudo 昇格・パスワード非保存・Task 失敗詳細の説明を追加。

## 4. 異常終了時の端末復元・入力残滓対策

### 4.1 現状の問題

- `setup_terminal()` は `enable_raw_mode` → `EnterAlternateScreen` →
  `EnableMouseCapture` を行うが、途中失敗時の復元や panic hook、終了シグナル時の
  復元がない。
- `run_app` が panic すると復元されない。特に release プロファイルは
  `panic = "abort"` なので RAII の Drop も走らず、raw mode / 代替画面 /
  マウスキャプチャが残る。
- SIGTERM / SIGHUP 等でプロセスが終了した場合も復元処理が走らない。
- 入力スレッド (`EventHandler`) は終了後もブロックし続け、チャネルに未処理の
  キーイベントが残る。カーネルの TTY 入力キューに type-ahead が残ったまま
  端末を通常モードへ戻すと、後続シェルがそのキー列を受け取ってしまう
  （いわゆるキー入力の残滓）。
- `run_app` 中のモーションキャプチャ `\x1b[?1003h` や SGR マウス
  (`?1006`)、UTF-8 マウス (`?1005`) 等を、通常の `DisableMouseCapture` だけで
  確実に消せるとは限らない。

### 4.2 端末復元ガードと復元シーケンス

`TerminalGuard` を導入し、端末状態の復元を一箇所へ集約する。

- 端末有効化の最初（`enable_raw_mode` の前後どちらか一方ではなく、失敗時も
  復元できるよう最初の操作前）にガードを作成し、`Drop` で必ず `restore()`。
  - `enable_raw_mode` / AlternateScreen / MouseCapture の途中で失敗しても、
    実施済みの変更を戻してエラー返却。
  - `restore()` は `AtomicBool` 等で冪等化し、Drop・panic hook・明示 restore が
    重複しても二重出力しない。
- 復元処理は best-effort で以下を順に実行し、最後に flush する:
  1. `?1003l`, `?1002l`, `?1000l`, `?1015l`, `?1006l`, `?1005l`
     （AnyMotion / ButtonMotion / PressRelease / urxvt / SGR / UTF8 mouse を明示 OFF）
  2. `panic` 等でカーソル非表示が残らないよう `?25h`、色/属性リセット `0m`
  3. `?1049l`（alternate screen を抜ける）または crossterm `LeaveAlternateScreen`
  4. `disable_raw_mode()`
  5. 必要なら改行を出してシェルプロンプトを代替画面の残骸と重ねない
- 一部の復元操作がエラーになっても残りを実行する（最初のエラーで中断しない）。
  復元自体のエラーはログへ残し、元のエラー/panic を隠さない。
- テスト可能にするため、復元シーケンス生成は純粋関数/Writer 注入可能な形にする。

### 4.3 panic / シグナル / 通常終了

- **通常終了・エラー終了**:
  - `run_app` の戻り値（Ok/Err）に関わらず `TerminalGuard::drop` で復元。
  - 復元前に `EventHandler::shutdown()` で入力スレッドを停止し、
    チャネルに溜まった入力イベントを破棄する。
- **panic**:
  - `run_tui`（または main の TUI 開始前）で panic hook を設定し、
    共有の復元状態を持つ `restore_terminal_best_effort()` を呼んでから
    既存フックを呼ぶ。release の `panic = "abort"` でも hook は abort 前に走るため、
    Drop なしでも端末を復元できる。
  - 復元後に panic メッセージが通常画面に見えるようにする。
  - hook は二重復元を避け、元の panic hook をチェーンする。
- **終了シグナル（Unix）**:
  - `run_app` の待機を `tokio::signal`（SIGTERM / SIGHUP / SIGINT / SIGQUIT）と
    `select!` し、受信時は通常の終了経路へ合流して復元・入力破棄後に終了する。
  - raw mode 中はキーボードの Ctrl+C が SIGINT にならないため、端末内の
    Ctrl+C は従来どおり子プロセス/PTY への入力として扱う。
  - SIGKILL や電源断、端末自体の切断は捕捉できないため、その場合はシェル側で
    `reset` が必要である旨をドキュメントに明記する。

### 4.4 入力スレッド停止と TTY 入力キュー破棄

- `EventHandler` に入力スレッドの停止フラグと JoinHandle を持たせ、
  `event::poll` を短い待機（例: 50〜100ms）で回しながら停止要求を確認する。
  - `shutdown()` は停止要求 → スレッド join → 受信チャネルの残イベント破棄
    を順に行う（通常終了・エラー終了・シグナル終了）。
  - 停止は高々数百ms以内に完了させ、UI 終了を遅らせすぎない。
- 入力スレッド停止後、端末を通常モードへ戻す前後で TTY 入力キューを破棄する
  （Unix: `libc::tcflush(STDIN_FILENO, TCIFLUSH)` 相当）。
  - 終了操作中にユーザーがタイプした未読キー（例: `q` 連打や入力中の文字）が
    後続シェルのコマンドとして解釈されるのを防ぐ。
  - flush は best-effort。TTY でない環境（テスト・パイプ）ではエラーを無視する。
  - キー入力内容はログへ出さない。
- panic hook / SIGKILL 近辺では join できない場合があるため、パニック復元時も
  `tcflush` と端末復元だけは best-effort で行う。abort 後の入力は保証しない。

### 4.5 テスト（端末復元・残滓）

- `terminal_restore_sequence()` / 注入 Writer で、mouse 各モード OFF・
  カーソル表示・reset・alternate screen 離脱・改行が含まれること。
- `TerminalGuard::restore()` の冪等性（明示 restore 後の Drop で二重出力しない）。
- 端末有効化の途中失敗を模したテストで、実施済み設定が戻ること。
- `EventHandler::shutdown()` が入力スレッドを停止し、チャネルに溜まった
  イベントを破棄して短時間で戻ること。
- テスト環境（非 TTY）で復元・flush がエラーにならず best-effort で完了すること。
- 手動/PTY 統合確認:
  - 実行中用に panic を起こしても raw mode / alternate screen / mouse が戻り、
    panic メッセージが読めること。
  - 実行中に SIGTERM を送っても端末が復元されること。
  - TUI 終了直前に複数キーを打っても、後続シェルへ入力が漏れないこと。

## 5. テスト計画

### 5.1 失敗表示

- Terminal/Action 非ゼロ終了で通知・詳細・出力末尾（前述 §2.5）。
- 起動失敗・バックグラウンド失敗・キャンセル後の遅延失敗。
- BulkAction の stderr パイプ捕捉と TUI 非汚染。
- Task Details の長いエラー詳細スクロールと選択変更時リセット。
- 通知文言に Task ID/説明/要約が含まれ、詳細全文で StatusBar を溢れさせないこと。

### 5.2 対話入力・sudo

- 疑似プロンプトスクリプト（`printf "Password: "; stty -echo; read ...`）を使い:
  - Terminal フォーカス時にキー入力が PTY へ届き処理が継続すること。
  - パスワードが画面・Task 説明・ログにエコーされないこと。
  - デタッチ後も処理が継続し、Tasks から再アタッチして続きへ入力できること。
- キュー待ちの対話 Action が開始されたとき、Terminal を奪わず `[TTY]` 表示＋
  一度だけの案内通知が出ること。
- `elevation = "optional"` の Action:
  - フィールドなし・confirm なしでも ActionForm が開き、既定 OFF で通常コマンドが
    実行されること（sudo が呼ばれない）。
  - トグルを ON にして実行すると sudo ラップされ、実行/キャンセル後に選択が
    OFF へ戻ること。トグルへの Enter が即実行にならないこと。
  - 複数選択では OFF なら非対話 BulkAction、ON なら PTY 対話タスクになること。
- ダミー `sudo` スクリプトを PATH に置いて:
  - ローカル `elevation = "sudo"` が `sudo -- sh -c '<cmd>'` を実行し、
    cwd・引数クォート・複数行コマンドが正しいこと。
  - SSH モードで `cd -- '<cwd>' && sudo -- sh -c '<cmd>'` になること。
  - `sudo` のプロンプトが PTY 上で表示・入力できること。
  - パスワードが Task 説明・Action プレビュー・コマンド引数に含まれないこと。
- `interactive = true` の複数コマンド BulkAction:
  - 1 つの PTY で順次実行され、途中失敗で停止すること。
  - キャンセルでプロセスグループが終了し、Cancelled になること。
  - 通常の非対話 BulkAction は従来どおり非 PTY で並列/順次実行されること。
- 狭い画面や既存ポップアップ・モーダルの排他レイヤーに回帰がないこと。

## 6. 実装順序

1. `TaskFailure` / イベント拡張、全終了経路の共通化、Terminal 出力末尾取得、
   StatusBar/Task Details 表示 + テスト
2. `TerminalSession` の出力末尾・プロセスグループ終了改善 + テスト
3. ActionConfig の `elevation`（none/sudo/optional）/ `interactive`、
   ActionForm の optional トグル/Menu 表示、ローカル/SSH ラッパー + テスト
4. 対話 BulkAction の PTY 実行・Task 一覧 `[TTY]`/アタッチ通知 + テスト
5. `TerminalGuard` / panic hook / シグナル処理 / `EventHandler::shutdown` /
   TTY 入力 flush の実装 + テスト
6. Guide / README / GEMINI / sample 更新、狭い画面・回帰テスト、手動確認

## 7. 対象外 / 将来

- tmado 内でのパスワード保存・キーチェーン連携・askpass GUI
- sudo 以外の昇格（doas / pkexec / su）は `ElevationMode` 追加で対応
- 複数対話タスクを同時表示するタブ/分割画面（Tasks から 1 つずつアタッチ）
- PTY 出力を解析した厳密な「入力待ち」自動判定（通知は対話タスクの存在/更新のみ）
- 非対話 BulkAction への stdin プロンプト対応（必要な場合は interactive を使う）
- 端末出力の永続ログ保存・検索
- SIGKILL・電源断・端末切断後の自動復元、および端末ハードウェア状態の完全復旧
- sudo の自動リトライ/権限失敗の自動判別、パスワードマネージャー連携
- ActionForm にパスワードを保持する入力欄
