# WebTransport 実装内の draft-15 参照コメントを最新 draft-16 に統一する

- Created: 2026-08-27
- Completed: {YYYY-MM-DD}
- Branch: feature/refactor-wt-align-draft-references-to-16
- Polished: {YYYY-MM-DD}
- Deps-Closed: 0234

## 目的

`src/` および `crates/tokio-s2n-quic/src/` 配下のソースコードコメントに残る
`draft-ietf-webtrans-http3-15` 参照を `draft-ietf-webtrans-http3-16` に統一する。
既存の draft-17 参照は変更せず、draft-15 参照だけを draft-16 に揃える。

## 現状

- リポジトリの一次資料は `refs/webtrans/draft-ietf-webtrans-http3-16.txt`
- 一方で `src/` 内の 20 以上のファイルに `draft-ietf-webtrans-http3-15` 参照が計 200 箇所以上残存している
  - 特に多い箇所: `src/webtransport/session/mod.rs` (31 箇所)、`src/connection/wt_stream.rs` (24 箇所)、`src/event.rs` (14 箇所)、`src/webtransport/connect/request.rs` (10 箇所)、`src/connection/wt_capsule.rs` (10 箇所)
- 本参照混在の直近の顕在化: `crates/tokio-s2n-quic/src/webtransport/session.rs` の `WtSession::close` の doc コメントは既に draft-16 に更新されたが、親クレート `src/webtransport/session/mod.rs` の `close_with_error`・`src/webtransport/capsule.rs` の `//!` doc は draft-15 のまま残っている
- draft-15 と draft-16 で節番号や本文が同じ節も多いが、Section 番号が変わっている節・新設された節もあるため、単純テキスト置換だけでは正確性を担保できない

## 設計方針

- `refs/webtrans/draft-ietf-webtrans-http3-16.txt` を主参照とし、各コメントの節番号と該当文言を実際に開いて確認する
- 参照節番号が draft-15 と draft-16 で **同一** の場合はテキストのみ `draft-15` → `draft-16` に置換
- 参照節番号が **変わっている** 場合は正しい節番号に置換
- draft-16 で **廃止された** 節・機能を参照している場合はコメント本文の書き直しが必要 (該当があれば個別に判断)
- コメント内の「将来変更される可能性がある」旨の注記は維持する (draft の仕様である以上、将来変更されうる)
- `refs/webtrans/draft-ietf-webtrans-http3-15.txt` の削除は本 issue の対象外 (別途 `update-refs` スキルの範囲)
- 対象範囲は `src/` と `crates/tokio-s2n-quic/src/` に限る。`refs/` 配下や `docs/` 配下のドキュメント引用は対象外
- 既存の draft-17 参照は変更しない。draft-15 参照だけを draft-16 に置換する
  (0234 / 0235 が更新した draft-17 の箇所も維持する)

## 完了条件

- `rg -n "draft-ietf-webtrans-http3-15" --glob "*.rs" src crates/tokio-s2n-quic/src` が 0 件を返す
- `git diff -U0 develop -- src crates/tokio-s2n-quic/src | rg "^[+-].*draft-ietf-webtrans-http3-17"`
  が 0 件である (既存の draft-17 参照を変更していない)
- 変更後も `cargo test --workspace --exclude interop_h3 --exclude interop_wt` /
  `cargo fmt --all -- --check` /
  `cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings` が通る
- 少なくとも `polish-refs` スキル (refs 引用の正確性検証) が変更箇所について致命的な誤りを検出しない

## 関連ファイル (draft-15 参照件数の多い順)

- `src/webtransport/session/mod.rs`
- `src/connection/wt_stream.rs`
- `src/event.rs`
- `src/webtransport/connect/request.rs`
- `src/connection/wt_capsule.rs`
- `src/webtransport/connect/mod.rs`
- `src/webtransport/session/flow_control.rs`
- `src/webtransport/stream.rs`
- `src/webtransport/connect/response.rs`
- `src/webtransport/capsule.rs`
- `src/webtransport/error.rs`
- `src/settings.rs`
- `src/webtransport/settings.rs`
- `src/webtransport/connect/draft.rs`
- `src/webtransport/mod.rs`
- `src/webtransport/connect/sf_parser.rs`
- `src/webtransport/datagram.rs`
- `src/webtransport/error.rs`
- `src/connection/client.rs`
- `src/connection/server.rs`

上記に加え、`crates/tokio-s2n-quic/src/` 配下の draft-15 参照も対象とする (`rg` で個別確認する)。

## 一次資料

- `refs/webtrans/draft-ietf-webtrans-http3-16.txt` (主参照)
- `refs/webtrans/draft-ietf-webtrans-http3-15.txt` (差分確認用。存在する場合)

## 対象外

- `WebTransportEvent::StreamReset` / `StreamStopSending` の doc は 0234 で draft-17 に
  更新するため、本 issue の対象外とする。0234 完了後に本 issue を実施する
