# tokio-ngtcp2 が StreamErrorWithId を受けたとき対象ストリームを RESET_STREAM する

- Created: 2026-12-06
- Completed: {YYYY-MM-DD}
- Branch: feature/add-ngtcp2-stream-error-id-reset
- Polished: 2026-12-07
- Deps-Closed: 0237

## 目的

`tokio-ngtcp2` の `pump` が `drain_events` から `StreamErrorWithId` を受けたとき、
`stream_id` を使って対象ストリームだけを RESET_STREAM し、
`shiguredo_http3::Connection::stream_reset` で後始末する。接続と他のストリームは
継続する。

## 現状

- 0237 で `Error::StreamErrorWithId { stream_id, error_code }` が追加され、
  `tokio-ngtcp2::Error::is_stream_error` は新しい variant も true を返す。
  `pump` のコメントも、ID 付きエラーとして保持する説明に更新済み。
- `crates/tokio-ngtcp2/src/h3.rs` の `pump` は `drain_events` の Err を
  `record_error` で保持するだけで、`quic.reset_stream` も
  `Connection::stream_reset` も呼ばない。
- `H3State` は `conn` と `events` を持ち、`pump` は `QuicConnectionRef` を受け取る。
  `Connection::stream_reset` は `stream_id`、エラーコード、`final_size` を受け取る。
- `H3State::handle_quic_event` は `StreamData` をすべて `feed_stream` に渡し、
  `StreamReset` をすべて `Connection::stream_reset` に渡す。破棄済みストリーム ID を
  記録する仕組みはない。
- `record_error` はストリームエラーを `stream_errors` に保持し、呼び出し元が
  `take_stream_error` で取り出す。リセット後もこの通知は維持する。

## 設計方針

- `stream_error_reset_target(error: &crate::Error) -> Option<(u64, u64)>` を追加する。
  `Error::Http3(shiguredo_http3::Error::StreamErrorWithId { stream_id, error_code })` の
  ときだけ `(stream_id, error_code.code())` を返し、`StreamError` (ID なし) と
  接続エラーは `None` を返す。
- `pump` の `drain_events` Err で、`stream_error_reset_target` が `Some` を返したら
  次を行う。
  - `quic.reset_stream(stream_id as StreamId, error_code)` で QUIC の対象ストリームを
    リセットする。QUIC 層ですでに閉じている場合はエラーになるため、戻り値は無視する
    (警告ログを出してもよい)。
  - `self.reset_target_stream(stream_id, error_code)?` で H3 層の状態を破棄する。
    `final_size` は要求 / 応答ストリームでは未使用のため 0 を渡す。
  - `quic.flush().await?` で RESET_STREAM を送信する。`pump` の既存 flush は
    `drain_events` より前なので、リセット後の flush を追加する。
  - `self.record_error(e)?` でストリームエラーを保持し、呼び出し元への通知を維持する。
  - `self.conn.drain_events()` を `Ok` または接続エラーになるまでループする。
    返る `StreamErrorWithId` ごとに `quic.reset_stream` → `reset_target_stream` →
    `quic.flush` → `record_error` を繰り返し、`Ok(events)` のたびに
    `H3State.events` へ push する。同じストリームのエラーは
    `retry_blocked_streams` のエントリ除去と `reset_target_stream` により再返却されない。
    `StreamErrorWithId` 以外のエラーは `record_error(e)?` で処理してループを終了する。
- `H3State::reset_target_stream` は `Connection::stream_reset` を呼び、成功後に
  `discarded_streams` に `stream_id` を追加する。
- `H3State` に `discarded_streams: HashSet<u64>` を追加し、`handle_quic_event` の
  `StreamData` と `StreamReset` で破棄済み ID を無視する。これにより、QUIC の
  `reset_stream` が送信方向だけを閉じた後も受信データでストリームが再作成されず、
  `Event::StreamReset` が重複しない。
- 破棄済み ID の `StreamData` を無視する場合も、
  `quic.extend_max_stream_offset(stream_id, data.len() as u64)` を呼んで接続レベルの
  フロー制御クレジットを戻す。戻さないと、破棄ストリームの受信データで接続全体の
  ウィンドウが枯渇し、他のストリームが継続できなくなる。
- `Connection::stream_reset` が積む `Event::StreamReset` は、他のローカル破棄と同様に
  `H3State.events` へ drain してアプリへ流す。後続の Data / Fin は
  `discarded_streams` で無視する。
- `self.conn.stream_reset` が接続エラーを返した場合だけ `pump` から返す。
  `quic.reset_stream` の失敗は接続エラーにしない。
- `pump` の「対象ストリームを特定できる」コメントを、対象ストリームをリセットして
  接続を維持する説明に更新する。
- テストは次の 2 点で行う。
  - `stream_error_reset_target` の単体テスト。`StreamErrorWithId` は
    `(stream_id, error_code.code())`、`StreamError` と `ConnectionError` は `None` を
    返すことを確認する。
  - `H3State::reset_target_stream` を追加し、`Connection::stream_reset` を呼ぶ。
    テストでは `H3State::new_client` の `conn` に静的 QPACK の有効なレスポンス
    HEADERS を `feed_stream` で与えて stream 4 を作り、`reset_target_stream(4, ...)` 後に
    `conn.drain_events()` が `Event::StreamReset` を含むこと、`discarded_streams` に
    4 が入ることを確認する。`feed_stream` が積むヘッダーイベントは先に drain してから
    リセットする。`H3State::poll_event` は `self.events` だけを返すため、テストでは
    `conn.drain_events` を使う。実接続の QUIC `reset_stream` は `pump` の 1 行として
    残るため、この単体テストでは QUIC 側の送信を検証しない。QUIC 側の実接続テストが
    既存のテスト基盤で可能なら追加する。
- テストのために private API を公開しない。`H3State` のテストは `h3.rs` の
  `#[cfg(test)]` に置く。

## 完了条件

- `pump` が `StreamErrorWithId` を受けたとき、対象ストリームに RESET_STREAM を送り、
  `Connection::stream_reset` で後始末する。
- RESET_STREAM の送信後に flush し、`drain_events` を再度呼んで残りのイベントと
  ストリームエラーを処理する。再 drain で別の `StreamErrorWithId` が返る場合も、
  同じ reset / flush / record の手順を `Ok` または接続エラーまで繰り返す。
- `discarded_streams` により、破棄済みストリームの後続 Data / Fin と重複する
  `StreamReset` を無視する。破棄済み Data のフロー制御クレジットは
  `extend_max_stream_offset` で戻す。`Event::StreamReset` はアプリへ 1 度だけ流す。
- リセット後も `record_error` によりストリームエラーが保持され、接続と他のストリームは
  継続する。
- `stream_error_reset_target`、`reset_target_stream`、`discarded_streams` のテストが
  追加される。
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` が通る。

## 関連ファイル

- `crates/tokio-ngtcp2/src/h3.rs`: `pump`、`record_error`、`take_stream_error`、
  `stream_error_reset_target`、`reset_target_stream`、`handle_quic_event`、
  `discarded_streams`
- `crates/tokio-ngtcp2/src/lib.rs`: `Error::is_stream_error`（0237 で対応済み）
- `crates/tokio-ngtcp2/src/client.rs` / `server.rs`: `pump` / `take_stream_error` の呼び出し元

## 一次資料

- `refs/h3/rfc9114.txt` Section 8: ストリームエラーは RESET_STREAM で通知する
- `refs/h3/rfc9204.txt` Section 2.2.2.2: Abandonment of a Stream (Stream Cancellation)

## 関連

- 0237: QPACK のブロック解除で検出したストリームエラーにストリーム ID を付けて返す
- 0192: `tokio-s2n-quic` の `drain_events` が `StreamError` を返した場合の
  RESET_STREAM 送出方針
