# send_request_inner が既存ストリームを上書きして受信状態と QPACK ブロック状態を失い得る

- Created: 2026-12-06
- Completed: 2026-12-07
- Branch: feature/fix-http3-request-stream-overwrite
- Polished: 2026-12-07

## 目的

`Connection::send_request_inner` が既存ストリームを確認せず
`self.streams.insert(stream_id, stream)` で上書きするのを防ぎ、受信済みデータ、
QPACK のブロック状態、`blocked_by_ricnt` の対応を失わないようにする。

## 現状

- `Connection::handle_bidirectional_stream` は受信データのストリームを
  `self.streams.entry(stream_id).or_insert_with(...)` で作成する。
- `Connection::send_request_inner` は `next_stream_id` を消費して `RequestStream` を
  作り、`self.streams.insert(stream_id, stream)` で無条件に挿入する。
- クライアントがまだ送信していない client-initiated bidi stream に統合層が
  データを渡した場合、先に `streams` が作られ、`send_request` の insert で上書きされる。
  上書き前のストリームが QPACK ブロック中であれば、そのブロック中ヘッダーと受信バッファが
  失われる。
- 一方、統合層が QUIC の双方向ストリームを開いた直後に
  `feed_stream(stream_id, &[], false)` で空のストリームを登録し、その後に
  `send_request` を呼ぶ使い方がある。この空のストリームは送受信の状態を持たないため、
  同じ ID で置き換えても失う状態はない。
- 上書き後の新しいストリームはブロック中ではないため、`blocked_by_ricnt` のエントリは
  次回の `retry_blocked_streams` で `take_qpack_blocked_header()` が `None` を返し、
  `clear_qpack_blocked` と per-entry removal で除去される。つまり「解除不能」にはならない。
  ただし、除去されるまでは `qpack_blocked_streams` の上限カウントに残るため、
  `QPACK_DECOMPRESSION_FAILED` を誤って発火し得る。
- 正当な QUIC 実装は、未作成のローカル開始ストリームに STREAM フレームが届くと
  `STREAM_STATE_ERROR` で接続を閉じる (RFC 9000 Section 19.8)。この経路に到達するのは、
  統合層が未作成ストリームのデータを `feed_stream` に誤って渡した場合である。
- `send_request` の doc は「ローカルな誤用エラーは接続を恒久エラー状態にしない」と
  している。既存ストリームとの衝突を接続エラーとして返す場合は、この契約を更新し、
  `remember_connection_error` を通す必要がある。

## 設計方針

- `send_request_inner` の冒頭、ロールと制御ストリームの確認後、
  `encode_qpack_headers` と `next_stream_id` の消費より前に、
  `self.streams.get(&self.next_stream_id)` を確認し、`is_pristine()` でない
  既存ストリームがあれば拒否する。
- 既存ストリームが `RequestStream::is_pristine()` を満たす場合は、状態を持たない
  登録直後の空ストリームとみなし、同じ ID で送信を続ける。後段の
  `streams.insert` が既存の空ストリームを置き換える。
  `is_pristine()` は、ストリーム状態が Open、送信状態が初期、送信バッファが空、
  受信状態が HEADERS 待ち、受信バッファ・ヘッダー・ボディが空、FIN 未受信、
  QPACK ブロック中でない、最初のフレーム未処理をすべて満たす場合に true とする。
- 既存ストリームが状態を持つ場合は、`next_stream_id` を消費せず、QPACK エンコードも
  行わず、`Error::ConnectionError(ErrorCode::StreamCreationError)` を返す。
  この衝突エラーは、`send_request_inner` の衝突分岐でのみ `remember_connection_error` を
  通して記録し、以後の API 呼び出しも同じ接続エラーを返すようにする。
  `send_request` 全体を `remember_connection_error` で包んではならない。ロール違反、
  制御ストリーム未設定、QPACK バッファの見積り不足、peer の
  `MAX_FIELD_SECTION_SIZE` 超過などのローカル誤用は、従来どおり接続を恒久エラーにしない。
- RFC 9000 Section 19.8 は QUIC transport の `STREAM_STATE_ERROR` を要求するが、
  本クレートの `Error` は QUIC transport error を表現しない。H3 層の接続エラーとして
  `H3_STREAM_CREATION_ERROR` (RFC 9114 Section 8.1) を使い、その理由をコメントと doc に書く。
- `send_request` の doc を更新し、既存ストリームとの衝突だけは接続を継続できない
  例外であることを明記する。
- テストは `src/connection/mod.rs` の inline テストで行う。private な `next_stream_id`、
  `streams`、`blocked_by_ricnt` を直接操作するため。
  - `Connection::client(Settings::default())` に `set_control_stream_id(2)` を設定する。
  - `next_stream_id` を 4 にする。
  - `RequestStream::new(4, Role::Client)` に
    `set_qpack_blocked(true, 1, Some((b"encoded".to_vec(), false)))` を設定して
    `streams` に挿入し、`blocked_by_ricnt` に `(1, 4)` を登録する。
  - 有効なリクエストヘッダーで `send_request` を呼び、
    `ConnectionError(StreamCreationError)` を確認する。
  - `next_stream_id` が 4 のまま、stream 4 がブロック中で
    `take_qpack_blocked_header()` が `Some` を返し、`blocked_by_ricnt` に `(1, 4)` が
    残ることを確認する。
  - 2 回目の `send_request` も同じ接続エラーを返すことを確認する。
  - `Connection::error` が `Some(ConnectionError(StreamCreationError))` であり、
    `poll_event` も同じ接続エラーを返すことを確認する。
  - 別の接続で `feed_stream(0, &[], false)` により空のストリームを登録し、
    `send_request` が同じ stream 0 を返して成功することを確認する。
  - 既存の `tests/test_connection.rs` の `local_send_error_does_not_latch_connection` が
    引き続き通ることを確認する。
- テストのために private API を公開しない。テストは inline の `#[cfg(test)]` に置く。

## 完了条件

- 既存ストリームがある `send_request` が既存ストリームを上書きしない。
- 送受信の状態を持たない登録直後の空ストリームは同じ ID で置き換えられ、送信が成功する。
- 拒否時に `next_stream_id` を消費せず、QPACK エンコーダーを変更しない。
- 既存ストリームのブロック状態、ブロック中ヘッダー、`blocked_by_ricnt` のエントリが残る。
- `ConnectionError(StreamCreationError)` が `remember_connection_error` を通り、
  以後の `send_request` も同じエラーを返す。
- ロール違反、制御ストリーム未設定、QPACK バッファ不足などのローカル誤用は、
  従来どおり接続を恒久エラーにしない。既存の
  `local_send_error_does_not_latch_connection` が通る。
- `send_request` の doc が新しい契約に一致する。
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` が通る。

## 関連ファイル

- `src/connection/mod.rs`: `send_request`、`send_request_inner`、
  `handle_bidirectional_stream`、`next_stream_id`、`streams`、`blocked_by_ricnt`、
  `remember_connection_error`
- `src/stream/request.rs`: `RequestStream`、`set_qpack_blocked`、
  `take_qpack_blocked_header`、`is_pristine`
- `src/error.rs`: `ErrorCode::StreamCreationError`

## 一次資料

- `refs/quic/rfc9000.txt` Section 19.8: 未作成のローカル開始ストリームへの STREAM フレームは
  `STREAM_STATE_ERROR`
- `refs/h3/rfc9114.txt` Section 8.1: `H3_STREAM_CREATION_ERROR` の定義

## 関連

- 0236: `retry_blocked_streams` の per-entry removal と `clear_qpack_blocked` の
  None 分岐。本 issue の「解除不能」という以前の記述はこの修正後の挙動と一致しないため、
  現状の害を「受信状態の喪失」と「上限カウントの一時的な残存」に修正した。
- 0237: QPACK のブロック解除で検出したストリームエラーに ID を付ける別経路。
  本 issue の `send_request` 上書き経路では `StreamErrorWithId` を使わない。

## 解決方法

- `Connection::send_request_inner` の冒頭、ロールと制御ストリームの確認後、
  `encode_qpack_headers` と `next_stream_id` の消費より前に、
  `next_stream_id` の既存ストリームを確認するようにした。
  `RequestStream::is_pristine()` が true の登録直後の空ストリームは、後段の
  `streams.insert` で置き換える。送受信の状態や QPACK ブロック状態を持つ
  ストリームは上書きせず、`ConnectionError(StreamCreationError)` を返す。
- 衝突エラーは `remember_connection_error` を通して記録し、以後の
  `send_request` / `poll_event` / `feed_stream` も同じ接続エラーを返す。
  `send_request` 全体をラップしないため、ロール違反・制御ストリーム未設定・
  QPACK バッファ見積り不足などのローカル誤用は従来どおりラッチしない。
- `RequestStream::is_pristine()` は、ストリーム状態が Open、送信状態が初期、
  送信バッファが空、受信状態が HEADERS 待ち、受信バッファ・ヘッダー・ボディが空、
  FIN 未受信、QPACK ブロック中でない、最初のフレーム未処理をすべて満たす場合に
  true を返す。
- `Connection::send_request` と公開 `ClientConnection::send_request` の doc に、
  衝突時の接続エラー、空の `feed_stream(stream_id, &[], false)` 登録の置き換え、
  接続を破棄する契約を追記した。
- inline テストを追加した。
  - QPACK ブロック中の stream 4 を send_request が上書きせず、接続エラーになり、
    次のストリーム ID を消費せず、ブロック状態と `blocked_by_ricnt` が残ること。
  - 衝突エラーが `Connection::error` に記録され、`poll_event` と 2 回目の
    `send_request` が同じ接続エラーを返すこと。
  - 空の `feed_stream(0, &[], false)` 登録は同じ ID で置き換えられ、HEADERS が
    送信待ちになること。
  - 部分フレームが受信バッファに残る stream 0 は上書きせず、接続エラー後も
    受信バッファが残ること。
  - 既存の `local_send_error_does_not_latch_connection` が引き続き通ること。
- `tokio-s2n-quic` の WT E2E（空の `feed_stream` 登録後に `send_request` する
  テストヘルパー経由）を含むワークスペーステストを通した。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
