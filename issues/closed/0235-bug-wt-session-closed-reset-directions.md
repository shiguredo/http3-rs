# SessionClosed の RESET / STOP_SENDING 対象と reliable_size を送信方向に合わせる

- Created: 2026-11-10
- Completed: 2026-12-07
- Branch: feature/fix-wt-session-closed-reset-directions
- Polished: 2026-12-07
- Refreshed: 2026-11-14
- Category: bug

## 目的

セッション終了時の `WebTransportEvent::SessionClosed` について、RESET の対象と
STOP_SENDING の対象をストリームの方向に合わせ、送信方向に WT ヘッダーがない
ストリームへヘッダー長の reliable_size を付けないようにする。

- `reset_streams` はローカルに送信方向があるストリームだけを含める
- 受信方向の中断対象は `stop_sending_streams` で別に返す
- `WtStreamReset.reliable_size` は送信方向に WT ヘッダーがある場合だけヘッダー長を含める

## 現状

- `Connection::terminate_wt_session_with` は `WtSession::associated_streams` の全ストリームと
  バッファ済みストリームを `reset_streams` に入れ、`Connection::wt_stream_header_len` の
  戻り値を reliable_size にしている。
- `associated_streams` には `Connection::associate_or_buffer_stream` 経由で
  ピア開始 uni / bidi も登録される。
- `Connection::wt_stream_header_len` はストリームが `wt_uni_streams` / `wt_bidi_streams` に
  登録されていれば、開始側がどちらかに関係なくヘッダー長を返す。
- draft-17 Section 4.3 は WT ヘッダーを双方向ストリームの開始側だけが送ると定める。
  ピア開始双方向ストリームの応答方向と、ピア開始 uni のローカル方向には WT ヘッダーが
  存在しない。
- `SessionClosed` の doc は `reset_streams` の全ストリームへ `RESET_STREAM_AT` と
  STOP_SENDING を送るよう指示している。
- この組み合わせにより、doc どおり実装すると次の接続エラーが起こり得る。
  - ピア開始双方向ストリーム: 応答方向の reliable_size がヘッダー長 (3 バイト) になる。
    応答を 3 バイト未満しか送っていない場合、Reliable Size > Final Size となり、
    ピアが FRAME_ENCODING_ERROR で接続を閉じる
    (draft-ietf-quic-reliable-stream-reset Section 4)。
  - ピア開始 uni ストリーム: ローカルに送信方向がない。RESET_STREAM_AT を送ると、
    ピアは send-only ストリームへの RESET_STREAM として STREAM_STATE_ERROR で
    接続を閉じる (RFC 9000 Section 19.4)。
  - ローカル開始 uni ストリーム: ローカルに受信方向がない。STOP_SENDING を送ると、
    ピアは receive-only ストリームへの STOP_SENDING として STREAM_STATE_ERROR で
    接続を閉じる (RFC 9000 Section 19.5)。
- 既存テスト `test_wt_session_closed_event_carries_reliable_sizes` は、
  ピア開始双方向ストリーム (stream 4) とピア開始 uni ストリーム (stream 2) に
  reliable_size = 3 を期待しており、現状の挙動を固定している。
- `crates/tokio-ngtcp2` と `crates/tokio-s2n-quic` は `reset_streams` をまだ消費していない
  (`tokio-ngtcp2` は `close_error_code` / `close_message` のみ参照し、`tokio-s2n-quic` は
  空の Vec を返す)。現時点では顕在化していないが、Sans I/O API の利用者が doc どおり
  実装すると発生する。
- `register_local_wt_stream` は WT ヘッダーを実際に送ったかどうかを追跡していない。
  本 issue では「登録後に WT ヘッダーを送信し、セッション終了までに送信済みであること」
  という API 契約を明記し、未送信のままセッション終了するエッジケースは対象外とする。
- ピアの RESET_STREAM 受信時に `disassociate_stream` がローカル送信方向まで外すため、
  その後のセッション終了で `reset_streams` に対象が出ない問題は本 issue では扱わない。

## 再現手順

1. サーバーでセッション 0 を確立する
2. クライアント開始双方向ストリーム 4 に `0x40 0x41 0x00` (WT ヘッダーのみ) を流し、
   サーバーが応答を送らない状態にする
3. CONNECT ストリームを reset してセッションを終了する
4. `SessionClosed.reset_streams` に stream 4 が reliable_size = 3 で含まれる。
   これを `RESET_STREAM_AT` で送ると Final Size 0 < Reliable Size 3 となり、
   仕様上ピアは FRAME_ENCODING_ERROR で閉じる
5. クライアント開始 uni ストリーム 2 も同様に `reset_streams` に含まれ、
   `RESET_STREAM_AT` の送信がピアで STREAM_STATE_ERROR になる

## 修正方針

- `WebTransportEvent::SessionClosed` に `stop_sending_streams: Vec<u64>` を追加する。
  `reset_streams` は RESET_STREAM_AT の対象、`stop_sending_streams` は STOP_SENDING の
  対象とし、両者を方向で分離する。
- 対象は次のとおりとする。
  - RESET_STREAM_AT: ローカル開始 bidi、ローカル開始 uni、ピア開始 bidi
  - STOP_SENDING: ローカル開始 bidi、ピア開始 bidi、ピア開始 uni
  - ピア開始 uni は RESET 対象に含めない
  - ローカル開始 uni は STOP_SENDING 対象に含めない
- `WtStreamReset.reliable_size` は、その送信方向に WT ヘッダーを送っている場合だけ
  ヘッダー長を含める。
  - ローカル開始 bidi / uni: ヘッダー長 (セッション終了までに送信済みという契約)
  - ピア開始 bidi の応答方向: 0
  - バッファ済みストリーム: 0
- `register_local_wt_stream` の doc に、登録後に WT ヘッダーを送信し、
  セッション終了までに送信済みであることを明記する。送信済み追跡の実装は
  本 issue の対象外とする。
- `SessionClosed` の doc を方向別に書き換え、doc どおり実装しても
  STREAM_STATE_ERROR / FRAME_ENCODING_ERROR にならないようにする。
- `WtStreamReset.reliable_size` と `Connection::wt_stream_header_len` の doc を
  方向依存に合わせて更新する。`wt_stream_header_len` の戻り値は現行のまま
  (ピア開始 bidi でもヘッダー長) とし、reliable_size にそのまま使わないことを明記する。
  `docs/WT_HTTP3.md` の送信側 reliable size の説明も更新する。
- `0199` は本 issue に統合するため closed にする。`0229` のアプリ指定オフセット、
  `0234` の受信 `StreamReset` doc、`0054` の先行判断を関連として明記する。
- `SessionClosed` へのフィールド追加と `reset_streams` の意味変更は、
  公開 API の破壊的変更として許容する。

## 完了条件

- `reset_streams` にピア開始 uni ストリームが含まれない。
- `stop_sending_streams` にローカル開始 bidi・ピア開始 bidi・ピア開始 uni が含まれ、
  ローカル開始 uni が含まれない。bidi は `reset_streams` と `stop_sending_streams` の
  両方に含まれる。
- ピア開始 bidi の reliable_size が 0 になる (アプリ指定オフセット導入時はオフセットのみ)。
- ローカル開始 bidi / uni の reliable_size がヘッダー長のままである。
- `wt_stream_header_len` の戻り値は変更せず、ピア開始 bidi の reliable_size 0 は
  `terminate_wt_session_with` 側で判定する。`account_wt_stream_reset` の
  final_size 差し引きが変わらないことを既存テストで確認する。
- `stop_sending_streams` は stream_id の `Vec<u64>` とし、bidi は
  `reset_streams` と両方に含まれ、エラーコードは `SessionClosed.error_code` を
  共用することを doc に明記する。
- バッファ済みのピア開始 uni が `reset_streams` に含まれず、バッファ済みの
  ピア開始 bidi が reliable_size 0 で `reset_streams` に含まれる。バッファ済みの
  ピア開始 uni / bidi は `stop_sending_streams` に含まれる。
- FIN 済みでも `associated_streams` に残るピア開始ストリームは、仕様上有効な
  STOP_SENDING 対象として `stop_sending_streams` に含める。
- `SessionClosed`、`WtStreamReset.reliable_size`、`wt_stream_header_len`、
  `register_local_wt_stream`、`docs/WT_HTTP3.md`、`crates/tokio-s2n-quic` の
  `SessionClosed` doc が方向別の挙動と一致する。
- `crates/tokio-s2n-quic` の `SessionClosed` 構築箇所とテストが新しいフィールドで
  コンパイル・通過する。
- 既存テストの期待値を更新し、上記を検証するテストがある。
- `cargo fmt --all -- --check` と
  `cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings` と
  `cargo test --workspace --exclude interop_h3 --exclude interop_wt` が通る。

## 関連ファイル

- `src/connection/wt_session.rs`: `Connection::terminate_wt_session_with`,
  `Connection::associate_or_buffer_stream`
- `src/connection/wt_stream.rs`: `Connection::wt_stream_header_len`,
  `Connection::resolve_wt_uni_stream_session_id`, `Connection::resolve_wt_bidi_stream_header`,
  `Connection::register_local_wt_stream`
- `src/event.rs`: `WebTransportEvent::SessionClosed`, `WtStreamReset`
- `src/connection/wt_types.rs`: `WtSession::associated_streams`
- `src/connection/wt_types.rs`: `WtSession::buffered_streams`,
  `BufferedStreamEntry::is_bidi`
- `src/connection/mod.rs`: `test_wt_session_closed_event_carries_reliable_sizes`,
  `test_wt_session_closed_event_carries_reliable_size_for_local_uni`,
  `test_wt_stream_header_len_helper`, `test_wt_stream_reset_no_double_accounting`
- `crates/tokio-ngtcp2/src/webtransport.rs` / `crates/tokio-s2n-quic/src/webtransport/session.rs`:
  `reset_streams` の消費状況
- `crates/tokio-s2n-quic/src/webtransport/session.rs` / `client.rs`:
  `SessionClosed` の構築箇所と `reset_streams` / `stop_sending_streams` の doc
- `docs/WT_HTTP3.md`: 送信側 reliable size の説明
- `src/connection/wt_session.rs`: `SessionClosed` の対象コメント
- `src/connection/wt_stream.rs`: `Connection::register_local_wt_stream` の契約 doc

## 一次資料

- `refs/webtrans/draft-ietf-webtrans-http3-17.txt` Section 4.2: uni WT ストリームのヘッダー
- 同 Section 4.3 (L754-807): WT ヘッダーは bidi の開始側だけが送る
- 同 Section 4.4 (L860-870): Reliable Size は送信方向の WT ヘッダー長 + アプリ指定オフセット
- 同 Section 6 (L1530-1545): セッション終了時に送信側をリセットし、受信側の読み取りを中断する
- `refs/quic/draft-ietf-quic-reliable-stream-reset-11.txt` Section 4 (L229-240):
  Reliable Size が Final Size より大きい場合は FRAME_ENCODING_ERROR
- 同 Section 5: Reliable Size 0 は有効で、送信方向の値である
- `refs/quic/rfc9000.txt` Section 19.4 (L6072-6073): send-only ストリームへの
  RESET_STREAM は STREAM_STATE_ERROR
- `refs/quic/rfc9000.txt` Section 19.5 (L6108-6110): receive-only ストリームへの
  STOP_SENDING は STREAM_STATE_ERROR
- `refs/quic/rfc9000.txt` Section 2.1: ストリーム ID の下位 2 ビットと方向

## 関連

- 0199: `SessionClosed.reset_streams` の doc 方向別化。本 issue が実装を含めて
  置き換えるため closed にした
- 0229: WT ストリームのアプリ指定リセットオフセット。reliable_size の加算規則を共有する
- 0234: 受信 `WebTransportEvent::StreamReset` の reliable size doc。本 issue は送信側のみ
- 0054: `reset_streams` と `wt_stream_header_len` を導入した先行判断

## 対象外

- `register_local_wt_stream` 登録後に WT ヘッダーを送る前にセッションが終了する
  エッジケースの送信済み追跡
- ピアの RESET_STREAM 受信時に `disassociate_stream` がローカル送信方向まで外す問題
- 上記 2 点は本 issue では扱わない。必要なら別 issue を起票する

## 解決方法

- `WebTransportEvent::SessionClosed` に `stop_sending_streams: Vec<u64>` を追加し、
  `reset_streams` を RESET_STREAM_AT の対象、`stop_sending_streams` を STOP_SENDING の
  対象に分離した。双方向ストリームは両方に含み、ピア開始 uni は reset から、
  ローカル開始 uni は STOP_SENDING から除外する。
- `terminate_wt_session_with` でストリーム種別とロールから方向を判定し、
  `reset_streams` と `stop_sending_streams` を stream_id 昇順で返すようにした。
  バッファ済みストリームはピア開始として扱い、bidi は reliable_size 0 の reset と
  STOP_SENDING、uni は STOP_SENDING のみに振り分ける。associated と buffered の
  両方に存在する場合は重複を除外する。
- `WtStreamReset.reliable_size` はローカル開始 bidi / uni のみ WT ヘッダー長とし、
  ピア開始 bidi の応答方向とバッファ済みストリームは 0 にした。
  `wt_stream_header_len` の戻り値は変更せず、判定は `terminate_wt_session_with` 側で行う。
- `SessionClosed`、`WtStreamReset.reliable_size`、`wt_stream_header_len`、
  `register_local_wt_stream`、`docs/WT_HTTP3.md` の doc を方向依存に更新した。
  終端状態からの RESET_STREAM 送出禁止 (RFC 9000 Section 3.3) と、
  ピア RESET_STREAM 受信済みストリームへの STOP_SENDING 抑制も明記した。
- `crates/tokio-s2n-quic` の `SessionClosed` 構築 2 箇所とテストヘルパ 1 箇所を
  新フィールドへ追従させ、doc の「空 Vec」記述も更新した。
- 0199 は本 issue に統合するため closed にした。
- テストを追加・更新した。
  - ピア開始 bidi / uni の方向分離と FIN 済み継続
  - ローカル開始 bidi / uni の方向分離
  - クライアント側のピア開始 bidi / uni とローカル開始 uni
  - バッファ済み bidi / uni、エントリ欠落、associated との重複
  - `reset_streams` / `stop_sending_streams` の昇順
- `cargo fmt --all -- --check`、`cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings`、
  `cargo test --workspace --exclude interop_h3 --exclude interop_wt` が通る。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
