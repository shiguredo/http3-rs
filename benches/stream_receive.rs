//! リクエスト受信経路を criterion で計測するベンチマーク
//!
//! `receive_request` は `Bytes` を所有権ごと受け取る `feed_stream_bytes` の
//! 経路を測る。`receive_request_slice` は従来のスライスを受け取る
//! `feed_stream` の経路を測る。セットアップ (サーバー作成、制御/QPACK
//! ストリームの投入、リクエストデータの準備) は計測区間に含めない。

use std::hint::black_box;

use bytes::Bytes;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use shiguredo_http3::{ClientConnection, Event, Header, ServerConnection, Settings};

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

/// サーバーへ投入する制御/QPACK データとリクエストデータ
struct RequestFixture {
    /// リクエストストリームのバイト列
    request_data: Vec<u8>,
    /// 制御ストリームのデータ
    control_data: Vec<u8>,
    /// QPACK エンコーダーストリームのデータ
    encoder_data: Vec<u8>,
    /// QPACK デコーダーストリームのデータ
    decoder_data: Vec<u8>,
}

/// クライアントでリクエストを生成し、サーバーへ投入するデータを作る
fn build_request(headers: &[Header], body: &[u8]) -> RequestFixture {
    let mut client = ClientConnection::new(Settings::default());
    let init = client
        .init_h3_streams(2, 6, 10)
        .expect("benchmark: init_h3_streams must succeed");
    let stream_id = client
        .send_request(headers, false)
        .expect("benchmark: send_request must succeed");
    client
        .send_body(stream_id, body, true)
        .expect("benchmark: send_body must succeed");
    let mut request_data = Vec::new();
    while let Some((data, _fin)) = client.take_stream_data(stream_id) {
        request_data.extend_from_slice(&data);
    }
    RequestFixture {
        request_data,
        control_data: init.control_data.to_vec(),
        encoder_data: init.encoder_data.to_vec(),
        decoder_data: init.decoder_data.to_vec(),
    }
}

/// 制御/QPACK ストリームを投入したサーバーを作る
fn setup_server(fixture: &RequestFixture) -> ServerConnection {
    let mut server = ServerConnection::new(Settings::default());
    server
        .init_h3_streams(3, 7, 11)
        .expect("benchmark: init_h3_streams must succeed");
    server
        .feed_stream(2, &fixture.control_data, false)
        .expect("benchmark: client SETTINGS must be accepted");
    server
        .feed_stream(6, &fixture.encoder_data, false)
        .expect("benchmark: client encoder stream type must be accepted");
    server
        .feed_stream(10, &fixture.decoder_data, false)
        .expect("benchmark: client decoder stream type must be accepted");
    server
}

/// 受信イベントを取り出して合計バイト数を返す
fn drain_events(server: &mut ServerConnection) -> u64 {
    let events = server
        .drain_events()
        .expect("benchmark: drain_events must succeed");
    let mut total = 0u64;
    for event in events {
        match event {
            Event::Header { name, value, .. } => {
                total += name.len() as u64 + value.len() as u64;
            }
            Event::Data { data, .. } => {
                total += data.len() as u64;
            }
            _ => {}
        }
    }
    total
}

/// リクエスト受信経路を計測する
fn bench_stream_receive(c: &mut Criterion) {
    let headers = request_headers();
    let body = vec![0xab_u8; BODY_LEN];
    let fixture = build_request(&headers, &body);
    let mut group = c.benchmark_group("stream_receive");

    group.bench_function("receive_request", |b| {
        b.iter_batched(
            || {
                let server = setup_server(&fixture);
                (server, Bytes::from(fixture.request_data.clone()))
            },
            |(mut server, request_data)| {
                server
                    .feed_stream_bytes(0, request_data, true)
                    .expect("benchmark: feed_stream_bytes must succeed");
                black_box(drain_events(&mut server))
            },
            BatchSize::LargeInput,
        );
    });

    group.bench_function("receive_request_slice", |b| {
        b.iter_batched(
            || {
                let server = setup_server(&fixture);
                (server, fixture.request_data.clone())
            },
            |(mut server, request_data)| {
                server
                    .feed_stream(0, &request_data, true)
                    .expect("benchmark: feed_stream must succeed");
                black_box(drain_events(&mut server))
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

criterion_group!(benches, bench_stream_receive);
criterion_main!(benches);
