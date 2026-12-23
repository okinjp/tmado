# ステータスバー・タスク表示・ビュー導線の設計

## 目的

- 成功通知と警告通知の表示時間を揃え、成功結果を読み切れるようにする。
- タスク実行中の進捗表示と、現在ディレクトリの表示をステータスバー上で共存させる。
- ステータスバー・タスク一覧・Tasks Details のコマンド/進捗表示を簡潔にする。
- 狭いステータスバーではタスク数を優先し、現在ディレクトリを自動スクロールで
  全文表示できるようにする。
- Explorer（Files）の選択中ファイル名も、列幅に収まらない場合は自動スクロールで
  全文表示できるようにする。
- 検索結果からタスク一覧へ戻れるようにし、ビュー間・結果ジャンプ・端末移行の
  「戻り先が失われる」導線切れを整理する。

## 1. 現状調査

### 1.1 通知の表示時間

`NotificationLevel::default_ttl()`（`src/tui/notifications.rs`）:

| レベル | 現状のTTL |
|---|---:|
| Info | 4秒 |
| Success | 4秒 |
| Warning | 6秒 |
| Error | 自動消滅なし |

成功通知が警告より2秒短く、複数ファイル操作や長いパスを含む成功メッセージを
読み切る前に消える。

### 1.2 ステータスバーの単一優先順位

`StatusBarComponent::draw`（`src/tui/components/status_bar.rs`）は左領域に
1つの文字列だけを表示し、次の優先順位で切り替える:

1. 通知（Error / Warning / Success / Info）
2. 実行中・待機中タスクの進捗（最新の active task）
3. ビュー別の通常表示（Explorer は選択中エントリのパス、Duplicates/Search/Tasks は件数）

そのためタスク実行中は Explorer の選択情報/ディレクトリ情報が完全に隠れ、
通知中はさらにタスク進捗も隠れる。右端のヒント領域は常に幅を確保するため、
狭い画面では左領域がさらに短くなる。

### 1.3 タスクのコマンド・進捗表示

- `BulkAction` の進捗メッセージは `Executing: <コマンド全文>`
  （`src/tui/app.rs`）。コマンド文字列は引用符付きパス・複数引数を含み長い。
- ステータスバーは `task.description` に続けて `progress.message` をそのまま連結する。
- タスク一覧（`TaskComponent::draw`）も進捗サフィックスに `progress.message` を
  そのまま出すため、行幅の大半がコマンド/パスで埋まり、`description` が圧迫される。
- `FileOperation` の進捗メッセージも `Copying <フルパス>` / `Removing <フルパス>` で、
  ステータスバーでは長いパスがそのまま流れる。
- 全文コマンドは実行中しか `Progress` に出ておらず、完了後は Tasks Details から
  参照できない（`BulkAction` の `commands` 自体は `TaskKind` に残っている）。

### 1.4 ビュー間の導線切れ

| 現在の操作 | 現状 | 問題 |
|---|---|---|
| Tasks の Keyword Search 結果を Enter | `enter_search_view` で Search へ。Search の Esc は常に Explorer | Tasks に戻れない |
| Tasks の Duplicate Search 結果を Enter | Duplicates へ。Duplicates の Esc は常に Explorer | Tasks に戻れない |
| Search Results で `t` | SearchComponent は `t` を処理しない | Tasks 一覧へ直接戻れない |
| Duplicates で `t` | DuplicateComponent は `t` を処理しない | Tasks 一覧へ直接移動できない |
| Explorer 以外で `t` | `t` は ExplorerComponent のみ | グローバル導線がビューごとに欠ける |
| Search Results の `Enter`（位置へジャンプ） | Explorer へ移動。Explorer の Esc は通知消去のみ | Search Results に戻れない |
| Duplicates の選択パス | 位置へジャンプするキーがない | 重複ファイルの場所を開けない |
| Tasks の Terminal/Action を Enter | `view_mode = Explorer`, `Focus::Terminal` でアタッチ | デタッチ/終了後に Tasks へ戻れない |
| 通知表示中の Esc | `clear_error_on_escape` が通知を消した後、コンポーネントの Esc も処理される | 通知を消すつもりがビューまで戻る/移動する |
| Tasks の BulkAction/FileOperation で Enter | Error 通知「Task has no interactive terminal」 | 操作不能の通知だが Details は既に表示されている |

### 1.5 Guide / ヒント

Search Results / Duplicates のヒント・Guide に `t`（Tasks）がなく、検索結果から
Tasks へ戻る導線が UI 上に存在しない。Esc の戻り先も Guide では常に Explorer と
書かれている。

### 1.6 Edit/ターミナルを明示デタッチしたときの Warning

Edit/Terminal を `Esc Esc` または `Ctrl+]` で明示的にデタッチしても、実行中の
タスクが background で output を出していると、次の tick で
`poll_terminal_tasks` が `Warning: Task #N (...) is interactive; open Tasks (t)
and press Enter to attach` を出す。ユーザー自身が意図して Edit を閉じた直後に
黄色の Warning が出るため、エラー/異常が起きたように見えて焦る。

## 2. 方針

- ステータスバーは1行のまま、左領域を **主表示（primary）** と
  **ディレクトリ表示（directory）** の2セグメントに分ける。
- 通知・タスク・ディレクトリ・ヒントは表示幅に応じて優先順位付きで短縮し、
  情報を落とす順番を明確にする。
- タスクの完全なコマンド/進捗メッセージはデータとして保持し、**Tasks Details に全文**を
  表示する。ステータスバーとタスク一覧では短いサマリだけを表示する。
- ビュー遷移は `ViewHistory` で戻り先を保持し、Esc / `t` / Enter の導線を
  ビュー間で一貫させる。
- Terminal/Edit 入力中は `t` や Esc のビュー遷移を横取りしない。
- 狭いステータスバーではタスク詳細を落として `Tasks: N` のみにし、ディレクトリ表示へ
  幅を割り当てる。収まらないディレクトリパスは自動スクロール（マーキー）で全文を
  読めるようにする。
- 自動スクロールはステータスバーのディレクトリと Explorer の選択中ファイル名で
  共通のマーキー部品を使い、必要なときだけ tick を回す（常時再描画しない）。
- Edit/ターミナルの明示デタッチ（`Esc Esc` / `Ctrl+]`）では Warning を出さず、
  従来どおりの **Info（シアン）** 通知で「バックグラウンド継続」を知らせる。
  バックグラウンドで新たに新規の対話入力待ちが発生した場合だけ Warning を残す。
- 通知の種別ラベルはステータスバーを圧迫しないよう短縮する
  （`Info` / `OK` / `Warn` / `Err`）。
- リモートバックエンドでの Tasks → Files / 検索結果・重複結果からの位置ジャンプ /
  履歴復帰は、ハンドラ内で `refresh().await` せず、表示を即座に切り替えて
  `docs/loading-indicators-design.md` の Directory Loader / Activity で
  background Refresh する。
- `docs/loading-indicators-design.md` の StatusBar 優先順位（通知 > Activity > Task > 通常）を
  維持しつつ、Activity/Task とディレクトリ表示を共存させる形に拡張する。

## 3. 通知 TTL・種別ラベル・色

`NotificationLevel::default_ttl()` を次のように揃える。

| レベル | 新しいラベル | 色（ステータスバー） | 新TTL |
|---|---|---|---:|
| Info | `Info` | シアン（`Cyan` / 黒文字） | 4秒 |
| Success | `OK` | 緑（`Green` / 黒文字） | **6秒** |
| Warning | `Warn` | 黄（`Yellow` / 黒文字） | **6秒** |
| Error | `Err` | 赤（`Red` / 白文字） | 自動消滅なし（従来どおり） |

- 成功と警告は同じ定数（例: `NOTIFICATION_SUCCESS_WARNING_TTL = 6s`）を参照する。
- 種別ラベルを短縮する:
  - `Warning` → `Warn`
  - `Error` → `Err`
  - Info / Success は `Info` / `OK` のまま
  - 表示例: `Info: ...` / `OK: ...` / `Warn: ...` / `Err: ...`
  - 狭いステータスバーでラベル分の幅を節約し、タスク数・ディレクトリ表示を残す。
- Info は従来どおりシアン、Success は緑のままラベル `OK` で区別する。
  明示デタッチ等の正常系通知は Info（シアン）を使い、成功完了の OK（緑）と
  色・ラベルの両方で区別する。
- 通知の優先順位（Error > Warning > Success > Info、上位表示中は下位を破棄）と
  Esc 消去・Error の永続表示は従来どおり。
- 成功通知は既存メッセージのままだが、長い成功メッセージでも6秒表示され、
  必要なら Esc で即消去できる。

## 4. ステータスバー設計

### 4.1 セグメント構成

新しいステータスバーは1行を次のように構成する（ヒントは従来どおり右寄せ）。

```
[ primary segment ] │ [ Dir: /current/path ]            [ hints (right) ]
```

- **primary**: 既存の優先順位で1つだけ選ぶ。
  1. 通知（Error / Warning / Success / Info）
  2. フォアグラウンド Activity（Loading/Connecting 等。loading-indicators 設計）
  3. 実行中/待機中タスクの進捗
  4. ビュー別の通常表示
- **directory**: 常に `Dir: <現在ディレクトリ>` を表示するセカンダリセグメント。
  通知・タスク・Activity のいずれが primary でも、幅が許す限り共存する。
- 区切りは ` │ `（表示幅3）。描画上は1行を超えない。

通常時（Explorer）の例:

```
 [3/20] photo.png (File) │ Dir: ~/Pictures                    [Arrows] Nav ... [h] Guide
```

タスク実行中の例:

```
 Tasks: 1 | #12 Bulk: Convert [2/5] 40% convert … │ Dir: ~/Pictures/export    [Arrows] Nav ... [h] Guide
```

通知中の例:

```
 OK: Copied 3 items (Esc to clear) │ Dir: ~/Pictures             [Arrows] Nav ... [h] Guide
```

- 通知が非常に長い場合は primary を幅いっぱいに使い、directory は隠れてよい。
- タスク実行中は **タスク進捗とディレクトリを両方残す**ことを優先し、
  ヒント側を先に短縮/省略する。
- Activity と Task が同時に存在する場合は loading-indicators の優先順位に従い
  primary は Activity、タスク件数は primary 末尾に `Tasks: N` として可能なら併記する。

### 4.2 幅配分と優先順位

`StatusBarComponent` に純粋関数としてレイアウト計算を切り出す（テスト可能にする）。

```rust
pub struct StatusBarModel {
    pub primary: StatusBarSegment,
    pub directory: Option<StatusBarSegment>,
    pub hints: String,
    pub style: StatusBarStyle,
}
```

幅ティア:

| 全幅 | モード | primary | directory | hints |
|---:|---|---|---|---|
| 100列以上 | Wide | 通知 / Activity / タスク詳細（タイトル・進捗・短縮コマンド）/ 通常表示 | `Dir:` + パス（収まらなければ自動スクロール） | 従来どおり全文 |
| 72〜99列 | Medium | 通知 / Activity / タスク（短縮コマンド省略）/ 通常表示 | `Dir:` + パス（自動スクロール、無効時は中央省略） | コンパクト化 |
| 72列未満 | Narrow | 通知 / Activity / **`Tasks: N` のみ** / 通常表示の最小形 | `Dir:` 固定 + 残余幅でパスを自動スクロール | `[h]` のみ、40列未満は省略 |

幅配分の規則:

1. 全幅からヒント幅を決める。
   - Wide は従来どおりヒント全文。Medium/Narrow は表示幅に応じてヒントを短縮し、
     Narrow では `[h]` のみ（極端に狭ければ省略）にする。
   - ヒント文字列は文字数ではなく `UnicodeWidthStr` の表示幅で計算する。
   - タスク実行中はヒントよりタスク数・ディレクトリを優先する。
2. 残りの左幅を primary と directory に分ける。
   - Wide/Medium: directory の最大幅は左幅の40%（上限48）、primary に最低12列を確保。
   - Narrow（タスク実行中）: primary は `Tasks: {running}`（+ queued が収まれば
     ` (+{queued})`）の固定幅だけを取り、残り全幅を directory に割り当てる。
     `Dir:` ラベルは固定表示し、パス部分だけをマーキー対象にする。
   - 左幅が極端に小さい場合（`Tasks: N │ Dir:` すら入らない目安20列未満）は
     primary を優先し directory を省略する。
3. primary が通知で長い場合は directory を縮小/省略して primary を優先する。
4. ディレクトリパスはローカルおよび SSH のホームディレクトリ配下を `~/...` に短縮する。
   - それでも directory 幅に収まらない場合:
     - `ui.marquee_enabled = true`（既定）: §6 の自動スクロールで全文を表示。
     - 無効時: 表示幅で中央省略し、先頭と末尾を残す。
5. Narrow の具体例（幅40列、ヒントなし）:

```text
Tasks: 1 │ Dir: ~/work/…    （実際はパス部分が右から左へ1列ずつスクロールし、
                             末尾ポーズ後に先頭へ戻る。`Dir:` は固定）
```

- ステータスバーの高さは1行のまま増やさない。
- 既存の `status_guide_rect` / `status_refresh_rect` は実際に描画したヒント文字列から
  算出し、クリック判定と表示を一致させる。

### 4.3 通常時・タスク時の primary 文言

| 状態 | primary 文言（例） |
|---|---|
| 通知 | `{Level}: {message} (Esc to clear)` |
| Activity | `⠋ Loading /path...`（loading-indicators 設計） |
| タスク実行中（Wide/Medium） | `Tasks: {running}` + queued + `\| #{id} {compact_title} {compact_progress}` |
| タスク実行中（Narrow） | `Tasks: {running}`（+ 収まれば `(+{queued})`）のみ |
| Explorer 通常 | `[{selected}/{total}] {name} ({Dir\|File})` |
| Search 通常 | `Search Results: {n} matches` |
| Duplicates 通常 | `Duplicates: {n} groups` |
| Tasks 通常 | `Task History: {n} tasks` |

- 通知表示中も directory セグメントは幅が許せば残す。
- タスクの詳細な状態は Tasks 画面で確認でき、status bar は現在の最新 active task のみ。
- Narrow でタスクが実行中/待機中のとき、タスク名・進捗・短縮コマンドは表示せず
  タスク数だけにする。空き時間でディレクトリ全文をマーキー表示する。
- Narrow で通知がアクティブな場合は従来どおり通知を primary にし、directory は
  幅が許せば残す（通知のマーキーは対象外）。

## 5. タスクのコンパクト表示

### 5.1 データと表示の分離

- `TaskRecord.description`、`TaskProgress.message`、`TaskKind::BulkAction.commands`、
  `TaskKind::Action { command }` などのデータは省略しない。
- 表示専用のフォーマッタを追加する（例: `src/tui/task_display.rs` または
  `TaskRecord` のヘルパー）:

```rust
pub fn compact_task_title(task: &TaskRecord) -> String;
pub fn compact_progress(task: &TaskRecord, max_width: usize) -> String;
pub fn summarize_command(command: &str, max_width: usize) -> String;
```

- 文字幅は `UnicodeWidthStr` で計測し、`…` で省略する。

### 5.2 `summarize_command`

ステータスバー/一覧向けにコマンドを短縮する。

- シェルを実行せず、文字列を空白で先頭トークンに分割する。
- 先頭トークンの引用符を外し、パスなら basename を取る
  （例: `/usr/bin/magick` → `magick`）。
- 引数が続く場合は `magick …` のように省略記号を付ける。
- `sudo -- sh -c ...` のようにラッパーが続く場合も先頭トークン中心の短い表現
  （例: `sudo …`）に留める。
- `max_width` を超える場合は末尾省略する。
- これは表示専用であり、実行コマンドや失敗詳細の文字列は変更しない。

### 5.3 表示場所ごとのルール

| 場所 | 表示 |
|---|---|
| ステータスバー | `#{id} {compact_task_title} {件数/進捗}`。空き幅がある場合のみ BulkAction の `summarize_command` を添える。`progress.message` のフルパス/コマンド全文は出さない |
| タスク一覧 | `#{id} {time} {status} {compact_task_title}` + 進捗バー/件数/パーセントのみ。進捗サフィックスに `progress.message` を出さない |
| Tasks Details | 従来の `Description` / `CWD` / `Progress` に加え、コマンドを明示的に表示 |

具体的な表示例:

```
# ステータスバー（タスク実行中）
Tasks: 1 | #12 Bulk: Convert 2/5 40% convert … │ Dir: ~/Pictures/export

# タスク一覧
#12 12:34 RUNNING Bulk Action: Convert [████░░░░] 40% (2/5)

# Tasks Details
 Type        : Bulk Action
 Description : Bulk Action: Convert (5 cmds)
 Command     : magick "/home/user/photos/a.png" "/home/user/photos/a.png.webp"
 Progress    : Executing: magick "/home/user/photos/a.png" ...
```

- `compact_task_title` は `TaskKind` から短いラベルを作る:
  - KeywordSearch: `Search "{query}"`（長い query は省略）
  - DuplicateSearch: `Duplicate Search`
  - Terminal / Action: `name` または `Terminal`
  - BulkAction: `Bulk: {name}` / `Bulk Action: {name}`
  - FileOperation: operation 名（`Copy` / `Delete` 等）
- `compact_progress`:
  - `total > 0`: 進捗バー（幅が足りる場合のみ）+ `{current}/{total}` + `{pct}%`
  - `total == 0`: 短い `phase` のみ。長い `message` は出さない
- `Progress.message` は Tasks Details の `Progress` に全文を表示する。
- `BulkAction` は Tasks Details に現在実行中/最後のコマンドと、`commands` の一覧
  （スクロール可能な Details 内、件数が多い場合は先頭数件+総件数）を表示する。
  完了後も `commands` から確認できるようにする。
- `TaskKind::Action { command }` / `Terminal { command }` も Details に
  `Command` 行を追加してよい（長い場合は Details のスクロールで読む）。

## 6. マーキー自動スクロール

### 6.1 共通部品

ステータスバーのディレクトリと Explorer の選択中ファイル名で、共通の
`MarqueeState` / 表示ヘルパーを使う（例: `src/tui/marquee.rs`）。

```rust
#[derive(Clone, Copy, Debug)]
pub struct MarqueeConfig {
    pub enabled: bool,
    pub start_delay_ms: u64,   // 1500
    pub step_interval_ms: u64, // 200
    pub end_pause_ms: u64,     // 1500
    pub gap_columns: usize,    // 4
    pub max_cycles: u32,       // 2 (0 = 無制限)
}

#[derive(Clone, Debug)]
pub struct MarqueeState {
    pub key: String,          // 対象パス/選択パス/幅/プレフィックス幅
    pub offset: usize,        // 表示開始列
    pub started_at: Instant,
    pub phase: MarqueePhase,  // StartDelay / Scrolling / EndPause / Stopped
    pub completed_cycles: u32,
}
```

設定は `[ui]` に追加し、`config_template.toml` / `tmado.toml.sample` / README /
GEMINI に反映する。

```toml
[ui]
marquee_enabled = true
# 選択/ディレクトリ変更後、スクロールを開始するまでの待機
marquee_start_delay_ms = 1500
# 1列進める間隔（既定200ms = 5fps）。1500ms ごとのコマ送りにも変更可能
marquee_step_interval_ms = 200
# 末尾まで表示した後の静止時間
marquee_end_pause_ms = 1500
# 先頭へ戻す前の空白列
marquee_gap_columns = 4
# 自動スクロールする最大周回数。2周したら先頭で静止する（0 = 無制限）
marquee_max_cycles = 2
```

- **1500ms は開始待ちと末尾ポーズの既定値**とし、移動自体は読みやすい間隔
  （既定200msで1表示列 = 5fps）で行う。設定で `marquee_step_interval_ms = 1500`
  にすれば1.5秒ごとのコマ送りにもできる。
- 既定では **`max_cycles = 2` で自動スクロールを停止し、先頭位置で静止する**。
  長いファイル名/パスも2周すれば全文が一度以上表示され、その後の常時再描画を
  避けられる。選択変更・ディレクトリ移動・対象幅変更で状態がリセットされ再開する。
  継続スクロールが必要なユーザーは `marquee_max_cycles = 0` を指定できる。
- 表示幅は `UnicodeWidthStr` / `UnicodeWidthChar` で計算する。全角文字や絵文字の
  途中で切らないよう、その文字が残り幅を超える場合は空白で埋める。
- スクロール文字列は `本文 + gap_columns分の空白 + 本文` を循環させ、末尾まで
  表示したら `end_pause_ms` 停止して先頭へ戻る。
- `offset` は1列ずつ進め、テキストが表示幅に収まる場合は `offset = 0` の静止表示
  （アニメーションなし）。
- `App` がステータスバー用と Explorer 用の `MarqueeState` を保持し、
  `next_tick_delay()` に次のマーキー期限を含める。スクロール中のみ tick を要求し、
  収まっている/画面外/モーダル表示中は tick を止める。Tick では `should_redraw` を
  立てるだけにして UI スレッドをブロックしない。
- キー（対象テキスト・選択パス・領域幅・プレフィックス幅）が変わったら状態を
  リセットして `start_delay_ms` からやり直す。

### 6.2 ステータスバーのディレクトリ自動スクロール

- `Dir: ` は固定プレフィックスとして常に表示し、その後ろのパス部分だけをマーキーする。
  スクロール中も `Dir:` が消えないため、何の文字列か判別できる。
- 対象は current_dir の表示文字列（ホームを `~` に短縮した後）。表示幅に収まれば静止。
- 狭い幅（§4.2 Narrow）では `Tasks: N` と `Dir:` を残し、残り幅でパスをスクロールする。
- current_dir が変わったらリセットする（ディレクトリ移動直後は先頭が `start_delay_ms`
  静止するため連続移動中にちらつかない）。
- マーキー状態はステータスバーのマウスヒット領域（Guide/Refresh）に影響しない。

### 6.3 Explorer（Files）選択中ファイル名の自動スクロール

- 対象は Explorer の **選択中行のファイル名列** のみ。非選択行は従来どおり
  末尾省略（`…`）のまま。
- アイコン/マーク（`📁 ` / `[x] `）は固定プレフィックスとし、ファイル名部分だけを
  スクロール対象にする。プレフィックス込みで Name 列幅を超える場合に発動する。
- 表示例:

```text
（静止 > 1500ms）
📁 very-long-file-name-that-does-not-fit-in-the-nam…
（スクロール中: ファイル名部分だけが1列ずつ移動）
📁 very-long-file-name-that-does-not-fit-in-the-name-column.txt
```

- Name 列の実幅は既存の `Constraint::Percentage(55)` から算出し、セル余白を
  考慮する。列幅・プレフィックス幅・ファイル名が変わったらリセットする。
- 選択変更（↑↓/クリック/ソート）、マーク切替、ディレクトリ移動、Refresh、
  Explorer 以外への遷移、Guide/モーダル表示中はスクロールを停止/リセットする。
- `marquee_enabled = false` の場合は選択行も従来どおり末尾省略にする。
- 行の選択状態・ソート・クリック位置・ファイルパスはスクロール表示で変化させない。
  `ExplorerComponent` のキャッシュはプレフィックスと生ファイル名を保持し、描画時に
  選択行だけ `visible_marquee_slice` で切り出す。

### 6.4 負荷とガード

- マーキーで増える処理は「可視セルの文字列切り出し + ratatui の差分描画」のみで、
  スクロール tick からバックエンド I/O・Preview 再読込・タスク再取得は行わない。
  `update_preview()` や `refresh()` をマーキー tick で呼ばない。
- 再描画は「スクロール中のマーキーが1つ以上ある」場合だけに限定する。
  テキストが収まる、`marquee_enabled=false`、Guide/モーダル中、対象ビューでない、
  `max_cycles` 到達後は `next_tick_delay()` にマーキー期限を入れず tick を止める。
- 既定は 200ms 間隔（5fps）・最大2周。1周あたり末尾で1500ms停止し、
  2周後に先頭で静止するため、ファイル選択/ディレクトリ移動直後だけの一時的な負荷になる。
  継続ループ（`max_cycles=0`）でも 5fps の差分描画で、ステータスバー+選択セルの
  数文字しか更新されない想定。CPU 使用率が問題になる環境では
  `marquee_step_interval_ms` を大きくするか `marquee_enabled=false` にできる。
- タスク実行中は既存の Task 進捗更新で 20ms 間隔の tick が既に走っているため、
  マーキーの追加による tick 頻度の増加はない。待機状態でもマーキー動作中だけの
  追加 wakeup で、2周後の静止により通常のイベント駆動へ戻る。
- 描画負荷を抑えるため、幅計算と `visible_marquee_slice` は対象文字列/幅が
  変わらない間はキャッシュし、毎 tick 全行を再計算しない。
- 計測目安: 通常の端末・100列程度の画面で `marquee` 有効2周の追加描画は
  1回あたり数セルの差分。操作の応答性への影響は小さい想定だが、
  実装時に idle CPU と描画時間を確認し、必要なら既定間隔を調整する。

## 7. ビュー遷移と戻り先

### 7.1 ViewHistory

`App` にビュー履歴スタックを追加する。

```rust
#[derive(Clone, Debug)]
pub enum ViewSnapshotData {
    Explorer,
    Search {
        results: Vec<PathBuf>,
        selected: Option<usize>,
    },
    Duplicates {
        groups: Vec<(String, Vec<PathBuf>)>,
        group: Option<usize>,
        path: Option<usize>,
    },
    Tasks {
        selected_task_id: Option<TaskId>,
    },
}

#[derive(Clone, Debug)]
pub struct ViewSnapshot {
    pub focus: Focus,
    pub current_dir: PathBuf,
    pub data: ViewSnapshotData,
}
```

- `App::view_history: Vec<ViewSnapshot>`（上限8件。古いものから破棄）。
- ビューをまたぐ明示的な遷移の直前に `push_view_snapshot()` する。
  同じビュー内のリスト移動・Preview/List フォーカス切替・Guide 開閉では積まない。
- `restore_view_snapshot(snapshot)` は `view_mode` / `focus` / 選択 / `current_dir`
  を復元し、Preview を更新する。
- `navigate_back()` は履歴を pop して復元する。空なら従来どおり Explorer へ戻る。

### 7.2 Esc の処理順序

通知消去とビュー遷移が同時に起きないよう、Esc を一か所で優先順位付けする。

1. Terminal/Edit 入力中: 従来どおりコンポーネントへ転送（Esc Esc / Ctrl+] でデタッチ）
2. モーダル（QuitConfirm / Guide / FileInfo / ActionMenu / ActionForm / InputBox）:
   モーダルが処理
3. 通知が表示中: 通知だけを消して **イベントを消費する**（下のビュー遷移を起こさない）
4. Preview フォーカス: 一覧ペインへ戻す（既存挙動）
5. 一覧フォーカス: `navigate_back()` で履歴を1つ戻る。
   履歴が空なら Explorer へ戻る（Search/Duplicates/Tasks の既存挙動）。
6. Explorer で履歴もない場合: 何もしない（通知は 3 で処理済み）

- これにより「通知を消すつもりが Search/Tasks から Explorer へ飛ぶ」問題を防ぐ。
- 既存の `clear_error_on_escape` は通知を消した場合に Esc を消費するよう統一する。

### 7.3 グローバル `t` ショートカット（Tasks）

- `InputMode::Normal` かつ Terminal/Edit 入力中でない場合、ビューに依存せず
  `t` をグローバルに処理して Tasks 一覧へ移動する。
  - 対象: Explorer / Search Results / Duplicates（Preview フォーカス中も含む）。
  - 除外: Terminal/Edit、モーダル表示中、InputBox。
- 遷移時:
  - 履歴の先頭が既に Tasks なら、新しい Tasks を積まずにそのスナップショットを
    復元する（Tasks → Search/Duplicates → `t` で元のタスク選択に戻る）。
  - それ以外は現在ビューを push して `enter_tasks_view()`。
- Explorer の既存 `t` は同じ処理に統合し、重複ハンドラを削除する。
- Search Results / Duplicates の status bar ヒントと Guide に `[t] Tasks` を追加する。

### 7.4 Tasks → 検索/重複結果の遷移

- `open_task_at` で Finished の KeywordSearch / DuplicateSearch を開く際:
  1. 現在の Tasks スナップショット（選択中 task id を含む）を push
  2. `enter_search_view` / `enter_duplicates_view` で結果を表示
- Search / Duplicates の Esc は `navigate_back()` により Tasks へ戻り、
  元のタスクが選択された状態になる。
- Search Results から `t` を押した場合も §7.3 の規則で Tasks へ戻る。
- Search Results の `Enter` 位置ジャンプ / Duplicates の `Enter` 位置ジャンプでは
  遷移前に Search / Duplicates スナップショットを push する。
  Explorer の Esc（通知なし）で元の Search Results / Duplicates に戻れる。
- `jump_to_last_result`（Explorer の `r`）も遷移元 Explorer を push し、
  Esc で Explorer に戻れるようにする。

### 7.5 Duplicates の位置ジャンプ

- Duplicates の Paths フォーカス（または Preview でない一覧フォーカス）で
  `Enter` / `Right` を押すと、選択中パスの親ディレクトリを Explorer で開き
  そのファイルを選択する。
- 既存の `open_search_result_location` をパス汎用の `open_path_location(path)` に
  整理し、Search / Duplicates の両方から利用する。
- 遷移前に Duplicates スナップショットを push するため、Explorer の Esc で
  元のグループ/パス選択へ戻れる。
- Guide / ヒントに `[Enter] Open` を追加する。

### 7.6 Tasks から開いた Terminal/Action の戻り先

- Tasks の `Enter` で Terminal/Action をアタッチする際、Tasks スナップショットを
  `terminal_origin` として保持する。
- デタッチ（Esc Esc / Ctrl+]）または端末終了時に、`terminal_origin` があれば
  Tasks へ戻る（元の task を選択）。なければ従来どおり Explorer / 現在ビューへ戻る。
- Terminal 内の Esc 転送や Ctrl+] の既存挙動は変えない。
- 既存の `open_task_at_restores_terminal_focus` の「アタッチ直後は Terminal
  フォーカス」は維持し、デタッチ後の戻り先だけを拡張する。

### 7.7 導線切れの総点検結果

| 導線 | 対応 |
|---|---|
| Tasks → Search/Duplicates → Esc が Explorer 固定 | ViewHistory で Tasks に戻る |
| Search/Duplicates から Tasks へ移動不能 | グローバル `t` |
| Search/Duplicates の Preview フォーカスで `t` が効かない | グローバル `t`（Edit/Terminal 除外） |
| Duplicates から選択パスの場所を開けない | `Enter`/`Right` で位置ジャンプ + 履歴 |
| Search 結果の位置ジャンプ後に Search へ戻れない | 履歴 + Explorer Esc |
| Duplicates の位置ジャンプ後に Duplicates へ戻れない | 履歴 + Explorer Esc |
| Tasks から開いた Terminal のデタッチ/終了後に Tasks へ戻れない | `terminal_origin` 復元 |
| 通知消去の Esc がビュー遷移も発火 | 通知消去時は Esc を消費 |
| Guide/ヒントに戻り先・`t`・Duplicates Enter の記載がない | Guide / status hints 更新 |
| Tasks の BulkAction/FileOperation Enter が Error 通知 | Details は表示済みなので Info 通知または no-op に変更し、不要なエラー扱いをやめる |
| Duplicates Esc が `slideshow_active` を解除しない | Search と同様に解除する |
| Search の空結果画面から戻る | 既存 Esc を履歴対応にする |

### 7.8 Edit/ターミナル明示デタッチ時の通知

- `Esc Esc`（500ms以内）および `Ctrl+]` によるデタッチを **明示デタッチ** として扱う。
- `detach_terminal` で `active_terminal` を外す前に、該当する実行中 Task の
  `TerminalSession::version()` を `terminal_output_versions` に記録する。
  - これにより直後の `poll_terminal_tasks` では「既読の出力」とみなされ、
    `Warn: Task #N ... is interactive` が出ない。
  - `interactive_attention` は既存どおりアクティブ中は解除しておく。
- 明示デタッチ時は **Info（シアン）** の一時通知を出す。
  - 実行中タスクがある場合: `Info: Detached; Task #N continues in background`
  - 該当タスクが見つからない/終了済みの場合: `Info: Detached`
  - TTL は Info 既定の4秒。Esc で即消去可能。
  - 既に Warning/Error が表示中の場合は通知優先順位に従い、Info は破棄されてよい。
- デタッチ後にそのタスクが **新しい出力** を出して version が進んだ場合は、
  従来どおり背景の対話入力待ちとして `Warn:` を一度だけ出す
  （sudo パスワード待ち等を見逃さないため）。
- 最初からアタッチしていない/フォーカスを外れた interactive Task の Warning、
  および `interactive_attention` の一度だけ通知する挙動は維持する。
- `handle_global_escape` / `Ctrl+]` の経路も同じ明示デタッチ処理を通す。
- Guide の Edit 説明に「デタッチしてもタスクはバックグラウンドで継続し、
  ステータスバーのタスク数に残る」旨を追記する。

### 7.9 リモートでの Tasks → Files / 履歴復帰の非同期化

現状は次の経路が UI ハンドラ内で `refresh().await` / `refresh_entries().await` を
待つため、SSH/OneDrive/rclone では一覧取得が終わるまで画面が止まり、
Tasks から Files へ戻る操作や位置ジャンプが遅く感じる。

- Tasks の Esc（Explorer へ戻る）
- Search Results / Duplicates の Esc（履歴復帰）
- Search Results / Duplicates からの位置ジャンプ（`open_path_location`）
- `open_task_at` の Terminal/Action アタッチ前の `refresh().await`
- 履歴復帰後の再描画・再取得

設計:

1. **表示切替を先に完了させる**
   - Tasks → Files の Esc では、まず `view_history` を pop して `view_mode` /
     `focus` / `current_dir` / 選択を復元し、保持している `entries` を即座に描画する。
   - Explorer の既存 `entries` は Tasks 表示中も破棄せず保持する。キャッシュが空の
     場合だけ左ペインに `Loading <path>...` のプレースホルダを出す。
   - Search/Duplicates の位置ジャンプや履歴復帰でも、復元可能なスナップショットを
     即座に表示し、ディレクトリ一覧の取得完了を待たない。
2. **Directory Loader / Activity へ接続**
   - `loading-indicators` 設計の `PendingDirectoryLoad` / `ActivityState` /
     `DirectoryLoadMode::{Refresh, Navigate}` / `BackendEvent::DirectoryLoaded` を使う。
   - Tasks → Files の復帰は対象 `current_dir` の `Refresh`、位置ジャンプは
     対象ディレクトリの `Navigate` として `tokio::spawn` し、UI スレッドは待たない。
   - 取得完了時は `request_id` を照合し、一致する場合だけ `entries` を置き換える。
     ユーザーが別ディレクトリへ移動したり別ビューへ戻った場合は古い結果を破棄する。
   - Refresh 中も既存一覧は残し、左ペインタイトルを `Files [Refreshing...]` /
     StatusBar primary を `⠋ Refreshing <path>...` にする（loading-indicators §2）。
     `Dir:` セグメントには対象パスを表示し、Activity と共存させる。
   - 取得失敗時は移動前/復帰前の一覧と選択を維持し、Error 通知を出す。移動先を
     空にしない。
3. **Terminal/Action アタッチを待たせない**
   - `open_task_at` の Terminal/Action は、`current_dir` を task の `cwd` に合わせて
     **先に** 端末へアタッチする（既に実行中の `TerminalSession` を表示する）。
   - 一覧の再取得は背後で Directory Loader に依頼し、完了を待たずに端末操作を
     開始できるようにする。端末終了/デタッチ後に復帰した時点で最新一覧が入る。
4. **履歴復帰との整合**
   - `navigate_back` は `restore_view_snapshot` を同期完了させ、必要なら直後に
     非同期 Refresh を投入する（復帰自体は即時）。
   - 復帰処理中に再度 Esc が押された場合は loading-indicators のキャンセル規則に
     従い、保留中の Activity を無効化して古い結果を破棄する。さらに履歴を戻す
     操作と混同しないよう、Activity キャンセルの Esc と view history の Esc の
     優先順位を明示する。
     - 例: `Directory Loader` 実行中は Explorer の Esc で Activity をキャンセルし、
       一覧は維持する（loading-indicators 既存方針）。Tasks/Search の Esc は
       ビュー復帰を優先し、復帰後に生成した Refresh Activity は別リクエストとして扱う。
   - watcher の `FileChanged` による Refresh 要求や task 完了後の `pending_refresh`
     も同じ Directory Loader 経由にし、Tasks 表示中に古い Refresh が UI を
     ブロックしないようにする。
5. **プレビュー取得**
   - Search/Duplicates の結果復帰時の Preview は既存の非同期 Preview worker と
     Loading プレースホルダを使い、Directory Refresh と直列に待たない。

## 8. 対象外 / 将来

- 複数通知の同時表示・通知履歴一覧（現状は単一通知のまま）。
- TTL のユーザー設定化（まずは固定値で Success=Warning=6秒）。
- ステータスバーの2行化・折り返し表示。
- タスクの実行コマンドをマウスでコピーする等の追加操作。
- ビュー履歴の永続化・タブ機能。
- 通知本文の自動スクロール（難読化・長文エラーは従来どおり静的表示）。
- 非選択行のファイル名スクロール（選択中行のみを対象にする）。
- backend-action-abstraction 設計 §6 の複数バックエンド横断（LocationRegistry /
  ScopedPath）と組み合わせた場合のロケーション別ディレクトリ表示。今回は
  現在の `current_dir` を `Dir:` として表示する。

## 9. テスト計画

### 9.1 通知 TTL

- `Success` と `Warning` の `default_ttl()` が等しく6秒であること。
- Info=4秒、Error なしを維持すること。
- 成功通知が5秒後も残り、6秒で消えること。
- 種別ラベルが `Info` / `OK` / `Warn` / `Err` になり、ステータスバー描画に
  そのまま出ること。Info がシアン、Success が緑、Warning が黄、Error が赤であること。
- Esc で通知を消した場合にビュー遷移が起きないこと（Search/Tasks 上で検証）。

### 9.2 ステータスバー

- タスク実行中に Explorer でステータスバーを描画すると、タスク進捗セグメントと
  `Dir: <current_dir>` が両方含まれること。
- 通知表示中も幅が十分なら `Dir:` が残ること。
- 幅 120 / 100 / 80 / 60 / 40 で描画し、はみ出し・パニックがなく、
  primary と directory の優先順位が保たれること。
- 長い `current_dir` が directory 幅を超える場合、マーキー有効時は全文がスクロール表示され、無効時は中央省略されること。
- 既存の `[h] Guide` / Refresh クリック領域が描画文字列と一致すること。
- loading-indicators の Activity がある場合も `Dir:` が共存できること。

### 9.3 タスク表示の短縮

- `summarize_command` が引用符付きパス・複数引数・長いコマンドを `convert …`
  程度に短縮し、`max_width` を超えないこと。
- BulkAction 実行中:
  - ステータスバーにコマンド全文やフルパスが出ず、短縮コマンド/件数のみになること。
  - タスク一覧の行に `Executing: <全文>` が出ないこと。
  - Tasks Details にコマンド全文と `Progress` 全文が表示されること。
- FileOperation の長いパス進捗でも、ステータスバー/一覧は短縮表示、
  Details は全文表示になること。
- マルチバイト文字（日本語パス等）で表示幅計算が崩れないこと。
- 完了後の BulkAction で Details から `commands` を確認できること。

### 9.4 マーキー自動スクロール・狭いステータスバー

- `visible_marquee_slice` が ASCII / 日本語 / 絵文字を含む文字列を表示幅で切り出し、
  文字の途中で切れたり幅を超えたりしないこと。
- `MarqueeState` を固定 `Instant` で進め、開始待ち1500ms、200msごとの1列ステップ、
  末尾ポーズ1500ms、gap経由の戻り、`max_cycles=2` 到達後の静止が仕様どおりであること。
- テキストが幅に収まる場合はアニメーションせず、`next_tick_delay` にマーキー期限が
  含まれないこと。キー変更で状態がリセットされること。
- ステータスバーの幅40〜70列でタスク実行中:
  - primary が `Tasks: N` のみになり、タスク名・進捗・コマンドが表示されないこと。
  - `Dir:` ラベルが固定のまま、パス部分が時間経過でスクロールし、全文が一巡すること。
  - 通知がアクティブな場合は通知が優先され、幅が許せば `Dir:` が残ること。
  - queued 併記が収まる場合のみ表示され、幅が足りなければ `Tasks: N` のみになること。
  - ヒントは Narrow で `[h]` のみ/省略に落ち、クリック矩形と描画が一致すること。
- Explorer で横長ファイル名を選択:
  - 1500ms 静止後にファイル名部分だけがスクロールし、全文が一巡すること。
  - 非選択行は末尾省略のままであること。
  - 選択変更・マーク切替・ディレクトリ移動・Guide 表示で停止/リセットされること。
  - `marquee_enabled = false` では従来の末尾省略になること。
  - スクロール中も選択行・クリック位置・ソート結果が変わらないこと。
- マーキー無効時・幅が足りる場合・`max_cycles` 到達後・モーダル表示中は
  余分な tick / 再描画が発生しないこと。スクロール tick で I/O や
  `update_preview` が呼ばれないこと。

### 9.5 ビュー遷移・戻り先

- Tasks の Finished KeywordSearch を Enter → Search → Esc で Tasks に戻り、
  元の task が選択されていること。
- 同様に DuplicateSearch → Duplicates → Esc で Tasks に戻ること。
- Search Results / Duplicates で `t` → Tasks へ移動し、Tasks から Esc で
  元のビューへ戻れること。
- Tasks → Search → `t` で履歴を重複させず元の Tasks 選択に戻ること。
- Search Results の位置ジャンプ → Explorer → Esc（通知なし）で Search Results に戻り、
  選択位置が維持されること。
- Duplicates の Paths で Enter → Explorer → Esc で Duplicates のグループ/パス選択が
  維持されること。
- Tasks から Terminal を開いてデタッチ/終了すると Tasks へ戻ること。
  Explorer から開いた Terminal は従来どおり Explorer へ戻ること。
- Edit/Terminal を `Esc Esc` または `Ctrl+]` で明示デタッチした直後:
  - Warning 通知が出ず、シアンの `Info: Detached; ...` 通知が出ること。
  - 該当タスクが実行中なら Task 番号とバックグラウンド継続の文言を含むこと。
  - デタッチ後に新しい出力が出た場合は背景 interactive の `Warn:` が一度だけ
    出ること。
  - ステータスバーのタスク数には引き続き表示されること。
  - Warning/Error 表示中の明示デタッチでは既存の上位通知が維持されること。
- 明示デタッチによらない background interactive Task の Warning は従来どおり
  一度だけ出ること（既存テスト維持）。
- Terminal/Edit 入力中の `t` が子プロセスへ転送され、Tasks へ遷移しないこと。
- 通知表示中の Esc が通知だけを消し、Search/Tasks のビューを移動しないこと。
- 履歴上限8件を超えた場合に古い履歴から破棄されること。
- Guide / status hints に `[t] Tasks` / Duplicates の `[Enter] Open` / Esc の戻り先が
  反映されていること。
- 遅いモックバックエンド（list_directory を遅延させる）で:
  - Tasks の Esc が即座に Explorer へ切り替わり、保持中の一覧と
    `Refreshing...` Activity が表示され、取得完了後に一覧が更新されること。
  - Search/Duplicates の位置ジャンプも同じく即時表示 + 非同期 Refresh になること。
  - Tasks から Terminal/Action をアタッチしても、ディレクトリ一覧取得完了を待たずに
    端末フォーカスへ移れること。
  - Refresh 完了前に別ディレクトリへ移動した場合、古い結果が現在の一覧を
    上書きしないこと。
  - Refresh 失敗時に元の一覧・選択が維持され、Error 通知が出ること。

## 10. 実装順序

1. 通知 TTL の統一・種別ラベル短縮（Info/OK/Warn/Err）・色調整・
   Esc 消去のイベント消費 + テスト
2. ステータスバーのセグメントモデル・幅ティア（Wide/Medium/Narrow）・
   `Tasks: N` + `Dir:` 表示 + テスト
3. 共通マーキー部品（`[ui]` 設定・表示幅計算・tick 管理）と
   ステータスバーディレクトリ / Explorer 選択中ファイル名への適用 + テスト
4. タスク表示フォーマッタ（compact title / progress / command summary）と
   ステータスバー・タスク一覧・Tasks Details への適用 + テスト
5. ViewHistory / `navigate_back` / グローバル `t` / Search・Duplicates・Tasks の
   遷移と位置ジャンプ / Terminal 戻り先 / 明示デタッチ時の既読化 + テスト
6. Directory Loader / Activity と接続し、リモートの Tasks → Files / 位置ジャンプ /
   Terminal アタッチ / 履歴復帰を非同期 Refresh 化 + 遅延モックテスト
   （`docs/loading-indicators-design.md` の実装と同時に行う）
7. Guide / status hints / README / GEMINI / `config_template.toml` /
   `tmado.toml.sample` 更新、狭い画面・回帰テスト
