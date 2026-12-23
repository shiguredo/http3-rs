//! HTTP/3 フレームデコーダー

use crate::error::FrameDecodeError;
use crate::qpack::DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE;
use crate::settings::Setting;
use crate::varint::{self, VarInt};

use bytes::Bytes;

use super::{
    DataPayload, Frame, FrameType, GoawayPayload, HeadersPayload, SettingsPayload, UnknownFrame,
};

/// フレームヘッダー (RFC 9114 Section 7.1)
///
/// `frame_type` / `payload_len` は wire 上 VarInt のため
/// [`VarInt`] 型で保持し RFC 9000 Section 16 の値域を型レベルで担保する。
/// `header_len` は decoder が受信した wire 上の実バイト長を保持する。
/// RFC 9000 Section 16 は最小エンコード必須ではない (frame type 例外は §12.4 の
/// QUIC frame type のみで HTTP/3 frame type には適用されない) ため、
/// `frame_type.encoded_len() + payload_len.encoded_len()` (値からの最小長)
/// と一致するとは限らない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    /// フレームタイプ
    frame_type: VarInt,
    /// ペイロード長
    payload_len: VarInt,
    /// ヘッダーのバイト長 (wire 上の実バイト長: type と length の VarInt 消費長の和)
    header_len: usize,
}

impl FrameHeader {
    /// 検証済みの値から構築する (crate 内部専用、decoder が使用)
    ///
    /// `frame_type` / `payload_len` は型レベルで VarInt 範囲が保証されており、
    /// `header_len` は呼び出し側が wire 上の実バイト消費長を渡す責務を負う
    /// (`varint::decode` の返す `consumed` の和)。本検証では下限 (= 最小エンコード長)
    /// と上限 (= 16 バイト、VarInt 2 つ分の最大エンコード長) のみを debug_assert する。
    pub(crate) const fn from_validated_parts(
        frame_type: VarInt,
        payload_len: VarInt,
        header_len: usize,
    ) -> Self {
        debug_assert!(header_len >= frame_type.encoded_len() + payload_len.encoded_len());
        debug_assert!(header_len <= 16);
        Self {
            frame_type,
            payload_len,
            header_len,
        }
    }

    /// フレームタイプを取得
    pub const fn frame_type(&self) -> VarInt {
        self.frame_type
    }

    /// ペイロード長を取得
    pub const fn payload_len(&self) -> VarInt {
        self.payload_len
    }

    /// ヘッダーのバイト長を取得
    pub const fn header_len(&self) -> usize {
        self.header_len
    }

    /// フレーム全体のバイト長
    ///
    /// `payload_len` は最大 `2^62 - 1` (RFC 9000 Section 16) のため、
    /// 32bit プラットフォームでは `usize` に収まらない可能性がある。
    /// その場合は [`None`] を返し、呼び出し側でエラー扱いする。
    pub fn total_len(&self) -> Option<usize> {
        let payload = usize::try_from(self.payload_len.get()).ok()?;
        self.header_len.checked_add(payload)
    }
}

/// フレームタイプの可変長整数のみをデコードする
///
/// 先頭の可変長整数が揃っていない場合は [`None`] を返す。
/// [`decode_frame_header`] のように length を要求せず、フレームタイプだけを先に
/// 読み取る用途で使う。length フィールドを持たないフレーム (WT_STREAM など) の
/// 位置判定のように、後続バイトの到着を待たずに型だけで判断できる場合に使う。
pub(crate) fn decode_frame_type(buf: &[u8]) -> Option<VarInt> {
    varint::decode(buf).ok().map(|(frame_type, _)| frame_type)
}

/// フレームヘッダーをデコードする
///
/// 成功時は `FrameHeader` を返す
pub fn decode_frame_header(buf: &[u8]) -> Result<FrameHeader, FrameDecodeError> {
    if buf.is_empty() {
        return Err(FrameDecodeError::BufferTooShort);
    }

    let (frame_type, type_len) =
        varint::decode(buf).map_err(|_| FrameDecodeError::BufferTooShort)?;

    if buf.len() < type_len {
        return Err(FrameDecodeError::BufferTooShort);
    }

    let (payload_len, len_len) =
        varint::decode(&buf[type_len..]).map_err(|_| FrameDecodeError::BufferTooShort)?;

    // HTTP/2 専用フレームのチェック
    if FrameType::is_http2_only(frame_type.get()) {
        return Err(FrameDecodeError::Http2Frame(frame_type));
    }

    // wire 上の実バイト長を保持する (RFC 9000 Section 16 は最小エンコード必須でない
    // ため、type_len + len_len は VarInt 値から計算した最小長と一致するとは限らない)
    Ok(FrameHeader::from_validated_parts(
        frame_type,
        payload_len,
        type_len + len_len,
    ))
}

/// フレームをデコードする
///
/// 成功時は `(Frame, 消費バイト数)` を返す。
/// HEADERS フレームの QPACK ペイロード長には
/// [`DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE`] を上限として適用する。
/// 上限を個別に設定する場合は [`decode_frame_with_limit`] を使う。
pub fn decode_frame(buf: &[u8]) -> Result<(Frame, usize), FrameDecodeError> {
    decode_frame_with_limit(buf, DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE)
}

/// フレームをデコードする (QPACK の encoded field section 長の上限指定つき)
///
/// 成功時は `(Frame, 消費バイト数)` を返す。
///
/// HEADERS フレーム (トレーラーを含む) のペイロードは QPACK の encoded field
/// section である。`Vec` へコピーする前、QPACK の復号を始める前に
/// `max_encoded_field_section_size` と比較し、超えている場合は
/// [`FrameDecodeError::EncodedFieldSectionTooLarge`] を返す
/// (RFC 9204 Section 7.4)。request stream 上ではこれを
/// `QPACK_DECOMPRESSION_FAILED` のストリームエラーとして扱う。ペイロード長の確保は上限内に収まるため、上限超過の入力で
/// 大きなメモリを確保しない。
pub fn decode_frame_with_limit(
    buf: &[u8],
    max_encoded_field_section_size: usize,
) -> Result<(Frame, usize), FrameDecodeError> {
    decode_frame_with_payload(buf, max_encoded_field_section_size, Bytes::copy_from_slice)
}

/// `Bytes` からフレームをデコードし、ペイロードをゼロコピーで取り出す
///
/// 入力の `Bytes` が所有するバッファを共有するため、DATA / HEADERS / 未知
/// フレームのペイロードをコピーせずに返す。フレーム境界が受信バッファの
/// チャンク境界と一致する場合にコピーを避けられる。
pub(crate) fn decode_frame_bytes(
    buf: &Bytes,
    max_encoded_field_section_size: usize,
) -> Result<(Frame, usize), FrameDecodeError> {
    decode_frame_with_payload(buf, max_encoded_field_section_size, |payload| {
        buf.slice_ref(payload)
    })
}

/// ペイロードの `Bytes` 化方法を差し替えてフレームをデコードする
fn decode_frame_with_payload<F>(
    buf: &[u8],
    max_encoded_field_section_size: usize,
    to_bytes: F,
) -> Result<(Frame, usize), FrameDecodeError>
where
    F: Fn(&[u8]) -> Bytes,
{
    let header = decode_frame_header(buf)?;

    // 32bit プラットフォームで payload_len が usize を超える場合は InvalidLength
    let total_len = header.total_len().ok_or(FrameDecodeError::InvalidLength)?;
    if buf.len() < total_len {
        return Err(FrameDecodeError::BufferTooShort);
    }

    let payload = &buf[header.header_len()..total_len];
    let frame_type_u64 = header.frame_type().get();

    // HEADERS のペイロードは QPACK の encoded field section である。
    // `Vec` へコピーする前に実装上限を検査し、上限超過の入力で無駄な
    // メモリを確保しない (RFC 9204 Section 7.4)。
    // トレーラーも HEADERS フレームで運ばれるため同じ検査で覆われる。
    if frame_type_u64 == FrameType::Headers as u64 && payload.len() > max_encoded_field_section_size
    {
        return Err(FrameDecodeError::EncodedFieldSectionTooLarge);
    }

    let frame = match FrameType::from_type(frame_type_u64) {
        Some(FrameType::Data) => Frame::Data(DataPayload::new(to_bytes(payload))),
        Some(FrameType::Headers) => Frame::Headers(HeadersPayload::new(to_bytes(payload))),
        Some(FrameType::Settings) => decode_settings_frame(payload)?,
        Some(FrameType::Goaway) => decode_goaway_frame(payload)?,
        Some(FrameType::MaxPushId) => decode_max_push_id_frame(payload)?,
        Some(FrameType::CancelPush | FrameType::PushPromise) => {
            // サーバープッシュはサポートしない
            //
            // RFC 9114 上の配置ルール:
            //   - CANCEL_PUSH (0x03): control stream でのみ送受信 (Section 7.2.3)
            //   - PUSH_PROMISE (0x05): request stream でのみ送信 (Section 7.2.5)
            //
            // 本実装ではサーバープッシュ機能を提供しないため、これらは stream 種別を
            // 問わず H3_FRAME_UNEXPECTED で拒否する。
            // MAX_PUSH_ID は control stream 上で正当に受信されうるため別経路で扱う
            // (Section 7.2.7)。
            return Err(FrameDecodeError::ServerPushNotSupported(
                header.frame_type(),
            ));
        }
        None => Frame::Unknown(
            UnknownFrame::new(header.frame_type(), to_bytes(payload))
                .expect("None arm receives only unknown non-HTTP/2 frame types"),
        ),
    };

    Ok((frame, total_len))
}

fn decode_settings_frame(payload: &[u8]) -> Result<Frame, FrameDecodeError> {
    let mut settings = SettingsPayload::new();
    let mut offset = 0;

    while offset < payload.len() {
        // payload は完全に受信済みなので、途中切れは H3_FRAME_ERROR (RFC 9114 Section 7.1)
        let (id, id_len) =
            varint::decode(&payload[offset..]).map_err(|_| FrameDecodeError::InvalidLength)?;
        offset += id_len;

        let (value, value_len) =
            varint::decode(&payload[offset..]).map_err(|_| FrameDecodeError::InvalidLength)?;
        offset += value_len;

        // 値域 / HTTP/2 専用 ID / bool / 重複は全て Setting::from_wire と
        // SettingsPayload::add の経路で検査する。未知 ID (0x00 を含む) は
        // RFC 9114 Section 7.2.4 の MUST ignore に従い Unknown として受理する。
        let setting = Setting::from_wire(id, value)?;
        settings.add(setting)?;
    }

    Ok(Frame::Settings(settings))
}

fn decode_goaway_frame(payload: &[u8]) -> Result<Frame, FrameDecodeError> {
    // payload は完全に受信済みなので、varint デコード失敗 (空 payload を含む) は H3_FRAME_ERROR
    // (RFC 9114 Section 7.1)。decode_settings_frame / decode_max_push_id_frame と同じ扱い。
    let (id, consumed) = varint::decode(payload).map_err(|_| FrameDecodeError::InvalidLength)?;
    // ペイロードに余剰バイトがあれば不正 (RFC 9114 Section 7.1)
    if consumed != payload.len() {
        return Err(FrameDecodeError::InvalidLength);
    }
    Ok(Frame::Goaway(GoawayPayload::new(id)))
}

fn decode_max_push_id_frame(payload: &[u8]) -> Result<Frame, FrameDecodeError> {
    // MAX_PUSH_ID ペイロードは push ID の単一 varint (RFC 9114 Section 7.2.7)
    let (id, consumed) = varint::decode(payload).map_err(|_| FrameDecodeError::InvalidLength)?;
    if consumed != payload.len() {
        return Err(FrameDecodeError::InvalidLength);
    }
    Ok(Frame::MaxPushId(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_frame_header() {
        // Type=0 (DATA), Length=5
        let buf = [0x00, 0x05];
        let header = decode_frame_header(&buf).expect("test must succeed");
        assert_eq!(header.frame_type().get(), 0);
        assert_eq!(header.payload_len().get(), 5);
        assert_eq!(header.header_len(), 2);

        // Type=4 (SETTINGS), Length=10
        let buf = [0x04, 0x0a];
        let header = decode_frame_header(&buf).expect("test must succeed");
        assert_eq!(header.frame_type().get(), 4);
        assert_eq!(header.payload_len().get(), 10);
    }

    #[test]
    fn test_decode_frame_type() {
        // 1 バイトの可変長整数はそのままフレームタイプになる
        assert_eq!(decode_frame_type(&[0x00]), Some(VarInt::from_static(0x00)));

        // WT_STREAM (0x41) の最小表現は 2 バイトの可変長整数である。
        // WT_STREAM は length を持たないため、後続のバイトが無くても
        // フレームタイプだけはデコードできる必要がある
        assert_eq!(
            decode_frame_type(&[0x40, 0x41]),
            Some(VarInt::from_static(0x41))
        );

        // 可変長整数が途中までの場合はタイプを確定できないため None
        assert_eq!(decode_frame_type(&[0x40]), None);

        // 空バッファもタイプを確定できない
        assert_eq!(decode_frame_type(&[]), None);

        // 4 バイト / 8 バイト表現でも同じ値になる (RFC 9000 Section 16 の
        // 非最小エンコードの許容。同節のフレームタイプの例外は QUIC フレームタイプに
        // 対するもので、HTTP/3 のフレームタイプは非最小表現もあり得る)
        assert_eq!(
            decode_frame_type(&[0x80, 0x00, 0x00, 0x41]),
            Some(VarInt::from_static(0x41))
        );
        assert_eq!(
            decode_frame_type(&[0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41]),
            Some(VarInt::from_static(0x41))
        );
        // 8 バイト表現の途中までの場合はタイプを確定できない
        assert_eq!(decode_frame_type(&[0xc0, 0x00, 0x00, 0x00]), None);
    }

    #[test]
    fn test_decode_frame_header_http2_frame() {
        // Type=2 (PRIORITY - HTTP/2 only)
        let buf = [0x02, 0x05];
        let result = decode_frame_header(&buf);
        assert_eq!(
            result,
            Err(FrameDecodeError::Http2Frame(VarInt::from_static(0x02)))
        );

        // Type=6 (PING - HTTP/2 only)
        let buf = [0x06, 0x08];
        let result = decode_frame_header(&buf);
        assert_eq!(
            result,
            Err(FrameDecodeError::Http2Frame(VarInt::from_static(0x06)))
        );
    }

    #[test]
    fn test_decode_settings_frame_http2_setting() {
        use crate::settings::SettingError;
        use crate::varint::VarInt;

        // SETTINGS frame with HTTP/2-only setting (ENABLE_PUSH=0x02)
        let buf = [0x04, 0x02, 0x02, 0x01];
        let result = decode_frame(&buf);
        assert_eq!(
            result,
            Err(FrameDecodeError::InvalidSetting(
                SettingError::Http2OnlyId {
                    id: VarInt::new(0x02).expect("test must succeed")
                }
            ))
        );
    }

    #[test]
    fn test_decode_frame_buffer_too_short() {
        let buf = [0x00]; // Missing length
        assert_eq!(decode_frame(&buf), Err(FrameDecodeError::BufferTooShort));

        let buf = [0x00, 0x05, 0x01, 0x02]; // Payload too short
        assert_eq!(decode_frame(&buf), Err(FrameDecodeError::BufferTooShort));
    }

    #[test]
    fn test_frame_header_total_len() {
        // frame_type 0 (1 バイト VarInt) + payload_len 50 (1 バイト VarInt) + payload 50
        let header =
            FrameHeader::from_validated_parts(VarInt::from_static(0), VarInt::from_static(50), 2);
        assert_eq!(header.header_len(), 2);
        assert_eq!(header.total_len(), Some(52));
    }

    #[test]
    fn test_decode_frame_handles_non_minimal_varint_encoding() {
        // RFC 9000 Section 16: 最小エンコード必須ではない (frame type 例外は QUIC layer のみ)。
        // wire 上で type=0 を 2 バイト (0x40 0x00)、payload_len=3 を 1 バイト (0x03) で
        // エンコードしたフレーム + payload 3 バイトを decode できることを確認する。
        let buf = [0x40, 0x00, 0x03, 0xaa, 0xbb, 0xcc];
        let header = decode_frame_header(&buf).expect("test must succeed");
        assert_eq!(header.frame_type().get(), 0); // DATA
        assert_eq!(header.payload_len().get(), 3);
        assert_eq!(header.header_len(), 3); // 2 バイト + 1 バイト
        assert_eq!(header.total_len(), Some(6));

        let (frame, consumed) = decode_frame(&buf).expect("test must succeed");
        assert_eq!(consumed, 6);
        match frame {
            Frame::Data(p) => assert_eq!(p.data(), &[0xaa, 0xbb, 0xcc][..]),
            other => panic!("expected DATA, got {other:?}"),
        }
    }

    #[test]
    fn test_decode_settings_frame_duplicate_id() {
        use crate::settings::SettingError;
        use crate::varint::VarInt;

        // SETTINGS フレームに同一 ID が 2 回含まれる場合 (RFC 9114 §7.2.4 MUST NOT)
        let buf = [0x04, 0x04, 0x01, 0x04, 0x01, 0x08];
        let result = decode_frame(&buf);
        assert_eq!(
            result,
            Err(FrameDecodeError::InvalidSetting(
                SettingError::DuplicateId {
                    id: VarInt::new(0x01).expect("test must succeed")
                }
            ))
        );
    }

    #[test]
    fn test_decode_settings_frame_reserved_id_is_ignored() {
        use crate::settings::Setting;
        use crate::settings::Settings;
        use crate::varint::VarInt;

        // 0x00 は RFC 9114 §11.2.2 Table 3 で Reserved だが HTTP/2 で定義された
        // 設定 ID ではないため §7.2.4.1 の H3_SETTINGS_ERROR MUST の対象外である。
        // §7.2.4 末尾の MUST ignore に従い、SETTINGS フレームとして正常に復号し
        // Unknown として保持したうえで、Settings へは反映しない。
        let buf = [0x04, 0x02, 0x00, 0x00];
        let (frame, consumed) = decode_frame(&buf).expect("test must succeed");
        assert_eq!(consumed, 4, "SETTINGS フレーム全体を消費する");
        let Frame::Settings(payload) = frame else {
            panic!("SETTINGS フレームとして復号されるべき");
        };
        assert_eq!(payload.len(), 1, "0x00 は Unknown として 1 件保持される");
        let Setting::Unknown(unknown) = payload.settings()[0] else {
            panic!("0x00 は Unknown として受理されるべき");
        };
        assert_eq!(unknown.id(), VarInt::ZERO);
        assert_eq!(unknown.value(), VarInt::ZERO);
        // Unknown は Settings に反映されない (MUST ignore)
        let settings = Settings::from_payload(&payload);
        assert!(settings.is_empty(), "Unknown は Settings に反映されない");
    }

    #[test]
    fn test_decode_settings_frame_invalid_boolean_ecp() {
        use crate::settings::SettingError;
        use crate::varint::VarInt;

        // SETTINGS_ENABLE_CONNECT_PROTOCOL (0x08) に 2 を設定する (RFC 8441 §3 違反)
        let buf = [0x04, 0x02, 0x08, 0x02];
        let result = decode_frame(&buf);
        assert_eq!(
            result,
            Err(FrameDecodeError::InvalidSetting(
                SettingError::InvalidBooleanValue {
                    id: VarInt::new(0x08).expect("test must succeed"),
                    value: VarInt::new(0x02).expect("test must succeed"),
                }
            ))
        );
    }

    #[test]
    fn test_decode_settings_frame_invalid_boolean_h3_datagram() {
        use crate::settings::SettingError;
        use crate::varint::VarInt;

        // SETTINGS_H3_DATAGRAM (0x33) に 5 を設定する (RFC 9297 §2.1.1 違反)
        let buf = [0x04, 0x02, 0x33, 0x05];
        let result = decode_frame(&buf);
        assert_eq!(
            result,
            Err(FrameDecodeError::InvalidSetting(
                SettingError::InvalidBooleanValue {
                    id: VarInt::new(0x33).expect("test must succeed"),
                    value: VarInt::new(0x05).expect("test must succeed"),
                }
            ))
        );
    }

    #[test]
    fn test_decode_server_push_frames_not_supported() {
        // CANCEL_PUSH (0x03) - サーバープッシュはサポートしない
        let buf = [0x03, 0x01, 0x00];
        let result = decode_frame(&buf);
        assert_eq!(
            result,
            Err(FrameDecodeError::ServerPushNotSupported(
                VarInt::from_static(0x03)
            ))
        );

        // PUSH_PROMISE (0x05) - サーバープッシュはサポートしない
        let buf = [0x05, 0x02, 0x00, 0x00];
        let result = decode_frame(&buf);
        assert_eq!(
            result,
            Err(FrameDecodeError::ServerPushNotSupported(
                VarInt::from_static(0x05)
            ))
        );
    }

    #[test]
    fn test_decode_max_push_id_frame() {
        // MAX_PUSH_ID (0x0d): サーバープッシュ非対応でも control stream 上では
        // 受信できなければならない (RFC 9114 Section 7.2.7)。デコード自体は成功する。
        let buf = [0x0d, 0x01, 0x05];
        let result = decode_frame(&buf).expect("test must succeed");
        assert_eq!(result, (Frame::MaxPushId(VarInt::from_static(5)), 3));
    }

    #[test]
    fn test_decode_goaway_frame_empty_payload_is_invalid_length() {
        // payload 長 0 の GOAWAY は途中切れ扱いで H3_FRAME_ERROR (RFC 9114 Section 7.1)。
        // BufferTooShort ではなく InvalidLength を返し、SETTINGS / MAX_PUSH_ID と一貫させる。
        let buf = [0x07, 0x00];
        assert_eq!(decode_frame(&buf), Err(FrameDecodeError::InvalidLength));
    }

    #[test]
    fn test_decode_frame_with_limit_rejects_headers_before_copy() {
        // HEADERS フレーム (type=0x01) のペイロードは QPACK の encoded field
        // section である。Vec へコピーする前に実装上限を検査すること
        // (RFC 9204 Section 7.4)。
        let at_limit = [0x01, 0x04, 0x00, 0x00, 0x00, 0x00];
        let (frame, consumed) =
            decode_frame_with_limit(&at_limit, 4).expect("上限ちょうどの HEADERS は復号できること");
        assert!(matches!(frame, Frame::Headers(_)));
        assert_eq!(consumed, at_limit.len());

        let above_limit = [0x01, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(
            decode_frame_with_limit(&above_limit, 4),
            Err(FrameDecodeError::EncodedFieldSectionTooLarge),
            "上限を 1 バイト超える HEADERS はペイロードのコピー前に拒否されること"
        );

        // HEADERS 以外のフレームには QPACK の実装上限を適用しない
        let data_above_limit = [0x00, 0x05, 0x01, 0x02, 0x03, 0x04, 0x05];
        assert!(
            decode_frame_with_limit(&data_above_limit, 4).is_ok(),
            "DATA フレームは QPACK の実装上限の対象外であること"
        );

        // 既定の decode_frame は実装上の既定上限 (16 MiB) を適用する
        assert!(
            decode_frame(&at_limit).is_ok(),
            "既定の上限内の HEADERS は復号できること"
        );
    }

    #[test]
    fn test_decode_goaway_frame_trailing_bytes_is_invalid_length() {
        // payload に余剰バイトがある GOAWAY も H3_FRAME_ERROR (RFC 9114 Section 7.1)。
        // length=2 だが ID varint は 1 バイト (0x05) で、余剰バイト 0x99 が残る。
        let buf = [0x07, 0x02, 0x05, 0x99];
        assert_eq!(decode_frame(&buf), Err(FrameDecodeError::InvalidLength));
    }
}
