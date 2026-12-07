# 受信 StreamReset の doc に Reliable Size 非搭載の理由と final_size の方向依存を記録する

- Created: 2026-11-09
- Completed: 2026-12-08
- Branch: feature/update-wt-stream-reset-reliable-size-doc
- Polished: 2026-12-08
- Deps-Closed: 0235
- Category: doc

## 目的

`WebTransportEvent::StreamReset` が受信リセットに `Reliable Size` を載せない理由を `src/event.rs` の doc コメントに記録する。
併せて `StreamReset` / `StreamStopSending` の variant 見出しの draft 参照を draft-17 に揃える。
`SessionClosed.reset_streams` の `WtStreamReset.reliable_size` は送信指示であるのに対し、`StreamReset` は受信通知であり、
両者は役割が異なる。受信通知に Reliable Size を載せる仕様上の要求も、値を供給できる下位 API もない。
なお送信側の doc は 0235 で方向依存に更新済みであり、本 issue は受信通知である `StreamReset` の doc と、
`StreamReset` / `StreamStopSending` の variant 見出しの draft 参照を扱う。
併せて、同じ variant の `final_size` の doc が方向非依存になっている誤りを修正する。
理由が残っていないと、将来「対称性のため」に値を供給できないフィールドを追加する変更が再提案される。

## 現状

- `WebTransportEvent::StreamReset` は `session_id` / `stream_id` / `error_code` / `final_size` の 4 フィールドで、
  Reliable Size を運ばない。発火点は `Connection::handle_wt_stream_reset`
- `WebTransportEvent::SessionClosed` は `reset_streams` と `stop_sending_streams` を持ち、
  0235 で送信方向と受信方向を分離済みである。`reset_streams` の `WtStreamReset` は `stream_id` と
  `reliable_size` を運び、`Connection::terminate_wt_session_with` が計算する `RESET_STREAM_AT` の送信指示である。
  `stop_sending_streams` は STOP_SENDING の送信指示であり、受信通知ではない
- draft-17 Section 4.4 は、送信者に `RESET_STREAM_AT` の使用と
  Reliable Size = その送信方向の WT ヘッダー長 + アプリ指定オフセットを MUST とし、
  中継者に同一 frame 型の送出とヘッダー長差の補正を MUST とする。
  受信者へ Reliable Size を引き渡す要求はなく、受信側の MUST は `WT_APPLICATION_ERROR` 範囲のエラーコードを
  変更せずアプリへ配送することである
- Reliable Size は方向依存である。WT ヘッダーは双方向ストリームの開始側だけが送るため、
  ローカル開始双方向ストリームの応答方向をピアがリセットする場合、ピアが送る Reliable Size はアプリ指定オフセットのみで、
  0 も有効値である (draft-ietf-quic-reliable-stream-reset-11 Section 5)
- 同 Section 5.2 は、イニシエータが同じストリームに複数の `RESET_STREAM_AT` を送って Reliable Size を減らせること、
  パケットの並び替えで大きい値が後から届いても受信側は増加を無視して最小値を使うことを定める
- `src/event.rs` の `StreamReset.final_size` の doc は、この値が stream header のバイト数以上であることを
  方向非依存に期待している。しかし `Connection::account_wt_stream_reset` は、ローカル開始双方向ストリームでは
  開始側がヘッダーを送るためピアの `final_size` にヘッダーが含まれないものとして扱っており、doc と矛盾する
- `final_size` の doc の引用は `(draft-ietf-webtrans-http3-15 Section 4.4)` だが、
  draft-15 / draft-17 の Section 4.4 に Final Size の要件はない。Final Size の定義は RFC 9000 Section 19.4 にあり、
  Reliable Size と Final Size の関係は draft-ietf-quic-reliable-stream-reset-11 Section 4 にある
- 固定依存の QUIC ライブラリが Final Size を公開しない場合 (tokio-s2n-quic) は
  `final_size = 0` が渡される。0 は実際の Final Size 0 とも区別できない
  (RFC 9000 Section 4.5 は、バイトを送っていない場合の Final Size を 0 と定義する)。
  ローカル検出の破棄でも 0 を渡すため、この場合も Final Size 0 ではない
- 固定依存の両アダプタは受信 Reliable Size を公開しない
  - `shiguredo_ngtcp2_tokio 2026.1.0-canary.4` の `ConnectionEvent::StreamReset` は
    `stream_id` / `final_size` / `app_error_code` のみ。下位の `ngtcp2_stream_reset` コールバックも
    `stream_id` / `final_size` / `app_error_code` だけを受け取り、Reliable Size を渡さない
  - `s2n-quic 1.92` / `s2n-quic-core 0.92` は `RESET_STREAM_AT` frame を持たず、
    `StreamError::StreamReset` は `error` 以外にプロトコルデータを持たず、Final Size も公開しない。
    `crates/tokio-s2n-quic/src/internal/connection_state.rs` の `stream_reset_only` は
    Final Size を渡せないため常に 0 を `Connection::stream_reset` に渡す
- closed issue 0054 は、受信イベントに `final_size` を追加し、`reliable_size` は `SessionClosed.reset_streams` にだけ
  追加する判断をしている。現在の非対称はこの決定に由来する
- 値の供給経路がない `Option` フィールドを公開 API に追加しても、ライブラリとして動作を
  保証できないため追加しない (本ライブラリの公開 API 方針)
- `src/event.rs` の `StreamReset` / `StreamStopSending` は `draft-ietf-webtrans-http3-15` を
  引用しているが、0235 は `WtStreamReset` / `SessionClosed` を draft-17 に更新済みである。
  open の 0182 は `src/` の draft 参照統一を目的としており、同じ doc ブロックを触る

## 設計方針

- `src/event.rs` の `WebTransportEvent::StreamReset` の doc に、`reliable_size` を搭載しない理由を記録する
  - draft-17 Section 4.4 は受信者への Reliable Size 引き渡しを要求しない
  - 固定依存の QUIC ライブラリが受信 Reliable Size を公開しない
  - 値を供給できる経路がない `Option` フィールドは動作を保証できないため公開しない
  - Reliable Size は送信方向に WT ヘッダーがある場合のみヘッダー長を含み、複数の
    `RESET_STREAM_AT` / `RESET_STREAM` では最小値のみ有効であるため、単純な対称フィールドとして扱えない
  - doc には内部ファイル名 (`CODEBASE.md` 等) や issue 番号を書かず、利用者視点の理由だけを書く
- 同じ doc で、`SessionClosed.reset_streams` の `WtStreamReset.reliable_size` は送信指示であり、
  本イベントの受信通知とは役割が異なることを明記する
- `StreamReset.final_size` の doc を方向依存に修正する。Final Size を取得できた場合、
  ピアが送信方向に WT ヘッダーを送っていればヘッダー長以上になるが、
  ローカル開始双方向ストリームの応答方向ではヘッダーを含まない。
- `final_size` の doc に、固定依存の QUIC ライブラリが Final Size を公開しない場合、
  実際の Final Size 0、ローカル検出の破棄の 3 つで 0 が入り、これらを区別できないことを明記する。
  RFC 9000 Section 4.5 も引用する。`StreamReset` の variant doc も
  「受信またはローカル検出の破棄」に合わせる
- `StreamReset.final_size` の既存引用 `(draft-ietf-webtrans-http3-15 Section 4.4)` を削除し、
  RFC 9000 Section 19.4 (Final Size の定義) と
  draft-ietf-quic-reliable-stream-reset-11 Section 4 (Reliable Size > Final Size で FRAME_ENCODING_ERROR)
  に置き換える
- `StreamReset` / `StreamStopSending` の variant 見出しの draft 参照を draft-17 に揃える。
  0182 と同一 doc ブロックを触るため、0182 の対象からこの 2 variant を外し、
  本 issue が draft-17 に更新する。0182 の完了条件 (draft-15 参照 0 件) だけでは
  draft-16 / 17 の混在を防げないため、0182 に `Deps-Open: 0234` を付けて実施順を固定する
- 再検討条件を `StreamReset` の doc に書く。
  固定依存の QUIC ライブラリが受信 Reliable Size を公開する、かつ受信アプリが宣言値そのものを必要とする
  ユースケースが生じた場合は、`StreamReset` へのフィールド追加と `Connection::stream_reset` の引数追加を
  破壊的変更として許容して再検討する。受信 Reliable Size は複数 frame の最小値だけが有効である点も再掲する
- doc コメントに issue 番号を書かず、理由そのものを書く
- 本 issue は受信通知である `StreamReset` の doc と、`StreamReset` / `StreamStopSending` の
  variant 見出しの draft 参照に限定する。送信指示である `WtStreamReset` /
  `SessionClosed.reset_streams` / `SessionClosed.stop_sending_streams` の doc は 0235 で
  方向依存に更新済みのため変更せず、`StreamReset` の doc から参照するに留める
- コードと公開 API は変更しない。`docs/WT_HTTP3.md` は送信側の Reliable Size を記載しており、
  受信側の非搭載と矛盾しないため変更しない

## 完了条件

- `WebTransportEvent::StreamReset` の doc に、非搭載理由と再検討条件が書かれている
- `SessionClosed.reset_streams` の `WtStreamReset.reliable_size` が送信指示であることと、
  受信通知との役割差が `WebTransportEvent::StreamReset` の doc に書かれている
- `StreamReset.final_size` の doc が方向依存を反映し、`Connection::account_wt_stream_reset` の扱いと一致している
- `final_size = 0` が「Final Size を取得できない場合」「実際の Final Size 0」
  「ローカル検出の破棄」を区別できないことを doc に明記し、
  `crates/tokio-s2n-quic/src/internal/connection_state.rs` の `stream_reset_only` が
  0 を渡す事実と矛盾しない
- `final_size` の既存引用が一次資料に実在する節 (RFC 9000 Section 19.4 /
  draft-ietf-quic-reliable-stream-reset-11 Section 4) を指している
- `StreamReset` / `StreamStopSending` の draft 参照が draft-17 に揃っている
- 0182 の主参照が draft-17 に更新されているか、0182 の対象から
  `StreamReset` / `StreamStopSending` が外れている
- 0235 更新後の `SessionClosed` / `WtStreamReset` の doc と矛盾しない
- `cargo fmt --all -- --check` と
  `cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings` と
  `cargo test --workspace --exclude interop_h3 --exclude interop_wt` が通る

## 関連ファイル

- `src/event.rs`: `WebTransportEvent::StreamReset`, `WtStreamReset`, `WebTransportEvent::SessionClosed`
- `src/connection/mod.rs`: `Connection::stream_reset` (再検討時に引数の追加対象になる)
- `src/connection/client.rs` / `src/connection/server.rs`: `stream_reset` (再検討時に同じく追加対象になる)
- `src/connection/wt_session.rs`: `Connection::handle_wt_stream_reset`,
  `Connection::terminate_wt_session_with`, `Connection::account_wt_stream_reset`
- `src/connection/wt_stream.rs`: `Connection::wt_stream_header_len`
- `crates/tokio-ngtcp2/src/h3.rs`: `ConnectionEvent::StreamReset` のハンドリングと `stream_reset` 呼び出し
- `crates/tokio-s2n-quic/src/internal/connection_state.rs`: `stream_reset_only`
- `crates/tokio-ngtcp2/Cargo.toml` / `crates/tokio-s2n-quic/Cargo.toml`: 固定依存のバージョン
- `crates/tokio-ngtcp2/README.md` / `crates/tokio-s2n-quic/README.md`: `reset_stream_at` の制約の記載

## 関連

- 0235: 送信側 `SessionClosed` の RESET / STOP_SENDING 方向分離と `WtStreamReset.reliable_size` の
  方向依存化を完了済み。本 issue は受信通知 `StreamReset` の doc と、
  `StreamReset` / `StreamStopSending` の variant 見出しのみを扱う
- 0182: `src/` の WT draft 参照統一。0182 の対象から `StreamReset` / `StreamStopSending` を外し、
  本 issue が draft-17 に更新する
- 0229: WT ストリームのアプリ指定リセットオフセット (送信側、本 issue とは目的が異なる)
- 0054: 受信 `final_size` と送信 `reliable_size` の先行決定

## 一次資料

- `refs/quic/rfc9000.txt` Section 4.5: バイトを送っていない場合の Final Size は 0

- `refs/webtrans/draft-ietf-webtrans-http3-17.txt` Section 4.4 (L809-887): 送信者 MUST、中継者 MUST、
  受信側は `WT_APPLICATION_ERROR` 範囲のエラーコード配送の MUST のみ
- 同 Section 4.3 (L754-807): WT ヘッダーは双方向ストリームの開始側だけが送ること (方向依存の根拠)
- `refs/quic/draft-ietf-quic-reliable-stream-reset-11.txt` Section 4 (L190-248): RESET_STREAM_AT frame と
  Reliable Size フィールド
- 同 Section 5 (L250-275): Reliable Size の 0 が有効値であること
- 同 Section 5.2 (L298-320): 複数 frame、減少のみ、受信側は最小値を使うこと
- `issues/closed/0054-bug-wt-reset-stream-at-final-size.md`: 受信 `final_size` と送信 `reliable_size` の先行決定
- `issues/pending/0229-wt-h3-draft-17-partial-reset-offset.md`: 送信側のアプリケーション指定オフセット
  (本 issue とは目的が異なる)
- 固定依存の配布ソース: `shiguredo_ngtcp2_tokio 2026.1.0-canary.4` の `src/lib.rs` と
  `shiguredo_ngtcp2_sys 2026.1.0-canary.4` の `src/bindings.rs`、`s2n-quic-core 0.92.0` の `src/stream/error.rs`
  - <https://crates.io/api/v1/crates/shiguredo_ngtcp2_tokio/2026.1.0-canary.4/download>
  - <https://crates.io/api/v1/crates/s2n-quic-core/0.92.0/download>

## 解決方法

- `WebTransportEvent::StreamReset` の doc に、受信した Reliable Size を載せない理由を
  記録した。draft-17 Section 4.4 が受信者への引き渡しを要求しないこと、
  固定依存の QUIC ライブラリが受信 Reliable Size を公開しないこと、
  値の供給経路がないフィールドを公開 API に追加しないことを明記した。
- Reliable Size は送信方向に WT ヘッダーがある場合だけヘッダー長を含み、0 も有効値で、
  複数の `RESET_STREAM_AT` / `RESET_STREAM` では最小値だけが有効であることを明記した。
- `SessionClosed.reset_streams` の `WtStreamReset.reliable_size` は送信方向の
  `RESET_STREAM_AT` に設定する値であり、本イベントの受信通知とは役割が異なることを明記した。
- `StreamReset.final_size` の doc を方向依存に修正し、Final Size を取得できた場合に
  ピアが送信方向へ WT ヘッダーを送っていればヘッダー長以上になること、
  ローカル開始双方向ストリームの応答方向ではヘッダーを含まないことを明記した。
- `final_size = 0` が、Final Size を公開しない QUIC ライブラリ、実際の Final Size 0、
  ローカル検出の破棄のいずれでも起こり、これらを区別できないことを明記した。
- 既存の `(draft-ietf-webtrans-http3-15 Section 4.4)` 引用を削除し、
  RFC 9000 Section 19.4 / Section 4.5 と
  draft-ietf-quic-reliable-stream-reset-11 Section 4 / 5 / 5.2 に置き換えた。
- `StreamReset` / `StreamStopSending` の variant 見出しを draft-17 に揃えた。
- 0182 の対象から `StreamReset` / `StreamStopSending` を外し、`Deps-Open: 0234` を
  付けて実施順を固定した。0234 の完了に合わせて `Deps-Closed: 0234` に更新した。
- コードと公開 API は変更していない。`cargo fmt --all -- --check`、
  `cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings`、
  `cargo test --workspace --exclude interop_h3 --exclude interop_wt` が通る。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
