//! テスト用の送信ストリームデータ取得ヘルパー

/// `take_stream_data` を FIN 交付または `None` まで繰り返し、全チャンクをまとめて返す
///
/// 送信バッファはチャンク単位でデータを返すため、1 回の `take_stream_data` で
/// 全データが取得できるとは限らない。FIN を交付した場合はそこで停止し、
/// FIN のないストリームは `None` が返るまで取得する。
pub fn take_all_stream_data<F>(mut take: F) -> (Vec<u8>, bool)
where
    F: FnMut() -> Option<(Vec<u8>, bool)>,
{
    let mut data = Vec::new();
    let mut fin = false;
    while let Some((chunk, chunk_fin)) = take() {
        data.extend_from_slice(&chunk);
        fin = chunk_fin;
        if fin {
            break;
        }
    }
    (data, fin)
}
