# tokio-ngtcp2 が StreamErrorWithId を受けたとき対象ストリームを RESET_STREAM する

- Created: 2026-12-06
- Completed: {YYYY-MM-DD}
- Branch: feature/add-ngtcp2-stream-error-id-reset
- Polished: {YYYY-MM-DD}
- Deps-Closed: 0237

## 目的

`tokio-ngtcp2` の `pump` が `drain_events` から `StreamErrorWithId` を受けたとき、
`stream_id` を使って対象ストリームだけを RESET_STREAM し、
`shiguredo_http3::Connection::stream_reset` で後始末する。接続と他のストリームは
継続する。

## 現状

- `crates/tokio-ngtcp2/src/h3.rs` の `pump` は `drain_events` の Err を
  `record_error` で保持するだけで、ストリーム ID を使った RESET_STREAM も
  `Connection::stream_reset` も呼ばない。
- `crates/tokio-ngtcp2/src/lib.rs` の `Error::is_stream_error` は
  `Error::StreamError` だけをストリームエラーとして扱う。
- `pump` のコメントは「該当ストリームはこの API では特定できない」としているが、
  0237 で `StreamErrorWithId { stream_id, error_code }` が追加されると事実と異なる。

## 設計方針

- 0237 で `Error::StreamErrorWithId` が追加された後、`Error::is_stream_error` は
  新しい variant も true を返すようにする。
- `pump` の `drain_events` Err で `StreamErrorWithId` を受けたら、
  `quic.reset_stream(stream_id, error_code)` と
  `self.conn.stream_reset(stream_id, error_code, 0)` を呼ぶ。`final_size` は
  要求 / 応答ストリームでは未使用のため 0 を渡す。
- 接続エラーは従来どおり `record_error` で呼び出し元へ返す。
- `pump` の「該当ストリームは特定できない」というコメントを、ID 付きエラーを
  使って対象ストリームを破棄する説明に更新する。
- テストでは、ブロックされた malformed HEADERS を含む実接続で
  `StreamErrorWithId` が発生したとき、対象ストリームに RESET_STREAM が送られ、
  接続と他のストリームが継続することを確認する。実接続テストが難しい場合は、
  リセット処理を `pump` から分離して単体テスト可能な形にする。

## 完了条件

- `pump` が `StreamErrorWithId` を受けたとき、対象ストリームに RESET_STREAM を送り、
  `Connection::stream_reset` で後始末する。
- 新しい variant が接続エラーとして扱われず、接続と他のストリームが継続する。
- `crates/tokio-ngtcp2` のテストで上記を確認する。
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` が通る。

## 関連ファイル

- `crates/tokio-ngtcp2/src/h3.rs`: `pump`、`record_error`、`take_stream_error`
- `crates/tokio-ngtcp2/src/lib.rs`: `Error::is_stream_error`
- `crates/tokio-ngtcp2/src/client.rs` / `server.rs`: `poll_event` の呼び出し元

## 一次資料

- `refs/h3/rfc9114.txt` Section 8: ストリームエラーは RESET_STREAM で通知する
- `refs/h3/rfc9204.txt` Section 2.2.2.2: Stream Cancellation

## 関連

- 0237: QPACK のブロック解除で検出したストリームエラーにストリーム ID を付けて返す
- 0192: `tokio-s2n-quic` の `drain_events` が `StreamError` を返した場合の
  RESET_STREAM 送出方針
