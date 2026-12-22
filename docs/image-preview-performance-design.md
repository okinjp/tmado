# 画像プレビュー高速化・軽量感向上設計

## 背景と現状のボトルネック

現在の画像プレビューは、

- `App::update_preview`（`src/tui/app.rs`）が選択変更ごとに tokio タスクを spawn し、
  メタデータ取得・ファイル読み込み・`image::load_from_memory` を実行
- `App::render_image_preview` が **描画スレッド上で同期的に**
  クロップ（`crop_imm`）とプロトコルエンコード（`Picker::new_protocol`）を実行
- `PreviewRenderKey` で同一状態の再エンコードはキャッシュしている

という構成になっている。次の問題がある。

1. **デコードの多重実行・キャンセル不能**
   - 選択を素早く動かしても、キャンセル済みトークンで進行中のデコードは止まらず、
     複数の画像デコードが並行して CPU・メモリを消費する。
2. **エンコードが UI スレッドをブロック**
   - ズーム・パン・スケールモード変更・端末リサイズごとに同期エンコードが走る。
   - キーリピート操作で入力・描画が詰まり、操作が重く感じられる。
3. **大きな画像の範囲制限が不十分**
   - 圧縮ファイルサイズ上限はあるが、デコード後の画素上限がない。
4. **ローディング中の見た目**
   - 読み込み開始時にプレビューが空白になる。画像パスやローディング状態の表示がない。
5. **待機時のループコスト**
   - 固定 20ms `Tick` と端末表示の毎 Tick 再描画。
   - `notify` のデバウンス待機や `sysinfo::System::new_all()` の起動コスト。
6. **テキストハイライトが UI スレッド実行**
   - `set_text_preview` が UI イベント処理中にシンタックスハイライトする。

## 目標

- 選択・ズーム・パン操作で UI スレッドをブロックしない。
- デコード/エンコードは同時実行数を制限し、**最新リクエストのみを優先**する。
- 短時間の移動では不要な画像をデコード・表示しないよう遅延を設ける。
- ローディング中は画像領域をブランクにし、パスと任意のアニメーションを表示する。
- 同一ディレクトリの隣接画像をメモリキャッシュへ先読みし、戻り操作を軽くする。
- ローカル/リモートバックエンドで遅延・先読み・サイズ制限を切り替える。
- 構文ハイライトもバックグラウンドワーカーへ移す。
- アイドル時の wakeup/再描画/起動コストを削減する。
- 既存のフィット・ズーム・パン・全プロトコル表示を維持する。

## 1. プレビュー状態遷移と表示遅延

### 状態
```rust
enum PreviewState {
    Idle,
    Pending { path: PathBuf, generation: u64, started_at: Instant },
    LoadingImage { path: PathBuf, generation: u64, started_at: Instant },
    Image { path: PathBuf, generation: u64 },
    Text { path: PathBuf, text: TextPreview },
    Directory { path: PathBuf, entries: Vec<FileMetadata> },
    Error { path: PathBuf, message: String },
}
```

### 遅延（不要なプレビューを避ける）
- 選択変更時、即座に旧リクエストをキャンセルし、`Pending` へ遷移。
- `preview_delay_ms`（既定 100ms、ローカル）経過後に初めてデコード/ハイライトを開始する。
- 遅延中に別項目が選択されたら、その項目の遅延タイマーへ置き換える。
  - デコード・ファイル読み込みは一切開始されない。
- 遅延中も画面には `Pending` のプレースホルダ（下記）を表示する。

### ローディング表示（ブランク + パス + 任意アニメーション）
- 画像領域は背景のみのブランクにし、中央または左上に
  `Loading: <image path>`（相対表示可能）を表示する。
- `loading_animation = true`（既定 true）の場合、スピナー（例: `| / - \` または点滅する `...`）を
  `loading_animation_ms`（既定 120ms）間隔で更新する。
- `loading_animation = false` の場合は静止したパス表示のみ。定期再描画も行わない。
- アニメーションのタイマーは **Loading 状態の間だけ有効**にし、画像適用・キャンセル時に停止する。
- 読み込み完了時に画像へ切り替える。読み込みに失敗した場合はパスとエラーメッセージを表示する。
- 前の画像は Loading 中に残留させず、ブランク + パス表示へ切り替える（現状の空白挙動を維持しつつ情報を追加）。

## 2. スレッドモデルの比較材料

比較対象:

1. **専用スレッド方式**: デコード用・エンコード用に blocking な `std::thread` を1本ずつ常駐させ、
   channel / latest-wins スロットでリクエストを渡す。
2. **`tokio::task::spawn_blocking` + セマフォ方式**: 既存 tokio runtime の blocking pool へ
   投げ、`Semaphore(1)` で同時実行を1本に制限する。latest-wins は dispatcher 側で保証。
3. **固定 worker pool（crossbeam/rayon 等）**: 汎用 pool を追加する案。

### 実測参考値（debug ビルド、2 vCPU、420x626 JPEG → 58x18 セル）
再現用の一時ベンチマークで計測した参考値（release では絶対値は大幅に小さくなるが、
順序関係・オーダーの目安になる）:

| 処理 | 実測 |
|---|---:|
| ファイルから JPEG デコード (`image::open`) | 176.6 ms |
| メモリから JPEG デコード (`load_from_memory`) | 84.4 ms |
| Halfblocks エンコード | 218.5 ms/op |
| Kitty エンコード | 139.4 ms/op |
| iTerm2 エンコード | 239.2 ms/op |
| Sixel エンコード | 696.0 ms/op |
| 専用スレッド channel 往復ディスパッチ | 8.25 µs/roundtrip |
| `spawn_blocking` 往復ディスパッチ | 27.15 µs/roundtrip |

### 比較表

| 観点 | 専用スレッド方式 | spawn_blocking + Semaphore |
|---|---|---|
| ディスパッチ遅延 | 約 8 µs | 約 27 µs（差は画像処理オーダーに対し無視できる） |
| 待機時リソース | スレッド2本常駐（スタック等） | アイドル時はブロッキングスレッドが待機（必要時のみ生成） |
| 同時実行制御 | ワーカー本数=1 で自然に保証 | `Semaphore` で保証、待機タスクが積まれないよう latest-wins 必須 |
| キャンセル/最新優先 | condvar/スロットで実装しやすい | generation チェック + スロット/取り消しで実装 |
| 終了処理 | channel close + join が必要 | runtime 終了に委譲しやすい |
| テスト容易性 | チャネルを差し替えて同期テストしやすい | tokio テストと相性が良いが blocking 完了待ちに注意 |
| 追加依存 | なし | なし（tokio 既存） |
| プラットフォーム | 標準機能のみ | 標準機能のみ |
| コード量 | やや多い（スレッド管理・latest slot） | やや少ない（dispatcher + semaphore） |

### 暫定推奨
- 計測上、ディスパッチ差（約 19 µs）は画像デコード/エンコード（数十〜数百 ms）に対して無視できる。
- 既存コードが tokio ベースであり、終了処理の単純さから **`spawn_blocking` + `Semaphore(1)` +
  latest-wins dispatcher** を第一候補とする。
- ただし「厳密に常駐1本・テストで決定的に制御したい」「runtime shutdown と独立させたい」場合は
  専用スレッド方式が有利。実装前に上記比較で最終決定する。
- 固定 worker pool（crossbeam/rayon）は依存追加に見合う利点がなく不採用候補。

## 3. PreviewService 分離

新規 `PreviewService` にデコード・エンコード・テキストハイライトを集約する。

```rust
pub struct PreviewService {
    event_tx: Sender<TuiEvent>,
    decode_semaphore: Arc<Semaphore>,   // 1 permit
    encode_semaphore: Arc<Semaphore>,   // 1 permit
    highlight_semaphore: Arc<Semaphore>,// 1 permit
    latest_decode: Arc<Mutex<Option<DecodeRequest>>>,
    latest_encode: Arc<Mutex<Option<EncodeRequest>>>,
    latest_highlight: Arc<Mutex<Option<HighlightRequest>>>,
    image_cache: ImageCache,
    protocol_cache: ProtocolCache,
}
```

- すべてのリクエストに `generation` / `path` / `PreviewRenderKey` を付与。
- ワーカー結果は `TuiEvent::Backend` で UI へ返し、現在の状態と一致する場合のみ適用する。
- UI の描画関数は重い処理を一切呼ばない。
- デコード→(環境に応じ)プリフェッチ→エンコードの順で、不要な古い generation を破棄する。

## 4. メモリキャッシュと同一ディレクトリ先読み

### デコード画像キャッシュ
- キー: `(backend kind, path, size, mtime, max_pixels, max_dimension)`。
- 値: `Arc<DynamicImage>` + 概算バイト数 + 最終利用時刻。
- **LRU + 総バイト上限**（既定 64MiB、設定可能）。現在表示中の画像は退避対象外。
- ディレクトリ移動時は別ディレクトリ分を段階的に退避（現在ディレクトリ優先）。
- ホットリロードやファイル変更イベントで該当パスのキャッシュを無効化する。
- ヒット時はデコードをスキップし、エンコードキャッシュもヒットすれば即描画する。

### 隣接画像のプリフェッチ
- 現在の表示順（フィルタ・ソート後のエントリ列）から、画像ファイルの前後
  `prefetch_neighbors` 件（既定 1、つまり前後1枚）を対象にする。
- 条件:
  - 現在の画像のデコード/エンコードが完了し、ワーカーがアイドルになってから
    `prefetch_idle_delay_ms`（既定 100ms）後に開始する。
  - アクティブな選択リクエストを優先し、プリフェッチは待機キュー/低優先度でのみ処理する。
  - 選択変更・ディレクトリ移動・終了時にプリフェッチ要求をすべて破棄する。
  - 圧縮サイズ上限・画素上限を超える画像、リモートバックエンド（後述）では既定で無効。
  - すでにキャッシュ済み・処理中のパスは重複要求しない。
- 先読みはまずデコード画像キャッシュまでとし、エンコード済みプロトコルの先読みは
  「現在のウィンドウサイズ・プロトコル・FitAll」に限定して可能なら行う（オプション）。

## 5. ローカル/リモートバックエンドの最適化

`StorageBackend` にプレビュー特性を問い合わせる API を追加する。

```rust
pub enum PreviewPolicy {
    Local,
    Remote,
}

pub trait StorageBackend {
    fn preview_policy(&self) -> PreviewPolicy { PreviewPolicy::Local }
    ...
}
```

- `LocalBackend` は `Local`（既定）。`OneDriveBackend` と `RcloneBackend` は `Remote` を返す。
- ポリシーごとの既定値:

| 設定 | Local | Remote |
|---|---:|---:|
| `preview_delay_ms` | 100ms | 350ms |
| `prefetch_neighbors` | 1 | 0（無効） |
| `max_pixels` | 64MP | 16MP |
| `max_dimension` | 4096 | 2560 |
| 画像キャッシュ | 64MiB | 32MiB（現在画像中心） |
| エンコードキャッシュ | 4件 | 2件 |

- リモートでは隣接画像のダウンロードを既定で行わず、ネットワーク・API レートを圧迫しない。
- 将来 OneDrive のサムネイル API を利用できる場合は、リモートの軽量プレビュー経路として追加検討する。
- リモート要求は読み込み開始前・完了後に generation を確認し、古いダウンロード結果を破棄する。
- 設定で上書き可能にする（例: `[preview.remote]` テーブル、または `preview_policy` の個別指定）。
- ローカルネットワークマウント等の判定はバックエンド実装依存とし、必要なら設定で明示指定できるようにする。

## 6. 構文ハイライトの worker 化

- テキストプレビューの読み込み・シンタックスハイライトを UI スレッドから分離する。
- 入力: `(path, content, generation)`、出力: スタイル付き `Line<'static>` 群（`TextPreview`）。
- `HighlightRequest` は latest-wins + `Semaphore(1)` で処理し、古い generation は破棄。
- 256KB 超は従来通りハイライトを省略し、大きなファイルで worker が長時間占有されないようにする。
- キャッシュキー: `(path, size, mtime, theme)`、上限件数/バイト数付き。
- ハイライト完了まではパス付きローディング表示（画像と同じプレースホルダ方針）を出す。
- 大文字ファイルでの応答性確認のため、UI スレッドではシンタックスセットの初期化も行わない
  （`SyntaxSet`/`ThemeSet` のロードを worker 側で遅延実行）。

## 7. エンコード・描画・ループの最適化

- クロップは worker 内で `Arc<DynamicImage>` から実行し、元画像全体のコピーを避ける。
- エンコード結果キャッシュは `PreviewRenderKey` に LRU（件数/バイト上限）。
- 背景チェッカーボードは描画ごとに `Vec<Line>` を生成せず、背景スタイル直接設定またはキャッシュを使う。
- 固定 20ms `Tick` を見直し、端末アクティブ・スライドショー・タスク実行・ローディングアニメーション中のみ
  必要な間隔でタイマーを有効化する。待機中はイベント待ちで wakeup しない。
- `TerminalSession` に画面更新カウンタを持たせ、変化時のみ再描画する。
- `notify` デバウンスはイベント受信時のみタイマー開始。`sysinfo` は `new_all()` を避け、
  必要なら `System::new()` + `refresh_memory()` に限定する。

## 8. 設定案

```toml
[preview]
delay_ms = 100                 # 選択確定からデコード開始までの遅延
loading_animation = true       # ローディングアニメーション
loading_animation_ms = 120     # アニメーション更新間隔
prefetch_neighbors = 1         # 同一ディレクトリ前後何枚を先読みするか
prefetch_idle_delay_ms = 100   # アイドル後に先読みを開始するまでの時間
max_pixels = 67108864          # デコード許容画素数（Local。Remoteは16777216）
max_dimension = 4096           # デコード後の最大辺（0で無効）
cache_bytes = 67108864         # デコード画像キャッシュの上限バイト数
encode_cache_entries = 4       # エンコード結果キャッシュ件数
encode_delay_ms = 20           # 連続ズーム/パン/リサイズのエンコードをまとめる trailing delay

[preview.remote]
delay_ms = 350
prefetch_neighbors = 0
max_pixels = 16777216
max_dimension = 2560
cache_bytes = 33554432
encode_cache_entries = 2
```

- 旧 `preview_debounce_ms` は `[preview] delay_ms` のエイリアス/互換入力として受け付ける。

## 9. 性能目標（目安）

- キー入力から UI 反応（タイトル・パス表示・フォーカス移動）まで: 16ms 以内
- 遅延中に選択が移動した場合、デコードが開始されない
- 連続ズーム/パンでエンコードバックログを作らず、最新キーのみ処理
- 同時デコード1・エンコード1・ハイライト1 を上限とする
- ローカルで前後画像へ移動した際、キャッシュヒット時はデコードなしで表示
- リモートで隣接画像の自動ダウンロードを行わない
- 待機時の wakeup を現状の約 50回/秒（20ms Tick）からイベント駆動に削減
- アイドル CPU 1% 未満（端末・アニメーション・スライドショー非実行時）

## 10. テスト・検証計画

### 単体テスト
- 遅延中に選択変更した場合にデコードが発火しない
- latest-wins: 連続要求で最新のみ処理、古い generation の結果を破棄
- 画像キャッシュ LRU とバイト上限、mtime/size 変更による無効化
- 同一ディレクトリ前後画像のプリフェッチ対象選択（ディレクトリ・非画像・上限超過を除外）
- Local/Remote ポリシーで遅延・先読み・上限が切り替わる
- Loading 状態・アニメーション off の描画内容（パス表示、アニメーションフレーム）
- 構文ハイライト worker の最新優先・サイズ上限・キャッシュ
- 画像フィット・ズーム・パン・クロップ計算（既存テストを拡張）

### E2E（`feature/e2e-tests` 側へ追加）
- 画像を連続移動した際、最終選択のみ表示され途中画像がデコード/表示されない
- ズーム連打で UI が固まらず、タイトルが即時更新される
- キャッシュ済みの前後画像へ戻ると高速表示される
- Loading 中のパス表示、アニメーション on/off の画面確認
- リモート相当（テスト用モック/ポリシー強制）で先読みが抑止される

### 手動・視覚検証
- 既存の視覚フィクスチャで Halfblocks/Sixel/Kitty/iTerm2 の表示確認
- 大きな画像・連続ズーム・ディレクトリ移動時の体感・CPU 使用率を確認
- スクリーンショットはローカル側へ退避

## 11. 実装フェーズ

1. PreviewService 基盤: 遅延タイマー、Placeholder/ローディング表示、worker 分離（方式決定後）
2. 画像デコード/エンコード worker、latest-wins、イベント通知、非ブロッキング描画
3. メモリキャッシュ・LRU・隣接プリフェッチ・Local/Remote ポリシー
4. 構文ハイライト worker 化とテキストキャッシュ
5. ループ・再描画・起動コスト軽量化（Tick、端末更新カウンタ、notify、sysinfo）
6. 単体・E2E・視覚検証、性能計測

## 未決事項（決定材料あり）

- スレッド方式: 計測上は `spawn_blocking + Semaphore` を推奨。専用スレッド方式との最終選択は
  上記比較表と実測を基に決定する。
- ~~画素上限既定値（Local 32MP / Remote 16MP 案）と上限超過時の表示。~~
  → Local 64MP / Remote 16MP を既定値とし、上限超過時は設定変更を促すメッセージを表示。
- キャッシュ上限の既定値と、エンコードキャッシュのバイト評価方法。
- プリフェッチ枚数の既定値（前後1枚案）とエンコード先読みを行うか。
- リモートでサムネイル API（OneDrive）を使うか。
- ローディングアニメーションのフレーム（ASCII スピナー/点滅）と無効化 UI の提供方法。


## 12. 実装結果（feature/image-preview-perf）

実装方針:

- `PreviewService`（`src/tui/preview_service.rs`）にデコード・エンコード・構文ハイライトの
  worker を集約。各 worker は `tokio::task::spawn_blocking` を使う単一ディスパッチャで、
  処理中は1件だけ実行し、待機中は latest-wins スロットで最新リクエストのみを保持する
  （同時実行1をディスパッチャ構造で保証するため Semaphore は不要）。
- 選択変更時は `begin_selection` で古い active/prefetch を破棄し、遅延後に読み込んだ
  画像を worker へ渡す。結果は request_id / `PreviewRenderKey` の一致時のみ UI に反映する。
- ローディング中はブランク領域に対象パスと任意のスピナーを表示し、アニメーションは
  ローディング中のみタイマーを有効化する。
- デコード画像キャッシュ（LRU + バイト上限）と同一ディレクトリ前後画像のアイドル後
  プリフェッチを実装。OneDrive / rclone は `PreviewPolicy::Remote` として先読み無効・
  長めの遅延・小さい上限を使用する。
- 構文ハイライトも worker 化し、UI ではリクエスト登録のみを行う。
- イベントループは固定 20ms Tick を廃止し、タスク・端末・スライドショー・ローディング
  アニメーションが必要な間だけ次回 Tick をスケジュールする。`notify` デバウンスは
  イベント受信時のみタイマーを開始し、端末は出力カウンタ変化時のみ再描画する。
- チェッカーボード背景は毎フレーム `Vec<Line>` を生成せずバッファへ直接描画する。

### 実測比較（debug ビルド、420x626 JPEG → 58x18 セル）

| 処理 | 変更前 | 変更後 |
|---|---:|---:|
| 画像読み込み（ファイルからデコード） | 96.6 ms | worker round-trip 87.3 ms |
| 画像読み込み（メモリからデコード） | 82.7 ms | — |
| デコードキャッシュヒット | — | 0.21 ms |
| 同期エンコード描画（1フレーム） | 185.9 ms | — |
| 非同期エンコード要求（UIブロック） | — | 0.87 ms |
| ズーム10回のUIブロック | 2114.8 ms | 29.7 ms |
| ズーム10回の最終反映まで | — | 289.0 ms |
| 構文ハイライト 68KB（UIブロック） | 863.3 ms | 0.003 ms |
| 構文ハイライト worker round-trip | — | 865.6 ms |

デバッグビルドでの参考値だが、UI スレッドのブロッキングが画像エンコード・構文ハイライトの
処理時間から切り離され、キャッシュヒット・先読みで体感の待ち時間が大きく減ることを確認した。


## 13. 追加最適化と大きな画像の扱い

### エンコードコアレス
- `[preview] encode_delay_ms`（既定 20ms）を追加。
- エンコードworkerはリクエスト到着直後ではなく trailing delay 経過後に最新キーだけを実行する。
  連続ズーム/パン/リサイズではタイマーがリセットされ、実行中の結果が無駄になる前に
  最新状態のみ処理する。
- デバッグ計測（420x626 JPEG）: 5ms間隔の2回エンコード要求で
  - コアレスなし: 363.2ms（encoded=1, superseded=1）— 1回分のエンコードを破棄
  - 20msコアレス: 211.3ms（encoded=1, superseded=0）

### 起動時評価の整理
- 端末プロトコル/フォントサイズは起動時に1回だけ解決し、`PreviewService::set_picker` で固定。
  エンコードごとの `Picker` 複製を廃止。
- 起動時の端末クエリを1回化。WezTerm の XTVERSION フォールバックは、
  SSHセッションで自動判定が Halfblocks になった場合のみ150msで実行する。
- `App::new` の初期refreshではプレビュー更新を行わず、サービス接続後に1回だけ実行。
- Explorerの選択中エントリはディレクトリ一覧のメタデータを再利用し、追加のstat/API呼び出しを削減。

### 大きな画像と省リソースの両立
- Localの `max_pixels` 既定値を **64MP** に引き上げ、48MP写真や8K画像を扱えるようにした。
  Remoteは16MPのまま（転送・デコード資源を優先して抑制）。
- デコード後の画像は `max_dimension`（Local 4096px / Remote 2560px）へ高速整数縮小
  （`thumbnail`）し、その縮小画像だけをメモリキャッシュへ保持する。
  - デコードは常に同時1件なので、ピークメモリは1画像のデコード分に制限。
  - 常駐キャッシュは `cache_bytes`（Local 64MiB / Remote 32MiB）のLRUで制限。
  - 64MPの一時デコードはRGBA換算で約256MBだが、縮小後は約30〜50MB程度に収まる。
- `max_pixels` 超過時はデコードを拒否し、サイズと `[preview] max_pixels` の変更を促す
  メッセージを表示する。
- 8MiBを超える画像ファイルは自動先読み（prefetch）の対象外とし、
  大きな隣接画像の読み込み・デコードでCPU/メモリを消費しない。
- 大画像の拡縮・先読みは `thumbnail` / `cache_bytes` / `max_dimension` により
  「高解像度プレビュー能力」と「常駐・ピーク資源の上限」を両立する。


## 14. ズーム・スクロール速度の改善

### ホイールスクロールの修正
- `Focus::Preview`（および画像表示中のプレビュー領域）へのホイール操作は
  パン/テキストスクロールのみ行い、`update_preview` を呼ばないようにした。
  従来はパン直後に再読み込みされ、ズーム/パンがリセットされていた。

### パン量とクランプ
- キー/ホイールのパン量を固定20セルからビューポートの約10%に変更。
- `preview_pan` を画像の余白範囲内（`preview_pan_bounds`）へクランプし、
  余白がない方向ではパンしない。端に達した後の無変化入力で再エンコードしない。

### 画像ピラミッド（遅延生成レベル）
- `PreviewImage` がベース画像と、必要時に生成する2の累乗倍率の縮小レベルを保持。
- crop 後の表示対象ピクセル数に応じ、十分な解像度を持つ最小レベルを選択して
  crop・resize する。4096px画像のFitAll/パンでは64px〜128px程度のレベルを使う。
- レベル生成は大きな縮小で Nearest プリデシメート + 小型バッファの box 平均。
- Halfblocks は `Picker::new_protocol(Scale)` の二段リサイズを避け、
  選択レベルから `Halfblocks::new` で直接セル解像度へ変換する。
- 生成済みレベルは再利用され、同じズーム帯でのパンはほぼ固定コストになる。

### スクロールUIの軽量化
- テキストプレビューの `Paragraph` をキャッシュし、描画ごとの全行 clone を廃止
  （内容更新時のみ clone、スクロール時は Paragraph を move）。
- Explorer は全エントリの `Row` を毎フレーム生成せず、表示文字列をキャッシュして
  可視行だけ `Table` に渡す。ディレクトリ変更・ソート・マーク変更で再構築。

### 実測（debugビルド、420x626 JPEG / 4096x2730、58x18 Halfblocks）

| 処理 | 変更前 | 変更後 |
|---|---:|---:|
| 同期エンコード描画（420x626） | 約179ms | 約38〜46ms |
| 10xズーム最終反映まで（非同期） | 約289ms | 約89〜142ms |
| 2回連続エンコード（コアレスあり） | 約211ms | 約91〜122ms |
| 4096x2730 FitAll 初回（レベル生成含む） | 約841ms | 約238ms |
| 4096x2730 FitAll レベルキャッシュ後 | 約841ms | 約8.4ms |
| 4096x2730 ズーム/パン レベルキャッシュ後 | 約841ms | 約9.1ms |

高倍率ズームで新しいレベルを初めて生成する初回のみ生成コストがかかるが、
同一ズーム帯のパンや再表示は大幅に高速化される。
