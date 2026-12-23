//! `take_stream_data` の送信データ取り出し経路を criterion で計測する
//!
//! セットアップでリクエストとボディを送信バッファへ積み、計測区間では
//! `take_stream_data` のループだけを実行する。導入前後で同じベンチマーク ID を
//! 使う。

use std::hint::black_box;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use shiguredo_http3::{ClientConnection, Header, Settings};

/// 送信するボディ長
const BODY_LEN: usize = 64 * 1024;

/// リクエストに含める追加ヘッダー数
const HEADER_COUNT: usize = 16;

/// ベンチマーク用のリクエストヘッダーを作る
fn request_headers() -> Vec<Header> {
    let mut headers = vec![
        Header::new(b":method", b"POST").expect("benchmark: valid method"),
        Header::new(b":scheme", b"https").expect("benchmark: valid scheme"),
        Header::new(b":authority", b"bench.example").expect("benchmark: valid authority"),
        Header::new(b":path", b"/bench").expect("benchmark: valid path"),
    ];
    for i in 0..HEADER_COUNT {
        let name = format!("x-bench-header-{i:02}");
        let value = format!("benchmark-value-{i:02}-0123456789abcdef");
        headers.push(Header::new(name, value).expect("benchmark: valid custom header"));
    }
    headers
}

/// 送信データを積んだ接続を作る
fn setup_connection(headers: &[Header], body: &[u8]) -> (ClientConnection, u64) {
    let mut conn = ClientConnection::new(Settings::default());
    conn.init_h3_streams(2, 6, 10)
        .expect("benchmark: init_h3_streams must succeed");
    let stream_id = conn
        .send_request(headers, false)
        .expect("benchmark: send_request must succeed");
    conn.send_body(stream_id, body, true)
        .expect("benchmark: send_body must succeed");
    (conn, stream_id)
}

/// `take_stream_data` で送信データをすべて取り出す
fn drain_stream_data(conn: &mut ClientConnection, stream_id: u64) -> u64 {
    let mut total = 0u64;
    while let Some((data, _fin)) = conn.take_stream_data(stream_id) {
        total += data.len() as u64;
    }
    total
}

/// `take_stream_data` の取り出し経路を計測する
fn bench_stream_take(c: &mut Criterion) {
    let headers = request_headers();
    let body = vec![0xab_u8; BODY_LEN];
    let mut group = c.benchmark_group("stream_take");

    group.bench_function("take_stream_data", |b| {
        b.iter_batched(
            || setup_connection(&headers, &body),
            |(mut conn, stream_id)| black_box(drain_stream_data(&mut conn, stream_id)),
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

criterion_group!(benches, bench_stream_take);
criterion_main!(benches);
