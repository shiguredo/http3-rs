//! QPACK の性能を criterion で計測するベンチマーク
//!
//! 計測対象は現実的なリクエストヘッダーセットと、動的テーブルを使うヘッダー列。
//! 導入前後を比較するときは `--save-baseline` と `--baseline` を使う。
//!
//! 実行例:
//!
//! ```sh
//! cargo bench --bench qpack_bench
//! cargo bench --bench qpack_bench -- --save-baseline before
//! cargo bench --bench qpack_bench -- --baseline before
//! ```

use std::hint::black_box;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use shiguredo_http3::qpack::{
    Decoder, DynamicDecoder, DynamicEncoder, Encoder, EncoderStream, Header, find_static_entry,
    huffman, integer,
};

/// 現実的なリクエストヘッダーセット
fn request_headers() -> Vec<Header> {
    vec![
        Header::new(b":method", b"GET").expect("benchmark: valid header"),
        Header::new(b":scheme", b"https").expect("benchmark: valid header"),
        Header::new(b":authority", b"www.example.com").expect("benchmark: valid header"),
        Header::new(b":path", b"/api/v1/items?page=2").expect("benchmark: valid header"),
        Header::new(
            b"user-agent",
            b"Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
              Chrome/120.0.0.0 Safari/537.36",
        )
        .expect("benchmark: valid header"),
        Header::new(b"accept", b"application/json").expect("benchmark: valid header"),
        Header::new(b"accept-encoding", b"gzip, deflate, br").expect("benchmark: valid header"),
        Header::new(b"accept-language", b"ja,en;q=0.9").expect("benchmark: valid header"),
    ]
}

/// 動的テーブルへ挿入し、対応するエンコーダーストリーム命令を送信バッファへ積む
///
/// `DynamicEncoder::insert` はテーブルを更新するだけであり、戻り値の命令を
/// エンコーダーストリームへ送らないとデコーダーのテーブルと同期しない
/// (RFC 9204 Section 4.3)。この関数はその一連の操作をまとめる。
fn insert_dynamic_entry(
    encoder: &mut DynamicEncoder,
    stream: &mut EncoderStream,
    name: &[u8],
    value: &[u8],
) {
    let instruction = encoder
        .insert(name.to_vec(), value.to_vec())
        .expect("benchmark: dynamic table insert");
    stream
        .encode_instruction(&instruction)
        .expect("benchmark: encoder instruction encoding");
    // ベンチマークでは送信しないため、積んだ命令は都度破棄する
    let pending = stream.get_data().len();
    stream.consume_data(pending);
}

/// QPACK の各シナリオを計測する
fn bench_qpack(c: &mut Criterion) {
    let headers = request_headers();
    let mut group = c.benchmark_group("qpack");

    // 静的テーブルのみを使うエンコード
    let mut static_encoder = Encoder::new();
    let estimate = shiguredo_http3::qpack::estimate_encoded_size(&headers);
    let mut static_buf = vec![0u8; estimate];
    let static_len = static_encoder
        .encode(&mut static_buf, &headers, 0)
        .expect("benchmark: static encode must succeed");
    assert_eq!(
        static_encoder.last_required_insert_count(),
        0,
        "benchmark: static encode must not reference the dynamic table"
    );
    group.bench_function("static_encode", |b| {
        b.iter(|| {
            let headers = black_box(&headers);
            let len = static_encoder
                .encode(&mut static_buf, headers, 0)
                .expect("benchmark: static encode must succeed");
            len as u64
        });
    });

    // 静的テーブルのみを使うデコード
    let static_decoder = Decoder::new();
    group.bench_function("static_decode", |b| {
        b.iter(|| {
            let decoded = static_decoder
                .decode(&static_buf[..static_len])
                .expect("benchmark: static decode must succeed");
            decoded.len() as u64
        });
    });

    // ハフマン復号 (user-agent 相当の文字列)
    let ua = b"Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
               Chrome/120.0.0.0 Safari/537.36";
    let ua_encoded_len = huffman::encoded_len(ua);
    let mut ua_encoded = vec![0u8; ua_encoded_len];
    let written = huffman::encode(&mut ua_encoded, ua).expect("benchmark: huffman encode");
    assert_eq!(written, ua_encoded_len);
    assert_eq!(
        huffman::decode(&ua_encoded).expect("benchmark: huffman decode"),
        ua,
        "benchmark: huffman roundtrip must preserve the user-agent"
    );
    group.bench_function("huffman_decode_user_agent", |b| {
        b.iter(|| {
            let encoded = black_box(&ua_encoded);
            let decoded = huffman::decode(encoded).expect("benchmark: huffman decode");
            decoded.len() as u64
        });
    });

    // 静的テーブル検索 (リクエストヘッダー 8 件分)
    let search_pairs: Vec<(&[u8], &[u8])> = headers
        .iter()
        .map(|header| (header.name(), header.value()))
        .collect();
    group.bench_function("static_table_find", |b| {
        b.iter(|| {
            let pairs = black_box(&search_pairs);
            let mut hits = 0u64;
            for (name, value) in pairs {
                let (exact, name_only) = find_static_entry(name, value);
                hits += exact.is_some() as u64 + name_only.is_some() as u64;
            }
            hits
        });
    });

    // プレフィックス整数のデコード (2 バイト表現)
    let integer_data = [0x7f, 0x81, 0x02];
    let (exact_method, _) = find_static_entry(b":method", b"GET");
    assert_eq!(
        exact_method,
        Some(17),
        "benchmark: static table lookup must find :method GET at index 17"
    );
    group.bench_function("integer_decode", |b| {
        b.iter(|| {
            let data = black_box(&integer_data);
            let (value, consumed) =
                integer::decode_integer(data, 7).expect("benchmark: integer decode");
            value + consumed as u64
        });
    });

    // 動的テーブルを使うエンコード
    let mut dynamic_encoder = DynamicEncoder::new();
    dynamic_encoder.set_max_table_capacity(4096);
    dynamic_encoder
        .set_table_capacity(4096)
        .expect("benchmark: table capacity");
    dynamic_encoder.set_peer_max_blocked_streams(100);
    let mut encoder_stream = EncoderStream::new();
    encoder_stream.set_max_table_capacity(4096);
    insert_dynamic_entry(
        &mut dynamic_encoder,
        &mut encoder_stream,
        b":authority",
        b"www.example.com",
    );
    insert_dynamic_entry(
        &mut dynamic_encoder,
        &mut encoder_stream,
        b"user-agent",
        b"Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
          Chrome/120.0.0.0 Safari/537.36",
    );
    insert_dynamic_entry(
        &mut dynamic_encoder,
        &mut encoder_stream,
        b"accept",
        b"application/json",
    );
    insert_dynamic_entry(
        &mut dynamic_encoder,
        &mut encoder_stream,
        b"accept-encoding",
        b"gzip, deflate, br",
    );
    let mut dynamic_buf = vec![0u8; estimate];
    let dynamic_len = dynamic_encoder
        .encode(&mut dynamic_buf, &headers, 0)
        .expect("benchmark: dynamic encode must succeed");
    assert!(
        dynamic_encoder.last_required_insert_count() > 0,
        "benchmark: dynamic encode must reference the dynamic table"
    );
    group.bench_function("dynamic_encode", |b| {
        b.iter(|| {
            let headers = black_box(&headers);
            let len = dynamic_encoder
                .encode(&mut dynamic_buf, headers, 0)
                .expect("benchmark: dynamic encode must succeed");
            len as u64
        });
    });

    // 動的テーブルを使うデコード
    let mut dynamic_decoder = DynamicDecoder::new();
    dynamic_decoder.set_max_table_capacity(4096);
    dynamic_decoder
        .set_table_capacity(4096)
        .expect("benchmark: table capacity");
    dynamic_decoder.insert(b":authority".to_vec(), b"www.example.com".to_vec());
    dynamic_decoder.insert(
        b"user-agent".to_vec(),
        b"Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
          Chrome/120.0.0.0 Safari/537.36"
            .to_vec(),
    );
    dynamic_decoder.insert(b"accept".to_vec(), b"application/json".to_vec());
    dynamic_decoder.insert(b"accept-encoding".to_vec(), b"gzip, deflate, br".to_vec());
    let initial_decode = dynamic_decoder
        .decode(&dynamic_buf[..dynamic_len])
        .expect("benchmark: dynamic decode must succeed");
    match initial_decode {
        shiguredo_http3::qpack::DecodeOutput::Decoded(decoded) => {
            assert_eq!(
                decoded.len(),
                headers.len(),
                "benchmark: dynamic decode must return all headers"
            );
        }
        shiguredo_http3::qpack::DecodeOutput::Blocked => {
            panic!("benchmark: dynamic decode must not be blocked");
        }
    }
    group.bench_function("dynamic_decode", |b| {
        b.iter(|| {
            let encoded = black_box(&dynamic_buf[..dynamic_len]);
            let output = dynamic_decoder
                .decode(encoded)
                .expect("benchmark: dynamic decode must succeed");
            match output {
                shiguredo_http3::qpack::DecodeOutput::Decoded(decoded) => decoded.len() as u64,
                shiguredo_http3::qpack::DecodeOutput::Blocked => 0,
            }
        });
    });

    // 動的テーブルへの挿入 (Bytes 化すると遅くなりうる経路)
    group.bench_function("dynamic_insert", |b| {
        b.iter_batched(
            || {
                let mut encoder = DynamicEncoder::new();
                encoder.set_max_table_capacity(1 << 20);
                encoder
                    .set_table_capacity(1 << 20)
                    .expect("benchmark: table capacity");
                (
                    encoder,
                    b"x-benchmark-dynamic-header".to_vec(),
                    b"benchmark-dynamic-value-0123456789abcdef".to_vec(),
                )
            },
            |(mut encoder, name, value)| {
                let instruction = encoder
                    .insert(name, value)
                    .expect("benchmark: dynamic table insert");
                black_box(instruction);
                1u64
            },
            BatchSize::SmallInput,
        );
    });

    group.finish();
}

criterion_group!(benches, bench_qpack);
criterion_main!(benches);
