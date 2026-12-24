//! 統合テスト: クライアント・サーバー間の通信シミュレーション

use shiguredo_http3::{
    ClientConnection, Event, Header, QpackEncoder, ServerConnection, Settings, VarInt,
};

#[path = "helpers/stream_data.rs"]
mod stream_data;

use stream_data::take_all_stream_data;

fn vi(value: u64) -> VarInt {
    VarInt::new(value).expect("test must succeed")
}

/// クライアントからサーバーへのリクエスト・レスポンス交換をシミュレート
#[test]
fn test_client_server_exchange() -> Result<(), Box<dyn std::error::Error>> {
    // クライアントとサーバーを作成
    let mut client = ClientConnection::with_default_settings();
    let mut server = ServerConnection::with_default_settings();

    // 制御ストリーム ID を設定
    // クライアント: 単方向ストリーム ID 2 (0b10)
    // サーバー: 単方向ストリーム ID 3 (0b11)
    client.set_control_stream_id(2)?;
    server.set_control_stream_id(3)?;

    // === Phase 1: 制御ストリームの SETTINGS 交換 ===

    // クライアントの制御ストリームデータを取得
    let (client_ctrl_data, client_ctrl_fin) = take_all_stream_data(|| client.take_stream_data(2));
    assert!(!client_ctrl_fin, "制御ストリームに FIN はないこと");

    // サーバーの制御ストリームデータを取得
    let (server_ctrl_data, server_ctrl_fin) = take_all_stream_data(|| server.take_stream_data(3));
    assert!(!server_ctrl_fin, "制御ストリームに FIN はないこと");

    // 制御ストリームデータを相互に送信
    server.feed_stream(2, &client_ctrl_data, false)?;
    client.feed_stream(3, &server_ctrl_data, false)?;

    // SETTINGS イベントを確認
    let client_event = client.poll_event()?.expect("test must succeed");
    assert!(matches!(client_event, Event::SettingsReceived { .. }));

    let server_event = server.poll_event()?.expect("test must succeed");
    assert!(matches!(server_event, Event::SettingsReceived { .. }));

    // === Phase 2: リクエスト送信 ===

    // クライアントがリクエストを送信
    let request_headers = vec![
        Header::new(b":method", b"GET").expect("test must succeed"),
        Header::new(b":path", b"/index.html").expect("test must succeed"),
        Header::new(b":scheme", b"https").expect("test must succeed"),
        Header::new(b":authority", b"example.com").expect("test must succeed"),
        Header::new(b"user-agent", b"shiguredo-http3/1.0").expect("test must succeed"),
    ];

    let stream_id = client.send_request(&request_headers, true)?;
    assert_eq!(stream_id, 0); // 最初のクライアント双方向ストリーム

    // リクエストデータを FIN 交付まで取得
    let (request_data, request_fin) = take_all_stream_data(|| client.take_stream_data(stream_id));
    assert!(request_fin, "リクエスト送信で FIN が交付されること");

    // サーバーがリクエストを受信
    server.feed_stream(stream_id, &request_data, request_fin)?;

    // サーバー側でヘッダーイベントを確認
    let mut received_headers = Vec::new();
    loop {
        match server.poll_event()? {
            Some(Event::HeadersBegin { stream_id: sid }) => {
                assert_eq!(sid, stream_id);
            }
            Some(Event::Header {
                stream_id: sid,
                name,
                value,
                ..
            }) => {
                assert_eq!(sid, stream_id);
                received_headers.push((name, value));
            }
            Some(Event::HeadersEnd { stream_id: sid }) => {
                assert_eq!(sid, stream_id);
                break;
            }
            Some(Event::StreamEnd { .. }) => break,
            None => break,
            _ => {}
        }
    }

    // リクエストヘッダーを検証
    assert!(
        received_headers
            .iter()
            .any(|(n, v)| n == b":method" && v == b"GET")
    );
    assert!(
        received_headers
            .iter()
            .any(|(n, v)| n == b":path" && v == b"/index.html")
    );

    // === Phase 3: レスポンス送信 ===

    // サーバーがレスポンスを送信
    let response_headers = vec![
        Header::new(b":status", b"200").expect("test must succeed"),
        Header::new(b"content-type", b"text/html").expect("test must succeed"),
        Header::new(b"content-length", b"13").expect("test must succeed"),
    ];

    server.send_response(stream_id, &response_headers, false)?;
    server.send_body(stream_id, b"Hello, World!", true)?;

    // レスポンスデータを FIN 交付まで取得
    let (response_data, response_fin) = take_all_stream_data(|| server.take_stream_data(stream_id));
    assert!(response_fin, "レスポンス送信で FIN が交付されること");

    // クライアントがレスポンスを受信
    client.feed_stream(stream_id, &response_data, response_fin)?;

    // クライアント側でレスポンスイベントを確認
    let mut response_headers_received = Vec::new();
    let mut body_data = Vec::new();

    loop {
        match client.poll_event()? {
            Some(Event::HeadersBegin { .. }) => {}
            Some(Event::Header { name, value, .. }) => {
                response_headers_received.push((name, value));
            }
            Some(Event::HeadersEnd { .. }) => {}
            Some(Event::Data { data, .. }) => {
                body_data.extend(data);
            }
            Some(Event::StreamEnd { .. }) => break,
            None => break,
            _ => {}
        }
    }

    // レスポンスを検証
    assert!(
        response_headers_received
            .iter()
            .any(|(n, v)| n == b":status" && v == b"200")
    );
    assert_eq!(body_data, b"Hello, World!");

    Ok(())
}

/// GOAWAY フレームの送受信をテスト
#[test]
fn test_goaway_exchange() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = ClientConnection::with_default_settings();
    let mut server = ServerConnection::with_default_settings();

    client.set_control_stream_id(2)?;
    server.set_control_stream_id(3)?;

    // 制御ストリームを交換
    let (client_ctrl, _) = take_all_stream_data(|| client.take_stream_data(2));
    let (server_ctrl, _) = take_all_stream_data(|| server.take_stream_data(3));

    server.feed_stream(2, &client_ctrl, false)?;
    client.feed_stream(3, &server_ctrl, false)?;

    // SETTINGS を消費
    let _ = client.poll_event()?;
    let _ = server.poll_event()?;

    // サーバーが GOAWAY を送信
    server.send_goaway(vi(0))?;

    // GOAWAY データを取得して送信
    let (goaway_data, _) = take_all_stream_data(|| server.take_stream_data(3));

    client.feed_stream(3, &goaway_data, false)?;

    // クライアントが GOAWAY を受信
    let event = client.poll_event()?.expect("test must succeed");
    let Event::GoawayReceived { id } = event else {
        panic!("expected Event::GoawayReceived, got {event:?}");
    };
    assert_eq!(id, vi(0));

    Ok(())
}

/// GOAWAY の単調減少制約 (RFC 9114 Section 5.2: "MUST NOT increase the value")
#[test]
fn test_goaway_monotonic_decrease() -> Result<(), Box<dyn std::error::Error>> {
    let mut server = ServerConnection::with_default_settings();
    server.set_control_stream_id(3)?;

    // 初回 GOAWAY (stream id 8 = client-initiated bidi 3 番目)
    server.send_goaway(vi(8))?;

    // 同一 ID の再送は許可される
    server.send_goaway(vi(8))?;

    // より小さな ID への減少も許可される
    server.send_goaway(vi(4))?;

    // より大きな ID への増加は IdError で拒否される
    let result = server.send_goaway(vi(8));
    assert!(result.is_err(), "GOAWAY id increase must be rejected");

    Ok(())
}

/// 複数リクエストの並行処理をテスト
#[test]
fn test_multiple_requests() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = ClientConnection::with_default_settings();
    let mut server = ServerConnection::with_default_settings();

    client.set_control_stream_id(2)?;
    server.set_control_stream_id(3)?;

    // 制御ストリームを交換
    let (client_ctrl, _) = take_all_stream_data(|| client.take_stream_data(2));
    let (server_ctrl, _) = take_all_stream_data(|| server.take_stream_data(3));

    server.feed_stream(2, &client_ctrl, false)?;
    client.feed_stream(3, &server_ctrl, false)?;

    // SETTINGS を消費
    let _ = client.poll_event()?;
    let _ = server.poll_event()?;

    // 複数のリクエストを送信
    let headers1 = vec![
        Header::new(b":method", b"GET").expect("test must succeed"),
        Header::new(b":path", b"/page1").expect("test must succeed"),
        Header::new(b":scheme", b"https").expect("test must succeed"),
        Header::new(b":authority", b"example.com").expect("test must succeed"),
    ];

    let headers2 = vec![
        Header::new(b":method", b"GET").expect("test must succeed"),
        Header::new(b":path", b"/page2").expect("test must succeed"),
        Header::new(b":scheme", b"https").expect("test must succeed"),
        Header::new(b":authority", b"example.com").expect("test must succeed"),
    ];

    let stream_id1 = client.send_request(&headers1, true)?;
    let stream_id2 = client.send_request(&headers2, true)?;

    // ストリーム ID は 4 ずつ増加
    assert_eq!(stream_id1, 0);
    assert_eq!(stream_id2, 4);

    // リクエストデータを FIN 交付まで取得
    let (data1, fin1) = take_all_stream_data(|| client.take_stream_data(stream_id1));
    let (data2, fin2) = take_all_stream_data(|| client.take_stream_data(stream_id2));
    assert!(fin1, "リクエスト 1 で FIN が交付されること");
    assert!(fin2, "リクエスト 2 で FIN が交付されること");

    // サーバーに送信
    server.feed_stream(stream_id1, &data1, fin1)?;
    server.feed_stream(stream_id2, &data2, fin2)?;

    // 両方のリクエストが受信されたことを確認
    let mut stream_ids = Vec::new();
    for event in server.drain_events()? {
        if let Event::HeadersBegin { stream_id } = event {
            stream_ids.push(stream_id);
        }
    }

    assert!(stream_ids.contains(&stream_id1));
    assert!(stream_ids.contains(&stream_id2));

    Ok(())
}

/// カスタム設定での接続をテスト
#[test]
fn test_custom_settings() {
    let settings = Settings::new()
        .max_field_section_size(vi(8192))
        .qpack_max_table_capacity(vi(4096))
        .qpack_blocked_streams(vi(100));

    let mut client = ClientConnection::new(settings);
    client.set_control_stream_id(2).expect("test must succeed");

    // ローカル設定を確認
    let local = client.local_settings();
    assert_eq!(local.max_field_section_size, Some(vi(8192)));
    assert_eq!(local.qpack_max_table_capacity, Some(vi(4096)));
    assert_eq!(local.qpack_blocked_streams, Some(vi(100)));
}

/// N ビット (never-indexed) が Event::Header まで伝達され、中継プロキシが
/// 受信ヘッダーを再エンコードしても Indexed Field Line に変換しないこと
/// (RFC 9204 Section 4.5.4 / RFC 7541 Section 6.2.2)。
#[test]
fn test_never_indexed_header_is_propagated_and_not_indexed_on_reencode()
-> Result<(), Box<dyn std::error::Error>> {
    let mut client = ClientConnection::with_default_settings();
    let mut server = ServerConnection::with_default_settings();

    client.set_control_stream_id(2)?;
    server.set_control_stream_id(3)?;

    let (client_ctrl_data, _) = take_all_stream_data(|| client.take_stream_data(2));
    let (server_ctrl_data, _) = take_all_stream_data(|| server.take_stream_data(3));
    server.feed_stream(2, &client_ctrl_data, false)?;
    client.feed_stream(3, &server_ctrl_data, false)?;
    let _ = client.poll_event()?;
    let _ = server.poll_event()?;

    // authorization を N=1 にして送信する。中継プロキシはこのヘッダーを
    // 圧縮してはならない。
    let request_headers = vec![
        Header::new(b":method", b"GET").expect("test must succeed"),
        Header::new(b":path", b"/").expect("test must succeed"),
        Header::new(b":scheme", b"https").expect("test must succeed"),
        Header::new(b":authority", b"example.com").expect("test must succeed"),
        Header::new(b"authorization", b"Bearer secret")
            .expect("test must succeed")
            .with_never_indexed(true),
    ];
    let stream_id = client.send_request(&request_headers, true)?;
    let (request_data, request_fin) = take_all_stream_data(|| client.take_stream_data(stream_id));
    assert!(request_fin, "リクエスト送信で FIN が交付されること");
    server.feed_stream(stream_id, &request_data, request_fin)?;

    // サーバー側の Event::Header で N ビットが保持されていること。
    let mut never_indexed_headers = Vec::new();
    let mut other_headers = Vec::new();
    for event in server.drain_events()? {
        if let Event::Header {
            name,
            value,
            never_indexed,
            ..
        } = event
        {
            if never_indexed {
                never_indexed_headers.push((name, value));
            } else {
                other_headers.push((name, value));
            }
        }
    }
    assert_eq!(
        never_indexed_headers,
        vec![(b"authorization".to_vec(), b"Bearer secret".to_vec())],
        "N=1 のヘッダーだけが never_indexed=true で通知されること"
    );
    assert!(
        other_headers
            .iter()
            .any(|(name, value)| name == b":method" && value == b"GET"),
        "N=0 のヘッダーは never_indexed=false で通知されること"
    );

    // 中継プロキシを模して Event::Header の名前・値・N ビットから Header を
    // 再構築し、受信側と同じ静的エンコーダーで再エンコードする。
    let (name, value) = never_indexed_headers
        .pop()
        .expect("N=1 のヘッダーが 1 件あること");
    let relayed = Header::new(&name, &value)
        .expect("受信したヘッダーの再構築に成功すること")
        .with_never_indexed(true);
    let mut encoder = QpackEncoder::new().use_huffman(false);
    let mut buf = vec![0u8; 256];
    let len = encoder
        .encode(&mut buf, &[relayed], 0)
        .expect("再エンコードに成功すること");

    // Required Insert Count (1 バイト) と Delta Base (1 バイト) の後の
    // 最初のフィールド行は 0x7x (01 11 xxxx: Literal with Name Reference,
    // N=1, T=1) であり、Indexed Field Line (0x8x / 0xcx) ではないこと。
    assert!(len > 2, "フィールド行が出力されること: {len}");
    assert_eq!(
        buf[2] & 0x80,
        0,
        "N=1 が Indexed Field Line (最上位ビット 1) に変換されないこと: {:#04x}",
        buf[2]
    );
    assert_eq!(
        buf[2] & 0x60,
        0x60,
        "Literal with Name Reference で N=1 が立つこと: {:#04x}",
        buf[2]
    );

    Ok(())
}

/// QPACK の実装上限を公開 API から設定・取得できること
#[test]
fn test_qpack_limits_setters_on_connections() {
    let mut client = ClientConnection::with_default_settings();
    client.set_max_qpack_encoded_field_section_size(1024);
    assert_eq!(
        client.max_qpack_encoded_field_section_size(),
        1024,
        "クライアントの encoded field section 長の上限が設定されること"
    );
    client.set_max_qpack_string_length(512);
    assert_eq!(
        client.max_qpack_string_length(),
        512,
        "クライアントの文字列長の上限が設定されること"
    );

    let mut server = ServerConnection::with_default_settings();
    server.set_max_qpack_encoded_field_section_size(2048);
    assert_eq!(
        server.max_qpack_encoded_field_section_size(),
        2048,
        "サーバーの encoded field section 長の上限が設定されること"
    );
    server.set_max_qpack_string_length(256);
    assert_eq!(
        server.max_qpack_string_length(),
        256,
        "サーバーの文字列長の上限が設定されること"
    );
}
