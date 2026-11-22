use shiguredo_http3::QpackError;
use shiguredo_http3::qpack::huffman;
use shiguredo_http3::qpack::{Decoder, DynamicDecoder};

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
            Err(QpackError::BufferTooShort | QpackError::DecodeFailed)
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
            Err(QpackError::BufferTooShort | QpackError::DecodeFailed)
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
