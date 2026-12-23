//! HTTP/3 制限設定
//!
//! ヘッダーサイズ、QPACK 関連の制限値を管理。

use crate::qpack::{DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE, DEFAULT_MAX_QPACK_STRING_LENGTH};

/// デフォルトの最大ヘッダーリストサイズ (バイト)
pub const DEFAULT_MAX_FIELD_SECTION_SIZE: u64 = 16 * 1024;

/// デフォルトの QPACK 最大テーブル容量 (バイト) (RFC 9204 Section 3.2.3)
pub const DEFAULT_QPACK_MAX_TABLE_CAPACITY: u64 = 4096;

/// デフォルトの QPACK ブロックストリーム数 (RFC 9204 Section 4.3.1)
pub const DEFAULT_QPACK_BLOCKED_STREAMS: u64 = 100;

/// デフォルトの受信ボディ累積上限 (バイト)
///
/// `RequestStream` が `recv_body` に保持する受信ボディの上限。
/// 上限を超えた場合は `H3_EXCESSIVE_LOAD` で接続を閉じる。
/// ピアが DATA フレームを送り続けてメモリを枯渇させるのを防ぐための値であり、
/// `SETTINGS_MAX_FIELD_SECTION_SIZE` とは独立している。
pub const DEFAULT_MAX_RECEIVED_BODY_SIZE: u64 = 16 * 1024 * 1024;

/// デフォルトの受信バッファ上限 (バイト)
///
/// `RequestStream` の `recv_buf` に未処理のまま保持できるデータ量の上限。
/// フレームを処理して消費した後の残留バイト数で判定するため、フレーム境界と
/// 受信チャンクが一致しない場合でも大きなフレーム 1 件で誤って拒否しない。
/// 上限を超えた場合は `H3_EXCESSIVE_LOAD` で接続を閉じる
/// (RFC 9114 Section 8.1)。
pub const DEFAULT_MAX_RECEIVE_BUFFER_SIZE: usize = 16 * 1024 * 1024;

/// HTTP/3 制限設定
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// 最大ヘッダーセクションサイズ (SETTINGS_MAX_FIELD_SECTION_SIZE)
    pub max_field_section_size: u64,
    /// QPACK 最大テーブル容量 (SETTINGS_QPACK_MAX_TABLE_CAPACITY)
    pub qpack_max_table_capacity: u64,
    /// QPACK ブロックストリーム数 (SETTINGS_QPACK_BLOCKED_STREAMS)
    pub qpack_blocked_streams: u64,
    /// 受信ボディの累積上限 (バイト)
    ///
    /// リクエストとレスポンスの `RequestStream` が `recv_body` に保持する
    /// ボディの上限。WebTransport CONNECT ストリームの DATA は Capsule データ
    /// であり、この上限の対象外である。
    pub max_received_body_size: u64,
    /// QPACK の encoded field section 長の実装上限 (バイト)
    ///
    /// SETTINGS で通知する値ではなく、受信側が復号前に適用するローカルな
    /// 実装上限 (RFC 9204 Section 7.4)。HEADERS / Trailers フレームの
    /// ペイロードは、フレームデコーダーが `Vec` へコピーする前にこの上限を
    /// 検査する。既定値は [`DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE`]。
    pub max_qpack_encoded_field_section_size: usize,
    /// QPACK の文字列長の実装上限 (バイト)
    ///
    /// SETTINGS で通知する値ではなく、受信側が復号・確保の前に適用する
    /// ローカルな実装上限 (RFC 9204 Section 7.4)。宣言された文字列長と
    /// Huffman 復号後の出力長の上界を検査する。既定値は
    /// [`DEFAULT_MAX_QPACK_STRING_LENGTH`]。
    pub max_qpack_string_length: usize,
    /// 受信バッファの上限 (バイト)
    ///
    /// リクエストストリームの `recv_buf` に未処理のまま保持するデータ量の
    /// 上限。フレーム処理後の残留バイト数で判定し、超えた場合は
    /// `H3_EXCESSIVE_LOAD` で接続を閉じる。既定値は
    /// [`DEFAULT_MAX_RECEIVE_BUFFER_SIZE`]。
    pub max_receive_buffer_size: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_field_section_size: DEFAULT_MAX_FIELD_SECTION_SIZE,
            qpack_max_table_capacity: DEFAULT_QPACK_MAX_TABLE_CAPACITY,
            qpack_blocked_streams: DEFAULT_QPACK_BLOCKED_STREAMS,
            max_received_body_size: DEFAULT_MAX_RECEIVED_BODY_SIZE,
            max_qpack_encoded_field_section_size: DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE,
            max_qpack_string_length: DEFAULT_MAX_QPACK_STRING_LENGTH,
            max_receive_buffer_size: DEFAULT_MAX_RECEIVE_BUFFER_SIZE,
        }
    }
}

impl Limits {
    /// 新しい制限設定を作成
    pub fn new() -> Self {
        Self::default()
    }

    /// 最大ヘッダーセクションサイズを設定
    pub fn max_field_section_size(mut self, size: u64) -> Self {
        self.max_field_section_size = size;
        self
    }

    /// QPACK 最大テーブル容量を設定
    pub fn qpack_max_table_capacity(mut self, capacity: u64) -> Self {
        self.qpack_max_table_capacity = capacity;
        self
    }

    /// QPACK ブロックストリーム数を設定
    pub fn qpack_blocked_streams(mut self, streams: u64) -> Self {
        self.qpack_blocked_streams = streams;
        self
    }

    /// 受信ボディの累積上限を設定
    pub fn max_received_body_size(mut self, size: u64) -> Self {
        self.max_received_body_size = size;
        self
    }

    /// QPACK の encoded field section 長の実装上限を設定
    pub fn max_qpack_encoded_field_section_size(mut self, size: usize) -> Self {
        self.max_qpack_encoded_field_section_size = size;
        self
    }

    /// QPACK の文字列長の実装上限を設定
    pub fn max_qpack_string_length(mut self, size: usize) -> Self {
        self.max_qpack_string_length = size;
        self
    }

    /// 受信バッファの上限を設定
    pub fn max_receive_buffer_size(mut self, size: usize) -> Self {
        self.max_receive_buffer_size = size;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_limits() {
        let limits = Limits::default();
        assert_eq!(
            limits.max_field_section_size,
            DEFAULT_MAX_FIELD_SECTION_SIZE
        );
        assert_eq!(
            limits.qpack_max_table_capacity,
            DEFAULT_QPACK_MAX_TABLE_CAPACITY
        );
        assert_eq!(limits.qpack_blocked_streams, DEFAULT_QPACK_BLOCKED_STREAMS);
        assert_eq!(
            limits.max_received_body_size,
            DEFAULT_MAX_RECEIVED_BODY_SIZE
        );
        assert_eq!(
            limits.max_qpack_encoded_field_section_size,
            DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE
        );
        assert_eq!(
            limits.max_qpack_string_length,
            DEFAULT_MAX_QPACK_STRING_LENGTH
        );
        assert_eq!(
            limits.max_receive_buffer_size,
            DEFAULT_MAX_RECEIVE_BUFFER_SIZE
        );
    }

    #[test]
    fn test_builder() {
        let limits = Limits::new()
            .max_field_section_size(32 * 1024)
            .qpack_max_table_capacity(4096)
            .qpack_blocked_streams(100)
            .max_received_body_size(1024)
            .max_qpack_encoded_field_section_size(8 * 1024)
            .max_qpack_string_length(4096)
            .max_receive_buffer_size(32 * 1024);

        assert_eq!(limits.max_field_section_size, 32 * 1024);
        assert_eq!(limits.qpack_max_table_capacity, 4096);
        assert_eq!(limits.qpack_blocked_streams, 100);
        assert_eq!(limits.max_received_body_size, 1024);
        assert_eq!(limits.max_qpack_encoded_field_section_size, 8 * 1024);
        assert_eq!(limits.max_qpack_string_length, 4096);
        assert_eq!(limits.max_receive_buffer_size, 32 * 1024);
    }
}
