//! `take_stream_data` の性能計測

#[path = "common/allocator.rs"]
mod allocator;

use std::hint::black_box;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use shiguredo_http3::{ClientConnection, Header, Settings};

/// 計測に使用するボディ長 (4 KiB を超えるためヘッダーとペイロードが別チャンクになる)
const BODY_LEN: usize = 16 * 1024;
/// 確保回数と確保バイト数を計測するときの反復回数
const ALLOCATION_ITERATIONS: u64 = 1000;

/// リクエストヘッダーを構築する
fn request_headers() -> Vec<Header> {
    vec![
        Header::new(b":method", b"POST").expect("request header must be valid"),
        Header::new(b":path", b"/").expect("request header must be valid"),
        Header::new(b":scheme", b"https").expect("request header must be valid"),
        Header::new(b":authority", b"example.com").expect("request header must be valid"),
    ]
}

/// 送信データを持つクライアント接続を構築する
fn setup() -> (ClientConnection, u64) {
    let mut client = ClientConnection::new(Settings::default());
    client
        .set_control_stream_id(2)
        .expect("control stream id must be valid");
    let stream_id = client
        .send_request(&request_headers(), false)
        .expect("request must be sent");
    let body = vec![0xABu8; BODY_LEN];
    client
        .send_body(stream_id, &body, true)
        .expect("body must be sent");
    (client, stream_id)
}

/// FIN の交付まで全チャンクを取り出す
fn take_all(conn: &mut ClientConnection, stream_id: u64) {
    while let Some((data, fin)) = conn.take_stream_data(stream_id) {
        black_box(data);
        if fin {
            break;
        }
    }
}

/// `take_stream_data` の計測
fn stream_take(c: &mut Criterion) {
    let (allocations, bytes) =
        allocator::measure_with_setup(ALLOCATION_ITERATIONS, setup, |(mut client, stream_id)| {
            take_all(&mut client, stream_id)
        });
    println!("stream_take/take_stream_data allocations per op: {allocations}");
    println!("stream_take/take_stream_data bytes per op: {bytes}");

    let mut group = c.benchmark_group("stream_take");
    group.bench_function("take_stream_data", |b| {
        b.iter_batched(
            setup,
            |(mut client, stream_id)| take_all(&mut client, stream_id),
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

criterion_group!(benches, stream_take);
criterion_main!(benches);
