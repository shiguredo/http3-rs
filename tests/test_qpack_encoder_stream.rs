use shiguredo_http3::QpackError;
use shiguredo_http3::qpack::{DynamicTable, EncoderStreamReceiver};

#[test]
fn insert_with_name_ref_static_invalid_index_does_not_drain() {
    // 静的テーブルに存在しないインデックス 99 で Insert with Name Reference を送信する
    // QPACK 静的テーブルは 0-98 の 99 エントリのみ
    // 名前参照の段階でエラーになるため消費バイト数が確定せず drain しない
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(4096);
    let mut table = DynamicTable::with_capacity(4096);

    // 名前参照による挿入 (static=1, name_index=99, value=空)
    // 6-bit prefix: 99 >= 63 → 0xFF, 0x24 (99-63=36)
    // 値文字列 (7-bit prefix): 長さ=0 → 0x00
    let data: &[u8] = &[0xFF, 0x24, 0x00];
    receiver
        .receive(data)
        .expect("テスト用の受信データが上限内であること");

    let result = receiver.process(&mut table);
    assert_eq!(
        result,
        Err(QpackError::InvalidIndex(99)),
        "不正な静的テーブルインデックスでエラーが返ること"
    );
    assert_eq!(
        receiver.buffer(),
        data,
        "名前参照エラー時は消費バイト数が確定しないため drain しないこと"
    );
}

#[test]
fn insert_with_name_ref_dynamic_invalid_index_does_not_drain() {
    // 空の動的テーブルに対して relative_index=5 で Insert with Name Reference を送信する
    // 名前参照の段階でエラーになるため消費バイト数が確定せず drain しない
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(4096);
    let mut table = DynamicTable::with_capacity(4096);

    // 名前参照による挿入 (static=0, name_index=5, value=空)
    // 6-bit prefix: 5 < 63 → 0x80 | 5 = 0x85
    // 値文字列 (7-bit prefix): 長さ=0 → 0x00
    let data: &[u8] = &[0x85, 0x00];
    receiver
        .receive(data)
        .expect("テスト用の受信データが上限内であること");

    let result = receiver.process(&mut table);
    assert_eq!(
        result,
        Err(QpackError::InvalidIndex(5)),
        "不正な動的テーブル相対インデックスでエラーが返ること"
    );
    assert_eq!(
        receiver.buffer(),
        data,
        "名前参照エラー時は消費バイト数が確定しないため drain しないこと"
    );
}

#[test]
fn insert_with_name_ref_capacity_overflow_drains_on_error() {
    // 容量不足で insert が失敗するケース
    // 静的テーブル index 0 (:authority) のエントリサイズ = 10 + 0 + 32 = 42 > 32
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(32);
    let mut table = DynamicTable::with_capacity(32);

    // 名前参照による挿入 (static=1, name_index=0, value=空)
    // 6-bit prefix: 0 < 63 → 0xC0 | 0 = 0xC0
    // 値文字列 (7-bit prefix): 長さ=0 → 0x00
    let data: &[u8] = &[0xC0, 0x00];
    receiver
        .receive(data)
        .expect("テスト用の受信データが上限内であること");

    let result = receiver.process(&mut table);
    assert_eq!(
        result,
        Err(QpackError::DecodeFailed),
        "容量超過で挿入が失敗しエラーが返ること"
    );
    // 0120: infinite loop 防止のため、insert 失敗時もバッファを drain する
    assert!(
        receiver.buffer().is_empty(),
        "insert 失敗時にバッファが drain されていること (infinite loop 防止)"
    );
}

#[test]
fn insert_with_literal_name_capacity_overflow_drains_on_error() {
    // 容量不足で insert が失敗するケース
    // エントリサイズ = 1 (name "a") + 0 (empty value) + 32 = 33 > 32
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(32);
    let mut table = DynamicTable::with_capacity(32);

    // リテラル名による挿入 (01 prefix, H=0, name 長さ=1)
    // 5-bit prefix: 1 < 31 → 0x40 | 1 = 0x41
    // name バイト列: 0x61 ('a')
    // 値文字列 (7-bit prefix): 長さ=0 → 0x00
    let data: &[u8] = &[0x41, 0x61, 0x00];
    receiver
        .receive(data)
        .expect("テスト用の受信データが上限内であること");

    let result = receiver.process(&mut table);
    assert_eq!(
        result,
        Err(QpackError::DecodeFailed),
        "容量超過で挿入が失敗しエラーが返ること"
    );
    // 0120: infinite loop 防止のため、insert 失敗時もバッファを drain する
    assert!(
        receiver.buffer().is_empty(),
        "insert 失敗時にバッファが drain されていること (infinite loop 防止)"
    );
}

#[test]
fn duplicate_invalid_index_drains_on_error() {
    // 空の動的テーブルに対して relative_index=5 で Duplicate を送信する
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(4096);
    let mut table = DynamicTable::with_capacity(4096);

    // 複製命令 (000 prefix, 5-bit prefix: 5 < 31 → 0x00 | 5 = 0x05)
    let data: &[u8] = &[0x05];
    receiver
        .receive(data)
        .expect("テスト用の受信データが上限内であること");

    let result = receiver.process(&mut table);
    assert_eq!(
        result,
        Err(QpackError::InvalidIndex(5)),
        "不正な相対インデックスでエラーが返ること"
    );
    // 0120: infinite loop 防止のため、duplicate 失敗時もバッファを drain する
    assert!(
        receiver.buffer().is_empty(),
        "duplicate 失敗時にバッファが drain されていること (infinite loop 防止)"
    );
}

// -------------------------------------------------------------------------
// 32 bit 環境の切り詰め回帰テスト
//
// 監査で wasm32 (32 bit ポインタ幅) の panic を再現した入力を x86_64 でも
// 実行し、プラットフォームによらず panic せず拒否されることを確認する。
// -------------------------------------------------------------------------

#[test]
fn insert_with_literal_name_rejects_string_length_that_wraps_on_32bit() {
    // Insert with Literal Name (H=0, 名前長 1, 名前 "a") と
    // 値文字列長 0xffff_ffff (7 bit プレフィックス)。
    //
    // 32 bit では prefix_len (6) + 0xffff_ffff が wrap してスライス panic に
    // なっていた。値本体が未受信なので両プラットフォームで Ok(None) を返し、
    // バッファを保持することを確認する。
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(4096);
    let mut table = DynamicTable::with_capacity(4096);
    let data: &[u8] = &[0x41, 0x61, 0x7f, 0x80, 0xff, 0xff, 0xff, 0x0f];
    receiver
        .receive(data)
        .expect("テスト用の受信データが上限内であること");

    let result = receiver.process(&mut table);
    // 64 bit では長さが usize に収まるため BufferTooShort (部分受信待ち)、
    // 32 bit では prefix_len との加算が usize に収まらないため DecodeFailed。
    // どちらも panic せず、受信バイト列を保持すること。
    assert!(
        matches!(result, Ok(None) | Err(QpackError::DecodeFailed)),
        "32 bit で長さが wrap する未完命令は panic せず拒否または待機すること: {result:?}"
    );
    assert_eq!(
        receiver.buffer(),
        data,
        "未完命令の受信バイト列は破棄せず保持すること"
    );
}

#[test]
fn insert_with_name_ref_rejects_static_index_above_u32() {
    // Insert with Name Reference (static=1) で静的インデックス 2^32 + 17、
    // 値長 0。
    //
    // 32 bit ではインデックスが 17 に切り詰められ :method のエントリを挿入して
    // いた。プラットフォームによらず InvalidIndex で拒否すること。
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(4096);
    let mut table = DynamicTable::with_capacity(4096);
    let data: &[u8] = &[0xff, 0xd2, 0xff, 0xff, 0xff, 0x0f, 0x00];
    receiver
        .receive(data)
        .expect("テスト用の受信データが上限内であること");

    let result = receiver.process(&mut table);
    assert_eq!(
        result,
        Err(QpackError::InvalidIndex(4294967313)),
        "2^32 + 17 の静的インデックスは切り詰めずに拒否されること"
    );
    assert!(
        table.is_empty(),
        "不正インデックスの命令で動的テーブルを変更しないこと"
    );
}

#[test]
fn duplicate_rejects_relative_index_above_u32() {
    // Duplicate で相対インデックス 2^32 を指定する。
    //
    // 32 bit では相対インデックスが 0 に切り詰められ最新エントリを複製して
    // いた。プラットフォームによらず InvalidIndex で拒否すること。
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_table_capacity(4096);
    let mut table = DynamicTable::with_capacity(4096);
    table
        .insert(b"name".to_vec(), b"value".to_vec())
        .expect("テスト用エントリの挿入に成功すること");
    let data: &[u8] = &[0x1f, 0xe1, 0xff, 0xff, 0xff, 0x0f];
    receiver
        .receive(data)
        .expect("テスト用の受信データが上限内であること");

    let result = receiver.process(&mut table);
    assert_eq!(
        result,
        Err(QpackError::InvalidIndex(4294967296)),
        "2^32 の相対インデックスは切り詰めずに拒否されること"
    );
    assert_eq!(
        table.len(),
        1,
        "不正な Duplicate で最新エントリを複製しないこと"
    );
}

// -------------------------------------------------------------------------
// 受信バッファ上限 (QPACK 受信バッファ DoS 対策)
// -------------------------------------------------------------------------

#[test]
fn receive_rejects_data_beyond_buffer_limit_without_growing() {
    // 上限を 64 KiB に設定し、上限内の 64 KiB を受信した後、64 MiB 相当の
    // 追加受信を繰り返してもバッファが増え続けないこと。
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_buffer_size(64 * 1024);

    let chunk = vec![0u8; 64 * 1024];
    receiver
        .receive(&chunk)
        .expect("上限ちょうどの受信に成功すること");
    assert_eq!(receiver.buffer().len(), 64 * 1024);

    // 1 MiB のチャンクを 64 回 (合計 64 MiB) 追加しようとしても、
    // すべて上限超過として拒否され、バッファ長は変わらない。
    let oversized_chunk = vec![0u8; 1024 * 1024];
    for attempt in 0..64 {
        assert_eq!(
            receiver.receive(&oversized_chunk),
            Err(QpackError::DecodeFailed),
            "{attempt} 回目の上限超過受信が拒否されること"
        );
        assert_eq!(
            receiver.buffer().len(),
            64 * 1024,
            "{attempt} 回目の拒否後もバッファ長が増えないこと"
        );
    }
}

#[test]
fn receive_rejects_single_chunk_larger_than_default_limit() {
    // 既定の上限 (16 MiB) を超える単一チャンクは、バッファに追記せず拒否すること。
    let mut receiver = EncoderStreamReceiver::new();
    assert_eq!(
        receiver.max_buffer_size(),
        shiguredo_http3::qpack::DEFAULT_MAX_ENCODER_STREAM_BUFFER_SIZE,
        "既定の受信バッファ上限が定数と一致すること"
    );
    let oversized = vec![0u8; shiguredo_http3::qpack::DEFAULT_MAX_ENCODER_STREAM_BUFFER_SIZE + 1];
    assert_eq!(receiver.receive(&oversized), Err(QpackError::DecodeFailed));
    assert!(
        receiver.buffer().is_empty(),
        "上限超過時はバッファに追記しないこと"
    );
}

#[test]
fn incomplete_instruction_with_huge_declared_length_is_bounded() {
    // Insert with Literal Name で値文字列長 0xffff_ffff を宣言し、本体を送らない。
    // 上限 (ここでは 1 KiB) を超えるまで追加しても、バッファは上限内に保たれること。
    let mut receiver = EncoderStreamReceiver::new();
    receiver.set_max_buffer_size(1024);
    let header: &[u8] = &[0x41, 0x61, 0x7f, 0x80, 0xff, 0xff, 0xff, 0x0f];
    receiver
        .receive(header)
        .expect("未完命令の宣言部は上限内なので受理されること");

    let filler = vec![0u8; 100];
    let mut rejected = false;
    for _ in 0..64 {
        if receiver.receive(&filler).is_err() {
            rejected = true;
            break;
        }
    }
    assert!(rejected, "上限を超える追加受信が拒否されること");
    assert!(
        receiver.buffer().len() <= 1024,
        "未完了命令のバッファ長が上限以下に保たれること: {}",
        receiver.buffer().len()
    );
}
