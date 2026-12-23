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

criterion とカウントアロケータで計測した。64 KiB ボディ、20 ヘッダー。時間は criterion の中央値、確保回数・確保バイト数はカウントアロケータの値。割合は表の中央値から算出する。criterion の change estimate は run ごとに揺れたため、表には中央値だけを載せる。

| 経路 | ベースライン時間 | 使い分け版時間 | ベースライン確保 | 使い分け版確保 |
| --- | --- | --- | --- | --- |
| `take_stream_data` | 726 ns | 150 ns | 1 回 / 66,217 B | 0 回 / 0 B |
| `send_body` + `take_stream_data` (スライス) | 2.66〜2.80 µs | 1.56 µs | 4 回 / 263,511 B | 2 回 / 131,077 B |
| `send_body_bytes` + `take_stream_data` | なし (新 API) | 218 ns | なし (新 API) | 1 回 / 5 B |
| `receive_request` (`feed_stream`) | 9.91〜10.00 µs | 9.09 µs | 208 回 / 291,689 B | 207 回 / 225,568 B |
| `receive_request` (`feed_stream_bytes`) | なし (新 API) | 8.06 µs | なし (新 API) | 205 回 / 93,134 B |
| `header_clone` | 25.9 ns | 25.5 ns | 2 回 / 62 B | 2 回 / 62 B |
| `qpack/dynamic_insert` | 60.4 ns | 62.4 ns | 3 回 / 290 B | 3 回 / 290 B |

- 送信の `send_body_bytes` はベースラインの `send_body` + `take_stream_data` に対して -91.8〜-92.2%、スライス送信は -41.4〜-44.3% の改善。
- 受信の `feed_stream_bytes` はベースラインの `feed_stream` に対して -18.7〜-19.4% の改善。
- `take_stream_data` は -79.3% の改善。送信バッファをチャンクキューにしたため呼び出し回数は増えるが、コピーと確保は減る。
- `receive_request_slice` (使い分け版の `feed_stream`) は -8.3〜-9.1% の改善。
- `header_clone` は -1.5% で、確保回数・確保バイト数は変わらない。
- `qpack/dynamic_insert` は +3.3% だが、`Header` と QPACK はコードを変更していない。criterion の change estimate は run によって regression と no change に分かれたため、時間の単発判定は採否の根拠にせず、確保回数・確保バイト数が変わらないことを回帰確認に使う。
- 全面移行の PoC (旧 Instant 計測) では `Header` clone が 9.4 ns から 37.1 ns、QPACK 動的挿入が 40.9 ns から 65.0 ns に悪化した。`Header` と QPACK を `Vec` のままにすると、この劣化を避けられる。
- 大型受信データのコピー削減は、入力が `Bytes` で受信バッファが空のときだけ入力を所有権ごと保持し、`decode_frame_bytes` と `Bytes::slice_ref` でペイロードを共有することで達成した。未処理データが残っている場合や `&[u8]` 入力は `BytesMut` に追記し、完成分を `split_to().freeze()` で切り出す。

## 設計方針

### Bytes を使う範囲

- 送信バッファ: `SendBuffer` を `VecDeque<Bytes>` のチャンクキューにする。`take_stream_data` / `get_stream_data` は先頭チャンクを返し、残りは再呼び出しで取り出す。
- 送信 API: `send_body_bytes(Bytes)` を追加する。DATA フレームのヘッダーだけを小さくエンコードし、ペイロードの `Bytes` はコピーせずチャンクとして積む。スライスを受け取る `send_body(&[u8])` は互換用であり、ペイロードをコピーする。`send_body` と `send_encoded_headers` はフレームヘッダーとペイロードを別チャンクに積み、`encode_frame` による全体の再コピーを避ける。
- 送信経路: `H3InitData` の各フィールド、`Event::Data`、WebTransport のストリームデータとデータグラムペイロード、`Datagram::payload`、`Connection::send_datagram` の戻り値を `Bytes` にする。`send_datagram_bytes(Bytes)` を追加し、入力のコピーを避ける。
- 受信 fast-path: `feed_stream_bytes(Bytes)` を追加する。入力が `Bytes` で受信バッファが空のときだけ、入力を所有権ごと保持し、ペイロードを `Bytes::slice_ref` / `slice` で切り出す。
- 受信 fallback: `feed_stream(&[u8])` と、未処理データが残っている場合は、`BytesMut` に追記し、完成分を `split_to().freeze()` で切り出す。入力由来の長さで `BytesMut::with_capacity` をしない。
- 受信バッファの上限: `Limits::max_receive_buffer_size` (既定 16 MiB) を使い、フレーム処理後に `recv_buf` へ残った未処理データの長さで判定する。超えた場合は `H3_EXCESSIVE_LOAD` の接続エラーにする。QPACK ブロック中の保持データは `max_qpack_blocked_bytes` で別に検査し、超えた場合は `QPACK_DECOMPRESSION_FAILED` のストリームエラーにする (RFC 9204 Section 7.4)。
- 実装上限超過: request stream で QPACK の encoded field section 長や文字列長が実装上限を超えた場合は `QPACK_DECOMPRESSION_FAILED` のストリームエラーにする (RFC 9204 Section 7.4)。接続は閉じない。
- 小さな長寿命データ: 4 KiB 以下の DATA ペイロードはコピーして元の受信バッファから独立させる。大きなペイロードは `Bytes` のスライスで共有する。
- フレームデコード: `decode_frame_bytes` を追加し、`Bytes::slice_ref` でペイロードを共有する。
- 依存: コアに `bytes = { version = "1.12", default-features = false }` を追加する。アダプタとテストには用途コメント付きで `bytes = "1.12"` を追加する。
- アダプタ: s2n-quic アダプタは QPACK データとストリームデータを `Bytes` で受け渡し、`send` にチャンク単位で渡す。WebTransport の送受信ストリームも `Bytes` を受け渡す。送信途中で失敗した場合は `SendStream` の drop による暗黙の FIN を避け、RESET_STREAM で閉じる。ngtcp2 アダプタはストリームデータとデータグラムを `Bytes` で受け渡し、データグラムは `send_datagram_bytes` を使う。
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
- `src/limits.rs` (`max_receive_buffer_size`)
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
- 受信バッファの上限はフレーム処理後の残留長で判定し、QPACK ブロック中の上限超過はストリームエラーにする。
- request stream の QPACK 実装上限超過は `QPACK_DECOMPRESSION_FAILED` のストリームエラーにし、接続を閉じない。
- `feed_stream(&[u8])` と `feed_stream_bytes(Bytes)` の両方で受信処理が動作する。
- criterion とカウントアロケータで、対象経路の改善と `Header` / QPACK の確保回数・確保バイト数に回帰がないことを確認する。`qpack/dynamic_insert` の時間は run による揺れを許容し、単発判定を採否の根拠にしない。
- テスト、PBT、fuzz、examples、interop、s2n-quic / ngtcp2 アダプタを追従させる。
- `interop_h3` / `interop_wt` の既存のリンク問題を除き、`cargo test --workspace --exclude interop_h3 --exclude interop_wt`、`cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings`、`cargo fmt --all -- --check` が成功する。
- README の「依存 0」の記載を現状に合わせて更新する。

## 検証状況

feature/change-introduce-bytes-crate 上で次を確認した。

- `cargo check --workspace --exclude interop_h3 --exclude interop_wt --all-targets`: 成功
- `cargo check --workspace --exclude interop_h3 --all-targets`: 成功 (`interop_wt` を含む)
- `cargo check -p interop_h3 --tests`: 成功
- `cargo test -p shiguredo_http3 --lib`: 成功 (622)
- `cargo test -p shiguredo_http3 --tests`: 成功 (integration 7 ほか)
- `cargo test -p pbt`: 成功
- `cargo test -p tokio-ngtcp2 -p tokio-s2n-quic`: 成功
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`: 成功
- `cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings`: 成功
- `cargo fmt --all -- --check`: 成功
- `cargo package --allow-dirty`: 成功 (`include` により tests / benches が除外される警告のみ)
- `interop_h3` のテストは `aws-lc-sys` と `boring-sys` の重複シンボルでリンクできない。develop でも同じ失敗が再現するため、この変更とは無関係な既存問題。CI も Linux では `interop_h3` / `interop_wt` を除外し、interop テストを macOS でのみ実行している。
- `fuzz_connection` を 3 秒 (140,623 runs)、`fuzz_stream` を 3 秒 (275,238 runs) 実行し、クラッシュなし。`feed_stream_bytes` と `send_body_bytes` の経路も追加した。
- README は `bytes` 依存に合わせて更新済み。
