# 最初のチャンクに FIN が付いた WebTransport 単方向ストリームで終了処理が欠ける

- Created: 2026-11-03
- Completed: 2026-12-08
- Branch: feature/fix-wt-uni-stream-first-chunk-fin
- Polished: 2026-12-08
- Refreshed: 2026-11-14
- Category: bug

## 目的

WebTransport 単方向ストリームの最初のチャンクに FIN が付いている場合に、
`UniStreamEnd` がセッション確立・`UniStreamOpen` / `UniStreamData` より前に配送され、
Pending では確立後の終了処理、Established ではフロー制御クレジットの回復と
受信量の追跡削除が欠ける不具合を修正する。

## 現状

- `src/connection/mod.rs` の `handle_new_unidirectional_stream` は、ストリームタイプ確定後の
  FIN 処理で `wt_uni_streams` からストリームを削除し、`WebTransportEvent::UniStreamEnd` を
  即時発火する。
- この経路は `src/connection/wt_stream.rs` の `handle_wt_uni_stream_fin` を経由しない。
- そのため次の状態別の処理が欠ける。
  - Pending: `mark_buffered_stream_fin` が呼ばれない。さらに `UniStreamEnd` が
    `SessionEstablished` / `UniStreamOpen` / `UniStreamData` より前に配送される。
    確立後は `deliver_buffered_streams` が FIN を認識できず、`UniStreamEnd` が配送されない。
    クレジット回復と `remove_stream_received_data` も行われない。
  - Established: `UniStreamEnd` は発火するが、`on_remote_stream_closed(false)` と
    `remove_stream_received_data` が呼ばれない。
- `handle_wt_uni_stream_fin` は状態別に次の処理を行う。
  - Pending: `mark_buffered_stream_fin` と `wt_uni_streams` への再登録のみ。
    クレジット回復・受信量追跡の削除は確立後の `deliver_buffered_streams` が行う。
  - Established: `on_remote_stream_closed(false)`、`remove_stream_received_data`、
    `UniStreamEnd` の発火。
- 双方向ストリームの初回チャンク FIN は、Pending の FIN 記録と Established の
  クレジット回復・受信量追跡削除が実装済みである。
  `tests/test_connection.rs` の `server_pending_session_buffers_uni_and_bidi_until_established`
  が Pending / Established の Open → Data → End を公開 API 経由で検証している
  (`df2a5b0`)。

## 再現手順

1. draft-17 の SETTINGS を交換し、transport parameter の検証を完了する
2. CONNECT を処理して Pending セッションを作る
3. クライアント開始単方向ストリーム (stream 6) に `0x54` + session ID + ペイロードを
   `fin = true` で流し込む
4. この時点で `UniStreamEnd` が `SessionEstablished` / `UniStreamOpen` /
   `UniStreamData` より前に発火する
5. 2xx を送ってセッションを確立する
6. `SessionEstablished` / `UniStreamOpen` / `UniStreamData` は発火するが、
   確立後のバッチに `UniStreamEnd` は含まれない

## 影響

- Pending セッションでは、確立前に `UniStreamEnd` が配送され、確立後のイベント列が
  `SessionEstablished` → `UniStreamOpen` → `UniStreamData` になって `UniStreamEnd` が欠ける。
- Pending セッションでは、確立後に `WT_MAX_STREAMS` のクレジットが回復せず、
  `stream_received_data` の追跡も残る。初期上限が小さいと次の単方向ストリームが
  `WT_FLOW_CONTROL_ERROR` になる。
- Established セッションでも、最初のチャンクに FIN が付いた単方向ストリームは
  `WT_MAX_STREAMS` のクレジットが回復せず、`stream_received_data` の追跡も残る。
- クライアントが受信するサーバー開始単方向ストリームでも同じ。

## 修正方針

- `handle_new_unidirectional_stream` の FIN 処理を `handle_wt_uni_stream_fin` の呼び出しへ
  置き換え、状態別の後処理を 1 箇所に集約する。
  - `pending_wt_uni_streams.remove(&stream_id)` は、session ID varint が未完のまま FIN が
    到着した場合の後始末として維持する。
  - 登録済み WT ストリームでは `handle_wt_uni_stream_fin` に委譲する。
- Pending では FIN をバッファエントリに記録するだけにし、`UniStreamEnd` を即時発火しない。
  クレジット回復と受信量追跡の削除は `deliver_buffered_streams` に任せ、二重計上を避ける。
- Established では `on_remote_stream_closed(false)`、`remove_stream_received_data`、
  `UniStreamEnd` を `handle_wt_uni_stream_fin` 経由で行う。
- Pending / Established の両方で `UniStreamOpen` → `UniStreamData` →
  `UniStreamEnd` の順で配送する。
- 公開 API 経由のテストで、サーバー / クライアントの両方と Pending / Established の
  両方を検証する。クレジット回復は初期上限を 1 にしたセッションで
  `take_wt_pending_capsules` の `WT_MAX_STREAMS` または次のストリーム受理で確認する。
- `remove_stream_received_data` は公開 API に出ないため、必要なら
  `src/connection/mod.rs` の `#[cfg(test)]` で内部状態を確認する。
- 双方向の同等経路 (`handle_wt_bidi_stream` 内の FIN 処理) とテスト
  `server_pending_session_buffers_uni_and_bidi_until_established` を参考にする。
- 既存の別チャンク FIN 経路 (`test_wt_uni_stream_fin`) に退行がないことを確認する。

## 完了条件

- Pending セッションで最初のチャンクに FIN が付いた単方向ストリームについて、
  確立前に `UniStreamOpen` / `UniStreamData` / `UniStreamEnd` が発火しない。
- Pending では確立後に `SessionEstablished` → `UniStreamOpen` → `UniStreamData` →
  `UniStreamEnd` の順で配送される。Established では `UniStreamOpen` → `UniStreamData` →
  `UniStreamEnd` の順で配送される。
- Pending / Established の両方で、最初のチャンクに FIN が付いた単方向ストリームの後、
  `WT_MAX_STREAMS` のクレジットが回復する。初期上限 1 のセッションで
  `take_wt_pending_capsules` の `WT_MAX_STREAMS` (maximum=2) を確認するか、
  同じセッションで次の単方向ストリームが `WT_FLOW_CONTROL_ERROR` にならず
  受理されることを確認する。
- クライアント側 (サーバー開始単方向ストリーム) でも同じ挙動になる。
- FIN が別チャンクで到着する既存の経路に退行がない。
- 公開接続 API 経由のテストで上記を検証する。`stream_received_data` の削除を
  検証する場合は `#[cfg(test)]` の内部テストで行う。
- `cargo fmt --all -- --check` と
  `cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings` と
  `cargo test --workspace --exclude interop_h3 --exclude interop_wt` が通る。

## 関連ファイル

- `src/connection/wt_stream.rs`: `handle_wt_uni_stream_fin`、
  `resolve_wt_uni_stream_session_id`
- `src/connection/wt_session.rs`: `deliver_buffered_streams`
- `src/connection/wt_types.rs`: `WtSession::on_remote_stream_closed`、
  `remove_stream_received_data`、`mark_buffered_stream_fin`
- `tests/test_connection.rs`: `server_pending_session_buffers_uni_and_bidi_until_established`、
  `client_pending_session_buffers_server_started_streams_and_datagrams`、
  `mod webtransport_buffering`
- `src/connection/mod.rs`: `handle_new_unidirectional_stream`、`handle_wt_uni_stream_fin`
  呼び出し、`test_wt_uni_stream_fin`、関連する `#[cfg(test)]`
- `crates/tokio-ngtcp2/src/webtransport.rs` / `crates/tokio-s2n-quic/src/webtransport/`:
  受信イベントの消費側 (変更予定なし)

## 一次資料

- `refs/webtrans/draft-ietf-webtrans-http3-17.txt` Section 4.2 (L738): 単方向 WT ストリームの形式
- 同 Section 4.6 (L910): 確立までのバッファリング SHOULD (L926-927)
- 同 Section 5.6 (L1266): `WT_MAX_STREAMS` カプセルの送信 SHOULD (L1277-1279)
- `refs/quic/rfc9000.txt` Section 19.8: STREAM の FIN

## 解決方法

- `handle_new_unidirectional_stream` の初回チャンク FIN 処理を
  `handle_wt_uni_stream_fin` の呼び出しへ置き換え、状態別の終了処理を集約した。
  - Pending: `mark_buffered_stream_fin` で FIN を記録し、`UniStreamEnd` は
    セッション確立後の `deliver_buffered_streams` で配送する。
  - Established: `on_remote_stream_closed(false)`、`remove_stream_received_data`、
    `UniStreamEnd` を `handle_wt_uni_stream_fin` 経由で行う。
- `pending_wt_uni_streams.remove` は session ID varint が未完のまま FIN が到着した
  場合の後始末として維持した。
- 公開 API 経由のテストを追加した。
  - サーバー Pending の初回チャンク FIN: 確立前イベントなし、確立後
    `SessionEstablished` → `UniStreamOpen` → `UniStreamData` → `UniStreamEnd`、
    `WT_MAX_STREAMS` 回復、次の uni 受理。
  - サーバー Established の初回チャンク FIN: Open → Data → End、
    `WT_MAX_STREAMS` (uni, maximum=2)、次の uni 受理。
  - クライアント Pending の初回チャンク FIN: 2xx 前イベントなし、確立後
    Open → Data → End。
  - クライアント Established の初回チャンク FIN: Open → Data → End、
    `WT_MAX_STREAMS` (uni, maximum=2)、次のサーバー開始 uni 受理。
- `WtPair::with_uni_stream_limit` を追加し、初期単方向ストリーム上限 1 の
  クレジット回復を検証できるようにした。
- `cargo fmt --all -- --check`、
  `cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings`、
  `cargo test --workspace --exclude interop_h3 --exclude interop_wt` が通る。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
