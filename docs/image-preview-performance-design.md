# 画像プレビュー高速化・軽量感向上設計

## 背景と現状のボトルネック

現在の画像プレビューは、

- `App::update_preview`（`src/tui/app.rs`）が選択変更ごとに tokio タスクを spawn し、
  メタデータ取得・ファイル読み込み・`image::load_from_memory` を実行
- `App::render_image_preview`（`src/tui/app.rs`）が **描画スレッド上で同期的に**
  クロップ（`crop_imm`）とプロトコルエンコード（`Picker::new_protocol`）を実行
- `PreviewRenderKey` で同一状態の再エンコードはキャッシュしている

という構成になっている。次の問題がある。

1. **デコードの多重実行・キャンセル不能**
   - 選択を素早く動かすと、キャンセル済みトークンでも進行中のデコード処理は止まらず、
     複数の画像デコードが並行して CPU・メモリを消費する。
   - `image::load_from_memory` は CPU バウンド処理だが、tokio タスク上で直接実行している。
2. **エンコードが UI スレッドをブロック**
   - ズーム・パン・スケールモード変更・端末リサイズごとに `render_image_preview` が
     `crop_imm` + プロトコルエンコードを同期実行する。
   - キーリピートでズーム/パンすると入力処理と描画が詰まり、操作が重く感じられる。
   - 特に iTerm2（PNG 再圧縮 + base64）、Sixel、Kitty はエンコードコストが高い。
3. **大きな画像のメモリ・CPU 上限が不十分**
   - 制限は圧縮ファイルサイズのみで、デコード後のピクセル数上限がない。
   - 高解像度画像は `DynamicImage` 全体を保持し、クロップのたびにコピーが発生する。
4. **ローディング中の見た目**
   - `update_preview` 開始時に `original_image` / `preview_image` をクリアするため、
     読み込み中にプレビューが空白になる。
   - デコード完了まで前の画像を維持する/ローディング表示を出す方が体感は軽い。
5. **待機時・端末表示時のループコスト**
   - `EventHandler` は 20ms ごとに `Tick` を送信し、メインループは毎回
     `tick_tasks` / `poll_terminal_tasks` を実行する。
   - 端末フォーカス中は内容が変わっていなくても 20ms ごとに再描画される。
   - `System::new_all()` を起動時に呼んでおり、初期化コストがやや重い。
6. **画像以外の同期処理**
   - テキストのシンタックスハイライトは UI スレッドで実行（256KB 上限で緩和済み）。
   - 背景チェッカーボードを毎フレーム `Vec<Line>` として生成している。

## 目標

- 画像の選択・ズーム・パン操作で **UI スレッドをブロックしない**。
- 同時実行するデコード/エンコードを制限し、**常に最新リクエストのみを優先**する。
- 大きな画像でもメモリ・CPU 使用量に上限を設ける。
- ローディング中も前の画像を維持し、操作の連続性を保つ。
- 待機時・端末表示時の不要な wakeup / 再描画を削減する。
- 既存の画像フィット・ズーム・パン・プロトコル対応を壊さない。

## 設計方針

### 1. PreviewService への分離

画像プレビュー処理を `PreviewService`（新規 `src/tui/preview_service.rs` 等）に集約し、
UI から直接重い処理を呼ばない。

```rust
pub struct PreviewRequest {
    pub generation: u64,
    pub path: PathBuf,
    pub request_kind: PreviewRequestKind,
}

pub enum PreviewRequestKind {
    Decode { max_pixels: u64, max_dimension: u32 },
    Encode {
        key: PreviewRenderKey,
        source: Arc<DynamicImage>,
    },
}

pub enum PreviewServiceEvent {
    Decoded {
        generation: u64,
        path: PathBuf,
        result: Result<Arc<DynamicImage>, String>,
    },
    Encoded {
        key: PreviewRenderKey,
        result: Result<Arc<Protocol>, String>,
    },
}
```

- **デコードワーカー**: ブロッキング専用スレッド（または `spawn_blocking`）1本。
  - 入力は latest-wins のスロット（`Mutex<Option<...>>` + `Condvar` 等）または
    容量1のチャネルで、新しいリクエストが来たら古い未処理リクエストを置き換える。
  - 処理開始前・結果送信前に generation と現在の選択パスを確認し、古い結果は破棄。
  - デコード中の新リクエストは「最新1件」として上書き保持し、多重デコードを防ぐ。
- **エンコードワーカー**: 1本（または最大1並列）。
  - UI の `render_image_preview` は同期的にエンコードせず、
    「要求キーを登録するだけ」で即座に描画を返す。
  - 最新の `PreviewRenderKey` のみを処理し、ズーム/パンの連続操作では
    中間状態を間引いて最新状態だけエンコードする。
  - 結果は `TuiEvent::Backend(BackendEvent::ImageProtocolReady { key, protocol })` で
    UI に通知し、現在のキーと一致する場合のみ採用する。
- `Protocol` は複数箇所から参照できるよう `Arc<Protocol>` で保持する。

### 2. デコード処理の改善

- `image::ImageReader` でヘッダから画像サイズを先に取得し、
  **画素上限**（例: デフォルト 32MP、最大 64MP）を超える画像はエラー表示または縮小デコードを試みる。
- デコード後、必要なら最大辺（例: 4096px）に縮小したものを `Arc<DynamicImage>` として保持。
  - 高倍率ズーム時も元データが必要な場合は、ピクセル上限の範囲で保持する。
- ファイル読み込み（async I/O）とデコード（blocking）を分離し、tokio worker を塞がない。
- 既存の `preview_debounce_ms` は維持し、デバウンス後の最新選択のみワーカーへ送る。
- ローディング中は `original_image` / `preview_image` を即座に消さず、
  前の画像と「Loading...」表示を維持する。新しい画像が適用された時点で切り替える。

### 3. エンコード・描画の最適化

- `render_image_preview` は以下だけを行う:
  1. 現在の `PreviewRenderKey` を計算
  2. キャッシュ一致ならキャッシュを描画
  3. 不一致ならエンコードワーカーへ要求を投げ、利用可能なら最後のプロトコルを描画
     （初回は背景/プレースホルダ）
- キャッシュに小さな LRU（例: 4〜8 エントリ）を追加し、ズームを戻した場合や
  同じ画像/サイズの再描画で再エンコードを避ける。エンコードデータ量が大きい場合は
  エントリ数を制限する。
- クロップはワーカー内で実行し、`Arc<DynamicImage>` の共有で元画像のコピーを避ける。
- リサイズフィルタは高速な Nearest を基本とし、必要なら設定で指定可能にする。
- 背景チェッカーボードは毎フレーム `Vec<Line>` を作らず、背景色/サイズ変更時のみ
  キャッシュするか、セルスタイル直接設定で描画する。

### 4. ループ・再描画の軽量化

- **イベント駆動化**:
  - 固定 20ms `Tick` は、スライドショー実行中・端末フォーカス中・タスク実行中など
    アニメーション/監視が必要な場合のみ有効化する。
  - 待機中は入力・バックエンドイベント・ファイル監視イベントを `recv()` で待つ。
  - スライドショー/タスク進捗は専用タイマーまたは次回時刻までの `tokio::time::sleep` を使う。
- **端末再描画の差分制御**:
  - `TerminalSession` に画面更新カウンタ（`AtomicU64`）を持たせ、パーサー更新時のみ加算。
  - 端末表示中はカウンタ変化時のみ再描画する。
  - 子プロセス終了監視は 20ms ごとではなく、100ms タイマーまたは待機タスクで行う。
- **起動時の軽量化**:
  - `sysinfo::System::new_all()` をやめ、必要なら `System::new()` + `refresh_memory()` のみにする。
  - メモリ上限が不要なら遅延取得する。
- **ホットリロード**:
  - `notify` のデバウンス処理はイベント受信時のみタイマーを開始する（待機中の定期 wake を廃止）。
- **テキストプレビュー**:
  - シンタックスハイライトは将来デコードワーカーと同様にバックグラウンド化可能。
    今回は 256KB 上限を維持し、必要ならハイライトも worker へ移す。

### 5. 設定案

```toml
[preview]
debounce_ms = 50
max_pixels = 33554432          # デコード許容画素数（既定 32MP）
max_dimension = 4096          # デコード後の最大辺（0 で無効）
encode_cache_entries = 4      # エンコード結果 LRU 数
# loading_style = "keep_previous" | "placeholder"
```

既存 `preview_debounce_ms` との互換性を保つため、旧キーが指定された場合は
`[preview] debounce_ms` より優先するか、エイリアスとして受け付ける。

## UI 状態遷移

```
選択変更
  └─ debounce 待ち（キャンセル可能なスリープ）
       └─ DecodeRequest(generation) を latest スロットへ
            └─ UI: 前の画像 + "Loading..." を表示
                 └─ Decoded(generation, image)
                      └─ generation 一致なら original_image を差し替え
                           └─ 現在の RenderKey で Encode 要求
                                └─ Encoded(key, protocol)
                                     └─ key 一致ならキャッシュ更新 + 再描画

ズーム/パン操作
  └─ preview_zoom/pan を更新（UIタイトルは即時更新）
       └─ 新しい RenderKey を latest encode スロットへ
            └─ ワーカーは最新キーのみエンコード
                 └─ UI は前のプロトコルを維持し、結果到着で差し替え
```

## 性能目標（目安）

- キー入力から UI 反応（タイトル更新・フォーカス移動）まで: **16ms 以内**
- 画像選択からデコード完了（一般的な写真〜500KB〜2MB）: 体感 200ms 以内を目標
- ズーム/パン連続操作時にエンコード待ちのバックログを作らない（最新のみ処理）
- 同時デコード 1 本・同時エンコード 1 本を上限とする
- 待機時の wakeup: 現在約 50回/秒（20ms Tick）から、待機状態ではイベント時のみに削減
- アイドル CPU: 1% 未満（端末/スライドショー非実行時）
- デコード後画像メモリ: `max_pixels` と `max_dimension` で上限を保証

## テスト・検証計画

### 単体テスト
- PreviewService の latest-wins スロット: 連続リクエスト時に最新のみ処理される
- 古い generation の Decode/Encode 結果が破棄される
- `PreviewRenderKey` キャッシュヒット/ミス、LRU 退避
- 画素上限・最大辺の縮小ロジック
- 画像フィット・ズーム・パン・クロップ計算（既存テストを拡張）
- 画像エンコード結果のプロトコル別出力（既存 iTerm2/Halfblocks テストを維持）

### E2E（`feature/e2e-tests` 側へ追加）
- 画像を多数含むディレクトリで連続移動し、最終選択の画像のみ表示されること
- ズームキー連打時にタイトルが即時更新され、操作が固まらないこと
- レガシー/大きな画像で画素上限エラーが表示されること
- アイドル時の wakeup/CPU は計測用ログまたは専用ベンチで確認

### 手動・視覚検証
- 既存の視覚フィクスチャ（写真・イラスト・文字・色パターン）で
  Halfblocks / Sixel / Kitty / iTerm2 の表示確認
- スクリーンショットはローカル側へ退避し、作業環境の容量を圧迫しない

## 実装フェーズ

1. **PreviewService 導入**: デコード/エンコードの blocking worker、latest-wins、イベント通知
2. **非ブロッキング描画**: `render_image_preview` の要求登録化、前画像の維持、Loading 表示
3. **画像制限・キャッシュ**: 画素/最大辺上限、LRU、背景キャッシュ
4. **イベントループ軽量化**: アダプティブ Tick、端末更新カウンタ、watcher 待機最適化、sysinfo 起動改善
5. **テスト・計測**: 単体 + E2E + 視覚確認、性能目標の検証

## 未決事項

- デコード/エンコードを 1 本ずつの専用スレッドにするか、`tokio::task::spawn_blocking` +
  セマフォにするか（レイテンシと実装の単純さで比較）。
- 画素上限の既定値（32MP / 64MP）と、上限超過時の挙動（エラー表示 / 縮小デコード）。
- エンコード LRU に保持する最大メモリ量（エントリ数だけでなくバイト上限も設けるか）。
- Loading 中の表示を「前の画像維持」にするか「プレースホルダ」にするか。
- 端末描画の更新間隔をイベント駆動 100% にするか、30fps 上限でタイマー併用するか。
- テキストのシンタックスハイライトも同時に worker 化するか（今回のスコープ外とする案）。
