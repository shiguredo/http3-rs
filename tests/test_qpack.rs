use shiguredo_http3::QpackError;
use shiguredo_http3::qpack::huffman;
use shiguredo_http3::qpack::{
    DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE, DEFAULT_MAX_QPACK_STRING_LENGTH, DecodeOutput, Decoder,
    DynamicDecoder, DynamicEncoder, DynamicTable, Encoder, EncoderInstruction, EncoderStream,
    EncoderStreamReceiver, Header,
};

#[test]
fn decode_eos_only_returns_error() {
    // EOS のみ: 30 ビット EOS (全て 1) + 2 ビットパディング (11)
    let data = [0xff, 0xff, 0xff, 0xff];
    assert!(huffman::decode(&data).is_err());
}

#[test]
fn decode_valid_symbol_then_eos_returns_error() {
    // 'a' (5 ビット) + EOS (30 ビット) + パディング (5 ビット, 全て 1)
    let data = [0x1f, 0xff, 0xff, 0xff, 0xff];
    assert!(huffman::decode(&data).is_err());
}

// -------------------------------------------------------------------------
// 32 bit 環境の切り詰め回帰テスト
//
// 監査で wasm32 (32 bit ポインタ幅) の panic を再現した入力を x86_64 でも
// 実行し、プラットフォームによらず panic せず拒否されることを確認する。
// -------------------------------------------------------------------------

#[test]
fn decoder_rejects_string_length_that_wraps_on_32bit() {
    // Required Insert Count = 0, Delta Base = 0,
    // Literal Field Line with Name Reference (N=0, T=1, index 0 = :authority)、
    // 値文字列長 0xffff_ffff (7 bit プレフィックス)。
    //
    // 32 bit では prefix_len (6) + 0xffff_ffff が wrap してスライス panic に
    // なっていた。64 bit では BufferTooShort、32 bit では DecodeFailed で拒否する。
    let data = [0x00, 0x00, 0x50, 0x7f, 0x80, 0xff, 0xff, 0xff, 0x0f];
    let result = Decoder::new().decode(&data);
    assert!(
        matches!(
            result,
            Err(QpackError::BufferTooShort | QpackError::DecodeFailed | QpackError::StringTooLong)
        ),
        "32 bit で長さが wrap する入力は panic せず拒否されること: {result:?}"
    );
}

#[test]
fn decoder_rejects_literal_name_length_that_wraps_on_32bit() {
    // Required Insert Count = 0, Delta Base = 0,
    // Literal Field Line with Literal Name で名前長 2^32 + 1 を宣言する。
    //
    // 32 bit では名前長が 1 に切り詰められ、名前 "A" のヘッダーとして受理されて
    // いた。64 bit では BufferTooShort、32 bit では DecodeFailed で拒否する。
    let data = [
        0x00, 0x00, 0x27, 0xfa, 0xff, 0xff, 0xff, 0x0f, 0x41, 0x01, 0x76,
    ];
    let result = Decoder::new().decode(&data);
    assert!(
        matches!(
            result,
            Err(QpackError::BufferTooShort | QpackError::DecodeFailed | QpackError::StringTooLong)
        ),
        "32 bit で名前長が切り詰められる入力は panic せず拒否されること: {result:?}"
    );
}

#[test]
fn decoder_rejects_static_index_above_u32() {
    // Required Insert Count = 0, Delta Base = 0,
    // Indexed Field Line (T=1, 静的インデックス 2^32 + 17)。
    //
    // 32 bit ではインデックスが 17 に切り詰められ :method: GET として受理されて
    // いた。プラットフォームによらず InvalidIndex で拒否すること。
    let data = [0x00, 0x00, 0xff, 0xd2, 0xff, 0xff, 0xff, 0x0f];
    let result = Decoder::new().decode(&data);
    assert_eq!(
        result,
        Err(QpackError::InvalidIndex(4294967313)),
        "2^32 + 17 の静的インデックスは切り詰めずに拒否されること"
    );
}

#[test]
fn decoder_rejects_static_name_reference_index_above_u32() {
    // Required Insert Count = 0, Delta Base = 0,
    // Literal Field Line with Name Reference (T=1, 静的インデックス 2^32 + 17)、
    // 値は空文字列。
    let data = [0x00, 0x00, 0x5f, 0x82, 0x80, 0x80, 0x80, 0x10, 0x00];
    let result = Decoder::new().decode(&data);
    assert_eq!(
        result,
        Err(QpackError::InvalidIndex(4294967313)),
        "2^32 + 17 の静的名前参照インデックスは切り詰めずに拒否されること"
    );
}

#[test]
fn dynamic_decoder_rejects_static_index_above_u32() {
    // 動的デコーダーも静的テーブルのインデックス変換を共有するため、
    // 同じ入力で InvalidIndex になること。
    let data = [0x00, 0x00, 0xff, 0xd2, 0xff, 0xff, 0xff, 0x0f];
    let result = DynamicDecoder::new().decode(&data);
    assert!(
        matches!(result, Err(QpackError::InvalidIndex(4294967313))),
        "動的デコーダーでも 2^32 + 17 の静的インデックスを拒否すること: {result:?}"
    );
}

// -------------------------------------------------------------------------
// 公開デコーダーの検証範囲と秘匿
// -------------------------------------------------------------------------

#[test]
fn decoder_returns_uppercase_authorization_but_debug_redacts_value() {
    // QPACK デコーダーは HTTP/3 の文脈検証を行わないため、大文字の
    // Authorization も Header として返る。ただし Debug は値を伏せること
    // (検証を迂回した Header がログに流れても認証情報を漏らさない)。
    //
    // Literal Field Line with Literal Name (N=0, H=0)、名前長 13、
    // 値 "Bearer super-secret"。
    let mut data = vec![0x00, 0x00, 0x27, 0x06];
    data.extend_from_slice(b"Authorization");
    data.push(0x13);
    data.extend_from_slice(b"Bearer super-secret");

    let headers = Decoder::new()
        .decode(&data)
        .expect("テスト用フィールドセクションのデコードに成功すること");
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].name(), b"Authorization");

    let debug = format!("{headers:?}");
    assert!(
        debug.contains("<redacted>"),
        "大文字 Authorization の値は redacted 表示されるべき: {debug}"
    );
    assert!(
        !debug.contains("super-secret"),
        "大文字 Authorization の生値が Debug に現れてはならない: {debug}"
    );
}

#[test]
fn decoder_rejects_field_value_with_control_characters() {
    // デコード経路でもフィールド値の NUL / CR / LF は拒否すること
    // (ログ注入・ヘッダー注入対策)。名前は x-test (6 バイト)。
    for (value, byte) in [
        (b"a\r\nX-Injected: 1".as_slice(), 0x0d),
        (b"a\nX-Injected: 1".as_slice(), 0x0a),
        (b"a\0b".as_slice(), 0x00),
    ] {
        let mut data = vec![0x00, 0x00, 0x26];
        data.extend_from_slice(b"x-test");
        data.push(value.len() as u8);
        data.extend_from_slice(value);

        let result = Decoder::new().decode(&data);
        assert_eq!(
            result,
            Err(QpackError::DecodeFailed),
            "制御文字 0x{byte:02x} を含むフィールド値は DecodeFailed で拒否されること"
        );
    }
}

// -------------------------------------------------------------------------
// N ビット (never-indexed) の保持
// -------------------------------------------------------------------------

#[test]
fn decoder_preserves_never_indexed_literal_field_line() {
    // Required Insert Count = 0, Delta Base = 0,
    // Literal Field Line with Literal Name (N=1, H=0, 名前長 1)、
    // 名前 "x"、値長 1、値 "v"。
    let data = [0x00, 0x00, 0x31, b'x', 0x01, b'v'];
    let headers = Decoder::new()
        .decode(&data)
        .expect("N=1 のリテラルフィールド行のデコードに成功すること");
    assert_eq!(headers.len(), 1);
    assert!(
        headers[0].never_indexed(),
        "N=1 のリテラルフィールド行は never_indexed を保持すること"
    );
    assert_eq!(headers[0].name(), b"x");
    assert_eq!(headers[0].value(), b"v");
}

#[test]
fn decoder_preserves_never_indexed_literal_with_name_reference() {
    // Required Insert Count = 0, Delta Base = 0,
    // Literal Field Line with Name Reference (N=1, T=1, 静的インデックス 0)、
    // 値長 1、値 "v"。
    let data = [0x00, 0x00, 0x70, 0x01, b'v'];
    let headers = Decoder::new()
        .decode(&data)
        .expect("N=1 の名前参照リテラルフィールド行のデコードに成功すること");
    assert_eq!(headers.len(), 1);
    assert!(headers[0].never_indexed());
    assert_eq!(headers[0].name(), b":authority");
    assert_eq!(headers[0].value(), b"v");
}

// -------------------------------------------------------------------------
// 復号前のサイズ上限 (QPACK 受信バッファ DoS 対策の残り)
// -------------------------------------------------------------------------

#[test]
fn decoder_accepts_encoded_field_section_at_limit_and_rejects_above_it() {
    // エンコード済みフィールドセクション長の上限ちょうどは受理し、
    // 1 バイトでも超えると復号前に EncodedFieldSectionTooLarge で拒否すること。
    let mut encoder = Encoder::new().use_huffman(false);
    let headers =
        vec![Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること")];
    let mut buf = vec![0u8; 128];
    let encoded_len = encoder
        .encode(&mut buf, &headers, 0)
        .expect("テスト用フィールドセクションのエンコードに成功すること");

    let mut decoder = Decoder::new();
    assert_eq!(
        decoder.max_encoded_field_section_size(),
        DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE,
        "既定のエンコード済みフィールドセクション長の上限が定数と一致すること"
    );

    decoder.set_max_encoded_field_section_size(encoded_len);
    assert_eq!(decoder.max_encoded_field_section_size(), encoded_len);
    assert!(
        decoder.decode(&buf[..encoded_len]).is_ok(),
        "上限ちょうどのフィールドセクションは受理されること"
    );

    decoder.set_max_encoded_field_section_size(encoded_len - 1);
    assert_eq!(
        decoder.decode(&buf[..encoded_len]),
        Err(QpackError::EncodedFieldSectionTooLarge),
        "上限を 1 バイト超えるフィールドセクションは復号前に拒否されること"
    );
}

#[test]
fn decoder_rejects_declared_string_length_above_limit() {
    // 非 Huffman のリテラル名と値を持つフィールドセクションで、宣言された
    // 文字列長が上限を超える場合は StringTooLong で拒否すること。
    let name = b"x-test";
    let value = [b'a'; 10];
    let mut encoder = Encoder::new().use_huffman(false);
    let headers = vec![Header::new(name, value).expect("テスト用ヘッダーの構築に成功すること")];
    let mut buf = vec![0u8; 128];
    let encoded_len = encoder
        .encode(&mut buf, &headers, 0)
        .expect("テスト用フィールドセクションのエンコードに成功すること");

    let mut decoder = Decoder::new();
    assert_eq!(
        decoder.max_string_length(),
        DEFAULT_MAX_QPACK_STRING_LENGTH,
        "既定の文字列長の上限が定数と一致すること"
    );

    // 名前 6 バイトと値 10 バイトはどちらも上限 10 以内なので受理される。
    decoder.set_max_string_length(value.len());
    assert_eq!(decoder.max_string_length(), value.len());
    assert!(
        decoder.decode(&buf[..encoded_len]).is_ok(),
        "上限ちょうどの文字列長は受理されること"
    );

    // 値の宣言長 10 バイトが上限 9 を超えるため拒否される。
    decoder.set_max_string_length(value.len() - 1);
    assert_eq!(
        decoder.decode(&buf[..encoded_len]),
        Err(QpackError::StringTooLong),
        "宣言された文字列長が上限を超える場合は拒否されること"
    );
}

#[test]
fn decoder_rejects_huffman_output_above_limit_before_decode() {
    // Literal Field Line with Name Reference (静的 :authority) と、
    // 5 バイトの Huffman 文字列。復号後長の上界は (8 * 5) / 5 + 1 = 9 バイト
    // なので、上限 8 では復号を始める前に StringTooLong で拒否すること。
    //
    // 本体は不正な Huffman (0xff の連続) であり、復号まで進めば
    // InvalidHuffman になる。StringTooLong との順序も確認できる。
    let data = [0x00, 0x00, 0x50, 0x85, 0xff, 0xff, 0xff, 0xff, 0xff];

    let mut decoder = Decoder::new();
    decoder.set_max_string_length(8);
    assert_eq!(
        decoder.decode(&data),
        Err(QpackError::StringTooLong),
        "Huffman 復号後の上界が上限を超える場合は復号前に拒否されること"
    );

    // 上界ちょうどの上限 9 なら長さ検査を通過し、復号段階のエラーになる。
    decoder.set_max_string_length(9);
    assert_eq!(
        decoder.decode(&data),
        Err(QpackError::InvalidHuffman),
        "上界ちょうどの上限では長さ検査を通過して復号エラーになること"
    );
}

#[test]
fn decoder_rejects_literal_name_length_above_limit() {
    // Literal Field Line with Literal Name (N=0, H=0, 名前長 7) で、
    // 上限 4 を超える名前長を宣言すると、名前本体を読む前に拒否すること。
    let mut data = vec![0x00, 0x00, 0x27];
    data.extend_from_slice(b"xxxxxxx");
    data.push(0x00);

    let mut decoder = Decoder::new();
    decoder.set_max_string_length(4);
    assert_eq!(
        decoder.decode(&data),
        Err(QpackError::StringTooLong),
        "リテラル名の宣言長が上限を超える場合は拒否されること"
    );
}

#[test]
fn dynamic_decoder_enforces_encoded_field_section_and_string_limits() {
    // DynamicDecoder でも同じ実装上限が適用され、getter / setter が機能すること。
    // Required Insert Count = 0, Delta Base = 0, Indexed Field Line
    // (静的 :method GET) は 3 バイト。
    let indexed = [0x00, 0x00, 0xd1];
    let mut decoder = DynamicDecoder::new();
    assert_eq!(
        decoder.max_encoded_field_section_size(),
        DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE
    );
    assert_eq!(decoder.max_string_length(), DEFAULT_MAX_QPACK_STRING_LENGTH);

    decoder.set_max_encoded_field_section_size(indexed.len());
    assert_eq!(
        decoder.max_encoded_field_section_size(),
        indexed.len(),
        "動的デコーダーのエンコード済みフィールドセクション長の上限が設定されること"
    );
    assert!(
        matches!(decoder.decode(&indexed), Ok(DecodeOutput::Decoded(_))),
        "上限ちょうどのフィールドセクションは受理されること"
    );

    decoder.set_max_encoded_field_section_size(indexed.len() - 1);
    assert!(
        matches!(
            decoder.decode(&indexed),
            Err(QpackError::EncodedFieldSectionTooLarge)
        ),
        "動的デコーダーでも上限超過は復号前に拒否されること"
    );

    // Literal Field Line with Name Reference (静的 :authority) と値 5 バイト。
    let literal = [0x00, 0x00, 0x50, 0x05, b'v', b'a', b'l', b'u', b'e'];
    decoder.set_max_encoded_field_section_size(literal.len());
    decoder.set_max_string_length(5);
    assert_eq!(
        decoder.max_string_length(),
        5,
        "動的デコーダーの文字列長の上限が設定されること"
    );
    assert!(
        matches!(decoder.decode(&literal), Ok(DecodeOutput::Decoded(_))),
        "上限ちょうどの文字列長は受理されること"
    );

    decoder.set_max_string_length(4);
    assert!(
        matches!(decoder.decode(&literal), Err(QpackError::StringTooLong)),
        "動的デコーダーでも宣言長が上限を超える文字列は拒否されること"
    );
}

// -------------------------------------------------------------------------
// Debug 出力の秘匿 (QPACK 動的テーブルと命令)
// -------------------------------------------------------------------------

/// ヘッダー値が `Debug` に文字列としても数値配列としても現れないことを確認する
fn assert_debug_redacts_value(debug: &str, value: &[u8]) {
    let value_text = String::from_utf8_lossy(value);
    assert!(
        !debug.contains(value_text.as_ref()),
        "ヘッダー値が文字列として Debug に現れてはならない: {debug}"
    );
    let value_array = format!("{value:?}");
    assert!(
        !debug.contains(&value_array),
        "ヘッダー値が数値配列として Debug に現れてはならない: {debug}"
    );
}

#[test]
fn qpack_dynamic_state_debug_redacts_header_values() {
    // 動的テーブル / エンコーダー / デコーダーの Debug に、機密ヘッダーの値が
    // 復元可能な形で現れないこと。名前はデバッグの実用性のため残す。
    let secret = b"Bearer super-secret";
    let mut table = DynamicTable::with_capacity(4096);
    table
        .insert(b"authorization".to_vec(), secret.to_vec())
        .expect("テスト用エントリの挿入に成功すること");
    let debug = format!("{table:?}");
    assert!(
        debug.contains("authorization"),
        "デバッグ用にヘッダー名は残ること: {debug}"
    );
    assert!(
        debug.contains("value_len"),
        "値の長さは表示されること: {debug}"
    );
    assert_debug_redacts_value(&debug, secret);

    let mut encoder = DynamicEncoder::new();
    encoder.set_max_table_capacity(4096);
    encoder
        .set_table_capacity(1024)
        .expect("テスト用容量の設定に成功すること");
    encoder
        .insert(b"cookie".to_vec(), b"session=secret-token".to_vec())
        .expect("テスト用エントリの挿入に成功すること");
    let debug = format!("{encoder:?}");
    assert!(
        debug.contains("cookie"),
        "デバッグ用にヘッダー名は残ること: {debug}"
    );
    assert_debug_redacts_value(&debug, b"session=secret-token");

    let mut decoder = DynamicDecoder::new();
    decoder.set_max_table_capacity(4096);
    decoder
        .set_table_capacity(1024)
        .expect("テスト用容量の設定に成功すること");
    decoder.insert(b"set-cookie".to_vec(), b"id=secret-token".to_vec());
    let debug = format!("{decoder:?}");
    assert!(
        debug.contains("set-cookie"),
        "デバッグ用にヘッダー名は残ること: {debug}"
    );
    assert_debug_redacts_value(&debug, b"id=secret-token");
}

#[test]
fn encoder_instruction_debug_redacts_header_values() {
    // 命令が運ぶヘッダー値は文字列としても数値配列としても表示しないこと。
    let secret = b"Bearer super-secret";

    let instruction = EncoderInstruction::InsertWithNameReference {
        is_static: true,
        name_index: 84,
        value: secret.to_vec(),
    };
    let debug = format!("{instruction:?}");
    assert!(
        debug.contains("value_len"),
        "値の長さは表示されること: {debug}"
    );
    assert_debug_redacts_value(&debug, secret);

    let instruction = EncoderInstruction::InsertWithLiteralName {
        name: b"authorization".to_vec(),
        value: secret.to_vec(),
    };
    let debug = format!("{instruction:?}");
    assert!(
        debug.contains("authorization"),
        "デバッグ用にヘッダー名は残ること: {debug}"
    );
    assert_debug_redacts_value(&debug, secret);
}

#[test]
fn encoder_stream_debug_redacts_pending_header_values() {
    // エンコーダーストリームの送信バッファに積まれたヘッダー値は表示しないこと。
    let secret = b"Bearer super-secret";
    let mut stream = EncoderStream::new();
    stream.set_max_table_capacity(4096);
    stream
        .encode_insert_with_literal_name(b"authorization", secret)
        .expect("テスト用命令のエンコードに成功すること");

    let debug = format!("{stream:?}");
    assert!(
        debug.contains("pending_len"),
        "送信バッファ長は表示されること: {debug}"
    );
    assert_debug_redacts_value(&debug, secret);
}

#[test]
fn encoder_stream_receiver_debug_redacts_buffered_header_values() {
    // 受信バッファに保持したピアの命令に含まれるヘッダー値と名前は
    // 生データとして表示しないこと。
    let secret = b"Bearer super-secret";
    let mut data = vec![0x4d];
    data.extend_from_slice(b"authorization");
    data.push(secret.len() as u8);
    data.extend_from_slice(secret);

    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(4096);
    receiver
        .receive(&data)
        .expect("テスト用の受信データが上限内であること");

    let debug = format!("{receiver:?}");
    assert!(
        debug.contains("buffered_len"),
        "受信バッファ長は表示されること: {debug}"
    );
    assert_debug_redacts_value(&debug, secret);
    assert!(
        !debug.contains("authorization"),
        "受信バッファの生データは表示しないこと: {debug}"
    );
}

// -------------------------------------------------------------------------
// 動的テーブル API の型安全化
// -------------------------------------------------------------------------

#[test]
fn dynamic_encoder_insert_returns_instruction_and_syncs_decoder() {
    // 挿入とエンコーダー命令の生成が 1 つの API で行われ、その命令を
    // エンコーダーストリーム経由で適用するとデコーダーの動的テーブルが
    // 同期すること (RFC 9204 Section 4.3)。
    let mut encoder = DynamicEncoder::new().use_huffman(false);
    encoder.set_max_table_capacity(4096);
    encoder
        .set_table_capacity(4096)
        .expect("テスト用容量の設定に成功すること");
    encoder.set_peer_max_blocked_streams(100);

    // 静的名前を持つヘッダーは名前参照の挿入命令になる
    let static_name_instruction = encoder
        .insert(b":authority".to_vec(), b"www.example.com".to_vec())
        .expect("テスト用エントリの挿入に成功すること");
    assert!(
        matches!(
            static_name_instruction,
            EncoderInstruction::InsertWithNameReference {
                is_static: true,
                ..
            }
        ),
        "静的名前を持つエントリは名前参照の挿入命令になること: {static_name_instruction:?}"
    );

    // 静的名前を持たないヘッダーはリテラル名の挿入命令になる
    let literal_name_instruction = encoder
        .insert(b"x-custom".to_vec(), b"custom-value".to_vec())
        .expect("テスト用エントリの挿入に成功すること");
    assert!(
        matches!(
            literal_name_instruction,
            EncoderInstruction::InsertWithLiteralName { .. }
        ),
        "静的名前を持たないエントリはリテラル名の挿入命令になること: {literal_name_instruction:?}"
    );

    // 命令をエンコーダーストリームへ書き込み、デコーダー側で適用する
    let mut stream = EncoderStream::new();
    stream.set_max_table_capacity(4096);
    stream
        .encode_instruction(&static_name_instruction)
        .expect("テスト用命令のエンコードに成功すること");
    stream
        .encode_instruction(&literal_name_instruction)
        .expect("テスト用命令のエンコードに成功すること");

    let mut decoder = DynamicDecoder::new();
    decoder.set_max_table_capacity(4096);
    decoder
        .set_table_capacity(4096)
        .expect("テスト用容量の設定に成功すること");
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(4096);
    receiver
        .receive(stream.get_data())
        .expect("テスト用の受信データが上限内であること");

    let mut processed = 0;
    while decoder
        .process_encoder_instruction(&mut receiver)
        .expect("テスト用命令の適用に成功すること")
        .is_some()
    {
        processed += 1;
    }
    assert_eq!(processed, 2, "挿入命令を 2 件適用すること");
    assert_eq!(
        decoder.table().insert_count(),
        2,
        "デコーダーの挿入カウントがエンコーダーと一致すること"
    );
    let entry = decoder
        .table()
        .get_by_absolute_index(0)
        .expect("1 件目のエントリが存在すること");
    assert_eq!(entry.name, b":authority");
    assert_eq!(entry.value, b"www.example.com");
    let entry = decoder
        .table()
        .get_by_absolute_index(1)
        .expect("2 件目のエントリが存在すること");
    assert_eq!(entry.name, b"x-custom");
    assert_eq!(entry.value, b"custom-value");

    // 挿入済みエントリを参照してエンコードし、同期済みデコーダーで
    // ブロックせず復号できること
    let headers = vec![
        Header::new(b":authority", b"www.example.com")
            .expect("テスト用ヘッダーの構築に成功すること"),
        Header::new(b"x-custom", b"custom-value").expect("テスト用ヘッダーの構築に成功すること"),
    ];
    let mut buf = vec![0u8; 256];
    let len = encoder
        .encode(&mut buf, &headers, 0)
        .expect("テスト用フィールドセクションのエンコードに成功すること");
    assert!(
        encoder.last_required_insert_count() > 0,
        "挿入済みエントリを参照すること"
    );
    match decoder
        .decode(&buf[..len])
        .expect("テスト用フィールドセクションのデコードに成功すること")
    {
        DecodeOutput::Decoded(decoded) => {
            assert_eq!(decoded.len(), headers.len());
            assert_eq!(decoded[0].name(), b":authority");
            assert_eq!(decoded[0].value(), b"www.example.com");
            assert_eq!(decoded[1].name(), b"x-custom");
            assert_eq!(decoded[1].value(), b"custom-value");
        }
        DecodeOutput::Blocked => {
            panic!("同期済みデコーダーはブロックせず復号できること");
        }
    }
}

#[test]
fn dynamic_encoder_insert_reports_disabled_or_failed_insertion() {
    // 動的テーブルが無効な間の挿入は DynamicTableDisabled になること
    // (RFC 9204 Section 3.2.3)。
    let mut encoder = DynamicEncoder::new();
    assert_eq!(
        encoder.insert(b"x-test".to_vec(), b"value".to_vec()),
        Err(QpackError::DynamicTableDisabled),
        "最大テーブル容量 0 では挿入できないこと"
    );

    // 容量を超えるエントリの挿入は InsertFailed になること
    encoder.set_max_table_capacity(50);
    encoder
        .set_table_capacity(50)
        .expect("テスト用容量の設定に成功すること");
    assert_eq!(
        encoder.insert(b"x-test".to_vec(), vec![b'v'; 64]),
        Err(QpackError::InsertFailed),
        "容量を超えるエントリは挿入できないこと"
    );
    assert_eq!(encoder.table().insert_count(), 0);
}

#[test]
fn dynamic_decoder_set_table_capacity_is_checked() {
    // 最大テーブル容量を超える capacity は拒否し、テーブルを変更しないこと。
    let mut decoder = DynamicDecoder::new();
    decoder.set_max_table_capacity(1024);

    assert_eq!(
        decoder.set_table_capacity(1025),
        Err(QpackError::CapacityExceeded),
        "最大容量を超える capacity は拒否されること"
    );
    assert_eq!(
        decoder.table().max_capacity(),
        0,
        "拒否時にテーブルの容量を変更しないこと"
    );

    decoder
        .set_table_capacity(1024)
        .expect("最大容量ちょうどの設定に成功すること");
    assert_eq!(decoder.table().max_capacity(), 1024);

    decoder
        .set_table_capacity(128)
        .expect("容量の縮小に成功すること");
    assert_eq!(decoder.table().max_capacity(), 128);
}
