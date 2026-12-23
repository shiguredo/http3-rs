# Bytes クレートを使い分けて導入する

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
- Branch: feature/change-introduce-bytes-crate
- Polished: {YYYY-MM-DD}

## 目的

tobi-quic が Bytes クレートを前提とする予定であり、`shiguredo_http3` の公開 API を Bytes に揃える必要がある。

ただし、すべてのバイト列を Bytes に置き換えるのではなく、コピー削減または速度向上が計測で確認できる経路に限定して導入する。依存 0 は失われるため、その判断もこの issue に含める。

公開 API のバイト列型が変わるため、後方互換のない変更として扱う。

## 現状

- `shiguredo_http3` は依存 0 で、公開 API と内部バッファは `Vec<u8>` / `&[u8]` / `Cow<'static, [u8]>` を使用している。
- `Connection::take_stream_data` は送信バッファを 1 つの `Vec<u8>` として返す。
- `Connection::send_body` はスライスをコピーし、DATA フレームのヘッダーとペイロードを 1 つのバッファに連結する。
- `Connection::feed_stream` は受信データを `&[u8]` で受け取り、内部バッファとフレームペイロードへコピーする。
- `issues/closed/0059-refactor-introduce-bytes-crate.md` では全面移行を検討したが、当時は性能問題が顕在化していないとして見送られた。
- 全面移行の PoC (旧 Instant 計測) では `Header` の単一 clone と QPACK 動的テーブル挿入が悪化し、送信経路と大型受信データだけが改善した。
- tobi-quic は Bytes を前提にする予定であり、`tobi-http3` 側で Vec と Bytes の変換が残る。

## 計測結果

criterion とカウントアロケータで計測した。64 KiB ボディ、20 ヘッダー。時間は criterion の中央値 (baseline/after を 2 回比較)、確保回数・確保バイト数はカウントアロケータの値。criterion の絶対値は旧 Instant 計測と異なるため、導入前後の比較に使う。

| 経路 | ベースライン時間 | 使い分け版時間 | ベースライン確保 | 使い分け版確保 |
| --- | --- | --- | --- | --- |
| `take_stream_data` | 726 ns | 150 ns | 1 回 / 66,217 B | 0 回 / 0 B |
| `send_body` + `take_stream_data` (スライス) | 2.66〜2.80 µs | 1.56 µs | 4 回 / 263,511 B | 2 回 / 131,077 B |
| `send_body_bytes` + `take_stream_data` | - | 218 ns | - | 1 回 / 5 B |
| `receive_request` (`feed_stream`) | 9.91〜10.00 µs | 9.09 µs | 208 回 / 291,689 B | 207 回 / 225,568 B |
| `receive_request` (`feed_stream_bytes`) | - | 8.06 µs | - | 205 回 / 93,134 B |
| `header_clone` | 25.9 ns | 25.5 ns | 2 回 / 62 B | 2 回 / 62 B |
| `qpack/dynamic_insert` | 60.4 ns | 62.4 ns | 3 回 / 290 B | 3 回 / 290 B |

- 送信の `send_body_bytes` はベースラインの `send_body` + `take_stream_data` に対して -91.7〜-91.9%、スライス送信は -44.4〜-47.2% の改善。
- 受信の `feed_stream_bytes` はベースラインの `feed_stream` に対して -17.4〜-17.7% の改善。
- `take_stream_data` は -77.8% の改善。送信バッファをチャンクキューにしたため呼び出し回数は増えるが、コピーと確保は減る。
- `receive_request_slice` (使い分け版の `feed_stream`) は 1 回目 -10.0%、2 回目 no change。
- `header_clone` と `qpack/dynamic_insert` は no change。
- qpack_bench の encode/decode は使い分け版でコードを変更していない。単発の criterion 判定では regression が出る回と出ない回があったため、採否の判定には使わず、`dynamic_insert` の no change を回帰確認に使う。
- 全面移行の PoC (旧 Instant 計測) では `Header` clone が 9.4 ns から 37.1 ns、QPACK 動的挿入が 40.9 ns から 65.0 ns に悪化した。`Header` と QPACK を `Vec` のままにすると、この劣化を避けられる。
- 大型受信データのコピー削減は、入力が `Bytes` で受信バッファが空のときだけ入力を所有権ごと保持し、`decode_frame_bytes` と `Bytes::slice_ref` でペイロードを共有することで達成した。それ以外は `BytesMut` にコピーする fallback を使う。

## 設計方針

### Bytes を使う範囲

- 送信バッファ: `SendBuffer` を `VecDeque<Bytes>` のチャンクキューにする。`take_stream_data` / `get_stream_data` は先頭チャンクを返し、残りは再呼び出しで取り出す。
- 送信 API: `send_body_bytes(Bytes)` を追加する。DATA フレームのヘッダーだけを小さくエンコードし、ペイロードの `Bytes` はコピーせずチャンクとして積む。スライスを受け取る `send_body(&[u8])` は互換用であり、ペイロードをコピーする。
- 送信経路: `H3InitData` の各フィールド、`Event::Data`、WebTransport のストリームデータとデータグラムペイロード、`Datagram::payload`、`Connection::send_datagram` の戻り値を `Bytes` にする。
- 受信 fast-path: `feed_stream_bytes(Bytes)` を追加する。入力が `Bytes` で受信バッファが空のときだけ、入力を所有権ごと保持し、ペイロードを `Bytes::slice_ref` / `slice` で切り出す。
- 受信 fallback: `feed_stream(&[u8])` と、未処理データが残っている場合は、`BytesMut` に追記して `freeze` する。入力由来の長さで `BytesMut::with_capacity` をしない。
- 受信バッファの上限: `max_qpack_blocked_bytes` と同じ値を使い、非ブロック時は `H3_EXCESSIVE_LOAD` で拒否する。保持する入力のサイズはこの上限内に収める。
- 小さな長寿命データ: 4 KiB 以下の DATA ペイロードはコピーして元の受信バッファから独立させる。大きなペイロードは `Bytes` のスライスで共有する。
- フレームデコード: `decode_frame_bytes` を追加し、`Bytes::slice_ref` でペイロードを共有する。
- 依存: コアに `bytes = { version = "1.12", default-features = false }` を追加する。アダプタとテストには用途コメント付きで `bytes = "1.12"` を追加する。
- アダプタ: s2n-quic アダプタは QPACK データとストリームデータを `Bytes` で受け渡し、`send` にチャンク単位で渡す。ngtcp2 アダプタはストリームデータとデータグラムを `Bytes` で受け渡す。
- テスト: `tests/helpers` に `take_all_stream_data` を追加し、テストは `take_stream_data` の全チャンクを消費する。

### Bytes を使わない範囲

- `Header` と `Event::Header` の name/value は `Vec<u8>` / `Cow<'static, [u8]>` のままにする。
- QPACK の `Header`、`DynamicEntry`、`EncoderInstruction` は `Vec<u8>` のままにする。
- エラー型、Capsule の未知ペイロード、受信ボディの検証用バッファなど、小さく短命なデータは `Vec<u8>` のままにする。
- `no_std` 化と `Buf` / `BufMut` へのパーサ書き換えは対象外とする。
- `tobi-quic` / `tobi-http3` 側の追従はこのリポジトリの対象外とする。

### 関連ファイル

- `src/connection/mod.rs` (`Connection::take_stream_data`, `Connection::feed_stream`, `Connection::feed_stream_bytes`, `Connection::send_body_bytes`)
- `src/connection/client.rs`, `src/connection/server.rs` (`send_body_bytes` のラッパー)
- `src/stream/mod.rs` (`SendBuffer`, `RecvBuffer`)
- `src/stream/request.rs` (`RequestStream::send_body_bytes`, `RequestStream::process_raw`, `RequestStream::receive_bytes`)
- `src/frame/mod.rs`, `src/frame/decoder.rs`
- `src/event.rs`
- `src/webtransport/datagram.rs`, `src/webtransport/session/mod.rs`
- `benches/`, `tests/helpers/`
- `crates/tokio-s2n-quic`, `crates/tokio-ngtcp2`, `examples`, `interop`, `pbt`, `fuzz`, `tests`
- `README.md`

## 完了条件

- 送信バッファをチャンクキューにし、`send_body_bytes(Bytes)` とチャンク単位の `take_stream_data` を実装する。
- 受信 fast-path の条件 (入力 `Bytes`、空のバッファ、受信バッファ上限、4 KiB 以下の DATA のコピー) を満たす。
- `feed_stream(&[u8])` と `feed_stream_bytes(Bytes)` の両方で受信処理が動作する。
- criterion とカウントアロケータで、対象経路の改善と `Header` / QPACK の回帰がないことを確認する。
- テスト、PBT、fuzz、examples、interop、s2n-quic / ngtcp2 アダプタを追従させる。
- `interop_h3` の既存のリンク問題を除き、`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が成功する。
- README の「依存 0」の記載を現状に合わせて更新する。

## 検証状況

feature/change-introduce-bytes-crate 上で次を確認した。

- `cargo check --workspace`: 成功
- `cargo test -p shiguredo_http3 --tests`: 成功 (lib 616、integration 7 ほか)
- `cargo test -p pbt`: 成功
- `cargo test -p tokio-ngtcp2 -p tokio-s2n-quic`: 成功
- `cargo test --workspace --exclude interop_h3`: 成功
- `cargo clippy --workspace --all-targets -- -D warnings`: 成功
- `cargo fmt --all -- --check`: 成功
- `interop_h3` のテストは `aws-lc-sys` と `boring-sys` の重複シンボルでリンクできない。develop でも同じ失敗が再現するため、この変更とは無関係な既存問題。CI も Linux では `interop_h3` / `interop_wt` を除外し、interop テストを macOS でのみ実行している。
- `fuzz_connection` を 5 秒 (244,071 runs)、`fuzz_stream` を 5 秒 (390,305 runs) 実行し、クラッシュなし。
- README は `bytes` 依存に合わせて更新済み。
