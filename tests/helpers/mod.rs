//! テスト用の共有ヘルパー

use bytes::Bytes;

/// `take_stream_data` を FIN 交付または `None` まで呼び出し、全チャンクを連結する
///
/// 送信バッファは複数チャンクに分かれるため、テストで全データを取得するときに使う。
pub fn take_all_stream_data(mut take: impl FnMut() -> Option<(Bytes, bool)>) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    let mut fin = false;
    while let Some((chunk, f)) = take() {
        data.extend_from_slice(&chunk);
        fin = f;
        if fin {
            break;
        }
    }
    (data, fin)
}
