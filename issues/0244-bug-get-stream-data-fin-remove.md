# get_stream_data の FIN 交付後にストリームを除去する

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
- Branch: feature/fix-get-stream-data-fin-remove
- Polished: 2026-12-23

## 目的

`Connection::get_stream_data` を直接使う呼び出し側が FIN 交付後に `consume_stream_data` を呼ばない場合、`remove_stream_if_done` の除去条件を満たすストリームでも `streams` にエントリが残り、受信ボディなどを保持し続ける。`get_stream_data` の FIN 交付分岐で `remove_stream_if_done` を呼び、除去条件を満たすストリームを解放する。

## 現状

- `Connection::get_stream_data` の `fin_pending` 分岐は `mark_fin_sent` と WebTransport セッションの終了 (`wt_sessions` に存在する場合) だけを行い、`remove_stream_if_done` を呼んでいない。
- `Connection::take_stream_data` は `get_stream_data` の後に必ず `consume_stream_data(stream_id, len)` を呼び、`consume_stream_data` 内の `remove_stream_if_done` が除去を行う。`get_stream_data` + `consume_stream_data` の 2 段階 API でも、FIN 交付後に `consume_stream_data(stream_id, 0)` を呼べば除去される。
- `remove_stream_if_done` の除去条件は `StreamState::Reset`、`StreamState::Closed` かつ送信バッファ完全消費済み (FIN 交付済み)、または `closed_wt_sessions` の tombstone である。片側クローズ (`LocalClosed`) のストリームは受信継続のため残る。
- リポジトリ内の統合層 (`crates/tokio-s2n-quic` / `crates/tokio-ngtcp2`) と examples は `take_stream_data` を使い、`Connection::get_stream_data` を直接呼ばない。tokio-s2n-quic の `get_stream_data` という名前の内部ラッパーも `take_stream_data` を呼ぶ。
- FIN 交付後に `get_stream_data` が `None` を返す挙動は現行から成立している。修正の有無を判別できないため、除去の検証には `streams` の状態を直接確認する必要がある。

## 設計方針

- `Connection::get_stream_data` の `fin_pending` 分岐で、WebTransport セッション終了の `if` ブロックを抜けた後に、WT セッションの有無にかかわらず `remove_stream_if_done(stream_id)` を呼んでから `(空, true)` を返す。
- `remove_stream_if_done` の除去条件は変更しない。両方向クローズ + 送信完了 (FIN 交付済み)、Reset、tombstone のストリームだけを除去し、片側クローズ (`LocalClosed`) のストリームは残す。
- `take_stream_data` の FIN 交付経路でも除去が維持されること。0242 で `take_stream_data` が `get_stream_data` を経由しない実装に変わった場合も、`get_stream_data` と `take_stream_data` の両方で FIN 交付時に `remove_stream_if_done` が呼ばれること。
- 既存の `get_stream_data` の FIN 交付後に `None` を返す挙動は回帰として維持する。

## 完了条件

- `get_stream_data` で FIN を交付した直後 (追加の `consume_stream_data` を呼ぶ前) に、`remove_stream_if_done` の除去条件を満たすストリームが `streams` から除去される。
- `get_stream_data` の `fin_pending` 分岐で、WT セッションの有無にかかわらず `remove_stream_if_done` が呼ばれる。
- `remove_stream_if_done` の条件は変更されず、片側クローズ (`LocalClosed`) のストリームは FIN 交付後も残る。
- `take_stream_data` の FIN 交付経路でも除去されることが維持される。
- `src/connection/mod.rs` の `#[cfg(test)]` に、サーバーがリクエスト FIN を受信して `fin=true` のレスポンスを送信し、`get_stream_data` で FIN を交付した直後に `streams.contains_key(&stream_id)` が false であることを確認するテストを追加する。片側クローズのストリームが残るテストと、`take_stream_data` の除去を確認するテストも追加する。
- 既存テストの `get_stream_data` の FIN 交付後 `None` の確認は維持する。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功する。
