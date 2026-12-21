# アプリケーション指定オフセットを RESET_STREAM_AT の Reliable Size に反映する

- Created: 2026-11-03
- Completed: 2026-12-21
- Branch: feature/add-wt-draft-17-partial-reset-offset
- Polished: {YYYY-MM-DD}
- Category: add

## 目的

draft-ietf-webtrans-http3-17 Section 4.4 で明確化された、`Reliable Size = 送信方向の WT ヘッダー長 + アプリケーション指定オフセット` を実現する。ヘッダーだけの配送保証に加え、アプリケーションが必要とするペイロード先頭部分も配送できるリセット API を用意する。

## 現状

- `src/connection/wt_stream.rs` の `Connection::wt_stream_header_len` は、登録されたセッション ID からヘッダーのエンコード長を返すだけで、アプリケーションのオフセットを受け取らない
- `src/connection/wt_session.rs` の `terminate_wt_session_with` は、セッション終了用の `WtStreamReset::reliable_size` をヘッダー長で生成する
- `src/event.rs` の `WtStreamReset` は Reliable Size を運べるが、アプリケーションが指定したオフセットから個別ストリームの送信中断を依頼する API はない
- `crates/tokio-s2n-quic/src/webtransport/session.rs` の `WtBiStream` / `WtSendStream` は `send` / `finish` を公開し、オフセット付きリセットを公開しない
- `crates/tokio-ngtcp2/src/h3.rs` の `QuicConnectionRef::reset_stream` は、stream ID と error code だけを下位層へ渡す
- 固定依存 `shiguredo_ngtcp2_tokio = 2026.1.0-canary.4` の配布ソースにある `ClientConnection::reset_stream_reliable` / `AcceptedConnection::reset_stream_reliable` も、stream ID と error code しか受け取らない
- `tobi_quic::Connection` は `peer_supports_reset_stream_at` と `reset_stream_at(stream_id, error_code, reliable_size)` を、`tobi_quic::SendStream` は `reset_stream_at(error_code, reliable_size)` と `set_reliable_reset_prefix(size)` を公開している。`tobi-webtransport` は WT ヘッダー長だけの `RESET_STREAM_AT` を実装済みで、アプリケーション指定オフセットを受け取る公開 API はない

## 設計方針

- `shiguredo_http3` に、WebTransport データストリームの送信方向とアプリケーション指定オフセットから `RESET_STREAM_AT` の Reliable Size を計算する API を追加する。オフセット省略時は `0` とする
- QUIC の Reliable Size に変換するときだけ、当該送信方向に実際に存在する WT ヘッダー長を加える。ピア開始 bidi の応答方向には WT ヘッダーを加えない
- WT アプリケーションエラーは `ApplicationErrorCode` の既存の変換を使い、セッション終了用のエラーと混同しない
- オフセットが Final Size を超える入力、加算オーバーフロー、QUIC varint の値域超過を拒否する。再リセット時に Reliable Size を増やさない制約とエラーコードの一貫性も下位 API の契約に合わせる
- セッション全体の終了と個別ストリームの中断を区別し、後者でセッションやほかのストリームを終了させない
- 端点実装の範囲に絞る。Section 4.4 の中継時のヘッダー長補正は要件として記録するが、中継機能は追加しない
- 送信側が保証すべき範囲と、受信側がその範囲を超えて配送する可能性を区別する。保証範囲より後ろのデータを、必ず受信できないとは定義しない
- `shiguredo_http3` の sans-I/O API を先に実装して canary を公開し、その後に `tobi-webtransport` の公開 API と E2E テストへ反映する
- `tokio-s2n-quic` / `tokio-ngtcp2` は下位 QUIC API が対応しない限り未対応として明示する

## reopened にする理由

pending にしたときの前提「下位 QUIC API が利用可能になるまで実装できない」は、tobi-quic には当てはまらない。`tobi_quic::Connection::peer_supports_reset_stream_at` と `reset_stream_at` が公開されており、`tobi-webtransport` もヘッダー長だけの `RESET_STREAM_AT` を既に実装している。残る作業は `shiguredo_http3` の sans-I/O API と `tobi-webtransport` の公開 API にアプリケーション指定オフセットを追加することであり、QUIC 層の待ちなしで着手できる。s2n-quic / ngtcp2 のアダプターは引き続き未対応として扱う。

## 完了条件

- `shiguredo_http3` の sans-I/O API が、送信方向の WT ヘッダー長とアプリケーション指定オフセットから Reliable Size を計算できる
- オフセット `0` と非ゼロ、複数の session ID の varint 長、ローカル開始 / ピア開始 bidi、送信 uni で Reliable Size が正しい
- 算術変換は PBT、値域外と再リセットの制約は境界値テストで検証する
- 実 QUIC 接続でヘッダーと指定プレフィックスを受信してからリセットを観測し、同じセッションの別ストリームを継続利用できる
- 下位 API が利用できない経路では、未対応として明示し、draft-17 の配送保証を満たしたと報告しない
- 追加する公開 API に実際の使用箇所とテストを用意する
- 新しい canary を公開し、`tobi-webtransport` がそれを使ってオフセット付きリセットを提供する

## 解決方法

- `shiguredo_http3` に `Connection::wt_stream_reset_reliable_size` と `webtransport::reliable_size_for_reset` を追加した。送信方向に WT ヘッダーがあるローカル開始 bidi / uni はヘッダー長にオフセットを加え、ピア開始 bidi の応答方向はオフセットのみを返す。ピア開始 uni は `WtStreamResetError::NoSendDirection`、未登録のローカル開始ストリームは `WtStreamResetError::StreamNotRegistered`、加算オーバーフローと QUIC varint の値域超過は `WtStreamResetError::ReliableSizeOutOfRange` を返す。`ClientConnection` / `ServerConnection` にも委譲メソッドを追加した
- `Connection::terminate_wt_session_with` のローカル開始ストリームの Reliable Size 計算を `Connection::wt_stream_reset_reliable_size` に寄せ、単体テストと PBT を追加した
- `tobi_webtransport` の `WtSendStream` / `WtBidirectionalStream` に `reset_with_offset` を追加した。`tobi_quic::SendStream::reset_stream_at` を使い、ピア開始 bidi の応答方向でもピアが `reset_stream_at` を広告していれば `RESET_STREAM_AT` を使う。ピアが `reset_stream_at` を広告していない場合はオフセット 0 のみ `RESET_STREAM` にフォールバックし、非ゼロのオフセットは `ResetStreamAtNotSupported` を返す
- 実接続の E2E テストで、WT ヘッダーと指定プレフィックスを受信してから `RESET_STREAM_AT` を観測し、同じセッションの別ストリームを継続利用できることを確認した
- `shiguredo_http3` 2026.1.0-canary.18 を公開し、tobi 側は PR #92 で反映した。tobi の `CODEBASE.md` に従い `CHANGES.md` は更新していない
- `tokio-s2n-quic` / `tokio-ngtcp2` のアダプターは下位 QUIC API の制約により引き続き未対応である。`0224` は pending のまま残す
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt`、`prek` が通る

### 関連ファイル

- `src/connection/wt_stream.rs`: `Connection::wt_stream_header_len`、`Connection::wt_stream_reset_reliable_size`
- `src/connection/wt_session.rs`: `Connection::terminate_wt_session_with`
- `src/event.rs`: `WtStreamReset`, `WebTransportEvent::SessionClosed`
- `src/error.rs`: `WtStreamResetError`
- `src/webtransport/stream.rs`: `reliable_size_for_reset`
- `src/connection/client.rs` / `src/connection/server.rs`: Reliable Size 計算 API の委譲
- `crates/tokio-s2n-quic/src/webtransport/session.rs`: `WtBiStream`, `WtSendStream`
- `crates/tokio-ngtcp2/src/h3.rs`: `QuicConnectionRef::reset_stream`
- `crates/tokio-ngtcp2/src/webtransport.rs`: `ClientWebTransportSession`
- `crates/tokio-ngtcp2/Cargo.toml`: 下位 QUIC クレートの固定依存
- tobi リポジトリ: `tobi-quic/src/connection.rs` (`peer_supports_reset_stream_at` / `reset_stream_at`)、`tobi-quic/src/stream.rs` (`SendStream::reset_stream_at` / `set_reliable_reset_prefix`)、`tobi-webtransport/src/stream.rs` (`WtSendStream::reset`)、`tobi-webtransport/src/driver.rs` (`header_len` / `reset_stream`)

### 一次資料

- `refs/webtrans/draft-ietf-webtrans-http3-17.txt` Section 4.3 / 4.4
- `refs/webtrans/draft-ietf-webtrans-overview-14.txt` Section 4.3
- `refs/quic/draft-ietf-quic-reliable-stream-reset-11.txt` Section 3 / 4 / 5.2
- <https://www.ietf.org/archive/id/draft-ietf-webtrans-http3-17.txt>
- <https://crates.io/api/v1/crates/shiguredo_ngtcp2_tokio/2026.1.0-canary.4/download>: 固定依存の配布物内の `client.rs` / `server.rs` を確認
