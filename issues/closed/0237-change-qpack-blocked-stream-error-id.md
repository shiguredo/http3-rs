# QPACK のブロック解除で検出したストリームエラーにストリーム ID を付けて返す

- Created: 2026-12-06
- Completed: 2026-12-06
- Branch: feature/change-qpack-blocked-stream-error-id
- Polished: 2026-12-06
- Deps-Closed: 0236

## 目的

QPACK のブロック解除時に検出したストリームエラーを、どのストリームで起きたか分かる形で
`Connection::poll_event` / `drain_events` から返す。統合層が対象ストリームを特定し、
H3_MESSAGE_ERROR でリセットする判断と後始末を行えるようにする。実際の
RESET_STREAM / STOP_SENDING の送信は各統合層の責務とする。

RFC 9114 Section 4.1.2 は、malformed な要求 / 応答を H3_MESSAGE_ERROR のストリームエラーとして
扱うことを MUST とする。QUIC 統合層は `feed_stream` 経由のストリームエラーは
RESET_STREAM / STOP_SENDING で処理できるが、`poll_event` 経由のブロック解除エラーは
ストリーム ID を知れないため、この MUST を満たせない。

## 現状

- `Connection::retry_blocked_streams` は `Result<(), Error>` を返し、ブロック解除後の
  ヘッダー検証などで `Error::StreamError(ErrorCode)` を返す。このエラーには
  ストリーム ID が含まれない。
- `Connection::poll_event` と `Connection::drain_events` は `retry_blocked_streams` の
  エラーをそのまま返す。`Connection::feed_stream` は呼び出し側がストリーム ID を
  知っているが、poll / drain 経路では知れない。
- 0236 の修正後は、エラー時にまだ処理していない解除可能ストリームは
  `blocked_by_ricnt` に残り、次の `poll_event` / `drain_events` で処理される。
  現行コードは解除可能エントリをまとめて削除するため、本 issue は 0236 の完了を前提とする。
- `Connection::remember_connection_error` は `Error::ConnectionError` だけを記録する。
  `Error::StreamError` では接続は継続する。
- `Connection::stream_reset` は通常のリクエスト / レスポンスストリームでは
  対象ストリームを破棄し、`Event::StreamReset` を 1 度積む。WebTransport の
  CONNECT ストリームでは `WebTransportEvent::SessionClosed`、WT データストリームでは
  `WebTransportEvent::StreamReset` になり、deferred 中の CONNECT では何も積まない。
- エラー検出時、そのストリームについて既に `self.events` に積まれた
  `Event::HeadersBegin` / `Event::Header` / `Event::HeadersEnd` / `Event::Data` は残る。
  ブロックされた HEADERS の解除後に、バッファ済みの DATA と malformed な Trailers を
  処理する経路では、これらを積んだ後に Trailers の検証が失敗する。この経路では
  `Event::StreamEnd` は積まれないため、その除去は inline テストで直接イベントを積んで
  確認する。

## 設計方針

- `Error` に `StreamErrorWithId { stream_id: u64, error_code: ErrorCode }` を追加する。
  既存の `StreamError(ErrorCode)` は、`send_request` の呼び出し側にストリーム ID が
  渡らない検証と、`feed_stream` / `send_response` のように呼び出し側がストリーム ID を
  知っている既存経路のために残す。
- `retry_blocked_streams` の各処理で `Error::StreamError` を受けたら、
  そのストリーム ID を付けた `StreamErrorWithId` を返す。
  0236 の per-entry removal により、残りの解除可能ストリームは
  `blocked_by_ricnt` に残るため、`poll_event` の次の呼び出しで処理される。
- エラーを返す前に、そのストリームについて `self.events` に残っている
  `Event::HeadersBegin` / `Event::Header` / `Event::HeadersEnd` / `Event::Data` /
  `Event::StreamEnd` を除去する。`Event::WebTransport(_)` はセッション状態を運ぶため
  除去しない。他のストリームのイベントも残す。
- `poll_event` と `drain_events` は `StreamErrorWithId` をそのまま返す。接続は閉じない。
  `drain_events` はエラー時に `Ok` を返さずイベントも返さない。ただし、エラー対象
  ストリームの上記イベントはキューから除去し、他ストリームのイベントは保持する。
  呼び出し側は返された `stream_id` のストリームを `stream_reset` で破棄し、
  再度 `poll_event` / `drain_events` を呼ぶ。この契約を doc に明記する。
- 統合層はローカル検出の破棄にも既存の `stream_reset` を使う。このとき
  `Event::StreamReset` はローカル破棄に伴う通知であり、ピアの RESET_STREAM 受信とは
  区別して扱う。`final_size` は要求 / 応答ストリームでは未使用のため 0 を渡す。
  状態機械は `stream_reset` でストリームを `streams` から除去するため、除去後に
  同じ `stream_id` の Data / Fin を `feed_stream` に渡すとストリームが再作成される。
  統合層はローカル破棄した `stream_id` を記録し、以後の ReadEvent を `feed_stream` に
  渡さない責任を負う。`stream_reset` と `Event::StreamReset` の doc は、この用途、
  区別、`final_size` の扱い、破棄済み ID を再投入しない前提を反映するよう要約と説明を
  更新する。
- ID を付ける対象はヘッダー検証だけではない。解除後の Trailers、content-length、
  WebTransport の DATA / FIN 処理から出る `StreamError` も同じ経路で ID を付ける。
- `feed_stream` と `send_response` の戻り値は今回は変更しない。呼び出し側が
  ストリーム ID を知っているため、既存の `StreamError` 経路を維持する。
- `Error` の `Display` に新しい variant を追加する。
- `tokio-ngtcp2::Error::is_stream_error` は `Error::StreamError` だけをストリームエラーと
  して扱うため、新しい variant を追加すると接続エラー扱いになる。
  `StreamErrorWithId` もストリームエラーとして扱うよう更新する。
- 各統合層が `stream_id` を使って RESET_STREAM / STOP_SENDING を送る実装は
  本 issue の対象外とする。`tokio-s2n-quic` は 0192、`tokio-ngtcp2` は別 issue で扱う。
  本 issue では、新しい variant を接続エラー扱いしないための分類更新
  (`tokio-ngtcp2::Error::is_stream_error`) とテストだけを行う。

## 完了条件

- 接続 A で、ブロックされた malformed HEADERS が解除されたとき、`poll_event` が
  `StreamErrorWithId { stream_id, error_code: MessageError }` を返す。
- 接続 B で、ブロックされた malformed HEADERS（または解除後の malformed Trailers）が
  解除されたとき、`drain_events` が同じストリーム ID の `StreamErrorWithId` を返す。
  エラーは one-shot のため、`poll_event` と `drain_events` は別々の接続で検証する。
- ブロックされた HEADERS の解除後、バッファ済みの DATA と malformed な Trailers を
  処理するシナリオで、エラー前に積まれた `HeadersBegin` / `Header` / `HeadersEnd` /
  `Data` が、エラー後に `poll_event` / `drain_events` から返らない。
  エラーは one-shot のため、`poll_event` と `drain_events` は別々の接続で検証する。
- `Event::StreamEnd` は、inline テストで `self.events` に直接積んだ場合に、
  エラー後に除去されることを確認する。
- 同じストリーム ID を持つ `Event::WebTransport(_)` は、inline テストで
  `self.events` に直接積んだ場合に、エラー後も除去されないことを確認する。
- 他の保留中ストリームエラーがない接続で、通常のリクエスト / レスポンスストリームの
  エラー後に `stream_reset` を呼ぶと、`Event::StreamReset` が 1 度だけ通知され、
  ストリームが `streams` から除去される。WebTransport の CONNECT / データストリームは
  `handle_wt_stream_reset` の既存の通知（`SessionClosed` / `WebTransportEvent::StreamReset`）
  に従う。`stream_reset` と `Event::StreamReset` の doc に、ローカル検出の破棄にも
  使うこと、`Event::StreamReset` がローカル破棄の通知でもあること、要求 / 応答
  ストリームでは `final_size` に 0 を渡すこと、破棄後に同じ `stream_id` を
  `feed_stream` に渡さない前提を反映する。
- 同じ挿入で解除可能な 2 本のストリームのうち、malformed にするストリームを
  `(ricnt, stream_id)` の昇順で最初に置く。1 本目のエラー後、次の `drain_events` の
  戻り値に 2 本目の `HeadersBegin` / `Header` / `HeadersEnd` が含まれる。
  `poll_event` の場合は `HeadersEnd` が返るまで複数回呼ぶ。
- 0236 が追加した `retry_blocked_streams` の回帰テストを、新しいエラー variant に
  合わせて更新する。
- `send_request` / `send_response` のローカル検証エラーは、従来どおり `StreamError` の
  まま返る。
- `tokio-ngtcp2::Error::is_stream_error` が `StreamErrorWithId` でも true を返す。
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` が通る。

## 後方互換性

`Error` は公開 enum のため、variant の追加は網羅マッチを使う利用者に影響する。
canary のため許容する。既存の `StreamError(ErrorCode)` は残す。

## 関連ファイル

- `src/error.rs`: `Error` / `Display`
- `src/connection/mod.rs`: `retry_blocked_streams`、`poll_event`、`drain_events`、inline テスト
- `src/event.rs`: `Event` の variant 定義と `Event::StreamReset` の doc
- `crates/tokio-ngtcp2/src/lib.rs`: `Error::is_stream_error`
- `crates/tokio-ngtcp2/src/h3.rs`: `H3State::record_error` / `take_stream_error` のテスト
- `src/connection/wt_session.rs`: `handle_wt_stream_reset` の既存の通知（参照）

## 一次資料

- `refs/h3/rfc9114.txt` Section 4.1.2: malformed な要求 / 応答は H3_MESSAGE_ERROR のストリームエラー
- `refs/h3/rfc9204.txt` Section 2.2.1: Insert Count が Required Insert Count 以上になった
  時点でストリームがブロック解除される
- `refs/h3/rfc9204.txt` Section 2.1.2: Required Insert Count とブロック状態の定義

## 関連

- 0236: `retry_blocked_streams` がエラー時にほかの解除可能なストリームを取り残す問題。
  本 issue は 0236 の修正を前提にする
- 0192: `tokio-s2n-quic` の `drain_events` が `StreamError` を返した場合の RESET_STREAM 送出方針。
  本 issue でストリーム ID が返るようになるため、0192 で発生源を判別できるようになる
- `tokio-ngtcp2` の ID ベースの RESET_STREAM 送信は、本 issue の完了後に別 issue で扱う

## 解決方法

- `Error::StreamErrorWithId { stream_id, error_code }` を追加した。`Display` は
  `stream error (stream N): H3_...` の形式にした。
- `Connection::retry_blocked_streams` の `validate_content_length` /
  `emit_header_events` / `process_stream_frames` のストリームエラーを
  `stream_error_with_id` で ID 付きに変換する。エラー対象ストリームの
  `HeadersBegin` / `Header` / `HeadersEnd` / `Data` / `StreamEnd` をイベントキューから
  除去し、他ストリームと `WebTransport` イベントは保持する。
- `poll_event` / `drain_events` の doc に、返された `stream_id` と `error_code` で
  `stream_reset(stream_id, error_code.code(), 0)` を呼び、破棄後に再取得すること、
  破棄済み ID を `feed_stream` に渡さないことを明記した。
- `stream_reset` の doc に、ローカル破棄にも使うこと、`final_size` は 0 とすること、
  要求 / 応答ストリームで同じ ID を複数回呼ぶと複数回 `Event::StreamReset` を積むこと、
  登録済み WebTransport では別イベントになり、deferred / 終了済み / バッファ済みでは
  通知されないことを明記した。
- 0236 の回帰テストを `StreamErrorWithId` に更新した。ほかに、poll / drain 別接続、
  malformed Trailers 後のイベント除去、他ストリーム / WebTransport イベント保持、
  StreamEnd 除去、`stream_reset` の通知、content-length 不一致（stream 4）、
  `tokio-ngtcp2` の分類、`tokio-s2n-quic` の ID 一致時 reset をテストした。
- `tokio-ngtcp2::Error::is_stream_error` は `StreamErrorWithId` も true にした。
  `tokio-s2n-quic` の `reset_stream_on_stream_error` は、`StreamErrorWithId` の
  `stream_id` が送信ストリームと一致する場合だけ reset するようにした。WT の
  H3_MESSAGE_ERROR 分岐も対象 ID で判定する。
- `retry_blocked_streams` 内の到達不能な content-length 再検証を削除し、検証を
  `process_stream_frames` の StreamEnd 経路に一本化した。削除はレビューで到達不能と
  確認した。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
- 実際の RESET_STREAM 送出（`tokio-ngtcp2` / `tokio-s2n-quic` の ID ベース）は
  0240 / 0192 で扱う。`feed_stream` の cross-stream エラーは本 issue の対象外。
