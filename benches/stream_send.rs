//! ボディ送信経路の性能計測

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

/// ヘッダー送信済みのクライアント接続と送信ボディを構築する
fn setup() -> (ClientConnection, u64, Vec<u8>) {
    let mut client = ClientConnection::new(Settings::default());
    client
        .set_control_stream_id(2)
        .expect("control stream id must be valid");
    let stream_id = client
        .send_request(&request_headers(), false)
        .expect("request must be sent");
    (client, stream_id, vec![0xCDu8; BODY_LEN])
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

/// `send_body` でボディを送信し、送信データをすべて取り出す
fn send_slice(conn: &mut ClientConnection, stream_id: u64, body: &[u8]) {
    conn.send_body(stream_id, body, true)
        .expect("body must be sent");
    take_all(conn, stream_id);
}

/// `send_body_vec` でボディを送信し、送信データをすべて取り出す
fn send_vec(conn: &mut ClientConnection, stream_id: u64, body: Vec<u8>) {
    conn.send_body_vec(stream_id, body, true)
        .expect("body must be sent");
    take_all(conn, stream_id);
}

/// `send_body` の計測
fn send_body(c: &mut Criterion) {
    let (allocations, bytes) = allocator::measure_with_setup(
        ALLOCATION_ITERATIONS,
        setup,
        |(mut client, stream_id, body)| send_slice(&mut client, stream_id, &body),
    );
    println!("stream_send/send_body allocations per op: {allocations}");
    println!("stream_send/send_body bytes per op: {bytes}");

    let (vec_allocations, vec_bytes) = allocator::measure_with_setup(
        ALLOCATION_ITERATIONS,
        setup,
        |(mut client, stream_id, body)| send_vec(&mut client, stream_id, body),
    );
    println!("stream_send/send_body_vec allocations per op: {vec_allocations}");
    println!("stream_send/send_body_vec bytes per op: {vec_bytes}");

    let mut group = c.benchmark_group("stream_send");
    group.bench_function("send_body", |b| {
        b.iter_batched(
            setup,
            |(mut client, stream_id, body)| send_slice(&mut client, stream_id, &body),
            BatchSize::SmallInput,
        );
    });
    group.bench_function("send_body_vec", |b| {
        b.iter_batched(
            setup,
            |(mut client, stream_id, body)| send_vec(&mut client, stream_id, body),
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

criterion_group!(benches, send_body);
criterion_main!(benches);
