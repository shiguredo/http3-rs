//! ボディ送信経路を criterion で計測するベンチマーク
//!
//! `send_body_and_take` は `send_body_bytes` に所有権付きの `Bytes` を渡す
//! 経路を測る。`send_body_and_take_slice` は従来のスライスを受け取る
//! `send_body` の経路を測る。セットアップ (接続作成、ヘッダー送信、ボディの
//! 準備) は計測区間に含めない。

use std::hint::black_box;

use bytes::Bytes;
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

/// リクエスト送信済みの接続を作る
fn setup_connection(headers: &[Header]) -> (ClientConnection, u64) {
    let mut conn = ClientConnection::new(Settings::default());
    conn.init_h3_streams(2, 6, 10)
        .expect("benchmark: init_h3_streams must succeed");
    let stream_id = conn
        .send_request(headers, false)
        .expect("benchmark: send_request must succeed");
    (conn, stream_id)
}

/// ストリームの送信データをすべて取り出して合計バイト数を返す
fn drain_stream_data(conn: &mut ClientConnection, stream_id: u64) -> u64 {
    let mut total = 0u64;
    while let Some((data, _fin)) = conn.take_stream_data(stream_id) {
        total += data.len() as u64;
    }
    total
}

/// ボディ送信経路を計測する
fn bench_stream_send(c: &mut Criterion) {
    let headers = request_headers();
    let mut group = c.benchmark_group("stream_send");

    group.bench_function("send_body_and_take", |b| {
        b.iter_batched(
            || {
                let (conn, stream_id) = setup_connection(&headers);
                (conn, stream_id, Bytes::from(vec![0xab; BODY_LEN]))
            },
            |(mut conn, stream_id, body)| {
                conn.send_body_bytes(stream_id, body, true)
                    .expect("benchmark: send_body_bytes must succeed");
                black_box(drain_stream_data(&mut conn, stream_id))
            },
            BatchSize::LargeInput,
        );
    });

    group.bench_function("send_body_and_take_slice", |b| {
        b.iter_batched(
            || {
                let (conn, stream_id) = setup_connection(&headers);
                (conn, stream_id, vec![0xab; BODY_LEN])
            },
            |(mut conn, stream_id, body)| {
                conn.send_body(stream_id, &body, true)
                    .expect("benchmark: send_body must succeed");
                black_box(drain_stream_data(&mut conn, stream_id))
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

criterion_group!(benches, bench_stream_send);
criterion_main!(benches);
