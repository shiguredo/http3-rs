# get_stream_data の FIN 交付後にストリームを除去する

- Created: 2026-12-23
- Completed: 2026-12-24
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

## 解決方法

- `get_stream_data` と `take_stream_data` の FIN 交付分岐で共通の `finish_fin_delivery` を呼ぶようにした。WebTransport CONNECT ストリームのローカル側 FIN 交付時は `terminate_wt_session` でセッションを終了し、その後 `remove_stream_if_done` を呼んで、FIN 交付時点で除去条件を満たすストリームを `streams` から除去する。`get_stream_data` を直接使う呼び出し側が FIN 交付後に追加の `consume_stream_data` を呼ばなくてもストリームが解放される。
- `remove_stream_if_done` の tombstone 条件に、送信バッファの未送信チャンクと未交付 FIN が残っていないこと (`has_pending_send` が false) を加えた。tombstone 済みの WebTransport CONNECT ストリームで応答 HEADERS / DATA / FIN が残っている間に `consume_stream_data` や `feed_stream` がストリームを除去し、応答の残りチャンクと FIN が失われる経路を防ぐためである。`StreamState::Closed` かつ送信完了、`Reset` の条件と、片側クローズのストリームを残す挙動は変更していない。FIN を交付すると `has_pending_send` が false になるため、FIN 交付時には従来どおり除去される。
- 既存の `get_stream_data` の FIN 交付後に `None` を返す挙動は維持した (FIN 交付済みなら FIN は再交付されない)。
- `src/connection/mod.rs` の `#[cfg(test)]` に次のテストを追加した。
  - サーバーがリクエスト FIN を受信して FIN 付きレスポンスを送信し、`get_stream_data` で FIN を交付した直後 (`consume_stream_data` を追加で呼ぶ前) に `streams` から除去されること
  - 片側クローズ (`LocalClosed`) のストリームは `get_stream_data` の FIN 交付後も残り、FIN 交付後に `get_stream_data` が `None` を返すこと
  - `take_stream_data` の FIN 交付経路でも除去されること
  - 確立済み WebTransport セッションで `get_stream_data` によりローカル FIN を交付すると、セッション終了、tombstone 記録、ストリーム除去、`SessionClosed` イベントが起きること
  - tombstone 済みの WebTransport CONNECT ストリームで、応答が複数チャンクに分かれる場合も `get_stream_data` + `consume_stream_data` で FIN まで全チャンクを取得できること
- `review-diff-code` を 3 周実行した。1 周目で、追加テストが FIN 交付後に `consume_stream_data(stream_id, 0)` を呼んでおり修正前でも通る点と、WebTransport の `get_stream_data` FIN 経路のテストが無い点を指摘され、修正した。2 周目までに `finish_fin_delivery` への共通化、tombstone 済みストリームの未送信応答保持、テストの検証タイミングとヘルパの整理を行った。最終周の致命的・重大の指摘は 0 件だった。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
- 検証コマンド: `cargo fmt --all -- --check`、`cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功。
