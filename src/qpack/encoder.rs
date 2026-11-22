//! QPACK エンコーダー (RFC 9204)
//!
//! 静的テーブルと動的テーブルを使用する QPACK エンコーダー。
//!
//! ## 機能
//!
//! - `Encoder`: 静的テーブルのみを使用するシンプルなエンコーダー
//! - `DynamicEncoder`: 動的テーブルも使用する拡張エンコーダー

use std::collections::{HashMap, VecDeque};
use std::fmt;

use crate::error::QpackError;

use super::dynamic_table::DynamicTable;
use super::encoder_stream::EncoderInstruction;
use super::header::Header;
use super::integer;
use super::table::find_static_entry;

/// QPACK エンコーダー
/// QPACK エンコーダー DynamicEncoder への統合
///
/// 静的テーブルのみを使用するエンコーダー。`DynamicEncoder` の型エイリアス。
/// `encode` メソッドは Required Insert Count = 0, Delta Base = 0 でエンコードする。
pub type Encoder = DynamicEncoder;

/// プレフィックス整数 (RFC 7541 Section 5.1) がワイヤ上で占めるバイト数を返す
///
/// `integer::encode_integer` と同じ規則で計算する。エンコードは失敗しないため
/// バッファサイズの見積りに使える。
fn encoded_integer_len(value: u64, prefix_bits: u8) -> usize {
    debug_assert!(
        (1..=8).contains(&prefix_bits),
        "prefix_bits must be in 1..=8 (RFC 7541 Section 5.1)"
    );
    let max_prefix = (1u64 << prefix_bits) - 1;
    if value < max_prefix {
        return 1;
    }
    // プレフィックスを超えた分は 7 ビットずつ継続ビット付きで格納される
    let mut len = 1;
    let mut remaining = value - max_prefix;
    while remaining >= 128 {
        remaining >>= 7;
        len += 1;
    }
    len + 1
}

/// 文字列リテラル (RFC 9204 Section 4.1.1) がワイヤ上で占める最大バイト数を返す
///
/// ハフマン符号化は生データより短くなる場合にのみ使われるため
/// (`wire::encode_string_with_prefix`)、非ハフマン時の長さが上限になる。
/// 32 bit 環境での桁あふれを避けるため、加算は飽和させる。
fn encoded_string_len(data_len: usize, prefix_bits: u8) -> usize {
    encoded_integer_len(data_len as u64, prefix_bits).saturating_add(data_len)
}

/// ヘッダーリストを静的テーブルのみでエンコードした場合のワイヤサイズを返す
///
/// Required Insert Count (1 バイト) と Delta Base (1 バイト) に加え、各フィールドの
/// プレフィックス長・文字列長プレフィックス・生データ長を厳密に積み上げる。
/// ハフマン符号化は生データより短くなる場合にのみ使われるため、この値は実際の
/// エンコード結果の上限になる。
///
/// 動的テーブルを参照する場合はインデックスの表現長が変わり得るため、呼び出し側は
/// バッファ不足時にバッファを拡張して再試行すること
/// (`Connection::encode_qpack_headers` を参照)。
pub fn estimate_encoded_size(headers: &[Header]) -> usize {
    // Required Insert Count (1 バイト) + Delta Base (1 バイト)
    let mut size = 2usize;

    for header in headers {
        let (exact_match, name_match) = find_static_entry(header.name(), header.value());

        // 32 bit 環境ではヘッダーの合計が `usize` を超え得るため、
        // 加算は飽和させ、桁あふれした場合は `usize::MAX` を返す。
        if let Some(index) = exact_match {
            // Indexed Field Line (静的テーブル): 1T + 6 ビットプレフィックスのインデックス
            size = size.saturating_add(encoded_integer_len(index as u64, 6));
        } else if let Some(index) = name_match {
            // Literal with Name Reference: 01NT + 4 ビットプレフィックスのインデックスと、
            // 7 ビットプレフィックスの値文字列
            size = size
                .saturating_add(encoded_integer_len(index as u64, 4))
                .saturating_add(encoded_string_len(header.value().len(), 7));
        } else {
            // Literal with Literal Name: 001N + 3 ビットプレフィックスの名前文字列と、
            // 7 ビットプレフィックスの値文字列
            size = size
                .saturating_add(encoded_string_len(header.name().len(), 3))
                .saturating_add(encoded_string_len(header.value().len(), 7));
        }
    }

    size
}

/// 動的テーブル対応 QPACK エンコーダー (RFC 9204)
///
/// 静的テーブルと動的テーブルの両方を使用してヘッダーを圧縮する。
pub struct DynamicEncoder {
    /// 動的テーブル
    table: DynamicTable,
    /// ハフマン符号化を使用するか
    use_huffman: bool,
    /// ピアの最大テーブル容量
    max_table_capacity: u64,
    /// Known Received Count (デコーダーが受信したと確認された挿入カウント)
    known_received_count: u64,
    /// 直前のエンコードで使用された Required Insert Count
    last_required_insert_count: u64,
    /// ピアの SETTINGS_QPACK_BLOCKED_STREAMS (RFC 9204 Section 2.1.2)
    peer_max_blocked_streams: u64,
    /// 未 ack フィールドセクションの Required Insert Count (stream_id → RIC の FIFO)
    /// (RFC 9204 Section 2.1.1, 4.4.1)
    unacked_section_rics: HashMap<u64, VecDeque<u64>>,
}

impl Default for DynamicEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for DynamicEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 動的テーブルのエントリ値は `DynamicTable` の Debug 実装で伏せられる。
        // それ以外のフィールドは数値・真偽値だけなのでそのまま表示する。
        f.debug_struct("DynamicEncoder")
            .field("table", &self.table)
            .field("use_huffman", &self.use_huffman)
            .field("max_table_capacity", &self.max_table_capacity)
            .field("known_received_count", &self.known_received_count)
            .field(
                "last_required_insert_count",
                &self.last_required_insert_count,
            )
            .field("peer_max_blocked_streams", &self.peer_max_blocked_streams)
            .field("unacked_section_rics", &self.unacked_section_rics)
            .finish()
    }
}

impl DynamicEncoder {
    /// 新しい動的エンコーダーを作成
    pub fn new() -> Self {
        Self {
            table: DynamicTable::new(),
            use_huffman: true,
            max_table_capacity: 0,
            known_received_count: 0,
            last_required_insert_count: 0,
            peer_max_blocked_streams: 0,
            unacked_section_rics: HashMap::new(),
        }
    }

    /// ハフマン符号化の使用を設定
    pub fn use_huffman(mut self, use_huffman: bool) -> Self {
        self.use_huffman = use_huffman;
        self
    }

    /// 最大テーブル容量を設定 (ピアの SETTINGS から)
    ///
    /// 通信では SETTINGS_QPACK_MAX_TABLE_CAPACITY の受信時に一度だけ設定する
    /// (RFC 9204 Section 3.2.3)。[`Self::set_table_capacity`] で適用済みの容量より
    /// 小さい値を設定すると容量不変条件が崩れるため、必ず適用前に呼ぶこと。
    pub fn set_max_table_capacity(&mut self, capacity: u64) {
        self.max_table_capacity = capacity;
    }

    /// ピアの SETTINGS_QPACK_BLOCKED_STREAMS を設定 (RFC 9204 Section 2.1.2)
    ///
    /// エンコーダーはブロックし得るストリーム数をこの値以下に制限しなければならない (MUST)。
    pub fn set_peer_max_blocked_streams(&mut self, max: u64) {
        self.peer_max_blocked_streams = max;
    }

    /// ピアの SETTINGS_QPACK_BLOCKED_STREAMS を取得
    pub fn peer_max_blocked_streams(&self) -> u64 {
        self.peer_max_blocked_streams
    }

    /// 動的テーブル容量を設定
    ///
    /// `capacity` が `max_table_capacity` を超える場合は `CapacityExceeded` を返す。
    /// 未 ack のフィールドセクションが参照するエントリを削除しないと容量に
    /// 収まらない場合は `EvictionBlocked` を返し、容量を変更しない
    /// (RFC 9204 Section 3.2.2 / 4.3.1)。`capacity = 0` も、参照中エントリを
    /// 削除しないと収まらない場合は拒否する。
    pub fn set_table_capacity(&mut self, capacity: u64) -> Result<(), QpackError> {
        if capacity > self.max_table_capacity {
            return Err(QpackError::CapacityExceeded);
        }
        if !self.table.try_set_capacity(capacity) {
            return Err(QpackError::EvictionBlocked);
        }
        Ok(())
    }

    /// 動的テーブルへの参照を取得
    pub fn table(&self) -> &DynamicTable {
        &self.table
    }

    /// Known Received Count を取得
    pub fn known_received_count(&self) -> u64 {
        self.known_received_count
    }

    /// 動的テーブルの挿入カウント (エンコーダーが送信した数) を取得
    pub fn insert_count(&self) -> u64 {
        self.table.insert_count()
    }

    /// Known Received Count を更新 (デコーダーからの確認応答)
    pub fn acknowledge(&mut self, count: u64) {
        if count > self.known_received_count {
            self.known_received_count = count;
        }
        self.update_eviction_limit();
    }

    /// フィールドセクションの送信を記録する (RFC 9204 Section 2.1.1)
    ///
    /// Required Insert Count > 0 のフィールドセクションを送信した際に呼び出す。
    /// Section Acknowledgment でこの RIC が ack されるまで、
    /// 関連する動的テーブルエントリの eviction を防ぐ。
    pub fn track_section(&mut self, stream_id: u64, required_insert_count: u64) {
        if required_insert_count > 0 {
            self.unacked_section_rics
                .entry(stream_id)
                .or_default()
                .push_back(required_insert_count);
            self.update_eviction_limit();
        }
    }

    /// Section Acknowledgment を処理する (RFC 9204 Section 4.4.1)
    ///
    /// 指定ストリームの最も古い未 ack フィールドセクションを解放し、
    /// ack された Required Insert Count で Known Received Count を更新する
    /// (RFC 9204 Section 2.1.4)。
    ///
    /// 全て ack 済みのストリームに対する Section Acknowledgment は
    /// QPACK_DECODER_STREAM_ERROR として扱う (RFC 9204 Section 4.4.1)。
    ///
    /// エラー時は `QpackError::DecodeFailed` を返す。呼び出し元で
    /// `ErrorCode::QpackDecoderStreamError` へマッピングすること。
    pub fn ack_section(&mut self, stream_id: u64) -> Result<(), QpackError> {
        let Some(rics) = self.unacked_section_rics.get_mut(&stream_id) else {
            return Err(QpackError::DecodeFailed);
        };
        let Some(ric) = rics.pop_front() else {
            return Err(QpackError::DecodeFailed);
        };
        if rics.is_empty() {
            self.unacked_section_rics.remove(&stream_id);
        }
        // Section Acknowledgment は、デコーダーがそのフィールドセクションのデコードに
        // 必要な全ての動的テーブル状態を受信したことを意味する (RFC 9204 Section 2.1.4)
        if ric > self.known_received_count {
            self.known_received_count = ric;
        }
        self.update_eviction_limit();
        Ok(())
    }

    /// Stream Cancellation を処理する (RFC 9204 Section 4.4.2)
    ///
    /// 指定ストリームの全ての未 ack フィールドセクションを解放する。
    pub fn cancel_stream(&mut self, stream_id: u64) {
        self.unacked_section_rics.remove(&stream_id);
        self.update_eviction_limit();
    }

    /// 未 ack セクションを持つストリーム数を取得
    pub fn blocked_streams_count(&self) -> usize {
        self.unacked_section_rics.len()
    }

    /// eviction_limit を再計算して動的テーブルに設定する
    ///
    /// eviction_limit = 未 ack フィールドセクションの最大 RIC
    /// (保守的: RIC 未満の全エントリを参照している可能性があるとみなす)
    fn update_eviction_limit(&mut self) {
        let max_ric = self
            .unacked_section_rics
            .values()
            .flat_map(|rics| rics.iter())
            .copied()
            .max()
            .unwrap_or(0);
        self.table.set_eviction_limit(max_ric);
        // ack で limit が下がったら、現在の容量に収まるまで削除する
        self.table.evict_to_fit_now();
    }

    /// ヘッダーリストをエンコード
    ///
    /// 動的テーブルを使用しない場合は静的テーブルのみで圧縮。
    /// 動的テーブルを使用する場合は Required Insert Count と Base を適切に設定。
    ///
    /// `blocked_streams_count` はブロックし得るストリーム数 (RIC > 0 の未 ack ストリーム数)。
    /// ピアの SETTINGS_QPACK_BLOCKED_STREAMS に達している場合は
    /// 動的テーブル参照を使用せず静的テーブルのみでエンコードする (RFC 9204 Section 2.1.2)。
    pub fn encode(
        &mut self,
        buf: &mut [u8],
        headers: &[Header],
        blocked_streams_count: usize,
    ) -> Option<usize> {
        // 動的テーブルが空の場合は静的テーブルのみを使用
        if self.table.is_empty() {
            self.last_required_insert_count = 0;
            return self.encode_static_only(buf, headers);
        }

        // 動的テーブル容量が 0 (ピア SETTINGS 未受信等) の場合は静的テーブルのみを使用
        // (RFC 9204 Section 3.2.3: max_table_capacity == 0 では動的テーブル参照禁止)
        if self.max_table_capacity == 0 {
            self.last_required_insert_count = 0;
            return self.encode_static_only(buf, headers);
        }

        // ブロック可能ストリーム数が上限に達している場合は動的テーブル参照を抑止
        // (RFC 9204 Section 2.1.2)
        if blocked_streams_count as u64 >= self.peer_max_blocked_streams {
            self.last_required_insert_count = 0;
            return self.encode_static_only(buf, headers);
        }

        self.encode_with_dynamic(buf, headers)
    }

    /// 直前のエンコードで使用された Required Insert Count を取得
    pub fn last_required_insert_count(&self) -> u64 {
        self.last_required_insert_count
    }

    /// 静的テーブルのみを使用してエンコード
    fn encode_static_only(&self, buf: &mut [u8], headers: &[Header]) -> Option<usize> {
        let mut offset = 0;

        // Required Insert Count = 0 (動的テーブルを参照しない)
        if buf.is_empty() {
            return None;
        }
        buf[offset] = 0x00;
        offset += 1;

        // Delta Base = 0 (Sign = 0)
        if offset >= buf.len() {
            return None;
        }
        buf[offset] = 0x00;
        offset += 1;

        // ヘッダーをエンコード
        for header in headers {
            let encoded = self.encode_header_static_only(&mut buf[offset..], header)?;
            offset += encoded;
        }

        Some(offset)
    }

    /// 動的テーブルを使用してエンコード
    fn encode_with_dynamic(&mut self, buf: &mut [u8], headers: &[Header]) -> Option<usize> {
        // 参照する動的テーブルエントリの最大絶対インデックスを計算
        let mut required_insert_count = 0u64;

        for header in headers {
            // 動的テーブルで検索
            let (exact, name_only) = self.table.find_entry(header.name(), header.value());
            if let Some(idx) = exact {
                if idx + 1 > required_insert_count {
                    required_insert_count = idx + 1;
                }
            } else if let Some(idx) = name_only
                && idx + 1 > required_insert_count
            {
                required_insert_count = idx + 1;
            }
        }

        self.last_required_insert_count = required_insert_count;

        let mut offset = 0;

        // Required Insert Count をエンコード
        let enc_insert_count = self.encode_required_insert_count(required_insert_count);
        offset += integer::encode_integer(&mut buf[offset..], enc_insert_count, 8, 0x00)?;

        // Base = Required Insert Count (シンプルな実装)
        // Sign = 0, Delta Base = 0 (Base = Required Insert Count)
        if offset >= buf.len() {
            return None;
        }
        buf[offset] = 0x00;
        offset += 1;

        let base = required_insert_count;

        // ヘッダーをエンコード
        for header in headers {
            let encoded = self.encode_header_with_dynamic(&mut buf[offset..], header, base)?;
            offset += encoded;
        }

        Some(offset)
    }

    /// Required Insert Count をエンコード (RFC 9204 Section 4.5.1.1)
    ///
    /// max_entries == 0 かつ req_insert_count != 0 は不変条件違反。
    /// 動的テーブルが無効 (max_table_capacity == 0) の場合に動的テーブル参照は発生しない。
    fn encode_required_insert_count(&self, req_insert_count: u64) -> u64 {
        if req_insert_count == 0 {
            return 0;
        }

        let max_entries = self.max_table_capacity / 32;
        debug_assert!(
            max_entries > 0,
            "max_entries == 0 with non-zero req_insert_count is an invariant violation"
        );
        if max_entries == 0 {
            // 防御的フォールバック: 動的テーブル無効時は RIC を 0 として扱う
            return 0;
        }

        let full_range = 2 * max_entries;
        (req_insert_count % full_range) + 1
    }

    /// 静的テーブルのみを使用してヘッダーをエンコード
    fn encode_header_static_only(&self, buf: &mut [u8], header: &Header) -> Option<usize> {
        let (exact_match, name_match) = find_static_entry(header.name(), header.value());

        // N=1 (never-indexed) のヘッダーは完全一致でも Indexed Field Line に
        // 変換しない (RFC 9204 Section 4.5.4 / RFC 7541 Section 6.2.2)。
        // 名前参照のリテラル表現 (N=1) で符号化する。
        if !header.never_indexed()
            && let Some(index) = exact_match
        {
            // Indexed Field Line (静的テーブル)
            return self.encode_indexed_field_static(buf, index);
        }

        if let Some(index) = name_match {
            // Literal with Name Reference (静的テーブル)
            self.encode_literal_with_name_ref_static(
                buf,
                index,
                header.value(),
                header.never_indexed(),
            )
        } else {
            // リテラル名による Literal with Literal Name
            self.encode_literal_with_literal_name(
                buf,
                header.name(),
                header.value(),
                header.never_indexed(),
            )
        }
    }

    /// 動的テーブルを使用してヘッダーをエンコード
    fn encode_header_with_dynamic(
        &self,
        buf: &mut [u8],
        header: &Header,
        base: u64,
    ) -> Option<usize> {
        // 動的テーブルで検索
        let (dyn_exact, dyn_name) = self.table.find_entry(header.name(), header.value());

        // 静的テーブルで検索
        let (static_exact, static_name) = find_static_entry(header.name(), header.value());

        // 優先順位: 動的完全一致 > 静的完全一致 > 動的名前一致 > 静的名前一致 > リテラル
        //
        // N=1 (never-indexed) のヘッダーは完全一致でも Indexed Field Line に
        // 変換しない (RFC 9204 Section 4.5.4 / RFC 7541 Section 6.2.2)。
        // 名前参照のリテラル表現 (N=1) を使い、値はリテラルとして送る。
        if !header.never_indexed() {
            if let Some(abs_index) = dyn_exact {
                // Indexed Field Line (動的テーブル)
                return self.encode_indexed_field_dynamic(buf, abs_index, base);
            }
            if let Some(index) = static_exact {
                // Indexed Field Line (静的テーブル)
                return self.encode_indexed_field_static(buf, index);
            }
        }

        if let Some(abs_index) = dyn_name {
            // Literal with Name Reference (動的テーブル)
            self.encode_literal_with_name_ref_dynamic(
                buf,
                abs_index,
                header.value(),
                base,
                header.never_indexed(),
            )
        } else if let Some(index) = static_name {
            // Literal with Name Reference (静的テーブル)
            self.encode_literal_with_name_ref_static(
                buf,
                index,
                header.value(),
                header.never_indexed(),
            )
        } else {
            // リテラル名によるリテラル表現 (Literal with Literal Name)
            self.encode_literal_with_literal_name(
                buf,
                header.name(),
                header.value(),
                header.never_indexed(),
            )
        }
    }

    /// Indexed Field Line (静的テーブル) をエンコード
    ///
    /// フォーマット: 1TNNNNNN (T=1 は静的テーブル)
    fn encode_indexed_field_static(&self, buf: &mut [u8], index: usize) -> Option<usize> {
        // 0xc0 = 11000000 (T=1)
        integer::encode_integer(buf, index as u64, 6, 0xc0)
    }

    /// Indexed Field Line (動的テーブル) をエンコード (RFC 9204 Section 4.5.2)
    ///
    /// フォーマット: 1TNNNNNN (T=0 は動的テーブル)
    /// relative_index = base - absolute_index - 1
    ///
    /// 現在の `encode_with_dynamic` は base = required_insert_count とするため、
    /// absolute_index < base が必ず成立し Post-Base Index 表現 (Section 4.5.3)
    /// には到達しない (RFC 9204 Section 3.2.6)。
    /// Base < Required Insert Count の戦略を導入した場合に Post-Base 表現が必要になる。
    fn encode_indexed_field_dynamic(
        &self,
        buf: &mut [u8],
        absolute_index: u64,
        base: u64,
    ) -> Option<usize> {
        debug_assert!(
            absolute_index < base,
            "absolute_index >= base の Post-Base Index 表現は未対応 (RFC 9204 Section 4.5.3)"
        );
        let relative_index = base - absolute_index - 1;
        // 0x80 = 10000000 (T=0)
        integer::encode_integer(buf, relative_index, 6, 0x80)
    }

    /// Literal with Name Reference (静的テーブル) をエンコード
    ///
    /// フォーマット: 01NTNNNN (N=never index, T=1 は静的テーブル)
    fn encode_literal_with_name_ref_static(
        &self,
        buf: &mut [u8],
        index: usize,
        value: &[u8],
        never_indexed: bool,
    ) -> Option<usize> {
        // 0x50 = 01010000 (N=0, T=1), never_indexed 時は 0x20 を OR して N=1 (0x70)
        let prefix = if never_indexed { 0x70 } else { 0x50 };
        let mut offset = integer::encode_integer(buf, index as u64, 4, prefix)?;

        // 値のエンコード
        let value_len = self.encode_string(&mut buf[offset..], value)?;
        offset += value_len;

        Some(offset)
    }

    /// Literal with Name Reference (動的テーブル) をエンコード (RFC 9204 Section 4.5.4)
    ///
    /// フォーマット: 01NTNNNN (N=never index, T=0 は動的テーブル)
    /// relative_index = base - absolute_index - 1
    ///
    /// 現在の `encode_with_dynamic` は base = required_insert_count とするため、
    /// absolute_index < base が必ず成立し Post-Base Name Reference 表現 (Section 4.5.5)
    /// には到達しない (RFC 9204 Section 3.2.6)。
    /// Base < Required Insert Count の戦略を導入した場合に Post-Base 表現が必要になる。
    fn encode_literal_with_name_ref_dynamic(
        &self,
        buf: &mut [u8],
        absolute_index: u64,
        value: &[u8],
        base: u64,
        never_indexed: bool,
    ) -> Option<usize> {
        debug_assert!(
            absolute_index < base,
            "absolute_index >= base の Post-Base Name Reference 表現は未対応 (RFC 9204 Section 4.5.5)"
        );
        let relative_index = base - absolute_index - 1;
        // 0x40 = 01000000 (N=0, T=0), never_indexed 時は 0x20 を OR して N=1 (0x60)
        let prefix = if never_indexed { 0x60 } else { 0x40 };
        let mut offset = integer::encode_integer(buf, relative_index, 4, prefix)?;

        // 値のエンコード
        let value_len = self.encode_string(&mut buf[offset..], value)?;
        offset += value_len;

        Some(offset)
    }

    /// Literal with Literal Name をエンコード
    ///
    /// フォーマット (RFC 9204 Section 4.5.6):
    /// ```text
    ///      0   1   2   3   4   5   6   7
    ///    +---+---+---+---+---+---+---+---+
    ///    | 0 | 0 | 1 | N |H|    Name     |
    ///    +---+---+---+---+---+-----------+
    ///    |  Name String (Length octets)  |
    ///    +-------------------------------+
    ///    |H|     Value Length (7+)       |
    ///    +---+---------------------------+
    ///    |  Value String (Length octets) |
    ///    +-------------------------------+
    /// ```
    fn encode_literal_with_literal_name(
        &self,
        buf: &mut [u8],
        name: &[u8],
        value: &[u8],
        never_indexed: bool,
    ) -> Option<usize> {
        let mut offset = 0;

        // 名前のエンコード (3-bit prefix)
        // Prefix: 001N (N=never_indexed), never_indexed 時は 0x10 を OR して N=1 (0x30)
        // H ビット (bit 3) と Name Length (bits 0-2)
        let prefix = if never_indexed { 0x30 } else { 0x20 };
        let name_len = self.encode_string_with_prefix(buf, name, 3, prefix)?;
        offset += name_len;

        // 値のエンコード (7 ビットプレフィックスの文字列リテラル)
        let value_len = self.encode_string(&mut buf[offset..], value)?;
        offset += value_len;

        Some(offset)
    }

    /// 文字列を指定された prefix bits でエンコード
    fn encode_string_with_prefix(
        &self,
        buf: &mut [u8],
        data: &[u8],
        prefix_bits: u8,
        prefix: u8,
    ) -> Option<usize> {
        super::wire::encode_string_with_prefix(buf, data, prefix_bits, prefix, self.use_huffman)
    }

    /// 文字列をエンコード (7-bit prefix)
    fn encode_string(&self, buf: &mut [u8], data: &[u8]) -> Option<usize> {
        super::wire::encode_string(buf, data, self.use_huffman)
    }

    /// エントリを動的テーブルに挿入し、対応するエンコーダーストリーム命令を返す
    ///
    /// 戻り値の [`EncoderInstruction`] をエンコーダーストリームへ書き込むことで、
    /// デコーダーの動的テーブルと同期する。命令を送らずに挿入したエントリを
    /// 参照すると、デコーダーは Required Insert Count を満たせずブロックする
    /// (RFC 9204 Section 2.1.2 / 4.3)。
    ///
    /// 静的名前を持つヘッダーは Insert With Name Reference を、それ以外は
    /// Insert With Literal Name を返す (RFC 9204 Section 4.3.2 / 4.3.3)。
    ///
    /// # エラー
    ///
    /// - [`QpackError::DynamicTableDisabled`][]:
    ///   `max_table_capacity` が 0 (RFC 9204 Section 3.2.3)
    /// - [`QpackError::InsertFailed`][]:
    ///   エントリが容量を超えるか、未 ack のフィールドセクションから参照されて
    ///   いるエントリを削除しないと収まらない
    ///   (RFC 9204 Section 2.1.1 / 3.2.2)
    pub fn insert(
        &mut self,
        name: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<EncoderInstruction, QpackError> {
        // 動的テーブルが無効な間は挿入もエンコーダーストリーム命令の送信も
        // 禁止される (RFC 9204 Section 3.2.3)。
        if self.max_table_capacity == 0 {
            return Err(QpackError::DynamicTableDisabled);
        }

        // 静的名前参照が使える場合は、テーブルへ名前を渡す前に索引を求める。
        let (_, static_name) = find_static_entry(&name, b"");
        if let Some(index) = static_name {
            // 値は命令が所有するため、テーブルへは複製を渡す。
            if self.table.insert(name, value.clone()).is_none() {
                return Err(QpackError::InsertFailed);
            }
            return Ok(EncoderInstruction::InsertWithNameReference {
                is_static: true,
                name_index: index as u64,
                value,
            });
        }

        if self.table.insert(name.clone(), value.clone()).is_none() {
            return Err(QpackError::InsertFailed);
        }
        Ok(EncoderInstruction::InsertWithLiteralName { name, value })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_indexed_field() {
        let mut encoder = Encoder::new().use_huffman(false);
        let headers = vec![Header::new(b":method", b"GET").expect("test must succeed")];

        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");

        // Required Insert Count (0) + Delta Base (0) + Indexed Field (17)
        assert!(len >= 3);
        assert_eq!(buf[0], 0x00); // Required Insert Count
        assert_eq!(buf[1], 0x00); // Delta Base
        assert_eq!(buf[2], 0xc0 | 17); // Indexed static table entry 17 (:method GET)
    }

    #[test]
    fn test_encode_literal_with_name_ref() {
        let mut encoder = Encoder::new().use_huffman(false);
        let headers = vec![Header::new(b":status", b"201").expect("test must succeed")];

        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");

        assert!(len >= 3);
        assert_eq!(buf[0], 0x00); // Required Insert Count
        assert_eq!(buf[1], 0x00); // Delta Base
        // 静的テーブルの名前参照 (24 が最初の :status エントリ)
    }

    #[test]
    fn test_encode_literal_with_literal_name() {
        let mut encoder = Encoder::new().use_huffman(false);
        let headers = vec![Header::new(b"x-custom", b"value").expect("test must succeed")];

        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");

        assert!(len > 4);
        assert_eq!(buf[0], 0x00); // Required Insert Count
        assert_eq!(buf[1], 0x00); // Delta Base
        // Literal with Literal Name: 001N|H|LLL
        // N=0, H=0, LLL=7 (max for 3-bit), 続きに 1 (8-7=1)
        // "x-custom" は 8 バイトなので 3-bit prefix を超える
        assert_eq!(buf[2], 0x27); // 0x20 | 7 = 0x27
        assert_eq!(buf[3], 0x01); // 8 - 7 = 1
    }

    #[test]
    fn test_encode_multiple_headers() {
        let mut encoder = Encoder::new();
        let headers = vec![
            Header::new(b":method", b"GET").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":path", b"/").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
        ];

        let mut buf = vec![0u8; 128];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");
        assert!(len > 0);
    }

    #[test]
    fn test_static_table_boundary() {
        // index >= 64 のエンコード (複数バイトのエンコードが必要)
        let mut encoder = Encoder::new();

        // index 98 (x-frame-options: sameorigin)
        let headers =
            vec![Header::new(b"x-frame-options", b"sameorigin").expect("test must succeed")];
        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");
        assert!(len > 0);
    }

    #[test]
    fn test_estimate_encoded_size() {
        let headers = vec![
            Header::new(b":method", b"GET").expect("test must succeed"),
            Header::new(b"x-custom", b"value").expect("test must succeed"),
        ];
        let estimate = estimate_encoded_size(&headers);
        assert!(estimate > 0);
    }

    #[test]
    fn encoded_integer_len_はプレフィックス境界で正しい長さを返す() {
        // 6 ビットプレフィックス: 62 未満は 1 バイト、62 以上は継続バイトを持つ
        assert_eq!(encoded_integer_len(0, 6), 1);
        assert_eq!(encoded_integer_len(62, 6), 1);
        assert_eq!(encoded_integer_len(63, 6), 2);
        assert_eq!(encoded_integer_len(63 + 127, 6), 2);
        assert_eq!(encoded_integer_len(63 + 128, 6), 3);
        // 7 ビットプレフィックス: 126 まで 1 バイト、127 以上は継続バイトを持つ
        assert_eq!(encoded_integer_len(126, 7), 1);
        assert_eq!(encoded_integer_len(127, 7), 2);
        assert_eq!(encoded_integer_len(127 + 127, 7), 2);
        assert_eq!(encoded_integer_len(127 + 128, 7), 3);
    }

    #[test]
    fn 見積りは静的テーブル完全一致の実エンコード長と一致する() {
        let headers = vec![Header::new(b":method", b"GET").expect("test must succeed")];
        let estimate = estimate_encoded_size(&headers);

        let mut encoder = Encoder::new().use_huffman(false);
        let mut buf = vec![0u8; estimate];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");
        assert_eq!(len, estimate, "静的テーブル完全一致の見積りが実長と不一致");
    }

    #[test]
    fn 見積りは値長プレフィックスの境界を考慮する() {
        // cookie は静的テーブルに名前があるため Literal with Name Reference になり、
        // 16,384 バイトの値は 7 ビットプレフィックスの長さ表現が 3 バイトになる。
        // 旧実装の「2 + 1 + 値長」では 2 バイト不足していた。
        // 0x80 はハフマン符号化が生データより長くなるため、非ハフマンでエンコードされる。
        let value = vec![0x80u8; 16_384];
        let headers = vec![Header::new(b"cookie", value).expect("test must succeed")];
        let estimate = estimate_encoded_size(&headers);

        let mut encoder = Encoder::new();
        let mut buf = vec![0u8; estimate];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");
        assert_eq!(
            len, estimate,
            "ハフマンが使われない値では見積りが実長と一致すること"
        );

        // 1 バイトでも不足するとエンコードに失敗する (見積りが厳密であること)
        let mut short = vec![0u8; estimate - 1];
        assert!(
            encoder.encode(&mut short, &headers, 0).is_none(),
            "見積り - 1 バイトではエンコードに失敗すること"
        );
    }

    #[test]
    fn 見積りはハフマン符号化されたエンコード結果の上限になる() {
        // 静的名前一致・完全一致・リテラル名の 3 経路と、長さプレフィックスの境界を含む。
        // ハフマン符号化は生データより短くなる場合にのみ使われるため、見積りは常に上限になる。
        let headers = vec![
            Header::new(b":method", b"GET").expect("test must succeed"),
            Header::new(b"cookie", vec![b'a'; 16_384]).expect("test must succeed"),
            Header::new(b"x-custom", vec![b'b'; 128]).expect("test must succeed"),
            Header::new(b"x-empty", b"").expect("test must succeed"),
        ];
        let estimate = estimate_encoded_size(&headers);

        let mut encoder = Encoder::new(); // ハフマン有効
        let mut buf = vec![0u8; estimate];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("見積りサイズのバッファでエンコードできること");
        assert!(
            len <= estimate,
            "見積り {} が実エンコード長 {} より小さい",
            estimate,
            len
        );
    }

    #[test]
    fn never_indexed_ヘッダーは_n_ビットを立ててエンコードされる() {
        // N=1 (never-indexed) のリテラル表現がエンコードされることを確認する
        // (RFC 9204 Section 4.5.4 / RFC 7541 Section 6.2.2)。
        let mut encoder = Encoder::new().use_huffman(false);

        // 静的テーブルに名前がある場合: Literal with Name Reference (01NT, N=1, T=1)
        // `:authority` は静的テーブル index 0 の名前を持つ
        let headers = vec![
            Header::new(b":authority", b"example.com")
                .expect("test must succeed")
                .with_never_indexed(true),
        ];
        let mut buf = vec![0u8; 64];
        encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");
        assert_eq!(
            buf[2], 0x70,
            "N=1 の Literal with Name Reference (0111 xxxx) であること"
        );

        // 静的テーブルに名前がない場合: Literal with Literal Name (001N)
        // "x-custom" は 8 バイトなので 3 ビットプレフィックスを超える
        let headers = vec![
            Header::new(b"x-custom", b"value")
                .expect("test must succeed")
                .with_never_indexed(true),
        ];
        let mut buf = vec![0u8; 64];
        encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");
        assert_eq!(
            buf[2], 0x37,
            "N=1 の Literal with Literal Name (0011 0111) であること"
        );
    }

    #[test]
    fn never_indexed_ヘッダーは静的な完全一致でも_indexed_field_line_にならない() {
        // authorization の空値は静的テーブル index 84 の完全一致だが、
        // N=1 の場合は Indexed Field Line (0xc0 | 84) に変換しないこと
        // (RFC 9204 Section 4.5.4 / RFC 7541 Section 6.2.2)。
        let mut encoder = Encoder::new().use_huffman(false);
        let headers = vec![
            Header::new(b"authorization", b"")
                .expect("test must succeed")
                .with_never_indexed(true),
        ];
        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");

        // Required Insert Count = 0、Delta Base = 0、
        // Literal with Name Reference (N=1, T=1, index 84 = 0x7f 0x45)、値長 0
        assert_eq!(
            &buf[..len],
            &[0x00, 0x00, 0x7f, 0x45, 0x00],
            "N=1 の完全一致は Indexed Field Line ではなくリテラル表現になること"
        );
    }

    #[test]
    fn never_indexed_ヘッダーは動的な完全一致でも_indexed_field_line_にならない() {
        // 動的テーブルに完全一致するエントリがあっても、N=1 の場合は
        // Indexed Field Line (0x80 | relative_index) に変換しないこと。
        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder
            .set_table_capacity(1024)
            .expect("test: capacity within max");
        encoder.set_peer_max_blocked_streams(100);
        encoder
            .insert(b"authorization".to_vec(), b"Bearer super-secret".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        let headers = vec![
            Header::new(b"authorization", b"Bearer super-secret")
                .expect("test must succeed")
                .with_never_indexed(true),
        ];
        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");

        // Required Insert Count = 1 (エンコード値 2)、Delta Base = 0、
        // Literal with Name Reference (N=1, T=0, relative index 0 = 0x60)、
        // 値長 19 (0x13)
        assert_eq!(buf[0], 0x02, "Required Insert Count が 1 であること");
        assert_eq!(buf[1], 0x00, "Delta Base が 0 であること");
        assert_eq!(
            buf[2], 0x60,
            "N=1 の Literal with Name Reference (0110 xxxx) であること"
        );
        assert_eq!(buf[3], 0x13, "値長が 19 であること");
        assert_eq!(&buf[4..len], b"Bearer super-secret");
    }

    #[test]
    fn test_dynamic_encoder_static_only() {
        let mut encoder = DynamicEncoder::new().use_huffman(false);
        let headers = vec![Header::new(b":method", b"GET").expect("test must succeed")];

        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode_with_dynamic(&mut buf, &headers)
            .expect("test must succeed");

        assert!(len >= 3);
        assert_eq!(buf[0], 0x00); // Required Insert Count
        assert_eq!(buf[1], 0x00); // Delta Base
        assert_eq!(buf[2], 0xc0 | 17); // Indexed static table entry 17
    }

    #[test]
    fn test_dynamic_encoder_with_dynamic_table() {
        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder
            .set_table_capacity(1024)
            .expect("test: capacity within max");
        encoder.set_peer_max_blocked_streams(100);

        // 動的テーブルにエントリを挿入
        encoder
            .insert(b":authority".to_vec(), b"www.example.com".to_vec())
            .expect("テスト用エントリの挿入に成功すること");
        assert_eq!(encoder.table().len(), 1);

        // エンコード
        let headers =
            vec![Header::new(b":authority", b"www.example.com").expect("test must succeed")];
        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode_with_dynamic(&mut buf, &headers)
            .expect("test must succeed");

        // Required Insert Count > 0 (動的テーブルを参照)
        assert!(len >= 3);
        // Encoded Insert Count = (1 % (2 * (4096/32))) + 1 = 2
        assert!(buf[0] > 0);
    }

    #[test]
    fn test_dynamic_encoder_blocked_streams_limit() {
        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder
            .set_table_capacity(1024)
            .expect("test: capacity within max");
        encoder.set_peer_max_blocked_streams(2);

        // 動的テーブルにエントリを挿入
        encoder
            .insert(b":authority".to_vec(), b"www.example.com".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        // blocked_streams_count < peer_max_blocked_streams: 動的テーブルを使用
        let headers =
            vec![Header::new(b":authority", b"www.example.com").expect("test must succeed")];
        let mut buf = vec![0u8; 64];
        let _len = encoder
            .encode(&mut buf, &headers, 0)
            .expect("test must succeed");
        assert!(buf[0] > 0); // RIC > 0

        // blocked_streams_count >= peer_max_blocked_streams: 静的テーブルのみ
        let mut buf2 = vec![0u8; 64];
        let len2 = encoder
            .encode(&mut buf2, &headers, 2)
            .expect("test must succeed");
        assert_eq!(buf2[0], 0x00); // RIC = 0
        assert!(len2 > 0);
    }

    #[test]
    fn test_dynamic_encoder_prefer_dynamic() {
        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder
            .set_table_capacity(1024)
            .expect("test: capacity within max");
        encoder.set_peer_max_blocked_streams(100);

        // :method = GET は静的テーブルにある (インデックス 17)
        // しかし、動的テーブルに追加すると動的テーブルが優先される
        encoder
            .insert(b":method".to_vec(), b"GET".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        let headers = vec![Header::new(b":method", b"GET").expect("test must succeed")];
        let mut buf = vec![0u8; 64];
        let len = encoder
            .encode_with_dynamic(&mut buf, &headers)
            .expect("test must succeed");

        assert!(len >= 3);
        // Required Insert Count が設定されている
        assert!(buf[0] > 0);
    }

    #[test]
    fn ack_section_は未追跡ストリームに対してエラーを返す() {
        let mut encoder = DynamicEncoder::new();
        // track_section していないストリーム ID に対する ack_section は
        // QPACK_DECODER_STREAM_ERROR (RFC 9204 Section 4.4.1)
        assert!(encoder.ack_section(42).is_err());
    }

    #[test]
    fn ack_section_は全て_ack_済みのストリームに対してエラーを返す() {
        let mut encoder = DynamicEncoder::new();
        encoder.track_section(1, 5);
        assert!(encoder.ack_section(1).is_ok());
        // 2 回目の ack は全て ack 済みなのでエラー
        assert!(encoder.ack_section(1).is_err());
    }

    #[test]
    fn encode_required_insert_count_は_max_entries_が_0_かつ_ric_が_0_のとき_0_を返す() {
        let encoder = DynamicEncoder::new();
        assert_eq!(encoder.encode_required_insert_count(0), 0);
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "invariant violation"))]
    fn encode_required_insert_count_は_max_entries_が_0_かつ_ric_が非ゼロのとき不変条件違反を検出する()
     {
        // debug ビルド: debug_assert! で panic する
        // release ビルド: 防御的に 0 を返す
        let encoder = DynamicEncoder::new();
        let result = encoder.encode_required_insert_count(5);
        // release ビルドで到達する場合
        assert_eq!(result, 0);
    }

    #[test]
    fn 相対インデックス表現は引き続き正しく動作する() {
        // absolute_index=1, base=3 → relative_index=1
        let encoder = DynamicEncoder::new();
        let mut buf = vec![0u8; 16];
        let len = encoder
            .encode_indexed_field_dynamic(&mut buf, 1, 3)
            .expect("test must succeed");
        assert_eq!(len, 1);
        // 0x80 | 1 = 0x81 (10000001)
        assert_eq!(buf[0], 0x81);
    }
    /// RFC 9204 Section 3.2.2 / 4.3.1: 未 ack セクションが参照するエントリを
    /// 削除しないと容量に収まらない場合、容量変更を拒否する
    #[test]
    fn test_set_table_capacity_rejected_when_eviction_blocked() {
        let mut encoder = DynamicEncoder::new();
        encoder.set_max_table_capacity(4096);
        encoder
            .set_table_capacity(200)
            .expect("test: capacity within max");
        encoder.set_peer_max_blocked_streams(100);

        encoder
            .insert(b"name1".to_vec(), b"value1".to_vec())
            .expect("テスト用エントリの挿入に成功すること");
        encoder
            .insert(b"name2".to_vec(), b"value2".to_vec())
            .expect("テスト用エントリの挿入に成功すること");
        encoder
            .insert(b"name3".to_vec(), b"value3".to_vec())
            .expect("テスト用エントリの挿入に成功すること");
        assert_eq!(encoder.table().current_size(), 129);

        // RIC=1 の未 ack セクションが abs=0 を参照している
        encoder.track_section(0, 1);
        assert_eq!(
            encoder.set_table_capacity(50),
            Err(QpackError::EvictionBlocked)
        );
        assert_eq!(encoder.table().max_capacity(), 200);
        assert_eq!(encoder.table().current_size(), 129);

        // 容量 0 も参照中エントリを削除できないため拒否される
        assert_eq!(
            encoder.set_table_capacity(0),
            Err(QpackError::EvictionBlocked)
        );

        // ack で limit が下がれば容量変更できる
        encoder.ack_section(0).expect("test: tracked section");
        encoder
            .set_table_capacity(50)
            .expect("test: eviction is allowed after ack");
        assert_eq!(encoder.table().max_capacity(), 50);
        assert!(encoder.table().current_size() <= 50);
    }
}
